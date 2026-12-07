//! Client side of the GUI/tray <-> service agent pipe. When the agent is reachable,
//! hosting is done by the agent and the GUI only shows its status and approval requests.

use std::sync::{Arc, Mutex};

use crate::ipc::{AgentStatus, GuiToAgent};

/// Called when the link state changes (e.g. to repaint the window).
pub type Notify = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct LinkState {
    connected: bool,
    status: AgentStatus,
    approvals: Vec<(u64, String, String)>,
    tx: Option<tokio::sync::mpsc::UnboundedSender<GuiToAgent>>,
}

pub struct AgentLink {
    state: Arc<Mutex<LinkState>>,
}

impl AgentLink {
    pub fn connected(&self) -> bool {
        self.state.lock().unwrap().connected
    }

    pub fn status(&self) -> AgentStatus {
        self.state.lock().unwrap().status.clone()
    }

    pub fn take_approvals(&self) -> Vec<(u64, String, String)> {
        std::mem::take(&mut self.state.lock().unwrap().approvals)
    }

    pub fn send(&self, msg: GuiToAgent) {
        if let Some(tx) = &self.state.lock().unwrap().tx {
            let _ = tx.send(msg);
        }
    }
}

#[cfg(windows)]
impl AgentLink {
    pub fn start(rt: &tokio::runtime::Runtime, notify: Notify) -> Self {
        use std::time::Duration;

        use mydesk_proto::framing::{read_msg, write_msg};
        use tokio::net::windows::named_pipe::ClientOptions;

        use crate::ipc::{AgentToGui, AGENT_PIPE};

        let state = Arc::new(Mutex::new(LinkState::default()));
        let st = state.clone();
        rt.spawn(async move {
            loop {
                let Ok(client) = ClientOptions::new().open(AGENT_PIPE) else {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                };
                let (mut r, mut w) = tokio::io::split(client);
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<GuiToAgent>();
                {
                    let mut s = st.lock().unwrap();
                    s.connected = true;
                    s.tx = Some(tx);
                }
                notify();
                let writer = tokio::spawn(async move {
                    while let Some(m) = rx.recv().await {
                        if write_msg(&mut w, &m).await.is_err() {
                            break;
                        }
                    }
                });
                while let Ok(msg) = read_msg::<_, AgentToGui>(&mut r).await {
                    let mut s = st.lock().unwrap();
                    match msg {
                        AgentToGui::Status(status) => s.status = status,
                        AgentToGui::ApprovalRequest {
                            req,
                            peer_id,
                            peer_name,
                        } => s.approvals.push((req, peer_id, peer_name)),
                    }
                    drop(s);
                    notify();
                }
                writer.abort();
                {
                    let mut s = st.lock().unwrap();
                    s.connected = false;
                    s.tx = None;
                }
                notify();
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        Self { state }
    }
}

#[cfg(not(windows))]
impl AgentLink {
    pub fn start(_rt: &tokio::runtime::Runtime, _notify: Notify) -> Self {
        Self {
            state: Arc::default(),
        }
    }
}
