//! 全局热键与开机自启。
//!
//! 热键：独立线程 `RegisterHotKey(NULL, ...)`（WM_HOTKEY 投递到线程消息队列）+
//! `GetMessageW` 循环；收到热键后调用切换回调（Win32 直接操作主窗口，
//! 不经过 gpui 实体，无跨线程问题）。换热键时向旧线程投递 `WM_QUIT` 退出。

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, RegisterHotKey, UnregisterHotKey,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, FindWindowW, GetMessageW, IsWindowVisible, MSG, PostThreadMessageW,
    SetForegroundWindow, ShowWindow, TranslateMessage, SW_HIDE, SW_RESTORE, WM_HOTKEY, WM_QUIT,
};

/// 热键线程 id（用于换键时投递 WM_QUIT）。None = 未注册。
static HOTKEY_THREAD: OnceLock<Mutex<Option<u32>>> = OnceLock::new();

fn hotkey_thread() -> &'static Mutex<Option<u32>> {
    HOTKEY_THREAD.get_or_init(|| Mutex::new(None))
}

/// 解析热键描述字符串为 `(修饰键, 虚拟键码)`。
/// 修饰键：ctrl/alt/shift/win；主键：a-z、0-9、f1-f12、space/tab/esc/enter/
/// `` ` ``/`-`/`=`。必须含至少一个修饰键（避免抢占普通按键）。
pub fn parse_hotkey(s: &str) -> Result<(u32, u32), String> {
    let mut mods = 0u32;
    let mut vk: Option<u32> = None;
    for part in s.split('+') {
        let k = part.trim().to_ascii_lowercase();
        match k.as_str() {
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "alt" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "win" | "super" => mods |= MOD_WIN,
            _ => {
                if vk.is_some() {
                    return Err(format!("热键只能有一个主键: {s}"));
                }
                vk = Some(parse_vk(&k)?);
            }
        }
    }
    if mods == 0 {
        return Err(format!("热键必须包含修饰键（ctrl/alt/shift/win）: {s}"));
    }
    match vk {
        Some(vk) => Ok((mods, vk)),
        None => Err(format!("热键缺少主键: {s}")),
    }
}

fn parse_vk(k: &str) -> Result<u32, String> {
    let mut chars = k.chars();
    if let Some(c) = chars.next()
        && chars.next().is_none()
    {
        if c.is_ascii_lowercase() {
            return Ok(c.to_ascii_uppercase() as u32);
        }
        if c.is_ascii_digit() {
            return Ok(c as u32);
        }
        return match c {
            '`' => Ok(0xC0),
            '-' => Ok(0xBD),
            '=' => Ok(0xBB),
            _ => Err(format!("未知主键: {k}")),
        };
    }
    match k {
        "space" => Ok(0x20),
        "tab" => Ok(0x09),
        "esc" | "escape" => Ok(0x1B),
        "enter" | "return" => Ok(0x0D),
        _ => {
            // F1-F12。
            if let Some(rest) = k.strip_prefix('f') {
                if let Ok(n) = rest.parse::<u32>()
                    && (1..=12).contains(&n)
                {
                    return Ok(0x70 + n - 1);
                }
            }
            Err(format!("未知主键: {k}"))
        }
    }
}

/// 注册全局热键（线程级 `RegisterHotKey` + 消息循环）。重复调用会先注销旧热键。
/// `on_toggle` 在热键线程中执行（须线程安全；本应用用它直接 Win32 切换窗口）。
pub fn register_global_hotkey(
    hotkey: &str,
    on_toggle: Arc<dyn Fn() + Send + Sync>,
) -> Result<(), String> {
    let (mods, vk) = parse_hotkey(hotkey)?;
    unregister_global_hotkey();
    std::thread::Builder::new()
        .name("fs-hotkey".into())
        .spawn(move || unsafe {
            let tid = GetCurrentThreadId();
            *hotkey_thread().lock().unwrap() = Some(tid);
            if RegisterHotKey(std::ptr::null_mut(), 1, mods, vk) == 0 {
                *hotkey_thread().lock().unwrap() = None;
                return;
            }
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                if msg.message == WM_HOTKEY {
                    on_toggle();
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            UnregisterHotKey(std::ptr::null_mut(), 1);
            *hotkey_thread().lock().unwrap() = None;
        })
        .map_err(|e| format!("热键线程启动失败: {e}"))?;
    Ok(())
}

/// 注销全局热键（向热键线程投递 WM_QUIT；未注册时为空操作）。
pub fn unregister_global_hotkey() {
    if let Some(tid) = *hotkey_thread().lock().unwrap() {
        unsafe {
            PostThreadMessageW(tid, WM_QUIT, 0, 0);
        }
    }
}

/// 查找主窗口句柄（标题「文件搜索」）。
fn main_window_hwnd() -> Option<HWND> {
    unsafe {
        let title: Vec<u16> = "文件搜索".encode_utf16().chain(std::iter::once(0)).collect();
        let hwnd: HWND = FindWindowW(std::ptr::null(), title.as_ptr());
        if hwnd.is_null() {
            None
        } else {
            Some(hwnd)
        }
    }
}

/// 显示主窗口（恢复并前置；热键与托盘共用）。
pub fn show_main_window() {
    if let Some(hwnd) = main_window_hwnd() {
        unsafe {
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
}

/// 隐藏主窗口（连同任务栏按钮消失）。
pub fn hide_main_window() {
    if let Some(hwnd) = main_window_hwnd() {
        unsafe {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

/// 切换主窗口可见性：可见则隐藏，否则恢复并前置。
pub fn toggle_main_window() {
    if let Some(hwnd) = main_window_hwnd() {
        unsafe {
            if IsWindowVisible(hwnd) != 0 {
                ShowWindow(hwnd, SW_HIDE);
            } else {
                ShowWindow(hwnd, SW_RESTORE);
                SetForegroundWindow(hwnd);
            }
        }
    }
}

/// 开机自启 Run 键：`HKCU\...\CurrentVersion\Run` 值名 `FileSearch`。
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const AUTORUN_VALUE: &str = "FileSearch";

/// 设置开机自启（写/删 HKCU Run 键；exe 路径引号包裹）。
pub fn set_launch_on_startup(enable: bool) -> Result<(), String> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE};
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let run = hkcu
        .open_subkey_with_flags(RUN_KEY, KEY_QUERY_VALUE | KEY_SET_VALUE)
        .map_err(|e| format!("打开 Run 键失败: {e}"))?;
    if enable {
        let exe = std::env::current_exe()
            .map_err(|e| format!("获取 exe 路径失败: {e}"))?
            .to_string_lossy()
            .to_string();
        run.set_value(AUTORUN_VALUE, &format!("\"{exe}\""))
            .map_err(|e| format!("写入自启失败: {e}"))?;
    } else {
        match run.delete_value(AUTORUN_VALUE) {
            Ok(()) => {}
            Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("删除自启失败: {e}")),
        }
    }
    Ok(())
}

/// 当前是否已启用开机自启（Run 键存在 `FileSearch` 值）。
pub fn launch_on_startup_enabled() -> bool {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE};
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    match hkcu.open_subkey_with_flags(RUN_KEY, KEY_QUERY_VALUE) {
        Ok(run) => run.get_value::<String, _>(AUTORUN_VALUE).is_ok(),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modifier_combinations() {
        let (mods, vk) = parse_hotkey("ctrl+alt+f").unwrap();
        assert_eq!(vk, 'F' as u32);
        assert!(mods & MOD_CONTROL != 0 && mods & MOD_ALT != 0 && mods & MOD_SHIFT == 0);
        let (_, vk) = parse_hotkey("alt+space").unwrap();
        assert_eq!(vk, 0x20);
        let (_, vk) = parse_hotkey("ctrl+shift+f12").unwrap();
        assert_eq!(vk, 0x70 + 11);
        let (_, vk) = parse_hotkey("win+9").unwrap();
        assert_eq!(vk, '9' as u32);
    }

    #[test]
    fn rejects_invalid_hotkeys() {
        // 无修饰键。
        assert!(parse_hotkey("f").is_err());
        // 缺主键。
        assert!(parse_hotkey("ctrl+alt").is_err());
        // 双主键。
        assert!(parse_hotkey("ctrl+a+b").is_err());
        // 未知键名。
        assert!(parse_hotkey("ctrl+foo").is_err());
        // F13 越界。
        assert!(parse_hotkey("ctrl+f13").is_err());
    }
}
