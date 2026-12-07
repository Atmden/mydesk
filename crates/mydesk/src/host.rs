//! Hosting shared by the GUI (no service installed) and the service agent.

use std::sync::{Arc, RwLock};

use anyhow::Result;
use mydesk_core::auth::{Approver, PasswordSource};
use mydesk_core::platform::Platform;
use mydesk_core::rendezvous::ServerStatus;
use mydesk_core::runtime::{HostRuntime, HostRuntimeConfig};
use mydesk_core::util::generate_otp;
use mydesk_proto::crypto::DeviceKeys;
use tokio_util::sync::CancellationToken;

use crate::config::Config;

/// One-time password, the optional permanent password and the whitelist of IDs that
/// connect without a password.
pub struct HostPasswords {
    otp: RwLock<String>,
    permanent: RwLock<Option<String>>,
    whitelist: RwLock<Vec<String>>,
}

impl HostPasswords {
    pub fn new(config: &Config) -> Self {
        Self {
            otp: RwLock::new(generate_otp()),
            permanent: RwLock::new(config.permanent_password()),
            whitelist: RwLock::new(config.whitelist.clone()),
        }
    }

    pub fn one_time(&self) -> String {
        self.otp.read().unwrap().clone()
    }

    pub fn regenerate(&self) {
        *self.otp.write().unwrap() = generate_otp();
    }

    /// Applies the permanent password and whitelist from a changed config.
    pub fn update(&self, config: &Config) {
        *self.permanent.write().unwrap() = config.permanent_password();
        *self.whitelist.write().unwrap() = config.whitelist.clone();
    }
}

impl PasswordSource for HostPasswords {
    fn passwords(&self) -> Vec<String> {
        let mut v = vec![self.one_time()];
        v.extend(self.permanent.read().unwrap().clone());
        v
    }

    fn trusted(&self, peer_id: &str) -> bool {
        self.whitelist
            .read()
            .unwrap()
            .iter()
            .any(|id| id == peer_id)
    }
}

pub struct LocalHost {
    pub runtime: HostRuntime,
    cancel: CancellationToken,
}

impl LocalHost {
    pub async fn start(
        config: &Config,
        keys: Arc<DeviceKeys>,
        platform: Arc<dyn Platform>,
        approver: Arc<dyn Approver>,
        passwords: Arc<HostPasswords>,
    ) -> Result<Self> {
        let cancel = CancellationToken::new();
        let runtime = HostRuntime::start(
            HostRuntimeConfig {
                server: config.server().to_string(),
                direct_port: config.direct_port,
                keys,
                platform,
                passwords,
                approver,
            },
            cancel.clone(),
        )
        .await?;
        Ok(Self { runtime, cancel })
    }
}

impl Drop for LocalHost {
    fn drop(&mut self) {
        self.runtime.disconnect_all();
        self.cancel.cancel();
    }
}

pub fn status_text(status: &ServerStatus) -> String {
    match status {
        ServerStatus::Connecting => "подключение к серверу…".into(),
        ServerStatus::Online { .. } => "сервер подключён".into(),
        ServerStatus::Offline { error } => format!("нет связи с сервером: {error}"),
    }
}
