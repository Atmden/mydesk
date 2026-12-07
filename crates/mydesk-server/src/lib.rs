//! MyDesk server: device ID registry, connection signalling and an untrusted relay.
//!
//! The relay only pipes bytes between two sockets presenting the same one-time token;
//! all session traffic is end-to-end encrypted by the clients. Relayed sessions can be
//! limited in duration, speed and number per ID ([`RelayLimits`]).

mod db;

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use mydesk_proto::crypto::verify_signature;
use mydesk_proto::framing::{read_msg, write_msg};
use mydesk_proto::messages::{
    register_payload, ClientMsg, PairHello, Role, ServerMsg, SessionOffer,
};
use mydesk_proto::{DISPLACED_MESSAGE, PAIRED_ACK, PROTOCOL_VERSION};
use rand::RngCore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Semaphore};
use tokio::time::timeout;
use tracing::{debug, info, warn};

pub use db::IdStore;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Clients send heartbeats every 20 s.
const CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const TOKEN_TTL: Duration = Duration::from_secs(30);
/// Clients ping every few seconds inside the session.
const RELAY_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const CONNECT_RATE_WINDOW: Duration = Duration::from_secs(60);
const CONNECT_RATE_LIMIT: usize = 20;
/// How often the list of IDs without limits is re-read.
const UNLIMITED_RELOAD: Duration = Duration::from_secs(60);

pub struct ServerConfig {
    pub rendezvous_addr: SocketAddr,
    pub relay_addr: SocketAddr,
    pub relay_public_host: Option<String>,
    pub db_path: PathBuf,
    pub max_relay_sessions: usize,
    pub limits: RelayLimits,
}

/// Limits of relayed sessions; the defaults limit nothing. Sessions where either side is
/// listed in `unlimited_file` are not limited.
#[derive(Clone, Debug, Default)]
pub struct RelayLimits {
    /// A relayed session is closed after this time.
    pub max_duration: Option<Duration>,
    /// Bytes per second in each direction of a relayed session.
    pub rate: Option<u64>,
    /// Concurrent relayed sessions one ID may take part in.
    pub per_id: Option<usize>,
    /// File with IDs exempt from the limits: one per line, `#` starts a comment.
    pub unlimited_file: Option<PathBuf>,
}

impl RelayLimits {
    fn any(&self) -> bool {
        self.max_duration.is_some() || self.rate.is_some() || self.per_id.is_some()
    }
}

/// Reads the IDs of `path`; a missing file is an empty list.
fn read_unlimited(path: &Path) -> HashSet<String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!("cannot read {}: {e}", path.display());
            }
            return HashSet::new();
        }
    };
    text.lines()
        .map(|l| l.split('#').next().unwrap_or(""))
        .map(normalize_id)
        .filter(|id| !id.is_empty())
        .collect()
}

fn normalize_id(id: &str) -> String {
    id.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect()
}

/// Issued relay token: expiry and the IDs of both sides.
struct Ticket {
    expires: Instant,
    ids: [String; 2],
}

struct Peer {
    tx: mpsc::Sender<ServerMsg>,
    noise_key: [u8; 32],
    addrs: Vec<SocketAddr>,
    conn_id: u64,
}

struct State {
    store: IdStore,
    online: Mutex<HashMap<String, Peer>>,
    /// Tokens issued by the rendezvous service, with expiry.
    tokens: Mutex<HashMap<[u8; 16], Ticket>>,
    /// First relay socket of each token, waiting for its partner.
    pending: Mutex<HashMap<[u8; 16], TcpStream>>,
    relay_slots: Arc<Semaphore>,
    relay_public_host: Option<String>,
    relay_port: u16,
    next_conn: AtomicU64,
    limits: RelayLimits,
    unlimited: RwLock<HashSet<String>>,
    /// Relayed sessions per ID.
    relayed: Mutex<HashMap<String, usize>>,
}

impl State {
    /// Whether the limits apply to a session between these IDs.
    fn limited(&self, ids: &[String; 2]) -> bool {
        if !self.limits.any() {
            return false;
        }
        let unlimited = self.unlimited.read().unwrap();
        !ids.iter().any(|id| unlimited.contains(id))
    }

    /// The first of `ids` that already has the allowed number of relayed sessions.
    fn busy_id<'a>(&self, ids: &'a [String; 2]) -> Option<&'a str> {
        let max = self.limits.per_id?;
        let relayed = self.relayed.lock().unwrap();
        ids.iter()
            .find(|id| relayed.get(id.as_str()).copied().unwrap_or(0) >= max)
            .map(|id| id.as_str())
    }

    fn reload_unlimited(&self) {
        if let Some(path) = &self.limits.unlimited_file {
            let ids = read_unlimited(path);
            let mut current = self.unlimited.write().unwrap();
            if *current != ids {
                info!("{} IDs without relay limits", ids.len());
                *current = ids;
            }
        }
    }
}

/// Counts a relayed session for both IDs while alive.
struct RelayedIds {
    state: Arc<State>,
    ids: [String; 2],
}

impl RelayedIds {
    /// Fails when one of the IDs is at its limit (`limited` sessions only).
    fn acquire(state: &Arc<State>, ids: [String; 2], limited: bool) -> Result<Self> {
        let mut relayed = state.relayed.lock().unwrap();
        if limited {
            if let Some(max) = state.limits.per_id {
                if let Some(id) = ids
                    .iter()
                    .find(|id| relayed.get(id.as_str()).copied().unwrap_or(0) >= max)
                {
                    bail!("relay limit of {max} sessions reached for {id}");
                }
            }
        }
        for id in &ids {
            *relayed.entry(id.clone()).or_default() += 1;
        }
        drop(relayed);
        Ok(Self {
            state: state.clone(),
            ids,
        })
    }
}

impl Drop for RelayedIds {
    fn drop(&mut self) {
        let mut relayed = self.state.relayed.lock().unwrap();
        for id in &self.ids {
            if let Some(n) = relayed.get_mut(id) {
                *n -= 1;
                if *n == 0 {
                    relayed.remove(id);
                }
            }
        }
    }
}

/// Token bucket for the relay speed limit.
struct Throttle {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl Throttle {
    fn new(rate: u64, now: Instant) -> Self {
        let rate = rate.max(1) as f64;
        // A quarter of a second of traffic may pass at once.
        let burst = (rate / 4.0).max(64.0 * 1024.0);
        Self {
            rate,
            burst,
            tokens: burst,
            last: now,
        }
    }

    /// Takes `n` bytes; returns how long to wait before sending them.
    fn take(&mut self, n: usize, now: Instant) -> Duration {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst) - n as f64;
        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-self.tokens / self.rate)
        }
    }
}

pub struct Server {
    rendezvous: TcpListener,
    relay: TcpListener,
    state: Arc<State>,
}

impl Server {
    pub async fn bind(cfg: ServerConfig) -> Result<Self> {
        let store = IdStore::open(&cfg.db_path)?;
        let rendezvous = TcpListener::bind(cfg.rendezvous_addr).await?;
        let relay = TcpListener::bind(cfg.relay_addr).await?;
        let relay_port = relay.local_addr()?.port();
        Ok(Self {
            rendezvous,
            relay,
            state: Arc::new(State {
                store,
                online: Mutex::new(HashMap::new()),
                tokens: Mutex::new(HashMap::new()),
                pending: Mutex::new(HashMap::new()),
                relay_slots: Arc::new(Semaphore::new(cfg.max_relay_sessions)),
                relay_public_host: cfg.relay_public_host,
                relay_port,
                next_conn: AtomicU64::new(1),
                unlimited: RwLock::new(
                    cfg.limits
                        .unlimited_file
                        .as_deref()
                        .map(read_unlimited)
                        .unwrap_or_default(),
                ),
                limits: cfg.limits,
                relayed: Mutex::new(HashMap::new()),
            }),
        })
    }

    pub fn rendezvous_addr(&self) -> SocketAddr {
        self.rendezvous.local_addr().expect("bound listener")
    }

    pub fn relay_addr(&self) -> SocketAddr {
        self.relay.local_addr().expect("bound listener")
    }

    pub async fn run(self) -> Result<()> {
        let Server {
            rendezvous,
            relay,
            state,
        } = self;

        let st = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(TOKEN_TTL);
            loop {
                tick.tick().await;
                let now = Instant::now();
                st.tokens.lock().unwrap().retain(|_, t| t.expires > now);
            }
        });

        if state.limits.unlimited_file.is_some() {
            let st = state.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(UNLIMITED_RELOAD);
                loop {
                    tick.tick().await;
                    st.reload_unlimited();
                }
            });
        }

        let st = state.clone();
        let mut relay_task = tokio::spawn(async move {
            loop {
                let (stream, addr) = match relay.accept().await {
                    Ok(v) => v,
                    Err(e) => {
                        warn!("relay accept: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let st = st.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_relay(st, stream).await {
                        debug!(%addr, "relay connection: {e:#}");
                    }
                });
            }
        });

        loop {
            tokio::select! {
                accepted = rendezvous.accept() => {
                    let (stream, addr) = match accepted {
                        Ok(v) => v,
                        Err(e) => {
                            warn!("rendezvous accept: {e}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    let st = state.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_client(st, stream, addr).await {
                            debug!(%addr, "client connection: {e:#}");
                        }
                    });
                }
                r = &mut relay_task => {
                    r?;
                    bail!("relay listener stopped");
                }
            }
        }
    }
}

async fn handle_client(state: Arc<State>, stream: TcpStream, addr: SocketAddr) -> Result<()> {
    stream.set_nodelay(true)?;
    let (mut r, mut w) = stream.into_split();
    let mut nonce = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut nonce);
    write_msg(
        &mut w,
        &ServerMsg::Hello {
            nonce,
            protocol: PROTOCOL_VERSION,
        },
    )
    .await?;

    let ClientMsg::Register {
        protocol,
        signing_key,
        noise_key,
        signature,
        local_addrs,
        controller_only,
    } = timeout(HANDSHAKE_TIMEOUT, read_msg(&mut r)).await??
    else {
        bail!("expected Register");
    };
    if protocol != PROTOCOL_VERSION {
        let message =
            format!("Несовместимая версия протокола: клиент {protocol}, сервер {PROTOCOL_VERSION}");
        write_msg(&mut w, &ServerMsg::Error { message }).await?;
        return Ok(());
    }
    if !verify_signature(
        &signing_key,
        &register_payload(&nonce, &noise_key),
        &signature,
    ) {
        let message = "Неверная подпись регистрации".to_string();
        write_msg(&mut w, &ServerMsg::Error { message }).await?;
        return Ok(());
    }
    let id = state.store.id_for_key(&signing_key)?;
    let conn_id = state.next_conn.fetch_add(1, Ordering::Relaxed);
    info!(%addr, %id, controller_only, "registered");

    let (tx, mut rx) = mpsc::channel::<ServerMsg>(32);
    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if write_msg(&mut w, &msg).await.is_err() {
                break;
            }
        }
    });
    tx.send(ServerMsg::Registered { id: id.clone() }).await?;

    if !controller_only {
        let old = state.online.lock().unwrap().insert(
            id.clone(),
            Peer {
                tx: tx.clone(),
                noise_key,
                addrs: local_addrs,
                conn_id,
            },
        );
        if let Some(old) = old {
            let _ = old.tx.try_send(ServerMsg::Error {
                message: DISPLACED_MESSAGE.into(),
            });
        }
    }

    let result = client_loop(&state, &mut r, &tx, &id, noise_key).await;

    if !controller_only {
        let mut online = state.online.lock().unwrap();
        if online.get(&id).is_some_and(|p| p.conn_id == conn_id) {
            online.remove(&id);
        }
    }
    drop(tx);
    let _ = timeout(Duration::from_secs(1), writer).await;
    info!(%addr, %id, "disconnected");
    result
}

async fn client_loop(
    state: &State,
    r: &mut OwnedReadHalf,
    tx: &mpsc::Sender<ServerMsg>,
    id: &str,
    noise_key: [u8; 32],
) -> Result<()> {
    let mut recent_connects: VecDeque<Instant> = VecDeque::new();
    loop {
        let msg: ClientMsg = timeout(CLIENT_IDLE_TIMEOUT, read_msg(r)).await??;
        match msg {
            ClientMsg::Heartbeat => tx.send(ServerMsg::HeartbeatAck).await?,
            ClientMsg::Register { .. } => bail!("duplicate Register"),
            ClientMsg::Connect { target_id } => {
                let now = Instant::now();
                while recent_connects
                    .front()
                    .is_some_and(|t| now.duration_since(*t) > CONNECT_RATE_WINDOW)
                {
                    recent_connects.pop_front();
                }
                if recent_connects.len() >= CONNECT_RATE_LIMIT {
                    let message = "Слишком много попыток подключения, подождите минуту".into();
                    tx.send(ServerMsg::ConnectFailed { target_id, message })
                        .await?;
                    continue;
                }
                recent_connects.push_back(now);
                match arrange_session(state, id, noise_key, &target_id) {
                    Ok(offer) => tx.send(ServerMsg::Offer(offer)).await?,
                    Err(message) => {
                        tx.send(ServerMsg::ConnectFailed { target_id, message })
                            .await?
                    }
                }
            }
        }
    }
}

/// Sends the host its offer and returns the controller's offer.
fn arrange_session(
    state: &State,
    my_id: &str,
    my_noise_key: [u8; 32],
    target_id: &str,
) -> std::result::Result<SessionOffer, String> {
    let target_id = target_id.trim().replace(' ', "");
    if target_id == my_id {
        return Err("Нельзя подключиться к самому себе".into());
    }
    let online = state.online.lock().unwrap();
    let Some(target) = online.get(&target_id) else {
        return Err("Устройство не в сети или ID не существует".into());
    };
    let ids = [my_id.to_string(), target_id.clone()];
    if state.limited(&ids) {
        if let Some(id) = state.busy_id(&ids) {
            info!(from = %my_id, to = %target_id, %id, "relay limit per ID reached");
            return Err(format!(
                "Превышено число одновременных сеансов через сервер для ID {id} \
                 (не больше {}). Закройте один из сеансов и повторите.",
                state.limits.per_id.unwrap_or(0)
            ));
        }
    }
    let mut token = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut token);
    state.tokens.lock().unwrap().insert(
        token,
        Ticket {
            expires: Instant::now() + TOKEN_TTL,
            ids,
        },
    );

    let to_host = SessionOffer {
        token,
        role: Role::Host,
        peer_id: my_id.to_string(),
        peer_noise_key: my_noise_key,
        peer_addrs: Vec::new(),
        relay_host: state.relay_public_host.clone(),
        relay_port: state.relay_port,
    };
    let to_controller = SessionOffer {
        token,
        role: Role::Controller,
        peer_id: target_id.clone(),
        peer_noise_key: target.noise_key,
        peer_addrs: target.addrs.clone(),
        relay_host: state.relay_public_host.clone(),
        relay_port: state.relay_port,
    };
    if target.tx.try_send(ServerMsg::Offer(to_host)).is_err() {
        return Err("Устройство не отвечает".into());
    }
    drop(online);
    info!(from = %my_id, to = %target_id, "session arranged");
    Ok(to_controller)
}

async fn handle_relay(state: Arc<State>, mut stream: TcpStream) -> Result<()> {
    stream.set_nodelay(true)?;
    let hello: PairHello = timeout(HANDSHAKE_TIMEOUT, read_msg(&mut stream)).await??;
    let token = hello.token;
    let valid = state
        .tokens
        .lock()
        .unwrap()
        .get(&token)
        .is_some_and(|t| t.expires > Instant::now());
    if !valid {
        bail!("unknown or expired relay token");
    }
    let partner = state.pending.lock().unwrap().remove(&token);
    let Some(mut first) = partner else {
        state.pending.lock().unwrap().insert(token, stream);
        let st = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(TOKEN_TTL).await;
            st.pending.lock().unwrap().remove(&token);
        });
        return Ok(());
    };
    let Some(ticket) = state.tokens.lock().unwrap().remove(&token) else {
        bail!("relay token already used");
    };
    let Ok(_permit) = state.relay_slots.clone().try_acquire_owned() else {
        bail!("relay session limit reached");
    };
    let limited = state.limited(&ticket.ids);
    let _counted = RelayedIds::acquire(&state, ticket.ids.clone(), limited).inspect_err(|e| {
        info!("{e}");
    })?;
    first.write_all(&[PAIRED_ACK]).await?;
    stream.write_all(&[PAIRED_ACK]).await?;
    let [a, b] = &ticket.ids;
    debug!(%a, %b, limited, "relay session started");
    let rate = if limited { state.limits.rate } else { None };
    let (ar, aw) = first.into_split();
    let (br, bw) = stream.into_split();
    let pipe = async {
        tokio::select! {
            r = copy_with_idle(ar, bw, rate) => { let _ = r; }
            r = copy_with_idle(br, aw, rate) => { let _ = r; }
        }
    };
    match state.limits.max_duration.filter(|_| limited) {
        Some(max) => {
            if timeout(max, pipe).await.is_err() {
                info!(%a, %b, "relay session closed: duration limit of {max:?}");
            }
        }
        None => pipe.await,
    }
    debug!(%a, %b, "relay session finished");
    Ok(())
}

async fn copy_with_idle(
    mut r: OwnedReadHalf,
    mut w: OwnedWriteHalf,
    rate: Option<u64>,
) -> std::io::Result<u64> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    let mut throttle = rate.map(|r| Throttle::new(r, Instant::now()));
    loop {
        let n = timeout(RELAY_IDLE_TIMEOUT, r.read(&mut buf))
            .await
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
        if n == 0 {
            let _ = w.shutdown().await;
            return Ok(total);
        }
        if let Some(t) = &mut throttle {
            let wait = t.take(n, Instant::now());
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
        w.write_all(&buf[..n]).await?;
        total += n as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn start(limits: RelayLimits) -> (Arc<State>, SocketAddr, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::bind(ServerConfig {
            rendezvous_addr: "127.0.0.1:0".parse().unwrap(),
            relay_addr: "127.0.0.1:0".parse().unwrap(),
            relay_public_host: None,
            db_path: dir.path().join("ids.redb"),
            max_relay_sessions: 10,
            limits,
        })
        .await
        .unwrap();
        let state = server.state.clone();
        let relay = server.relay_addr();
        tokio::spawn(server.run());
        (state, relay, dir)
    }

    fn ticket(state: &State, a: &str, b: &str) -> [u8; 16] {
        let mut token = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut token);
        state.tokens.lock().unwrap().insert(
            token,
            Ticket {
                expires: Instant::now() + TOKEN_TTL,
                ids: [a.into(), b.into()],
            },
        );
        token
    }

    /// Connects both sides of `token`; `None` when the relay refused the pair.
    async fn pair(relay: SocketAddr, token: [u8; 16]) -> Option<(TcpStream, TcpStream)> {
        let mut a = TcpStream::connect(relay).await.unwrap();
        write_msg(&mut a, &PairHello { token }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut b = TcpStream::connect(relay).await.unwrap();
        write_msg(&mut b, &PairHello { token }).await.unwrap();
        let mut ack = [0u8; 1];
        let got = timeout(Duration::from_secs(2), a.read(&mut ack))
            .await
            .unwrap();
        match got {
            Ok(1) if ack[0] == PAIRED_ACK => {
                b.read_exact(&mut ack).await.unwrap();
                Some((a, b))
            }
            _ => None,
        }
    }

    fn peer() -> (Peer, mpsc::Receiver<ServerMsg>) {
        let (tx, rx) = mpsc::channel(8);
        let peer = Peer {
            tx,
            noise_key: [0; 32],
            addrs: Vec::new(),
            conn_id: 1,
        };
        (peer, rx)
    }

    #[tokio::test]
    async fn relay_session_ends_after_max_duration() {
        let limits = RelayLimits {
            max_duration: Some(Duration::from_millis(300)),
            ..Default::default()
        };
        let (state, relay, _dir) = start(limits).await;
        let (mut a, mut b) = pair(relay, ticket(&state, "111", "222")).await.unwrap();
        a.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        b.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        // The relay closes both sockets once the time is up.
        let n = timeout(Duration::from_secs(3), b.read(&mut buf))
            .await
            .expect("session must be closed");
        assert!(matches!(n, Ok(0) | Err(_)));
    }

    #[tokio::test]
    async fn unlimited_ids_are_not_cut() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("unlimited.txt");
        std::fs::write(&file, "# ours\n111 222 333  # office\n\n").unwrap();
        let limits = RelayLimits {
            max_duration: Some(Duration::from_millis(200)),
            unlimited_file: Some(file),
            ..Default::default()
        };
        let (state, relay, _db) = start(limits).await;
        let (mut a, mut b) = pair(relay, ticket(&state, "111222333", "444"))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        a.write_all(b"pong").await.unwrap();
        let mut buf = [0u8; 4];
        timeout(Duration::from_secs(2), b.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"pong");
    }

    #[tokio::test]
    async fn sessions_per_id_are_limited() {
        let limits = RelayLimits {
            per_id: Some(2),
            ..Default::default()
        };
        let (state, relay, _dir) = start(limits).await;
        let first = pair(relay, ticket(&state, "111", "222")).await;
        let second = pair(relay, ticket(&state, "111", "333")).await;
        assert!(first.is_some() && second.is_some());
        // A third session of 111 is refused when arranged...
        let (host, _rx) = peer();
        state.online.lock().unwrap().insert("444".into(), host);
        let err = arrange_session(&state, "111", [0; 32], "444").unwrap_err();
        assert!(err.contains("111"), "{err}");
        // ...and by the relay itself.
        assert!(pair(relay, ticket(&state, "444", "111")).await.is_none());
        // Other IDs are not affected.
        assert!(arrange_session(&state, "555", [0; 32], "444").is_ok());
        // Closing a session frees a place.
        drop(first);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(arrange_session(&state, "111", [0; 32], "444").is_ok());
        // IDs from the exempt list are not counted against the limit.
        drop(second);
        state.unlimited.write().unwrap().insert("111".into());
        let _a = pair(relay, ticket(&state, "111", "222")).await.unwrap();
        let _b = pair(relay, ticket(&state, "111", "333")).await.unwrap();
        let _c = pair(relay, ticket(&state, "111", "666")).await.unwrap();
        assert!(arrange_session(&state, "111", [0; 32], "444").is_ok());
    }

    #[test]
    fn throttle_spreads_traffic() {
        let start = Instant::now();
        let mut t = Throttle::new(100_000, start);
        // The burst passes at once, the rest waits for the rate.
        assert_eq!(t.take(64 * 1024, start), Duration::ZERO);
        let wait = t.take(100_000, start);
        assert!((wait.as_secs_f64() - 1.0).abs() < 0.01, "{wait:?}");
        // After that wait the bucket is empty again but not in debt.
        let later = start + wait;
        assert!(t.take(1, later) > Duration::ZERO);
        let much_later = later + Duration::from_secs(10);
        assert_eq!(t.take(1000, much_later), Duration::ZERO);
    }

    #[test]
    fn reads_unlimited_list() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ids.txt");
        assert!(read_unlimited(&file).is_empty());
        std::fs::write(&file, "123-456-789\n # comment\n987 654 321 # home\n").unwrap();
        let ids = read_unlimited(&file);
        assert_eq!(ids.len(), 2);
        assert!(ids.contains("123456789") && ids.contains("987654321"));
    }
}
