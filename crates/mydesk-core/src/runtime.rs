//! Host runtime: keeps the device registered and serves incoming sessions.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use mydesk_proto::crypto::{handshake, DeviceKeys};
use mydesk_proto::messages::SessionOffer;
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::auth::{authenticate_host, Approver, AuthLimiter, PasswordSource};
use crate::host::run_host_loop;
use crate::platform::Platform;
use crate::rendezvous::{self, RendezvousConfig, RendezvousHandle};
use crate::transport::{establish_host, run_direct_listener, DirectRegistry};
use crate::util::hostname;

pub struct HostRuntimeConfig {
    pub server: String,
    /// 0 disables direct LAN connections.
    pub direct_port: u16,
    pub keys: Arc<DeviceKeys>,
    pub platform: Arc<dyn Platform>,
    pub passwords: Arc<dyn PasswordSource>,
    pub approver: Arc<dyn Approver>,
}

#[derive(Debug, Clone)]
pub enum HostEvent {
    SessionStarted { peer_id: String, peer_name: String },
    SessionEnded { peer_id: String },
    AuthFailed { peer_id: String, reason: String },
}

struct Shared {
    keys: Arc<DeviceKeys>,
    platform: Arc<dyn Platform>,
    passwords: Arc<dyn PasswordSource>,
    approver: Arc<dyn Approver>,
    limiter: AuthLimiter,
    direct: Option<Arc<DirectRegistry>>,
    events: broadcast::Sender<HostEvent>,
    active: AtomicU32,
    root: CancellationToken,
    sessions: Mutex<CancellationToken>,
}

/// Running host; dropping it does not stop it — cancel the token passed to `start`.
#[derive(Clone)]
pub struct HostRuntime {
    pub rendezvous: RendezvousHandle,
    shared: Arc<Shared>,
}

impl HostRuntime {
    pub async fn start(cfg: HostRuntimeConfig, cancel: CancellationToken) -> Result<Self> {
        let mut direct = None;
        let mut direct_port = None;
        if cfg.direct_port != 0 {
            match TcpListener::bind(("0.0.0.0", cfg.direct_port)).await {
                Ok(listener) => {
                    let registry = Arc::new(DirectRegistry::default());
                    direct_port = Some(listener.local_addr()?.port());
                    tokio::spawn(run_direct_listener(
                        listener,
                        registry.clone(),
                        cancel.clone(),
                    ));
                    direct = Some(registry);
                }
                Err(e) => warn!(
                    "direct connections disabled, cannot listen on {}: {e}",
                    cfg.direct_port
                ),
            }
        }
        let (rendezvous, mut offers) = rendezvous::spawn(
            RendezvousConfig {
                server: cfg.server,
                keys: cfg.keys.clone(),
                controller_only: false,
                direct_port,
            },
            cancel.clone(),
        );
        let shared = Arc::new(Shared {
            keys: cfg.keys,
            platform: cfg.platform,
            passwords: cfg.passwords,
            approver: cfg.approver,
            limiter: AuthLimiter::default(),
            direct,
            events: broadcast::channel(32).0,
            active: AtomicU32::new(0),
            sessions: Mutex::new(cancel.child_token()),
            root: cancel.clone(),
        });
        let rt = Self {
            rendezvous: rendezvous.clone(),
            shared: shared.clone(),
        };
        tokio::spawn(async move {
            loop {
                let offer = tokio::select! {
                    _ = cancel.cancelled() => return,
                    o = offers.recv() => match o { Some(o) => o, None => return },
                };
                let shared = shared.clone();
                let server_host = rendezvous.server_host().to_string();
                tokio::spawn(async move {
                    let peer_id = offer.peer_id.clone();
                    if let Err(e) = serve(shared.clone(), offer, &server_host).await {
                        warn!(peer = %peer_id, "host session: {e:#}");
                    }
                });
            }
        });
        Ok(rt)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<HostEvent> {
        self.shared.events.subscribe()
    }

    pub fn active_sessions(&self) -> u32 {
        self.shared.active.load(Ordering::Relaxed)
    }

    /// Ends all running host sessions.
    pub fn disconnect_all(&self) {
        let mut s = self.shared.sessions.lock().unwrap();
        s.cancel();
        *s = self.shared.root.child_token();
    }
}

struct ActiveGuard<'a>(&'a Shared, String);

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
        let _ = self.0.events.send(HostEvent::SessionEnded {
            peer_id: self.1.clone(),
        });
    }
}

async fn serve(shared: Arc<Shared>, offer: SessionOffer, server_host: &str) -> Result<()> {
    let stream = establish_host(&offer, server_host, shared.direct.as_deref()).await?;
    let chan = handshake(stream, false, &shared.keys, Some(&offer.peer_noise_key)).await?;
    let (mut tx, mut rx) = (chan.sender, chan.receiver);
    let peer = match authenticate_host(
        &mut tx,
        &mut rx,
        &chan.handshake_hash,
        &hostname(),
        &offer.peer_id,
        shared.passwords.passwords(),
        shared.passwords.trusted(&offer.peer_id),
        shared.approver.as_ref(),
        &shared.limiter,
    )
    .await
    {
        Ok(p) => p,
        Err(e) => {
            let _ = shared.events.send(HostEvent::AuthFailed {
                peer_id: offer.peer_id.clone(),
                reason: format!("{e:#}"),
            });
            return Err(e);
        }
    };
    info!(peer = %offer.peer_id, name = %peer.name, "host session started");
    shared.active.fetch_add(1, Ordering::Relaxed);
    let _guard = ActiveGuard(&shared, offer.peer_id.clone());
    let _ = shared.events.send(HostEvent::SessionStarted {
        peer_id: offer.peer_id.clone(),
        peer_name: peer.name,
    });
    let cancel = shared.sessions.lock().unwrap().clone();
    run_host_loop(tx, rx, shared.platform.clone(), cancel).await
}
