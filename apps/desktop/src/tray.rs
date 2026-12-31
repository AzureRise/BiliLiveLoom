//! Minimal Windows system-tray icon for background mode.
//!
//! CPUI owns the main window and its event loop, but has no tray API. This
//! module creates a tiny hidden Win32 window on a dedicated message-loop thread
//! and exposes a channel of [`TrayEvent`]s to the CPUI application. The CPUI
//! `Waker` bridges tray clicks back to the main thread; no extra crate or
//! event-loop hook is required.

use cpui::Waker;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    Show,
    Exit,
}

pub struct Tray {
    #[cfg(windows)]
    hwnd: isize,
    join: Option<JoinHandle<()>>,
}

impl Tray {
    /// Start the tray icon on a background thread. Returns events plus a handle
    /// whose drop removes the icon and joins the tray message loop.
    #[cfg(windows)]
    pub fn start(waker: Waker) -> Result<(Self, Receiver<TrayEvent>), String> {
        let (event_tx, event_rx) = channel::<TrayEvent>();
        let (ready_tx, ready_rx) = channel::<Result<isize, String>>();
        let join = std::thread::Builder::new()
            .name("blt-tray".into())
            .spawn(move || imp::run_thread(event_tx, waker, ready_tx))
            .map_err(|e| format!("无法启动托盘线程：{e}"))?;
        let hwnd = match ready_rx.recv_timeout(Duration::from_secs(4)) {
            Ok(Ok(hwnd)) => hwnd,
            Ok(Err(err)) => {
                let _ = join.join();
                return Err(err);
            }
            Err(_) => return Err("系统托盘初始化超时".into()),
        };
        Ok((Self { hwnd, join: Some(join) }, event_rx))
    }

    #[cfg(not(windows))]
    pub fn start(_waker: Waker) -> Result<(Self, Receiver<TrayEvent>), String> {
        Err("系统托盘目前仅支持 Windows".into())
    }

    /// Remove the icon and end the tray message loop.
    pub fn shutdown(&mut self) {
        #[cfg(windows)]
        {
            if self.join.is_some() {
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                        self.hwnd as windows_sys::Win32::Foundation::HWND,
                        windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                        0,
                        0,
                    );
                }
            }
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(windows)]
mod imp {
    use super::{Sender, TrayEvent, Waker};
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
        DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, LoadIconW, PostMessageW,
        PostQuitMessage, RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage,
        MF_SEPARATOR, MF_STRING, MSG, TPM_RIGHTBUTTON, WM_CLOSE, WM_COMMAND,
        WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WM_USER,
        WNDCLASSW,
    };

    const WM_TRAY: u32 = WM_USER + 0x1A;
    static TRAY_BRIDGE: OnceLock<(Sender<TrayEvent>, Waker)> = OnceLock::new();

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn send(event: TrayEvent) {
        if let Some((tx, waker)) = TRAY_BRIDGE.get() {
            let _ = tx.send(event);
            waker.wake();
        }
    }

    unsafe fn base_icon_data(hwnd: HWND, icon: *mut core::ffi::c_void) -> NOTIFYICONDATAW {
        let mut nid: NOTIFYICONDATAW = zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY;
        nid.hIcon = icon;
        let tip = wide("BiliLiveLoom");
        for (i, ch) in tip.iter().take(nid.szTip.len() - 1).enumerate() {
            nid.szTip[i] = *ch;
        }
        nid
    }

    unsafe fn show_menu(hwnd: HWND) {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let show = wide("显示主窗口");
        let exit = wide("退出 BiliLiveLoom");
        AppendMenuW(menu, MF_STRING, 1, show.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, 2, exit.as_ptr());
        let mut point: POINT = zeroed();
        if GetCursorPos(&mut point) == 0 {
            point.x = 0;
            point.y = 0;
        }
        SetForegroundWindow(hwnd);
        // Let Windows deliver the selected command to the owner window.
        // Keep tray operations on the normal message loop, including exit.
        TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON,
            point.x,
            point.y,
            0,
            hwnd,
            null(),
        );
        let _ = PostMessageW(hwnd, 0, 0, 0);
        DestroyMenu(menu);
    }

    unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_COMMAND if lparam == 0 => {
                match wparam {
                    1 => send(TrayEvent::Show),
                    2 => send(TrayEvent::Exit),
                    _ => {}
                }
                0
            }
            WM_TRAY => {
                let mouse = (lparam as u32) & 0xFFFF;
                if mouse == WM_LBUTTONUP || mouse == WM_LBUTTONDBLCLK {
                    send(TrayEvent::Show);
                    return 0;
                }
                if mouse == WM_RBUTTONUP || mouse == WM_CONTEXTMENU {
                    show_menu(hwnd);
                    return 0;
                }
                0
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                let mut nid = base_icon_data(hwnd, null_mut());
                nid.uFlags = 0;
                Shell_NotifyIconW(NIM_DELETE, &nid);
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub fn run_thread(events: Sender<TrayEvent>, waker: Waker, ready: Sender<Result<isize, String>>) {
        unsafe {
            let instance = GetModuleHandleW(null());
            if instance.is_null() {
                let _ = ready.send(Err("GetModuleHandleW 失败".into()));
                return;
            }
            // IDI_APPLICATION is a system resource, not an executable resource.
            let icon = LoadIconW(null_mut(), 32512 as *const u16);
            if icon.is_null() {
                let _ = ready.send(Err(format!("无法加载托盘图标（Windows 错误 {}）", GetLastError())));
                return;
            }
            let class_name = wide("BiliLiveLoomTrayWindow");
            let class = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: icon,
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: class_name.as_ptr(),
            };
            let atom = RegisterClassW(&class);
            if atom == 0 {
                let err = GetLastError();
                let _ = ready.send(Err(format!("无法注册托盘窗口（Windows 错误 {err}）")));
                return;
            }
            let title = wide("BiliLiveLoom Tray");
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                instance,
                null_mut(),
            );
            if hwnd.is_null() {
                let err = GetLastError();
                let _ = ready.send(Err(format!("无法创建托盘窗口（Windows 错误 {err}）")));
                return;
            }
            let mut nid = base_icon_data(hwnd, icon);
            if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
                let err = GetLastError();
                DestroyWindow(hwnd);
                let _ = ready.send(Err(format!("无法添加系统托盘图标（Windows 错误 {err}）")));
                return;
            }
            let _ = TRAY_BRIDGE.set((events, waker));
            let _ = ready.send(Ok(hwnd as isize));
            let mut msg: MSG = zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}
