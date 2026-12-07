//! Per-user window preferences (`%APPDATA%\MyDesk\ui.toml` on Windows, next to the
//! config elsewhere). Unlike the machine-wide config, writing them never needs
//! administrator rights.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Prefs {
    /// New remote sessions open as tabs of one window (`false`: each in its own window).
    pub session_tabs: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self { session_tabs: true }
    }
}

fn path() -> PathBuf {
    crate::history::user_dir().join("ui.toml")
}

impl Prefs {
    pub fn load() -> Self {
        std::fs::read_to_string(path())
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let p = path();
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(p, text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_fields_use_defaults() {
        let p: Prefs = toml::from_str("").unwrap();
        assert_eq!(p, Prefs::default());
        let p: Prefs = toml::from_str("session_tabs = false").unwrap();
        assert!(!p.session_tabs);
    }
}
