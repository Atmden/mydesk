//! OS abstraction used by the host side of a session.
//!
//! Capturers, injectors and clipboards are created on (and used from) a single dedicated
//! thread each, so implementations do not need to be `Send`. This matters on Windows,
//! where the input desktop is attached per thread.

use anyhow::Result;
use mydesk_proto::messages::{DisplayInfo, KeyEvent, MouseEvent};

pub mod mock;

/// A captured screen image in BGRA order.
#[derive(Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// Bytes per row (>= width * 4).
    pub stride: usize,
    pub data: Vec<u8>,
}

pub trait ScreenCapturer {
    fn displays(&mut self) -> Result<Vec<DisplayInfo>>;
    fn select(&mut self, index: usize) -> Result<()>;
    /// Waits up to `timeout_ms` for a new image. `Ok(None)` means "nothing changed".
    fn capture(&mut self, timeout_ms: u32) -> Result<Option<Frame>>;
}

pub trait InputInjector {
    /// `display` is the display currently shown to the controller; mouse coordinates are
    /// relative to it.
    fn mouse(&mut self, event: &MouseEvent, display: Option<&DisplayInfo>) -> Result<()>;
    fn key(&mut self, event: &KeyEvent) -> Result<()>;
    fn ctrl_alt_del(&mut self) -> Result<()>;
}

pub trait ClipboardProvider {
    fn get_text(&mut self) -> Option<String>;
    fn set_text(&mut self, text: &str) -> Result<()>;
}

pub trait Platform: Send + Sync {
    fn create_capturer(&self) -> Result<Box<dyn ScreenCapturer>>;
    fn create_injector(&self) -> Result<Box<dyn InputInjector>>;
    fn create_clipboard(&self) -> Result<Box<dyn ClipboardProvider>>;
}
