//! Input injection through `SendInput`.

use anyhow::{bail, Result};
use mydesk_core::platform::InputInjector;
use mydesk_core::proto::messages::{DisplayInfo, KeyEvent, MouseButton, MouseEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    MAPVK_VK_TO_VSC_EX, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::desktop::sync_thread_desktop;

#[derive(Default)]
pub struct WinInjector;

fn send(inputs: &[INPUT]) -> Result<()> {
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        bail!("SendInput injected {sent} of {} events", inputs.len());
    }
    Ok(())
}

fn mouse_input(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Absolute move to display-relative coordinates, normalized over the virtual desktop.
fn move_input(x: i32, y: i32, display: Option<&DisplayInfo>) -> INPUT {
    let (ox, oy, dw, dh) = display
        .map(|d| (d.x, d.y, d.width as i32, d.height as i32))
        .unwrap_or((0, 0, i32::MAX, i32::MAX));
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2),
        )
    };
    let px = ox + x.clamp(0, dw - 1);
    let py = oy + y.clamp(0, dh - 1);
    let nx = ((px - vx) as i64 * 65535 / (vw - 1) as i64) as i32;
    let ny = ((py - vy) as i64 * 65535 / (vh - 1) as i64) as i32;
    mouse_input(
        nx,
        ny,
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )
}

impl InputInjector for WinInjector {
    fn mouse(&mut self, event: &MouseEvent, display: Option<&DisplayInfo>) -> Result<()> {
        sync_thread_desktop();
        match *event {
            MouseEvent::Move { x, y } => send(&[move_input(x, y, display)]),
            MouseEvent::Button { button, down, x, y } => {
                let (flags, data) = match (button, down) {
                    (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                    (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
                    (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                    (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
                    (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                    (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                    (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, 1),
                    (MouseButton::Back, false) => (MOUSEEVENTF_XUP, 1),
                    (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, 2),
                    (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, 2),
                };
                let click = mouse_input(0, 0, data, flags);
                if x >= 0 && y >= 0 {
                    send(&[move_input(x, y, display), click])
                } else {
                    send(&[click])
                }
            }
            MouseEvent::Wheel { dx, dy } => {
                let mut inputs = Vec::new();
                if dy != 0 {
                    inputs.push(mouse_input(0, 0, dy, MOUSEEVENTF_WHEEL));
                }
                if dx != 0 {
                    inputs.push(mouse_input(0, 0, dx, MOUSEEVENTF_HWHEEL));
                }
                send(&inputs)
            }
        }
    }

    fn key(&mut self, event: &KeyEvent) -> Result<()> {
        sync_thread_desktop();
        let scan = unsafe { MapVirtualKeyW(u32::from(event.vk), MAPVK_VK_TO_VSC_EX) };
        let mut flags = KEYBD_EVENT_FLAGS(0);
        if scan != 0 {
            flags |= KEYEVENTF_SCANCODE;
            if scan & 0xFF00 == 0xE000 || scan & 0xFF00 == 0xE100 {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
        }
        if !event.down {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(event.vk),
                    wScan: (scan & 0xFF) as u16,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        send(&[input])
    }

    fn ctrl_alt_del(&mut self) -> Result<()> {
        crate::sas::send_sas()
    }
}
