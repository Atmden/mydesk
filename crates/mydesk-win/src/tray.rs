//! Notification area (tray) icon with a context menu, plain Win32.
//!
//! [`run`] owns the calling thread: it creates a hidden window, adds the icon and pumps
//! messages until [`TrayHandler::tick`] asks to quit. The icon is re-added when Explorer
//! restarts, and adding is retried while the taskbar is not ready yet (right after logon).

use std::cell::RefCell;

use anyhow::{bail, Result};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, LoadIconW, LoadImageW,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
    SetMenuDefaultItem, SetTimer, TrackPopupMenu, TranslateMessage, HICON, IDI_APPLICATION,
    IMAGE_ICON, LR_DEFAULTCOLOR, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, SM_CXSMICON, SM_CYSMICON,
    TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WM_APP,
    WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_TIMER,
    WNDCLASSW, WS_OVERLAPPED,
};

use crate::wide;

const WM_TRAY: u32 = WM_APP + 1;
const TIMER_ID: usize = 1;
const TIMER_MS: u32 = 1000;

pub enum MenuItem {
    /// Command `id` (non-zero); `default` is shown in bold.
    Item {
        id: u32,
        text: String,
        enabled: bool,
        default: bool,
    },
    Separator,
}

pub trait TrayHandler {
    /// Tooltip text (at most 127 characters are shown).
    fn tooltip(&mut self) -> String;
    /// Context menu, built each time it is opened.
    fn menu(&mut self) -> Vec<MenuItem>;
    /// Left click on the icon.
    fn activate(&mut self);
    fn command(&mut self, id: u32);
    /// Called every second; returning `false` removes the icon and ends [`run`].
    fn tick(&mut self) -> bool;
}

struct State {
    handler: Box<dyn TrayHandler>,
    icon: HICON,
    added: bool,
    tip: String,
    taskbar_created: u32,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn icon_data(hwnd: HWND, icon: HICON, tip: &str) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    let tip: Vec<u16> = tip.encode_utf16().take(nid.szTip.len() - 1).collect();
    nid.szTip[..tip.len()].copy_from_slice(&tip);
    nid
}

fn load_icon() -> HICON {
    unsafe {
        let module = GetModuleHandleW(None).unwrap_or_default();
        // Resource 1 is the application icon embedded by build.rs.
        let (cx, cy) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
        match LoadImageW(module, PCWSTR(1 as _), IMAGE_ICON, cx, cy, LR_DEFAULTCOLOR) {
            Ok(h) => HICON(h.0),
            Err(_) => LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
        }
    }
}

/// Adds the icon or updates its tooltip.
fn refresh(hwnd: HWND, st: &mut State) {
    let tip = st.handler.tooltip();
    if st.added && tip == st.tip {
        return;
    }
    let nid = icon_data(hwnd, st.icon, &tip);
    unsafe {
        if st.added && !Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() {
            st.added = false;
        }
        if !st.added {
            st.added = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
        }
    }
    st.tip = tip;
}

fn show_menu(hwnd: HWND, st: &mut State) {
    let items = st.handler.menu();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for item in &items {
            match item {
                MenuItem::Item {
                    id,
                    text,
                    enabled,
                    default,
                } => {
                    let flags = if *enabled {
                        MF_STRING
                    } else {
                        MF_STRING | MF_GRAYED
                    };
                    let text = wide(text);
                    let _ = AppendMenuW(menu, flags, *id as usize, PCWSTR(text.as_ptr()));
                    if *default {
                        let _ = SetMenuDefaultItem(menu, *id, 0);
                    }
                }
                MenuItem::Separator => {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                }
            }
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Without this the menu does not close when clicking elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if cmd.0 != 0 {
            st.handler.command(cmd.0 as u32);
        }
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // Handlers run with the state borrowed; they must not re-enter the message loop
    // except through TrackPopupMenu, whose nested messages are ignored here.
    let handled = STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return false;
        };
        let Some(st) = guard.as_mut() else {
            return false;
        };
        match msg {
            WM_TRAY => match lparam.0 as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => st.handler.activate(),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd, st),
                _ => {}
            },
            WM_TIMER => {
                if st.handler.tick() {
                    refresh(hwnd, st);
                } else {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                }
            }
            WM_DESTROY => {
                let nid = icon_data(hwnd, st.icon, "");
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                    PostQuitMessage(0);
                }
            }
            m if m == st.taskbar_created && m != 0 => {
                // Explorer restarted: the icon has to be added again.
                st.added = false;
                refresh(hwnd, st);
            }
            _ => return false,
        }
        true
    });
    if handled {
        LRESULT(0)
    } else {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

/// Shows the icon and runs the message loop on the current thread.
pub fn run(handler: Box<dyn TrayHandler>) -> Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = w!("MyDeskTray");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: class,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            bail!("RegisterClassW failed");
        }
        // A regular (never shown) window: message-only windows do not get the
        // TaskbarCreated broadcast.
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("MyDesk tray"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            instance,
            None,
        )?;
        let mut st = State {
            handler,
            icon: load_icon(),
            added: false,
            tip: String::new(),
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
        };
        refresh(hwnd, &mut st);
        STATE.with(|cell| *cell.borrow_mut() = Some(st));
        SetTimer(hwnd, TIMER_ID, TIMER_MS, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        STATE.with(|cell| cell.borrow_mut().take());
    }
    Ok(())
}

/// Creates the per-session tray mutex (see [`crate::service::tray_mutex_name`]); `None`
/// if another tray process of this session already holds it. The mutex lives as long as
/// the process.
pub fn claim_session() -> Result<Option<windows::Win32::Foundation::HANDLE>> {
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcessId};
    unsafe {
        let mut session = 0u32;
        ProcessIdToSessionId(GetCurrentProcessId(), &mut session)?;
        let name = wide(&crate::service::tray_mutex_name(session));
        let handle = CreateMutexW(None, false, PCWSTR(name.as_ptr()))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = windows::Win32::Foundation::CloseHandle(handle);
            return Ok(None);
        }
        Ok(Some(handle))
    }
}

/// Restores and activates the top-level window titled `title`; `false` if there is none.
pub fn focus_window(title: &str) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, IsIconic, ShowWindow, SW_RESTORE};
    let title = wide(title);
    unsafe {
        let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) else {
            return false;
        };
        if hwnd.is_invalid() {
            return false;
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
        true
    }
}
