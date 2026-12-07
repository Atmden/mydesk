//! `mydesk.exe agent`: started by the service as SYSTEM in the active console session.
//!
//! Hosts incoming sessions (including on the login screen and UAC prompts) and serves
//! the GUI over the `mydesk_agent` pipe: status, one-time password, approvals.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use mydesk_core::auth::{Approver, BoxFuture};
use mydesk_core::rendezvous::ServerStatus;
use mydesk_core::runtime::HostRuntime;
use mydesk_proto::framing::{read_msg, write_msg};
use mydesk_win::pipe::{create_server, SDDL_INTERACTIVE_USERS};
use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};

use crate::config::{config_mtime, data_dir, load_or_create_keys, Config};
use crate::host::{status_text, HostPasswords, LocalHost};
use crate::ipc::{AgentStatus, AgentToGui, GuiToAgent, AGENT_PIPE};

pub fn run() -> Result<()> {
    crate::logging::init_file(&data_dir().join("logs"), "agent");
    mydesk_win::set_dpi_aware();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = rt.block_on(agent_main());
    if let Err(e) = &result {
        warn!("agent stopped: {e:#}");
    }
    result
}

struct PendingRequest {
    reply: oneshot::Sender<bool>,
    peer_id: String,
    peer_name: String,
}

/// Forwards approval requests to connected GUIs and tray icons (the tray opens the
/// window, which then receives the still pending requests).
#[derive(Default)]
struct IpcApprover {
    clients: Mutex<Vec<mpsc::UnboundedSender<AgentToGui>>>,
    pending: Mutex<HashMap<u64, PendingRequest>>,
    next: AtomicU64,
    allowed: AtomicBool,
}

impl IpcApprover {
    fn reply(&self, req: u64, accept: bool) {
        if let Some(p) = self.pending.lock().unwrap().remove(&req) {
            let _ = p.reply.send(accept);
        }
    }

    /// Registers a newly connected client and sends it the requests still waiting.
    /// A request may arrive twice (here and from `approve`); clients ignore repeats.
    fn add_client(&self, client: mpsc::UnboundedSender<AgentToGui>) {
        let mut pending = self.pending.lock().unwrap();
        // Requests whose session gave up waiting.
        pending.retain(|_, p| !p.reply.is_closed());
        for (&req, p) in pending.iter() {
            let _ = client.send(AgentToGui::ApprovalRequest {
                req,
                peer_id: p.peer_id.clone(),
                peer_name: p.peer_name.clone(),
            });
        }
        self.clients.lock().unwrap().push(client);
    }
}

impl Approver for IpcApprover {
    fn available(&self) -> bool {
        if !self.allowed.load(Ordering::Relaxed) {
            return false;
        }
        let mut clients = self.clients.lock().unwrap();
        clients.retain(|c| !c.is_closed());
        !clients.is_empty()
    }

    fn approve(&self, peer_id: String, peer_name: String) -> BoxFuture<bool> {
        let req = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(
            req,
            PendingRequest {
                reply: tx,
                peer_id: peer_id.clone(),
                peer_name: peer_name.clone(),
            },
        );
        for c in self.clients.lock().unwrap().iter() {
            let _ = c.send(AgentToGui::ApprovalRequest {
                req,
                peer_id: peer_id.clone(),
                peer_name: peer_name.clone(),
            });
        }
        Box::pin(async move { rx.await.unwrap_or(false) })
    }
}

struct Shared {
    approver: Arc<IpcApprover>,
    passwords: Arc<HostPasswords>,
    runtime: Mutex<HostRuntime>,
    reload: mpsc::UnboundedSender<()>,
}

impl Shared {
    fn status(&self) -> AgentStatus {
        let rt = self.runtime.lock().unwrap().clone();
        let status = rt.rendezvous.status();
        AgentStatus {
            id: rt.rendezvous.my_id(),
            online: matches!(status, ServerStatus::Online { .. }),
            server_status: status_text(&status),
            one_time_password: self.passwords.one_time(),
            active_sessions: rt.active_sessions(),
        }
    }
}

async fn agent_main() -> Result<()> {
    // Creating the first pipe instance doubles as a single-instance check.
    let first_pipe =
        create_server(AGENT_PIPE, SDDL_INTERACTIVE_USERS, true).context("agent already running")?;
    let keys = Arc::new(load_or_create_keys()?);
    let platform = mydesk_win::platform().context("platform unavailable")?;
    let mut config = Config::load();
    let approver = Arc::new(IpcApprover::default());
    approver
        .allowed
        .store(config.allow_interactive, Ordering::Relaxed);
    let passwords = Arc::new(HostPasswords::new(&config));
    let start_host = |config: Config| {
        let (keys, platform, approver, passwords) = (
            keys.clone(),
            platform.clone(),
            approver.clone() as Arc<dyn Approver>,
            passwords.clone(),
        );
        async move { LocalHost::start(&config, keys, platform, approver, passwords).await }
    };
    let mut host = start_host(config.clone()).await?;
    info!(server = %config.server(), "agent started");

    let (reload_tx, mut reload_rx) = mpsc::unbounded_channel();
    let shared = Arc::new(Shared {
        approver: approver.clone(),
        passwords: passwords.clone(),
        runtime: Mutex::new(host.runtime.clone()),
        reload: reload_tx,
    });
    tokio::spawn(pipe_server(first_pipe, shared.clone()));

    let mut mtime = config_mtime();
    let mut tick = tokio::time::interval(Duration::from_secs(3));
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            r = reload_rx.recv() => if r.is_none() { break },
        }
        let new_mtime = config_mtime();
        if new_mtime == mtime {
            continue;
        }
        mtime = new_mtime;
        let new = Config::load();
        if new == config {
            continue;
        }
        info!("configuration changed");
        passwords.update(&new);
        approver
            .allowed
            .store(new.allow_interactive, Ordering::Relaxed);
        if new.server() != config.server() || new.direct_port != config.direct_port {
            drop(host);
            host = start_host(new.clone()).await?;
            *shared.runtime.lock().unwrap() = host.runtime.clone();
        }
        config = new;
    }
    Ok(())
}

async fn pipe_server(first: tokio::net::windows::named_pipe::NamedPipeServer, shared: Arc<Shared>) {
    let mut server = first;
    loop {
        if server.connect().await.is_ok() {
            tokio::spawn(serve_gui(server, shared.clone()));
        }
        server = loop {
            match create_server(AGENT_PIPE, SDDL_INTERACTIVE_USERS, false) {
                Ok(s) => break s,
                Err(e) => {
                    warn!("cannot create agent pipe: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        };
    }
}

async fn serve_gui(pipe: tokio::net::windows::named_pipe::NamedPipeServer, shared: Arc<Shared>) {
    let (mut r, mut w) = tokio::io::split(pipe);
    let (tx, mut rx) = mpsc::unbounded_channel::<AgentToGui>();
    shared.approver.add_client(tx);
    let writer_shared = shared.clone();
    let writer = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            let msg = tokio::select! {
                m = rx.recv() => match m { Some(m) => m, None => break },
                _ = tick.tick() => AgentToGui::Status(writer_shared.status()),
            };
            if write_msg(&mut w, &msg).await.is_err() {
                break;
            }
        }
    });
    while let Ok(msg) = read_msg::<_, GuiToAgent>(&mut r).await {
        match msg {
            GuiToAgent::RefreshPassword => shared.passwords.regenerate(),
            GuiToAgent::Approval { req, accept } => shared.approver.reply(req, accept),
            GuiToAgent::DisconnectAll => shared.runtime.lock().unwrap().disconnect_all(),
            GuiToAgent::ReloadConfig => {
                let _ = shared.reload.send(());
            }
        }
    }
    writer.abort();
}
