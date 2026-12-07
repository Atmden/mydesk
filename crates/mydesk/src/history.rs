//! Recent outgoing connections, so partner IDs don't have to be typed again.
//!
//! Stored per user (not in the machine-wide config shared with the service):
//! `%APPDATA%\MyDesk\history.toml` on Windows, next to the config elsewhere.
//! A partner's password is stored only on request, encrypted with DPAPI for the current
//! Windows user.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const MAX_ENTRIES: usize = 30;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: String,
    /// Computer name reported by the host during the last session.
    #[serde(default)]
    pub name: String,
    /// Name given by the user; shown instead of the computer name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub alias: String,
    /// Remembered partner password, DPAPI-protected (current user), hex-encoded.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password: String,
    /// Unix time of the last connection.
    pub last: u64,
}

impl Entry {
    /// The user's name for the entry, else the computer name, else the ID.
    pub fn title(&self) -> String {
        [&self.alias, &self.name]
            .into_iter()
            .find(|s| !s.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| mydesk_core::util::format_id(&self.id))
    }

    pub fn has_password(&self) -> bool {
        !self.password.is_empty()
    }

    pub fn password(&self) -> Option<String> {
        let raw = hex::decode(&self.password).ok()?;
        let plain = mydesk_win::dpapi::unprotect(&raw).ok()?;
        String::from_utf8(plain).ok().filter(|s| !s.is_empty())
    }
}

#[derive(Serialize, Deserialize, Default, Debug, PartialEq)]
pub struct History {
    #[serde(default, rename = "session")]
    pub entries: Vec<Entry>,
}

/// Per-user data directory: `%APPDATA%\MyDesk` on Windows, the config directory elsewhere.
pub fn user_dir() -> PathBuf {
    if cfg!(windows) {
        std::env::var_os("APPDATA")
            .map(|d| PathBuf::from(d).join("MyDesk"))
            .unwrap_or_else(crate::config::data_dir)
    } else {
        crate::config::data_dir()
    }
}

fn path() -> PathBuf {
    user_dir().join("history.toml")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl History {
    pub fn load() -> Self {
        std::fs::read_to_string(path())
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Best effort: history is a convenience, failures are only logged.
    pub fn save(&self) {
        let p = path();
        let result = p
            .parent()
            .map(std::fs::create_dir_all)
            .unwrap_or(Ok(()))
            .and_then(|_| toml::to_string_pretty(self).map_err(std::io::Error::other))
            .and_then(|text| std::fs::write(&p, text));
        if let Err(e) = result {
            tracing::warn!("cannot save history {}: {e}", p.display());
        }
    }

    /// Moves `id` to the top (adding it if new).
    pub fn record(&mut self, id: &str) {
        self.record_at(id, now());
    }

    fn record_at(&mut self, id: &str, at: u64) {
        let mut entry = match self.entries.iter().position(|e| e.id == id) {
            Some(i) => self.entries.remove(i),
            None => Entry {
                id: id.to_string(),
                name: String::new(),
                alias: String::new(),
                password: String::new(),
                last: at,
            },
        };
        entry.last = at;
        self.entries.insert(0, entry);
        // Entries the user named or saved a password for are dropped last.
        while self.entries.len() > MAX_ENTRIES {
            let i = self
                .entries
                .iter()
                .rposition(|e| e.alias.is_empty() && e.password.is_empty())
                .unwrap_or(self.entries.len() - 1);
            self.entries.remove(i);
        }
    }

    pub fn get(&self, id: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// Updates the computer name; returns `true` if it changed.
    pub fn set_name(&mut self, id: &str, name: &str) -> bool {
        match self.entries.iter_mut().find(|e| e.id == id) {
            Some(e) if e.name != name => {
                e.name = name.to_string();
                true
            }
            _ => false,
        }
    }

    /// Sets the user's name for an entry (empty clears it).
    pub fn set_alias(&mut self, id: &str, alias: &str) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.id == id) {
            e.alias = alias.trim().to_string();
        }
    }

    /// Remembers (`Some`) or forgets (`None`) the partner's password.
    pub fn set_password(&mut self, id: &str, password: Option<&str>) -> anyhow::Result<()> {
        let Some(e) = self.entries.iter_mut().find(|e| e.id == id) else {
            return Ok(());
        };
        e.password = match password.filter(|p| !p.is_empty()) {
            Some(p) => hex::encode(mydesk_win::dpapi::protect_for_user(p.as_bytes())?),
            None => String::new(),
        };
        Ok(())
    }

    pub fn remove(&mut self, id: &str) {
        self.entries.retain(|e| e.id != id);
    }
}

/// "только что", "5 мин назад", "3 ч назад", "2 дн назад".
pub fn ago(last: u64) -> String {
    let secs = now().saturating_sub(last);
    match secs {
        0..=59 => "только что".into(),
        60..=3599 => format!("{} мин назад", secs / 60),
        3600..=86_399 => format!("{} ч назад", secs / 3600),
        _ => format!("{} дн назад", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn most_recent_first_without_duplicates() {
        let mut h = History::default();
        h.record_at("111", 1);
        h.record_at("222", 2);
        assert!(h.set_name("111", "office-pc"));
        assert!(!h.set_name("111", "office-pc"));
        h.record_at("111", 3);
        assert_eq!(h.entries.len(), 2);
        assert_eq!(h.entries[0].id, "111");
        assert_eq!(h.entries[0].name, "office-pc");
        assert_eq!(h.entries[0].last, 3);
        h.set_alias("111", "  Бухгалтерия ");
        h.set_password("111", Some("pw-123")).unwrap();
        assert_eq!(h.entries[0].title(), "Бухгалтерия");
        assert_eq!(h.entries[1].title(), "222");
        for i in 0..100 {
            h.record_at(&i.to_string(), 10 + i);
        }
        assert_eq!(h.entries.len(), MAX_ENTRIES);
        // The named entry survives although it is the oldest one.
        let named = h.get("111").unwrap();
        assert_eq!(named.alias, "Бухгалтерия");
        assert_eq!(named.password().as_deref(), Some("pw-123"));
        h.set_password("111", None).unwrap();
        assert!(!h.get("111").unwrap().has_password());
        h.remove("99");
        assert_eq!(h.entries[0].id, "98");
        // Files written before aliases and passwords existed still load.
        let old: History =
            toml::from_str("[[session]]\nid = \"1\"\nname = \"pc\"\nlast = 5\n").unwrap();
        assert_eq!(old.entries[0].title(), "pc");
        let text = toml::to_string_pretty(&h).unwrap();
        assert_eq!(toml::from_str::<History>(&text).unwrap(), h);
    }
}
