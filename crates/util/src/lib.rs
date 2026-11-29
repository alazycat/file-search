//! Small formatting helpers shared by the GUI and CLI.

use std::time::Duration;

pub fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else if value >= 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

pub fn human_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 1000 {
        format!("{ms} ms")
    } else if d.as_secs() < 60 {
        format!("{:.1} s", d.as_secs_f64())
    } else {
        let mins = d.as_secs() / 60;
        let secs = d.as_secs() % 60;
        format!("{mins}m {secs}s")
    }
}

/// `YYYY-MM-DD HH:MM` in the local timezone.
pub fn format_unix_time(secs: u32) -> String {
    let offset = *LOCAL_OFFSET.get_or_init(local_offset_seconds);
    let local = secs as i64 + offset;
    let (days, rem) = (local.div_euclid(86_400), local.rem_euclid(86_400) as u32);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        rem / 3600,
        (rem % 3600) / 60
    )
}

static LOCAL_OFFSET: std::sync::OnceLock<i64> = std::sync::OnceLock::new();

/// Seconds east of UTC, sampled once per process.
pub fn local_offset_secs() -> i64 {
    *LOCAL_OFFSET.get_or_init(local_offset_seconds)
}

/// Seconds east of UTC, sampled once per process.
fn local_offset_seconds() -> i64 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
        unsafe {
            let mut local = std::mem::zeroed::<SYSTEMTIME>();
            let mut utc = std::mem::zeroed::<SYSTEMTIME>();
            GetLocalTime(&mut local);
            GetSystemTime(&mut utc);
            let to_secs = |st: &SYSTEMTIME| {
                days_from_civil(st.wYear as i64, st.wMonth as u32, st.wDay as u32) * 86_400
                    + st.wHour as i64 * 3600
                    + st.wMinute as i64 * 60
                    + st.wSecond as i64
            };
            to_secs(&local) - to_secs(&utc)
        }
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// Days since the Unix epoch for a civil date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

pub fn parent_of(path: &str) -> &str {
    match path.rfind('\\') {
        Some(0) => &path[..1],
        Some(i) => &path[..i],
        None => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.50 KB");
        assert_eq!(human_size(20 * 1024 * 1024), "20.0 MB");
    }

    #[test]
    fn counts() {
        assert_eq!(thousands(1_204_331), "1,204,331");
        assert_eq!(thousands(7), "7");
    }

    #[test]
    fn dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(days_from_civil(2024, 2, 29), 19_782);
        let s = format_unix_time(1_718_000_000);
        assert_eq!(s.len(), 16);
        assert!(s.starts_with("2024-06-"));
    }

    #[test]
    fn parents() {
        assert_eq!(parent_of("C:\\a\\b.txt"), "C:\\a");
        assert_eq!(parent_of("C:\\b.txt"), "C:");
    }
}
