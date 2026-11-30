//! Windows shell integration: fixed-drive discovery, "open with default app",
//! and "reveal in Explorer".

use std::path::PathBuf;
use std::sync::Arc;

#[cfg(windows)]
use windows_sys::Win32::Foundation::GetLastError;

#[cfg(windows)]
mod drag_out;

#[cfg(windows)]
mod hotkey;

#[cfg(windows)]
mod tray;

/// 托盘菜单动作（GUI 在 gpui 上下文中执行；非 Windows 平台无托盘）。
#[cfg(windows)]
pub use tray::TrayAction;

#[cfg(not(windows))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Rebuild,
    Quit,
}

/// 全局热键解析为 `(修饰键, 虚拟键码)`（设置校验复用）。
#[cfg(windows)]
pub use hotkey::parse_hotkey;

/// 非 Windows 平台不支持全局热键（保持 GUI 代码平台无关）。
#[cfg(not(windows))]
pub fn parse_hotkey(_hotkey: &str) -> Result<(u32, u32), String> {
    Err("not supported on this platform".into())
}

#[cfg(windows)]
mod win {
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn fixed_drives() -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mask = unsafe { GetLogicalDrives() };
        for i in 0..26u32 {
            if mask & (1 << i) == 0 {
                continue;
            }
            let letter = (b'A' + i as u8) as char;
            let root = format!("{letter}:\\");
            let w = wide(&root);
            let kind = unsafe { GetDriveTypeW(w.as_ptr()) };
            if kind == DRIVE_FIXED {
                out.push(PathBuf::from(root));
            }
        }
        out
    }

    pub fn open_path(path: &str) -> Result<(), String> {
        let op = wide("open");
        let file = wide(path);
        let ret = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if ret as isize > 32 {
            Ok(())
        } else {
            Err(format!("ShellExecute failed (code {})", ret as isize))
        }
    }

    pub fn reveal_in_explorer(path: &str) -> Result<(), String> {
        std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{path}\""))
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Ask UAC to start this executable again with administrator rights.
    pub fn relaunch_elevated() -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let op = wide("runas");
        let file = wide(&exe.to_string_lossy());
        let ret = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if ret as isize > 32 {
            Ok(())
        } else {
            Err(format!("提权启动失败 (code {})", ret as isize))
        }
    }

    pub fn apps_use_light_theme() -> bool {
        use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
        use winreg::RegKey;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let themes = match hkcu.open_subkey_with_flags(
            r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            KEY_READ,
        ) {
            Ok(k) => k,
            Err(_) => return false,
        };
        themes
            .get_value::<u32, _>("AppsUseLightTheme")
            .map(|v| v != 0)
            .unwrap_or(false)
    }

    /// 用默认编辑器打开文件：ShellExecuteW verb `edit`（关联了编辑器的类型
    /// 直接进编辑器）；无 edit 关联（返回值 ≤32）时回退 `open`（默认程序）。
    pub fn open_with_editor(path: &str) -> Result<(), String> {
        let file = wide(path);
        let edit = wide("edit");
        let ret = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                edit.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if ret as isize > 32 {
            return Ok(());
        }
        let open = wide("open");
        let ret = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                open.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if ret as isize > 32 {
            Ok(())
        } else {
            Err(format!("打开失败 (code {})", ret as isize))
        }
    }

    /// 在目录中打开终端：优先 Windows Terminal（`wt -d <dir>`，app execution
    /// alias 在 PATH 中）；wt 不可用时回退 cmd 并保持窗口定位到该目录。
    pub fn open_terminal(dir: &str) -> Result<(), String> {
        if std::process::Command::new("wt")
            .arg("-d")
            .arg(dir)
            .spawn()
            .is_ok()
        {
            return Ok(());
        }
        std::process::Command::new("cmd")
            .raw_arg(format!("/K cd /d \"{dir}\""))
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("无法启动终端: {e}"))
    }
}

#[cfg(not(windows))]
mod win {
    use std::path::PathBuf;

    pub fn fixed_drives() -> Vec<PathBuf> {
        vec![PathBuf::from("/")]
    }

    pub fn open_path(_path: &str) -> Result<(), String> {
        Err("not supported on this platform".into())
    }

    pub fn reveal_in_explorer(_path: &str) -> Result<(), String> {
        Err("not supported on this platform".into())
    }

    pub fn relaunch_elevated() -> Result<(), String> {
        Err("not supported on this platform".into())
    }

    pub fn apps_use_light_theme() -> bool {
        false
    }

    pub fn open_with_editor(_path: &str) -> Result<(), String> {
        Err("not supported on this platform".into())
    }

    pub fn open_terminal(_dir: &str) -> Result<(), String> {
        Err("not supported on this platform".into())
    }
}

pub fn fixed_drives() -> Vec<PathBuf> {
    win::fixed_drives()
}

/// Open a file with the user's default application.
pub fn open_path(path: &str) -> Result<(), String> {
    win::open_path(path)
}

/// Show the file selected in Windows Explorer.
pub fn reveal_in_explorer(path: &str) -> Result<(), String> {
    win::reveal_in_explorer(path)
}

/// Restart the app elevated (UAC prompt) to enable MFT indexing.
pub fn relaunch_elevated() -> Result<(), String> {
    win::relaunch_elevated()
}

/// 用户偏好应用使用浅色主题（`HKCU\...\Themes\Personalize\AppsUseLightTheme`）。
/// 键不存在或读取失败时返回 false（按深色处理）。
pub fn apps_use_light_theme() -> bool {
    win::apps_use_light_theme()
}

/// 用默认编辑器打开文件（edit verb，无关联回退默认程序）。
pub fn open_with_editor(path: &str) -> Result<(), String> {
    win::open_with_editor(path)
}

/// 在目录打开终端（Windows Terminal 优先，回退 cmd）。
pub fn open_terminal(dir: &str) -> Result<(), String> {
    win::open_terminal(dir)
}

/// 结果行拖出：OLE `DoDragDrop` 把文件拖给目标（资源管理器复制）。
/// 异步启动——在独立 STA 线程执行，立即返回启动结果。
pub fn drag_out(paths: &[String]) -> Result<(), String> {
    #[cfg(windows)]
    {
        drag_out::drag_out(paths)
    }
    #[cfg(not(windows))]
    {
        let _ = paths;
        Err("not supported on this platform".into())
    }
}

/// 结果行按下即启动拖出监视（platform 内部轮询鼠标；移动超阈值进入 OLE 拖放）。
pub fn begin_drag_out(path: String) {
    #[cfg(windows)]
    {
        drag_out::begin_drag_out(path);
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
}

/// 注册全局热键（换键自动注销旧的；回调在热键线程执行）。
pub fn register_global_hotkey(
    hotkey: &str,
    on_toggle: Arc<dyn Fn() + Send + Sync>,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        hotkey::register_global_hotkey(hotkey, on_toggle)
    }
    #[cfg(not(windows))]
    {
        let _ = (hotkey, on_toggle);
        Err("not supported on this platform".into())
    }
}

/// 切换主窗口可见性（热键回调内直接调用）。
pub fn toggle_main_window() {
    #[cfg(windows)]
    {
        hotkey::toggle_main_window();
    }
}

/// 设置开机自启（HKCU Run 键）。
pub fn set_launch_on_startup(enable: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        hotkey::set_launch_on_startup(enable)
    }
    #[cfg(not(windows))]
    {
        let _ = enable;
        Err("not supported on this platform".into())
    }
}

/// 当前是否已启用开机自启。
pub fn launch_on_startup_enabled() -> bool {
    #[cfg(windows)]
    {
        hotkey::launch_on_startup_enabled()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 注册系统托盘（左键切换主窗口；菜单动作经 `on_action` 交还 GUI）。
pub fn init_tray(
    on_toggle: Arc<dyn Fn() + Send + Sync>,
    on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        tray::init_tray(on_toggle, on_action)
    }
    #[cfg(not(windows))]
    {
        let _ = (on_toggle, on_action);
        Ok(())
    }
}

/// 显示主窗口（恢复并前置；托盘菜单与单实例唤起共用）。
pub fn show_main_window() {
    #[cfg(windows)]
    {
        hotkey::show_main_window();
    }
}

/// 隐藏主窗口（关闭按钮最小化到托盘时调用）。
pub fn hide_main_window() {
    #[cfg(windows)]
    {
        hotkey::hide_main_window();
    }
}

/// 单实例互斥体：返回 false 表示已有实例（其主窗口已被唤起），调用方应退出。
/// 本进程持有命名 mutex 直到退出（内核对象随进程清理，无需显式 CloseHandle）。
pub fn acquire_single_instance() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::ERROR_ALREADY_EXISTS;
        use windows_sys::Win32::System::Threading::CreateMutexW;
        let name: Vec<u16> = "Local\\FileSearchSingleInstance"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            // 创建失败（罕见）防御性放行，不阻止启动。
            return true;
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            hotkey::show_main_window();
            return false;
        }
        true
    }
    #[cfg(not(windows))]
    {
        true
    }
}

pub fn is_elevated() -> bool {
    #[cfg(windows)]
    {
        // A token with a linked (elevation) token means the process is running as admin.
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::Security::{
            GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return false;
            }
            let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut size = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                &mut elevation as *mut _ as *mut _,
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut size,
            );
            CloseHandle(token);
            ok != 0 && elevation.TokenIsElevated != 0
        }
    }
    #[cfg(not(windows))]
    {
        false
    }
}
