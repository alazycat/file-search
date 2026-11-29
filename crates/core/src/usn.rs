//! NTFS USN change-journal access (`FSCTL_QUERY_USN_JOURNAL`,
//! `FSCTL_READ_USN_JOURNAL`).
//!
//! Used to answer "did anything on this volume change since the index was
//! built?" without walking the disk. Records are returned in journal order and
//! carry the file reference, parent reference, attributes and file name.

use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalInfo {
    pub id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsnRecord {
    /// File reference number (low 48 bits; the high 16 bits are a sequence number).
    pub frn: u64,
    pub parent_frn: u64,
    pub usn: i64,
    pub reason: u32,
    pub attrs: u32,
    pub name: String,
}

/// The 48-bit record number of a file reference.
#[inline]
pub fn record_number(frn: u64) -> u64 {
    frn & 0x0000_FFFF_FFFF_FFFF
}

/// Result of one bounded journal read.
pub struct JournalDelta {
    pub records: Vec<UsnRecord>,
    /// Start position for the next read.
    pub next_usn: i64,
    /// True when `max_records` was hit and more data remains.
    pub truncated: bool,
    /// True when at least one record could not be parsed (format or bounds).
    pub unparsed: bool,
}

/// Parse V2/V3 USN records from a `FSCTL_READ_USN_JOURNAL` output buffer.
///
/// `buf` starts after the 8-byte `USN` prefix (the next start position).
pub(crate) fn parse_records(buf: &[u8], out: &mut Vec<UsnRecord>) -> bool {
    let mut offset = 0usize;
    let mut all_parsed = true;
    while offset + 8 <= buf.len() {
        let len = rd_u32(buf, offset) as usize;
        if len < 60 || offset + len > buf.len() {
            all_parsed = false;
            break;
        }
        let major = rd_u16(buf, offset + 4);
        let record = match major {
            2 => {
                let name_len = rd_u16(buf, offset + 56) as usize;
                let name_off = rd_u16(buf, offset + 58) as usize;
                if name_len == 0 || name_off + name_len * 2 > len {
                    None
                } else {
                    Some(UsnRecord {
                        frn: rd_u64(buf, offset + 8),
                        parent_frn: rd_u64(buf, offset + 16),
                        usn: rd_i64(buf, offset + 24),
                        reason: rd_u32(buf, offset + 40),
                        attrs: rd_u32(buf, offset + 52),
                        name: utf16_name(buf, offset + name_off, name_len),
                    })
                }
            }
            // 128-bit references; only the low 64 bits are used.
            3 if len >= 76 => {
                let name_len = rd_u16(buf, offset + 72) as usize;
                let name_off = rd_u16(buf, offset + 74) as usize;
                if name_len == 0 || name_off + name_len * 2 > len {
                    None
                } else {
                    Some(UsnRecord {
                        frn: rd_u64(buf, offset + 8),
                        parent_frn: rd_u64(buf, offset + 24),
                        usn: rd_i64(buf, offset + 40),
                        reason: rd_u32(buf, offset + 56),
                        attrs: rd_u32(buf, offset + 68),
                        name: utf16_name(buf, offset + name_off, name_len),
                    })
                }
            }
            _ => None,
        };
        match record {
            Some(record) => out.push(record),
            None => all_parsed = false,
        }
        offset += len;
    }
    all_parsed
}

fn utf16_name(buf: &[u8], offset: usize, code_units: usize) -> String {
    let mut units = Vec::with_capacity(code_units);
    for i in 0..code_units {
        units.push(rd_u16(buf, offset + i * 2));
    }
    String::from_utf16_lossy(&units)
}

fn rd_u16(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([buf[at], buf[at + 1]])
}

fn rd_u32(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

fn rd_u64(buf: &[u8], at: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[at..at + 8]);
    u64::from_le_bytes(b)
}

fn rd_i64(buf: &[u8], at: usize) -> i64 {
    rd_u64(buf, at) as i64
}

/// 64-bit file id (record number) of an existing file or directory.
pub fn file_id(path: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle, OPEN_EXISTING,
        };

        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return None;
        }
        let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
        let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
        unsafe { CloseHandle(handle) };
        if ok == 0 {
            return None;
        }
        Some(((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

/// An open volume handle for journal queries.
pub struct Journal {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
    #[cfg(not(windows))]
    _private: (),
}

#[cfg(windows)]
impl Drop for Journal {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.handle) };
    }
}

impl Journal {
    pub fn open(volume: char) -> Result<Self, String> {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::{
                GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
            };
            use windows_sys::Win32::Storage::FileSystem::{
                CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
            };

            let path: Vec<u16> = format!("\\\\.\\{volume}:")
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
            let handle = unsafe {
                CreateFileW(
                    path.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    share,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };
            let handle = if handle == INVALID_HANDLE_VALUE {
                unsafe {
                    CreateFileW(
                        path.as_ptr(),
                        GENERIC_READ,
                        share,
                        std::ptr::null(),
                        OPEN_EXISTING,
                        0,
                        std::ptr::null_mut(),
                    )
                }
            } else {
                handle
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(format!(
                    "无法打开卷 {volume}:（需要管理员权限）: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(Self { handle })
        }
        #[cfg(not(windows))]
        {
            let _ = volume;
            Err("USN 日志仅支持 Windows".into())
        }
    }

    pub fn info(&self) -> Result<JournalInfo, String> {
        #[cfg(windows)]
        {
            use std::ffi::c_void;
            use windows_sys::Win32::System::IO::DeviceIoControl;
            use windows_sys::Win32::System::Ioctl::{FSCTL_QUERY_USN_JOURNAL, USN_JOURNAL_DATA_V0};

            let mut buf = [0u64; 16];
            let mut returned = 0u32;
            let ok = unsafe {
                DeviceIoControl(
                    self.handle,
                    FSCTL_QUERY_USN_JOURNAL,
                    std::ptr::null(),
                    0,
                    buf.as_mut_ptr() as *mut c_void,
                    size_of_val(&buf) as u32,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || returned < size_of::<USN_JOURNAL_DATA_V0>() as u32 {
                return Err(format!(
                    "USN 日志不可用（未启用或无权限）: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let data =
                unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const USN_JOURNAL_DATA_V0) };
            if data.UsnJournalID == 0 || data.NextUsn <= 0 {
                return Err("USN 日志不可用（未启用）".into());
            }
            Ok(JournalInfo {
                id: data.UsnJournalID,
                first_usn: data.FirstUsn,
                next_usn: data.NextUsn,
            })
        }
        #[cfg(not(windows))]
        {
            Err("USN 日志仅支持 Windows".into())
        }
    }

    /// Read journal records starting at `start_usn`, at most `max_records`.
    pub fn read_since(&self, start_usn: i64, max_records: usize) -> Result<JournalDelta, String> {
        #[cfg(windows)]
        {
            use std::ffi::c_void;
            use windows_sys::Win32::System::IO::DeviceIoControl;
            use windows_sys::Win32::System::Ioctl::{
                FSCTL_READ_USN_JOURNAL, READ_USN_JOURNAL_DATA_V0,
            };

            let info = self.info()?;
            let mut records = Vec::new();
            let mut usn = start_usn;
            let mut truncated = false;
            let mut unparsed = false;
            // `u64` backing keeps the buffer 8-byte aligned for DeviceIoControl.
            let mut buf = vec![0u64; 32 * 1024];

            while records.len() < max_records {
                let request = READ_USN_JOURNAL_DATA_V0 {
                    StartUsn: usn,
                    ReasonMask: u32::MAX,
                    ReturnOnlyOnClose: 0,
                    Timeout: 0,
                    BytesToWaitFor: 0,
                    UsnJournalID: info.id,
                };
                let mut returned = 0u32;
                let ok = unsafe {
                    DeviceIoControl(
                        self.handle,
                        FSCTL_READ_USN_JOURNAL,
                        &request as *const _ as *const c_void,
                        size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                        buf.as_mut_ptr() as *mut c_void,
                        size_of_val(&buf[..]) as u32,
                        &mut returned,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    // ERROR_HANDLE_EOF (38) means the journal has no more records.
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() == Some(38) {
                        break;
                    }
                    return Err(format!("读取 USN 日志失败: {err}"));
                }
                if returned <= 8 {
                    break;
                }
                let bytes = unsafe {
                    std::slice::from_raw_parts(buf.as_ptr() as *const u8, returned as usize)
                };
                let next_usn = rd_i64(bytes, 0);
                let before = records.len();
                if !parse_records(&bytes[8..], &mut records) {
                    unparsed = true;
                }
                if records.len() == before && next_usn <= usn {
                    break;
                }
                if next_usn <= usn {
                    break;
                }
                usn = next_usn;
                if records.len() >= max_records {
                    truncated = true;
                    break;
                }
                if usn >= info.next_usn {
                    break;
                }
            }
            if records.len() > max_records {
                records.truncate(max_records);
                truncated = true;
            }
            Ok(JournalDelta {
                records,
                next_usn: usn,
                truncated,
                unparsed,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = (start_usn, max_records);
            Err("USN 日志仅支持 Windows".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_v2(buf: &mut Vec<u8>, frn: u64, parent: u64, usn: i64, name: &str) -> usize {
        let units: Vec<u16> = name.encode_utf16().collect();
        let name_off = 60usize;
        let mut len = name_off + units.len() * 2;
        len = len.div_ceil(8) * 8;
        let start = buf.len();
        buf.resize(start + len, 0);
        let rec = &mut buf[start..start + len];
        rec[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        rec[4..6].copy_from_slice(&2u16.to_le_bytes());
        rec[8..16].copy_from_slice(&frn.to_le_bytes());
        rec[16..24].copy_from_slice(&parent.to_le_bytes());
        rec[24..32].copy_from_slice(&usn.to_le_bytes());
        rec[40..44].copy_from_slice(&0x100u32.to_le_bytes());
        rec[52..56].copy_from_slice(&0x20u32.to_le_bytes());
        rec[56..58].copy_from_slice(&(units.len() as u16).to_le_bytes());
        rec[58..60].copy_from_slice(&(name_off as u16).to_le_bytes());
        for (i, unit) in units.iter().enumerate() {
            rec[name_off + i * 2..name_off + i * 2 + 2].copy_from_slice(&unit.to_le_bytes());
        }
        len
    }

    #[test]
    fn parses_v2_records() {
        let mut buf = Vec::new();
        push_v2(&mut buf, 0x1234, 0x5, 100, "report.txt");
        push_v2(&mut buf, 0x1235, 0x1234, 200, "笔记.docx");
        let mut out = Vec::new();
        assert!(parse_records(&buf, &mut out));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].frn, 0x1234);
        assert_eq!(out[0].parent_frn, 0x5);
        assert_eq!(out[0].name, "report.txt");
        assert_eq!(out[1].usn, 200);
        assert_eq!(out[1].name, "笔记.docx");
    }

    fn push_v3(buf: &mut Vec<u8>, frn: u64, parent: u64, usn: i64, name: &str) -> usize {
        let units: Vec<u16> = name.encode_utf16().collect();
        let name_off = 76usize;
        let mut len = name_off + units.len() * 2;
        len = len.div_ceil(8) * 8;
        let start = buf.len();
        buf.resize(start + len, 0);
        let rec = &mut buf[start..start + len];
        rec[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        rec[4..6].copy_from_slice(&3u16.to_le_bytes());
        rec[8..16].copy_from_slice(&frn.to_le_bytes());
        rec[24..32].copy_from_slice(&parent.to_le_bytes());
        rec[40..48].copy_from_slice(&usn.to_le_bytes());
        rec[56..60].copy_from_slice(&0x200u32.to_le_bytes());
        rec[68..72].copy_from_slice(&0x10u32.to_le_bytes());
        rec[72..74].copy_from_slice(&(units.len() as u16).to_le_bytes());
        rec[74..76].copy_from_slice(&(name_off as u16).to_le_bytes());
        for (i, unit) in units.iter().enumerate() {
            rec[name_off + i * 2..name_off + i * 2 + 2].copy_from_slice(&unit.to_le_bytes());
        }
        len
    }

    #[test]
    fn parses_v3_records() {
        let mut buf = Vec::new();
        push_v3(&mut buf, 0x77, 0x5, 42, "v3-name.txt");
        let mut out = Vec::new();
        assert!(parse_records(&buf, &mut out));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "v3-name.txt");
        assert_eq!(out[0].attrs, 0x10);
        assert_eq!(out[0].parent_frn, 0x5);
    }

    #[test]
    fn record_numbers_mask_sequence() {
        assert_eq!(record_number(0x0005_0000_0000_002A), 0x2A);
    }

    #[test]
    fn ignores_truncated_tail() {
        let mut buf = Vec::new();
        push_v2(&mut buf, 1, 5, 1, "a.txt");
        let mut out = Vec::new();
        assert!(!parse_records(&buf[..40], &mut out));
        assert!(out.is_empty());
    }
}
