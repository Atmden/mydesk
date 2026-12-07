//! In-memory platform for tests and demos: a synthetic animated screen, recorded input
//! and a shared clipboard string.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use mydesk_proto::messages::{DisplayInfo, KeyEvent, MouseEvent};

use super::{ClipboardProvider, Frame, InputInjector, Platform, ScreenCapturer};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Injected {
    Mouse(MouseEvent),
    Key(KeyEvent),
    CtrlAltDel,
}

#[derive(Clone)]
pub struct MockPlatform {
    pub width: u32,
    pub height: u32,
    /// Number of simulated monitors (side by side).
    pub displays: u32,
    pub injected: Arc<Mutex<Vec<Injected>>>,
    pub clipboard: Arc<Mutex<String>>,
}

impl MockPlatform {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            displays: 1,
            injected: Arc::default(),
            clipboard: Arc::default(),
        }
    }
}

impl Platform for MockPlatform {
    fn create_capturer(&self) -> Result<Box<dyn ScreenCapturer>> {
        Ok(Box::new(MockCapturer {
            width: self.width,
            height: self.height,
            displays: self.displays.max(1),
            index: 0,
            tick: 0,
        }))
    }

    fn create_injector(&self) -> Result<Box<dyn InputInjector>> {
        Ok(Box::new(MockInjector(self.injected.clone())))
    }

    fn create_clipboard(&self) -> Result<Box<dyn ClipboardProvider>> {
        Ok(Box::new(MockClipboard(self.clipboard.clone())))
    }
}

struct MockCapturer {
    width: u32,
    height: u32,
    displays: u32,
    index: u32,
    tick: u32,
}

impl ScreenCapturer for MockCapturer {
    fn displays(&mut self) -> Result<Vec<DisplayInfo>> {
        Ok((0..self.displays)
            .map(|i| DisplayInfo {
                name: format!("MOCK{}", i + 1),
                x: (i * self.width) as i32,
                y: 0,
                width: self.width,
                height: self.height,
                primary: i == 0,
            })
            .collect())
    }

    fn select(&mut self, index: usize) -> Result<()> {
        self.index = index as u32;
        Ok(())
    }

    fn capture(&mut self, timeout_ms: u32) -> Result<Option<Frame>> {
        std::thread::sleep(Duration::from_millis(u64::from(timeout_ms.min(20))));
        self.tick += 1;
        let (w, h) = (self.width, self.height);
        let mut data = vec![0u8; (w * h * 4) as usize];
        // Gradient background with a moving white square.
        let sq = (self.tick * 8) % w.max(1);
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let inside = x >= sq && x < sq + 32 && y < 32;
                let (b, g, r) = if inside {
                    (255, 255, 255)
                } else {
                    // Each simulated monitor has its own tint.
                    (
                        (x % 256) as u8,
                        (y % 256) as u8,
                        (128 + self.index * 90) as u8,
                    )
                };
                data[i..i + 4].copy_from_slice(&[b, g, r, 255]);
            }
        }
        Ok(Some(Frame {
            width: w,
            height: h,
            stride: (w * 4) as usize,
            data,
        }))
    }
}

struct MockInjector(Arc<Mutex<Vec<Injected>>>);

impl InputInjector for MockInjector {
    fn mouse(&mut self, event: &MouseEvent, _display: Option<&DisplayInfo>) -> Result<()> {
        self.0.lock().unwrap().push(Injected::Mouse(*event));
        Ok(())
    }

    fn key(&mut self, event: &KeyEvent) -> Result<()> {
        self.0.lock().unwrap().push(Injected::Key(*event));
        Ok(())
    }

    fn ctrl_alt_del(&mut self) -> Result<()> {
        self.0.lock().unwrap().push(Injected::CtrlAltDel);
        Ok(())
    }
}

struct MockClipboard(Arc<Mutex<String>>);

impl ClipboardProvider for MockClipboard {
    fn get_text(&mut self) -> Option<String> {
        Some(self.0.lock().unwrap().clone())
    }

    fn set_text(&mut self, text: &str) -> Result<()> {
        *self.0.lock().unwrap() = text.to_string();
        Ok(())
    }
}
