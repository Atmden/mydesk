//! Client for the rendezvous server: keeps the device registered, requests sessions and
//! receives incoming session offers.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use mydesk_proto::crypto::DeviceKeys;
use mydesk_proto::framing::{read_msg, write_msg};
use mydesk_proto::messages::{register_payload, ClientMsg, Role, ServerMsg, SessionOffer};
use mydesk_proto::{DEFAULT_RENDEZVOUS_PORT, DISPLACED_MESSAGE, PROTOCOL_VERSION};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::util::{local_ip, normalize_id, split_host_port};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HEARTBEAT: Duration = Duration::from_secs(20);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Pause before reconnecting after another copy took over our ID.
const DISPLACED_RETRY: Duration = Duration::from_secs(60);
/// Status while no server address is configured (builds without a built-in server).
pub const NO_SERVER_MESSAGE: &str = "сервер не задан: укажите его в ⚙ Настройки → Сервер";

pub struct RendezvousConfig {
    /// `host[:port]` of the rendezvous server.
    pub server: String,
    pub keys: Arc<DeviceKeys>,
    /// Controller-only clients can connect to others but do not receive sessions.
    pub controller_only: bool,
    /// Port of the local direct-connection listener, announced to controllers.
    pub direct_port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerStatus {
    Connecting,
    Online { id: String },
    Offline { error: String },
}

enum Command {
    Connect {
        target: String,
        reply: oneshot::Sender<std::result::Result<SessionOffer, String>>,
    },
}

#[derive(Clone)]
pub struct RendezvousHandle {
    status: watch::Receiver<ServerStatus>,
    commands: mpsc::Sender<Command>,
    server_host: String,
}

impl RendezvousHandle {
    pub fn status(&self) -> ServerStatus {
        self.status.borrow().clone()
    }

    pub fn my_id(&self) -> Option<String> {
        match &*self.status.borrow() {
            ServerStatus::Online { id } => Some(id.clone()),
            _ => None,
        }
    }

    /// Host name of the rendezvous server (default relay host).
    pub fn server_host(&self) -> &str {
        &self.server_host
    }

    pub async fn wait_online(&mut self, limit: Duration) -> Result<String> {
        timeout(limit, async {
            loop {
                if let Some(id) = self.my_id() {
                    return Ok(id);
                }
                if self.status.changed().await.is_err() {
                    bail!("rendezvous client stopped");
                }
            }
        })
        .await
        .map_err(|_| anyhow!("сервер недоступен"))?
    }

    /// Asks the server to arrange a session with `target`.
    pub async fn request_session(&self, target: &str) -> Result<SessionOffer> {
        if self.my_id().is_none() {
            bail!("нет подключения к серверу");
        }
        let (reply, rx) = oneshot::channel();
        self.commands
            .send(Command::Connect {
                target: normalize_id(target),
                reply,
            })
            .await
            .map_err(|_| anyhow!("rendezvous client stopped"))?;
        match timeout(REQUEST_TIMEOUT, rx).await {
            Err(_) => bail!("сервер не ответил"),
            Ok(Err(_)) => bail!("соединение с сервером прервано"),
            Ok(Ok(Err(message))) => bail!(message),
            Ok(Ok(Ok(offer))) => Ok(offer),
        }
    }
}

/// Starts the client; incoming host offers are delivered on the returned receiver.
pub fn spawn(
    cfg: RendezvousConfig,
    cancel: CancellationToken,
) -> (RendezvousHandle, mpsc::Receiver<SessionOffer>) {
    let (status_tx, status_rx) = watch::channel(ServerStatus::Connecting);
    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    let (offer_tx, offer_rx) = mpsc::channel(16);
    let (host, _) = split_host_port(&cfg.server, DEFAULT_RENDEZVOUS_PORT);
    tokio::spawn(run(cfg, status_tx, cmd_rx, offer_tx, cancel));
    (
        RendezvousHandle {
            status: status_rx,
            commands: cmd_tx,
            server_host: host,
        },
        offer_rx,
    )
}

async fn run(
    cfg: RendezvousConfig,
    status: watch::Sender<ServerStatus>,
    mut commands: mpsc::Receiver<Command>,
    offers: mpsc::Sender<SessionOffer>,
    cancel: CancellationToken,
) {
    if cfg.server.trim().is_empty() {
        // Nothing to connect to: stay offline and refuse requests until stopped.
        status.send_replace(ServerStatus::Offline {
            error: NO_SERVER_MESSAGE.into(),
        });
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                c = commands.recv() => match c {
                    Some(Command::Connect { reply, .. }) => {
                        let _ = reply.send(Err(NO_SERVER_MESSAGE.into()));
                    }
                    None => return,
                },
            }
        }
    }
    let mut backoff = Duration::from_secs(1);
    loop {
        status.send_replace(ServerStatus::Connecting);
        let result = session(&cfg, &status, &mut commands, &offers, &cancel, &mut backoff).await;
        if cancel.is_cancelled() {
            return;
        }
        let mut error = match result {
            Ok(()) => "соединение закрыто".to_string(),
            Err(e) => format!("{e:#}"),
        };
        warn!("rendezvous: {error}");
        // Another copy registered the same ID. Reconnecting at once would push it out
        // in turn, and both copies would flap between online and offline forever.
        let wait = if error == DISPLACED_MESSAGE {
            error = "ID этого компьютера занят другой запущенной копией MyDesk \
                     (закройте её); повтор через минуту"
                .into();
            DISPLACED_RETRY
        } else {
            backoff
        };
        status.send_replace(ServerStatus::Offline { error });
        // Fail requests queued while offline.
        while let Ok(Command::Connect { reply, .. }) = commands.try_recv() {
            let _ = reply.send(Err("нет подключения к серверу".into()));
        }
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(wait) => {}
        }
        backoff = (backoff * 2).min(Duration::from_secs(15));
    }
}

async fn session(
    cfg: &RendezvousConfig,
    status: &watch::Sender<ServerStatus>,
    commands: &mut mpsc::Receiver<Command>,
    offers: &mpsc::Sender<SessionOffer>,
    cancel: &CancellationToken,
    backoff: &mut Duration,
) -> Result<()> {
    let (host, port) = split_host_port(&cfg.server, DEFAULT_RENDEZVOUS_PORT);
    if host.is_empty() {
        bail!("адрес сервера не задан");
    }
    let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect((host.as_str(), port)))
        .await
        .map_err(|_| anyhow!("таймаут подключения к {host}:{port}"))?
        .map_err(|e| anyhow!("не удалось подключиться к {host}:{port}: {e}"))?;
    stream.set_nodelay(true)?;
    let (mut r, mut w) = stream.into_split();

    let ServerMsg::Hello { nonce, protocol } = timeout(CONNECT_TIMEOUT, read_msg(&mut r)).await??
    else {
        bail!("unexpected server greeting");
    };
    if protocol != PROTOCOL_VERSION {
        bail!("версия протокола сервера {protocol} не поддерживается");
    }
    let local_addrs: Vec<SocketAddr> = match (cfg.direct_port, cfg.controller_only) {
        (Some(p), false) => local_ip()
            .map(|ip| SocketAddr::new(ip, p))
            .into_iter()
            .collect(),
        _ => Vec::new(),
    };
    let keys = &cfg.keys;
    write_msg(
        &mut w,
        &ClientMsg::Register {
            protocol: PROTOCOL_VERSION,
            signing_key: keys.signing_public(),
            noise_key: keys.noise_public,
            signature: keys.sign(&register_payload(&nonce, &keys.noise_public)),
            local_addrs,
            controller_only: cfg.controller_only,
        },
    )
    .await?;
    let id = match timeout(CONNECT_TIMEOUT, read_msg(&mut r)).await?? {
        ServerMsg::Registered { id } => id,
        ServerMsg::Error { message } => bail!(message),
        other => bail!("unexpected reply {other:?}"),
    };
    info!(%id, "registered on rendezvous server");
    status.send_replace(ServerStatus::Online { id });
    *backoff = Duration::from_secs(1);

    // Reading is not cancel-safe; do it in a separate task.
    let (srv_tx, mut srv_rx) = mpsc::channel::<Result<ServerMsg>>(16);
    let reader = tokio::spawn(async move {
        loop {
            let msg = read_msg::<_, ServerMsg>(&mut r).await;
            let stop = msg.is_err();
            if srv_tx.send(msg).await.is_err() || stop {
                break;
            }
        }
    });
    let _reader_guard = AbortOnDrop(reader);

    let mut pending: HashMap<String, oneshot::Sender<std::result::Result<SessionOffer, String>>> =
        HashMap::new();
    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    heartbeat.tick().await;
    let mut acked = true;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            _ = heartbeat.tick() => {
                if !acked {
                    bail!("сервер не отвечает");
                }
                acked = false;
                write_msg(&mut w, &ClientMsg::Heartbeat).await?;
            }
            cmd = commands.recv() => {
                let Some(Command::Connect { target, reply }) = cmd else { return Ok(()) };
                write_msg(&mut w, &ClientMsg::Connect { target_id: target.clone() }).await?;
                if let Some(old) = pending.insert(target, reply) {
                    let _ = old.send(Err("запрос заменён новым".into()));
                }
            }
            msg = srv_rx.recv() => {
                let msg = msg.ok_or_else(|| anyhow!("соединение с сервером потеряно"))??;
                match msg {
                    ServerMsg::HeartbeatAck => acked = true,
                    ServerMsg::Offer(offer) => match offer.role {
                        Role::Host => {
                            debug!(peer = %offer.peer_id, "incoming session offer");
                            let _ = offers.try_send(offer);
                        }
                        Role::Controller => {
                            if let Some(reply) = pending.remove(&offer.peer_id) {
                                let _ = reply.send(Ok(offer));
                            }
                        }
                    },
                    ServerMsg::ConnectFailed { target_id, message } => {
                        if let Some(reply) = pending.remove(&target_id) {
                            let _ = reply.send(Err(message));
                        }
                    }
                    ServerMsg::Error { message } => bail!(message),
                    ServerMsg::Registered { .. } | ServerMsg::Hello { .. } => {}
                }
            }
        }
    }
}

pub(crate) struct AbortOnDrop<T>(pub tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}
