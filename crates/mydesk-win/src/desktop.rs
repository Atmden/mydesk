//! Following the input desktop (Default / Winlogon / UAC secure desktop).
//!
//! Capture and injection only work on the desktop that currently receives input, so the
//! capture and input threads call [`sync_thread_desktop`] regularly. Switching to the
//! secure desktops requires running as SYSTEM (the service-launched agent).

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;

use crate::from_wide;

const GENERIC_ALL: u32 = 0x1000_0000;

fn desktop_name(desk: HDESK) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut needed = 0u32;
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
        .ok()?;
    }
    Some(from_wide(&buf))
}

/// Attaches the calling thread to the current input desktop. Returns `true` if the
/// desktop changed. The thread must not own windows or hooks.
pub fn sync_thread_desktop() -> bool {
    unsafe {
        let Ok(input) = OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(GENERIC_ALL),
        ) else {
            return false;
        };
        let current = GetThreadDesktop(GetCurrentThreadId()).ok();
        let same = match (current.and_then(desktop_name), desktop_name(input)) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(&b),
            _ => true,
        };
        if same || SetThreadDesktop(input).is_err() {
            let _ = CloseDesktop(input);
            return false;
        }
        // The previous desktop handle obtained from GetThreadDesktop must not be closed;
        // the new one stays open while the thread uses it.
        true
    }
}

/// Name of the current input desktop ("Default", "Winlogon", ...).
pub fn input_desktop_name() -> Option<String> {
    unsafe {
        let input = OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(GENERIC_ALL),
        )
        .ok()?;
        let name = desktop_name(input);
        let _ = CloseDesktop(input);
        name
    }
}
