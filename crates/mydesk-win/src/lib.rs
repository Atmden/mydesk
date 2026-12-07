//! Windows implementation of the MyDesk platform traits plus Windows-only plumbing
//! (service, named pipes, DPAPI, elevation).
//!
//! On other operating systems only [`platform`] (returning `None`) and the DPAPI
//! fallbacks are available, so the rest of the workspace builds everywhere.

use std::sync::Arc;

use mydesk_core::platform::Platform;

#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod clipboard;
#[cfg(windows)]
pub mod desktop;
#[cfg(windows)]
pub mod elevate;
#[cfg(windows)]
pub mod http;
#[cfg(windows)]
mod input;
#[cfg(windows)]
pub mod pipe;
#[cfg(windows)]
pub mod sas;
#[cfg(windows)]
pub mod service;
#[cfg(windows)]
pub mod tray;

pub mod dpapi;

/// The host platform of this OS, if hosting is supported.
pub fn platform() -> Option<Arc<dyn Platform>> {
    #[cfg(windows)]
    {
        Some(Arc::new(WinPlatform))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Makes coordinates physical pixels; call once at process start for headless hosts.
pub fn set_dpi_aware() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::HiDpi::{
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(windows)]
struct WinPlatform;

#[cfg(windows)]
impl Platform for WinPlatform {
    fn create_capturer(&self) -> anyhow::Result<Box<dyn mydesk_core::platform::ScreenCapturer>> {
        Ok(Box::new(capture::WinCapturer::new()))
    }

    fn create_injector(&self) -> anyhow::Result<Box<dyn mydesk_core::platform::InputInjector>> {
        Ok(Box::new(input::WinInjector))
    }

    fn create_clipboard(
        &self,
    ) -> anyhow::Result<Box<dyn mydesk_core::platform::ClipboardProvider>> {
        Ok(Box::new(clipboard::WinClipboard::new()?))
    }
}

#[cfg(windows)]
pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
pub(crate) fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Asks Windows 11 to round the corners of this process's windows and draws their
/// system parts (title bar of decorated windows, border) dark, matching the app theme.
/// Cheap and idempotent: call it whenever new windows may have appeared. Older Windows
/// versions ignore the attributes.
pub fn style_windows() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::{BOOL, HWND, LPARAM, TRUE};
        use windows::Win32::Graphics::Dwm::{
            DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR,
            DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        };
        use windows::Win32::System::Threading::GetCurrentProcessId;
        use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId};

        unsafe fn set<T>(
            hwnd: HWND,
            attr: windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE,
            v: T,
        ) {
            let _ = DwmSetWindowAttribute(
                hwnd,
                attr,
                &v as *const T as *const std::ffi::c_void,
                std::mem::size_of::<T>() as u32,
            );
        }

        unsafe extern "system" fn visit(hwnd: HWND, _: LPARAM) -> BOOL {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == GetCurrentProcessId() {
                // COLORREF is 0x00BBGGRR: the title bar colour of the theme (#0f182b) and
                // its border (#222f49).
                set(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND);
                set(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, TRUE);
                set(hwnd, DWMWA_CAPTION_COLOR, 0x002b_180f_u32);
                set(hwnd, DWMWA_BORDER_COLOR, 0x0049_2f22_u32);
            }
            TRUE
        }

        let _ = EnumWindows(Some(visit), LPARAM(0));
    }
}

/// A named mutex held for the lifetime of the value: a cross-process "only one of us"
/// lock (`Local\…` per session, `Global\…` per computer). Elsewhere it always succeeds.
pub struct NamedMutex {
    #[cfg(windows)]
    handle: windows::Win32::Foundation::HANDLE,
}

// The handle is only closed on drop.
unsafe impl Send for NamedMutex {}
unsafe impl Sync for NamedMutex {}

impl NamedMutex {
    /// Creates the mutex; `None` if another process already holds one with this name.
    pub fn acquire(name: &str) -> Option<Self> {
        #[cfg(windows)]
        unsafe {
            use windows::core::PCWSTR;
            use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
            use windows::Win32::System::Threading::CreateMutexW;
            let wname = wide(name);
            // Without a handle we cannot coordinate; don't block the caller then.
            let Ok(handle) = CreateMutexW(None, false, PCWSTR(wname.as_ptr())) else {
                return Some(Self {
                    handle: Default::default(),
                });
            };
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(Self { handle })
        }
        #[cfg(not(windows))]
        {
            let _ = name;
            Some(Self {})
        }
    }
}

impl Drop for NamedMutex {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            if !self.handle.is_invalid() {
                let _ = windows::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}
