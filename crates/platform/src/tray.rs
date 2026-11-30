//! 系统托盘图标：独立线程 + 隐藏消息窗口 + `Shell_NotifyIconW`。
//!
//! - 左键单击：调用 `on_toggle`（与全局热键同一行为，切换主窗口）；
//! - 右键菜单：「显示主窗口」（platform 内部直接 show）、「立即重建索引」/「退出」
//!   （经 `on_action` 交给 GUI 层，由 UI ticker 在 gpui 上下文中处理）。
//!
//! gpui 无原生托盘支持；托盘回调消息走消息窗口 wnd_proc，回调存在全局 static
//! 中（wnd_proc 是裸 extern 函数，拿不到线程闭包捕获的回调）。

use std::sync::Arc;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DispatchMessageW, DestroyMenu,
    GetCursorPos, GetMessageW, HICON, HWND_MESSAGE, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTSIZE,
    MF_SEPARATOR, MF_STRING, MSG, RegisterClassW, SetForegroundWindow, TPM_LEFTBUTTON,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WNDCLASSW, WM_APP,
    WM_LBUTTONUP, WM_RBUTTONUP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{LoadIconW, LoadImageW};

use super::hotkey::show_main_window;

/// 托盘菜单回调消息（WM_APP 区间，托盘图标 uCallbackMessage 用）。
const WM_TRAY_CALLBACK: u32 = WM_APP + 7;
/// 托盘图标 id（同一窗口内唯一即可）。
const TRAY_ID: u32 = 1;
/// 托盘窗口类名。
const TRAY_CLASS: &str = "FileSearchTrayWnd";
/// 菜单项 id。
const MENU_SHOW: u32 = 1;
const MENU_REBUILD: u32 = 2;
const MENU_QUIT: u32 = 3;

/// 托盘菜单动作（交给 GUI 在 gpui 上下文中执行）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    /// 立即重建索引。
    Rebuild,
    /// 退出应用。
    Quit,
}

static TRAY_TOGGLE: OnceLock<Arc<dyn Fn() + Send + Sync>> = OnceLock::new();
static TRAY_ACTION: OnceLock<Arc<dyn Fn(TrayAction) + Send + Sync>> = OnceLock::new();

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 从 exe 资源加载应用图标（build.rs `set_icon` 默认资源 id 为 1；等价
/// `MAKEINTRESOURCEW(1)`，windows-sys 不导出该 C 宏故手工转换），
/// 加载失败回退系统默认应用图标。
fn load_app_icon() -> HICON {
    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let hicon = LoadImageW(
            hinstance,
            1usize as *const u16,
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE,
        );
        if !hicon.is_null() {
            return hicon;
        }
        LoadIconW(std::ptr::null_mut(), IDI_APPLICATION)
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_TRAY_CALLBACK {
        // lParam 是鼠标消息（默认版本回调约定）。
        match lparam as u32 {
            WM_LBUTTONUP => {
                if let Some(on_toggle) = TRAY_TOGGLE.get() {
                    on_toggle();
                }
            }
            WM_RBUTTONUP => {
                show_popup_menu(hwnd);
            }
            _ => {}
        }
        let _ = wparam;
        return 0;
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// 右键弹出菜单（TPM_RETURNCMD 同步返回选中项）。
/// 弹出前须 SetForegroundWindow，否则菜单不会在点击别处时自动消失。
fn show_popup_menu(hwnd: HWND) {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let show = wide("显示主窗口");
        let rebuild = wide("立即重建索引");
        let quit = wide("退出");
        AppendMenuW(menu, MF_STRING, MENU_SHOW as usize, show.as_ptr());
        AppendMenuW(menu, MF_STRING, MENU_REBUILD as usize, rebuild.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        AppendMenuW(menu, MF_STRING, MENU_QUIT as usize, quit.as_ptr());

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_LEFTBUTTON | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        ) as u32;
        DestroyMenu(menu);
        match chosen {
            MENU_SHOW => show_main_window(),
            MENU_REBUILD => {
                if let Some(on_action) = TRAY_ACTION.get() {
                    on_action(TrayAction::Rebuild);
                }
            }
            MENU_QUIT => {
                if let Some(on_action) = TRAY_ACTION.get() {
                    on_action(TrayAction::Quit);
                }
            }
            _ => {}
        }
    }
}

/// 注册托盘图标。重复调用为空操作（本应用只调用一次）。
///
/// - `on_toggle`：左键回调（托盘线程执行）；
/// - `on_action`：菜单动作回调（托盘线程执行；GUI 侧一般转 channel）。
pub fn init_tray(
    on_toggle: Arc<dyn Fn() + Send + Sync>,
    on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
) -> Result<(), String> {
    let _ = TRAY_TOGGLE.set(on_toggle);
    let _ = TRAY_ACTION.set(on_action);
    std::thread::Builder::new()
        .name("fs-tray".into())
        .spawn(tray_thread)
        .map_err(|e| format!("托盘线程启动失败: {e}"))?;
    Ok(())
}

/// 托盘线程主体：注册窗口类 → 创建 message-only 隐藏窗口 → 加托盘图标 →
/// 消息循环（wnd_proc 处理回调消息）。
fn tray_thread() {
    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = wide(TRAY_CLASS);
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(tray_wnd_proc);
        wc.hInstance = hinstance;
        wc.lpszClassName = class_name.as_ptr();
        if RegisterClassW(&wc) == 0 {
            return;
        }
        // message-only 窗口（parent = HWND_MESSAGE）：不进任务栏、不显示。
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            std::ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }

        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_CALLBACK;
        nid.hIcon = load_app_icon();
        for (i, w) in "文件搜索".encode_utf16().take(127).chain([0u16]).enumerate() {
            nid.szTip[i] = w;
        }
        if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
            return;
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}
