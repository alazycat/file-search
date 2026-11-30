//! 结果拖出到资源管理器：OLE `DoDragDrop` 拖放源（CF_HDROP + `IDropSource`）。
//!
//! 全程在独立 STA 线程中执行——`DoDragDrop` 自带模态消息循环，
//! 不阻塞 gpui 主线程；拖放期间资源管理器按 CF_HDROP 语义复制文件。

use windows::core::{implement, HRESULT};
use windows::Win32::Foundation::{
    DRAGDROP_S_DROP, DV_E_FORMATETC, E_NOTIMPL, HGLOBAL, POINT,
};
use windows::Win32::System::Com::{
    CoInitializeEx, COINIT_APARTMENTTHREADED, DATADIR_GET, FORMATETC, IDataObject,
    IDataObject_Impl, STGMEDIUM, TYMED_HGLOBAL, DVASPECT_CONTENT,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{
    DoDragDrop, CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, IDropSource, IDropSource_Impl,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::{DROPFILES, SHCreateStdEnumFmtEtc};

/// OLE 文档值 0x80040103；windows crate 未提供常量，手写。
const OLE_E_ADVISENOTSUPPORTED: HRESULT = HRESULT(0x80040103_u32 as _);
/// OLE 文档值 0x00040101（DRAGDROP_S_CANCEL）；同上。
const DRAGDROP_S_CANCEL: HRESULT = HRESULT(0x00040101_u32 as _);

/// 构造 CF_HDROP 全局内存：DROPFILES 头 + 双 NUL 结尾宽字符路径表。
fn build_hdrop(paths_wide: &[u16]) -> windows::core::Result<HGLOBAL> {
    let header = std::mem::size_of::<DROPFILES>();
    let data = paths_wide.len() * 2;
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, header + data)?;
        let p = GlobalLock(h) as *mut u8;
        if p.is_null() {
            return Err(windows::core::Error::from_hresult(HRESULT(
                0x8007000E_u32 as _,
            )));
        }
        std::ptr::write(
            p as *mut DROPFILES,
            DROPFILES {
                pFiles: header as u32,
                pt: POINT::default(),
                fNC: windows::core::BOOL(0),
                fWide: windows::core::BOOL(1),
            },
        );
        std::ptr::copy_nonoverlapping(
            paths_wide.as_ptr() as *const u8,
            p.add(header),
            data,
        );
        let _ = GlobalUnlock(h);
        Ok(h)
    }
}

/// 提供单个 CF_HDROP 格式的 `IDataObject`。每次 `GetData` 返回新分配的副本
/// （目标释放后源数据仍可重复读取）。
#[implement(IDataObject)]
struct FileDataObject {
    paths_wide: Vec<u16>,
}

impl IDataObject_Impl for FileDataObject_Impl {
    fn GetData(
        &self,
        pformatetcin: *const FORMATETC,
    ) -> windows::core::Result<STGMEDIUM> {
        unsafe {
            let f = &*pformatetcin;
            if f.cfFormat != CF_HDROP.0 || f.tymed & (TYMED_HGLOBAL.0 as u32) == 0 {
                return Err(windows::core::Error::from_hresult(DV_E_FORMATETC));
            }
            let h = build_hdrop(&self.paths_wide)?;
            Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: windows::Win32::System::Com::STGMEDIUM_0 { hGlobal: h },
                pUnkForRelease: std::mem::ManuallyDrop::new(None),
            })
        }
    }

    fn GetDataHere(
        &self,
        pformatetc: *const FORMATETC,
        pmedium: *mut STGMEDIUM,
    ) -> windows::core::Result<()> {
        // 资源管理器拖放目标均走 GetData；此处按最小实现拒绝。
        let _ = (pformatetc, pmedium);
        Err(windows::core::Error::from_hresult(E_NOTIMPL))
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> windows::core::HRESULT {
        unsafe {
            let f = &*pformatetc;
            if f.cfFormat == CF_HDROP.0 && f.tymed & (TYMED_HGLOBAL.0 as u32) != 0 {
                HRESULT(0)
            } else {
                DV_E_FORMATETC
            }
        }
    }

    fn GetCanonicalFormatEtc(
        &self,
        pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> windows::core::HRESULT {
        unsafe {
            // 无 canonical 形式：按文档复制入参格式并置空 ptd。
            if !pformatetcout.is_null() {
                *pformatetcout = FORMATETC { ptd: std::ptr::null_mut(), ..*pformatectin };
            }
            HRESULT(0)
        }
    }

    fn SetData(
        &self,
        pformatetc: *const FORMATETC,
        pmedium: *const STGMEDIUM,
        frelease: windows::core::BOOL,
    ) -> windows::core::Result<()> {
        let _ = (pformatetc, pmedium, frelease);
        Err(windows::core::Error::from_hresult(E_NOTIMPL))
    }

    fn EnumFormatEtc(
        &self,
        dwdirection: u32,
    ) -> windows::core::Result<windows::Win32::System::Com::IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(windows::core::Error::from_hresult(E_NOTIMPL));
        }
        unsafe {
            let fmt = FORMATETC {
                cfFormat: CF_HDROP.0,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            SHCreateStdEnumFmtEtc(&[fmt])
        }
    }

    fn DAdvise(
        &self,
        pformatetc: *const FORMATETC,
        advf: u32,
        padvsink: windows::core::Ref<windows::Win32::System::Com::IAdviseSink>,
    ) -> windows::core::Result<u32> {
        let _ = (pformatetc, advf, padvsink);
        Err(windows::core::Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }

    fn DUnadvise(&self, dwconnection: u32) -> windows::core::Result<()> {
        let _ = dwconnection;
        Err(windows::core::Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }

    fn EnumDAdvise(
        &self,
    ) -> windows::core::Result<windows::Win32::System::Com::IEnumSTATDATA> {
        Err(windows::core::Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }
}

/// 标准 `IDropSource`：Esc 取消、左键释放落盘、默认反馈光标。
#[implement(IDropSource)]
struct DropSource;

impl IDropSource_Impl for DropSource_Impl {
    fn QueryContinueDrag(
        &self,
        fescapepressed: windows::core::BOOL,
        grfkeystate: MODIFIERKEYS_FLAGS,
    ) -> windows::core::HRESULT {
        if fescapepressed.as_bool() {
            DRAGDROP_S_CANCEL
        } else if grfkeystate.0 & MK_LBUTTON.0 == 0 {
            // 左键已释放（MK_LBUTTON 位为 0）→ 落盘。
            DRAGDROP_S_DROP
        } else {
            HRESULT(0)
        }
    }

    fn GiveFeedback(&self, dweffect: DROPEFFECT) -> windows::core::HRESULT {
        let _ = dweffect;
        // 返回 S_OK 表示使用系统默认光标反馈。
        HRESULT(0)
    }
}

/// 启动拖放：在独立 STA 线程执行 `DoDragDrop`（模态循环由系统接管）。
/// Esc 取消或无目标释放均按正常结束处理。
pub fn drag_out(paths: &[String]) -> Result<(), String> {
    let paths: Vec<String> = paths.to_vec();
    std::thread::Builder::new()
        .name("fs-drag-out".into())
        .spawn(move || {
            let inited = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let res = run_drag(&paths);
            if inited == HRESULT(0) || inited == HRESULT(1) {
                // S_OK / S_FALSE：本线程初始化的才需要反初始化。
                unsafe { windows::Win32::System::Com::CoUninitialize() };
            }
            res
        })
        .map(|_| ())
        .map_err(|e| format!("拖放线程启动失败: {e}"))
}

/// 从鼠标按下状态启动拖出监视：左键保持按下且移动超过阈值（6px）即进入
/// OLE 拖放；直接释放则静默退出，不干扰单击/双击语义。线程自行结束。
pub fn begin_drag_out(path: String) {
    let ok = std::thread::Builder::new()
        .name("fs-drag-watch".into())
        .spawn(move || unsafe {
            use windows_sys::Win32::Foundation::POINT;
            use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
                GetAsyncKeyState, VK_LBUTTON,
            };
            use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
            let mut start = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut start) == 0 {
                return;
            }
            loop {
                std::thread::sleep(std::time::Duration::from_millis(15));
                // 高位为 1 = 左键按下；已释放且未拖出 → 结束（单击正常处理）。
                if (GetAsyncKeyState(VK_LBUTTON as i32) as u16) & 0x8000 == 0 {
                    return;
                }
                let mut now = POINT { x: 0, y: 0 };
                if GetCursorPos(&mut now) == 0 {
                    return;
                }
                let dx = (now.x - start.x).abs();
                let dy = (now.y - start.y).abs();
                if dx >= 6 || dy >= 6 {
                    let _ = drag_out(&[path]);
                    return;
                }
            }
        })
        .is_ok();
    if !ok {
        eprintln!("拖出监视线程启动失败");
    }
}

fn run_drag(paths: &[String]) -> Result<(), String> {
    // 每个路径后跟 NUL，最后再补一个 NUL（CF_HDROP 双 NUL 终止）。
    let mut wide_all: Vec<u16> = Vec::new();
    for p in paths {
        wide_all.extend(p.encode_utf16());
        wide_all.push(0);
    }
    wide_all.push(0);
    let data: IDataObject = FileDataObject { paths_wide: wide_all }.into();
    let source: IDropSource = DropSource.into();
    let mut effect = DROPEFFECT(0);
    let hr = unsafe { DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect) };
    if hr == DRAGDROP_S_DROP || hr == DRAGDROP_S_CANCEL {
        Ok(())
    } else if hr.is_ok() {
        Ok(())
    } else {
        Err(format!("DoDragDrop 失败: {hr:?}"))
    }
}
