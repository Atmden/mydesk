use anyhow::Result;
use mydesk_core::platform::ClipboardProvider;

pub struct WinClipboard(arboard::Clipboard);

impl WinClipboard {
    pub fn new() -> Result<Self> {
        Ok(Self(arboard::Clipboard::new()?))
    }
}

impl ClipboardProvider for WinClipboard {
    fn get_text(&mut self) -> Option<String> {
        self.0.get_text().ok()
    }

    fn set_text(&mut self, text: &str) -> Result<()> {
        self.0.set_text(text.to_string())?;
        Ok(())
    }
}
