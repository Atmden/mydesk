//! Controller side of a session.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Result};
use mydesk_proto::crypto::{handshake, DeviceKeys, SecureReceiver, SecureSender};
use mydesk_proto::messages::{DisplayInfo, FileEntry, KeyEvent, MouseEvent, SessionMsg};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tracing::{debug, info, warn};

use crate::auth::authenticate_controller;
use crate::codec::FrameBuffer;
use crate::files::{FileTransfers, TransferProgress};
use crate::host::spawn_reader;
use crate::rendezvous::RendezvousHandle;
use crate::transport::establish_controller;
use crate::util::{now_ms, path_separator};

const PING_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq)]
pub struct HostInfo {
    pub hostname: String,
    pub os: String,
    pub displays: Vec<DisplayInfo>,
    pub current_display: u32,
}

impl HostInfo {
    pub fn path_separator(&self) -> char {
        path_separator(&self.os)
    }
}

#[derive(Debug)]
pub enum ControllerCommand {
    Mouse(MouseEvent),
    Key(KeyEvent),
    CtrlAltDel,
    SelectDisplay(u32),
    Clipboard(String),
    ListRemote {
        req: u32,
        path: String,
    },
    Upload {
        id: u32,
        local: PathBuf,
        remote_dir: String,
    },
    Download {
        id: u32,
        remote: String,
        local_dir: PathBuf,
    },
    Close,
}

#[derive(Debug, Clone)]
pub enum ControllerEvent {
    HostInfo(HostInfo),
    Clipboard(String),
    RemoteList {
        req: u32,
        path: String,
        entries: Vec<FileEntry>,
        error: Option<String>,
    },
    Transfer(TransferProgress),
    Closed(String),
}

/// An authenticated, not yet running controller session.
pub struct ControllerSession {
    tx: SecureSender,
    rx: SecureReceiver,
    pub peer_id: String,
    pub host_name: String,
    pub info: HostInfo,
}

/// Arranges a session through the rendezvous server, connects and authenticates.
pub async fn connect(
    rendezvous: &RendezvousHandle,
    keys: &DeviceKeys,
    target_id: &str,
    my_name: &str,
    password: Option<&str>,
) -> Result<ControllerSession> {
    let my_id = rendezvous.my_id().unwrap_or_default();
    let offer = rendezvous.request_session(target_id).await?;
    let stream = establish_controller(&offer, rendezvous.server_host()).await?;
    let chan = handshake(stream, true, keys, Some(&offer.peer_noise_key)).await?;
    let (mut tx, mut rx) = (chan.sender, chan.receiver);
    let host_name = authenticate_controller(
        &mut tx,
        &mut rx,
        &chan.handshake_hash,
        &my_id,
        my_name,
        password,
    )
    .await?;
    let info = match timeout(Duration::from_secs(15), rx.recv()).await {
        Ok(Ok(SessionMsg::HostInfo {
            hostname,
            os,
            displays,
            current_display,
        })) => HostInfo {
            hostname,
            os,
            displays,
            current_display,
        },
        Ok(Ok(SessionMsg::Close { reason })) => bail!(reason),
        Ok(Ok(other)) => bail!("unexpected message {other:?}"),
        Ok(Err(e)) => return Err(e),
        Err(_) => bail!("удалённый компьютер не прислал описание экрана"),
    };
    info!(peer = %offer.peer_id, "controller session established");
    Ok(ControllerSession {
        tx,
        rx,
        peer_id: offer.peer_id,
        host_name,
        info,
    })
}

/// Handle used by the UI to drive a running session.
pub struct ControllerHandle {
    commands: mpsc::UnboundedSender<ControllerCommand>,
    pub events: mpsc::UnboundedReceiver<ControllerEvent>,
    pub frame: Arc<Mutex<FrameBuffer>>,
    next_id: AtomicU32,
}

impl ControllerHandle {
    pub fn send(&self, cmd: ControllerCommand) {
        let _ = self.commands.send(cmd);
    }

    /// Allocates an ID for a file transfer or listing request.
    pub fn next_id(&self) -> u32 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn is_closed(&self) -> bool {
        self.commands.is_closed()
    }
}

impl Drop for ControllerHandle {
    fn drop(&mut self) {
        let _ = self.commands.send(ControllerCommand::Close);
    }
}

impl ControllerSession {
    /// Starts the session loop. `notify` is called whenever new data is available
    /// (typically requests a UI repaint).
    pub fn spawn(self, notify: Arc<dyn Fn() + Send + Sync>) -> ControllerHandle {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let frame = Arc::new(Mutex::new(FrameBuffer::default()));
        let _ = ev_tx.send(ControllerEvent::HostInfo(self.info.clone()));
        tokio::spawn(run_controller(
            self.tx,
            self.rx,
            cmd_rx,
            ev_tx,
            frame.clone(),
            notify,
        ));
        ControllerHandle {
            commands: cmd_tx,
            events: ev_rx,
            frame,
            next_id: AtomicU32::new(1),
        }
    }
}

async fn run_controller(
    mut tx: SecureSender,
    rx: SecureReceiver,
    mut commands: mpsc::UnboundedReceiver<ControllerCommand>,
    events: mpsc::UnboundedSender<ControllerEvent>,
    frame: Arc<Mutex<FrameBuffer>>,
    notify: Arc<dyn Fn() + Send + Sync>,
) {
    let mut incoming = spawn_reader(rx);
    let mut files = FileTransfers::new(false);
    let mut ping = tokio::time::interval(PING_INTERVAL);
    let emit = |e: ControllerEvent| {
        let _ = events.send(e);
        notify();
    };

    let result: Result<String> = async {
        loop {
            tokio::select! {
                biased;
                msg = incoming.recv() => {
                    let Some(msg) = msg else { return Ok("Соединение потеряно".to_string()) };
                    match msg {
                        SessionMsg::VideoFrame(f) => {
                            let seq = f.seq;
                            let applied = tokio::task::block_in_place(|| frame.lock().unwrap().apply(&f));
                            if let Err(e) = applied {
                                warn!("bad video frame: {e:#}");
                            }
                            tx.send(&SessionMsg::FrameAck { seq }).await?;
                            notify();
                        }
                        SessionMsg::HostInfo { hostname, os, displays, current_display } => {
                            emit(ControllerEvent::HostInfo(HostInfo { hostname, os, displays, current_display }));
                        }
                        SessionMsg::Clipboard { text } => emit(ControllerEvent::Clipboard(text)),
                        SessionMsg::FileListResponse { req, path, entries, error } => {
                            emit(ControllerEvent::RemoteList { req, path, entries, error });
                        }
                        SessionMsg::Pong { ts } => debug!(rtt_ms = now_ms().saturating_sub(ts), "pong"),
                        SessionMsg::Close { reason } => return Ok(reason),
                        other => {
                            for reply in files.handle(&other) {
                                tx.send(&reply).await?;
                            }
                        }
                    }
                }
                cmd = commands.recv() => {
                    let Some(cmd) = cmd else {
                        let _ = tx.send(&SessionMsg::Close { reason: "Управляющая сторона отключилась".into() }).await;
                        return Ok("Сеанс завершён".to_string());
                    };
                    let msg = match cmd {
                        ControllerCommand::Mouse(e) => SessionMsg::Mouse(e),
                        ControllerCommand::Key(e) => SessionMsg::Key(e),
                        ControllerCommand::CtrlAltDel => SessionMsg::CtrlAltDel,
                        ControllerCommand::SelectDisplay(index) => SessionMsg::SelectDisplay { index },
                        ControllerCommand::Clipboard(text) => SessionMsg::Clipboard { text },
                        ControllerCommand::ListRemote { req, path } => SessionMsg::FileListRequest { req, path },
                        ControllerCommand::Upload { id, local, remote_dir } => {
                            match files.start_send(id, &local, &remote_dir) {
                                Ok(m) => m,
                                Err(e) => {
                                    emit(ControllerEvent::Transfer(TransferProgress {
                                        id,
                                        name: local.display().to_string(),
                                        outgoing: true,
                                        total: 0,
                                        done: 0,
                                        state: crate::files::TransferState::Failed(format!("{e:#}")),
                                    }));
                                    continue;
                                }
                            }
                        }
                        ControllerCommand::Download { id, remote, local_dir } => {
                            let name = remote
                                .rsplit(['\\', '/'])
                                .next()
                                .unwrap_or(&remote)
                                .to_string();
                            files.expect_download(id, local_dir, name);
                            SessionMsg::FileDownloadRequest { id, path: remote }
                        }
                        ControllerCommand::Close => {
                            let _ = tx.send(&SessionMsg::Close { reason: "Управляющая сторона завершила сеанс".into() }).await;
                            return Ok("Сеанс завершён".to_string());
                        }
                    };
                    tx.send(&msg).await?;
                }
                _ = ping.tick() => tx.send(&SessionMsg::Ping { ts: now_ms() }).await?,
                _ = std::future::ready(()), if files.has_pending() => {
                    if let Some(m) = files.next_message() {
                        tx.send(&m).await?;
                    }
                }
            }
            for p in files.take_events() {
                emit(ControllerEvent::Transfer(p));
            }
        }
    }
    .await;

    files.abort_all();
    for p in files.take_events() {
        emit(ControllerEvent::Transfer(p));
    }
    let reason = match result {
        Ok(r) => r,
        Err(e) => format!("Соединение прервано: {e:#}"),
    };
    info!("controller session ended: {reason}");
    emit(ControllerEvent::Closed(reason));
    // Dropping `commands` marks the handle as closed.
}
