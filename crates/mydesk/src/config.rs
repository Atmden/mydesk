//! Configuration and device identity stored in `%ProgramData%\MyDesk` (Windows) or
//! `~/.config/mydesk` (elsewhere). Shared by the GUI and the service agent.

use std::path::PathBuf;
use std::time::SystemTime;

use anyhow::{Context, Result};
use mydesk_proto::crypto::DeviceKeys;
use mydesk_proto::DEFAULT_DIRECT_PORT;
use serde::{Deserialize, Serialize};

/// Server built into the executable:
/// `MYDESK_DEFAULT_SERVER=host[:port] cargo build --release -p mydesk`. Without it the
/// build has no built-in server and the user enters one in the settings.
pub const DEFAULT_SERVER: &str = match option_env!("MYDESK_DEFAULT_SERVER") {
    Some(s) => s,
    None => "",
};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Config {
    /// Rendezvous server override, `host[:port]`; empty means [`DEFAULT_SERVER`].
    pub server: String,
    /// Port for direct LAN connections; 0 disables them.
    pub direct_port: u16,
    /// Permanent (unattended access) password, DPAPI-protected, hex-encoded.
    pub permanent_password: String,
    /// Allow connecting without a password after the local user accepts.
    pub allow_interactive: bool,
    /// Controller IDs allowed to connect without a password or confirmation.
    pub whitelist: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: String::new(),
            direct_port: DEFAULT_DIRECT_PORT,
            permanent_password: String::new(),
            allow_interactive: true,
            whitelist: Vec::new(),
        }
    }
}

pub fn data_dir() -> PathBuf {
    if cfg!(windows) {
        let base = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
        PathBuf::from(base).join("MyDesk")
    } else {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("mydesk")
    }
}

pub fn config_path() -> PathBuf {
    data_dir().join("config.toml")
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn config_mtime() -> Option<SystemTime> {
    std::fs::metadata(config_path())
        .and_then(|m| m.modified())
        .ok()
}

impl Config {
    /// The server to use: the override from the config or the built-in one.
    pub fn server(&self) -> &str {
        match self.server.trim() {
            "" => DEFAULT_SERVER,
            s => s,
        }
    }

    /// Stores an override; the built-in address or an empty string clears it, so the
    /// installation follows the server compiled into future versions.
    pub fn set_server(&mut self, server: &str) {
        let server = server.trim();
        self.server = if server == DEFAULT_SERVER {
            String::new()
        } else {
            server.to_string()
        };
    }

    pub fn load() -> Self {
        std::fs::read_to_string(config_path())
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(data_dir())?;
        let text = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(config_path(), text)
    }

    pub fn permanent_password(&self) -> Option<String> {
        if self.permanent_password.is_empty() {
            return None;
        }
        let raw = hex::decode(&self.permanent_password).ok()?;
        let plain = mydesk_win::dpapi::unprotect(&raw).ok()?;
        String::from_utf8(plain).ok().filter(|s| !s.is_empty())
    }

    pub fn set_permanent_password(&mut self, password: &str) -> Result<()> {
        self.permanent_password = if password.is_empty() {
            String::new()
        } else {
            hex::encode(mydesk_win::dpapi::protect(password.as_bytes())?)
        };
        Ok(())
    }
}

/// Adds an ID to the whitelist; returns the normalized ID or `None` if it is invalid.
pub fn whitelist_add(list: &mut Vec<String>, id: &str) -> Option<String> {
    let id: String = mydesk_core::util::normalize_id(id).replace('-', "");
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if !list.contains(&id) {
        list.push(id.clone());
    }
    Some(id)
}

/// Loads the device key, creating it on first start.
pub fn load_or_create_keys() -> Result<DeviceKeys> {
    let path = data_dir().join("device.key");
    if let Ok(bytes) = std::fs::read(&path) {
        return DeviceKeys::from_bytes(&bytes).context("повреждён файл ключа устройства");
    }
    let keys = DeviceKeys::generate();
    std::fs::create_dir_all(data_dir())
        .with_context(|| format!("не удалось создать {}", data_dir().display()))?;
    std::fs::write(&path, keys.to_bytes())
        .with_context(|| format!("не удалось сохранить {}", path.display()))?;
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_server_with_override() {
        let mut c = Config::default();
        assert_eq!(c.server(), DEFAULT_SERVER);
        c.set_server("  other.example.com:9000 ");
        assert_ne!(DEFAULT_SERVER, "other.example.com:9000");
        assert_eq!(c.server(), "other.example.com:9000");
        c.set_server(DEFAULT_SERVER);
        assert!(c.server.is_empty());
        assert_eq!(c.server(), DEFAULT_SERVER);
        // Configs written before the built-in server existed keep working.
        let old: Config = toml::from_str("server = \"\"\ndirect_port = 21118").unwrap();
        assert_eq!(old.server(), DEFAULT_SERVER);
        assert!(old.whitelist.is_empty());
    }

    #[test]
    fn whitelist_ids_are_normalized() {
        let mut list = Vec::new();
        assert_eq!(
            whitelist_add(&mut list, " 123 456 789 ").as_deref(),
            Some("123456789")
        );
        assert_eq!(
            whitelist_add(&mut list, "123-456-789").as_deref(),
            Some("123456789")
        );
        assert_eq!(whitelist_add(&mut list, "abc"), None);
        assert_eq!(whitelist_add(&mut list, ""), None);
        assert_eq!(list, vec!["123456789".to_string()]);
    }
}
