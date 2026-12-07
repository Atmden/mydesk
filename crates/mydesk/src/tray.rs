//! `mydesk.exe tray`: notification area icon, started by the service for the logged-on
//! user. Shows the ID and the agent's state, opens the window (also when an incoming
//! connection waits for confirmation) and exits when the service stops or its exe is
//! replaced by an update (the service then starts the tray of the new version).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use mydesk_core::util::format_id;
use mydesk_win::tray::{MenuItem, TrayHandler};
use tracing::{info, warn};

use crate::agent_link::AgentLink;
use crate::ipc::GuiToAgent;

/// Title of the main window (see `gui::run`).
const MAIN_WINDOW_TITLE: &str = "MyDesk";
const CMD_OPEN: u32 = 1;
const CMD_COPY_ID: u32 = 2;
const CMD_DISCONNECT: u32 = 3;
/// Consecutive service checks (one per tick) that may fail before the tray exits.
const SERVICE_GRACE_TICKS: u32 = 5;

pub fn run() -> Result<()> {
    crate::logging::init_file(&std::env::temp_dir(), "mydesk-tray");
    let Some(_mutex) = mydesk_win::tray::claim_session()? else {
        info!("tray already running in this session");
        return Ok(());
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let agent = AgentLink::start(&rt, Arc::new(|| {}));
    let exe = std::env::current_exe()?;
    let tray = Tray {
        _rt: rt,
        agent,
        exe_stamp: file_stamp(&exe),
        exe,
        last_open: None,
        service_misses: 0,
    };
    info!("tray started");
    mydesk_win::tray::run(Box::new(tray))?;
    info!("tray stopped");
    Ok(())
}

/// Size, modification and creation time of a file: tells whether the exe at a path was
/// replaced (a copy keeps the modification time of its source, but is created anew).
type FileStamp = (u64, Option<SystemTime>, Option<SystemTime>);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok(), m.created().ok()))
}

struct Tray {
    _rt: tokio::runtime::Runtime,
    agent: AgentLink,
    exe: PathBuf,
    /// [`file_stamp`] of `exe` at start.
    exe_stamp: Option<FileStamp>,
    last_open: Option<Instant>,
    service_misses: u32,
}

impl Tray {
    fn id(&self) -> Option<String> {
        self.agent
            .connected()
            .then(|| self.agent.status().id)
            .flatten()
    }

    /// Brings the main window to the front or starts it.
    fn open_window(&mut self) {
        if mydesk_win::tray::focus_window(MAIN_WINDOW_TITLE) {
            return;
        }
        // The window needs a moment to appear; don't start it twice.
        if self
            .last_open
            .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
        {
            return;
        }
        self.last_open = Some(Instant::now());
        if let Err(e) = std::process::Command::new(&self.exe).spawn() {
            warn!("cannot start the window: {e}");
        }
    }
}

impl TrayHandler for Tray {
    fn tooltip(&mut self) -> String {
        if !self.agent.connected() {
            return "MyDesk — служба запускается…".into();
        }
        let s = self.agent.status();
        let mut tip = match &s.id {
            Some(id) => format!("MyDesk — ID {}", format_id(id)),
            None => "MyDesk".into(),
        };
        if !s.online {
            tip.push_str("\nнет связи с сервером");
        }
        if s.active_sessions > 0 {
            tip.push_str(&format!("\nПодключено: {}", s.active_sessions));
        }
        tip
    }

    fn menu(&mut self) -> Vec<MenuItem> {
        let id = self.id();
        let active = self.agent.status().active_sessions;
        let mut items = vec![
            MenuItem::Item {
                id: CMD_OPEN,
                text: "Открыть MyDesk".into(),
                enabled: true,
                default: true,
            },
            MenuItem::Item {
                id: CMD_COPY_ID,
                text: match &id {
                    Some(id) => format!("Скопировать ID {}", format_id(id)),
                    None => "Скопировать ID".into(),
                },
                enabled: id.is_some(),
                default: false,
            },
        ];
        if active > 0 {
            items.push(MenuItem::Separator);
            items.push(MenuItem::Item {
                id: CMD_DISCONNECT,
                text: format!("Отключить всех ({active})"),
                enabled: true,
                default: false,
            });
        }
        items
    }

    fn activate(&mut self) {
        self.open_window();
    }

    fn command(&mut self, id: u32) {
        match id {
            CMD_OPEN => self.open_window(),
            CMD_COPY_ID => {
                if let Some(id) = self.id() {
                    if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(id)) {
                        warn!("clipboard: {e}");
                    }
                }
            }
            CMD_DISCONNECT => self.agent.send(GuiToAgent::DisconnectAll),
            _ => {}
        }
    }

    fn tick(&mut self) -> bool {
        // An incoming connection waits for confirmation: show the window, it receives
        // the pending request from the agent.
        if !self.agent.take_approvals().is_empty() {
            self.open_window();
        }
        // Uninstalled or updated: this copy of the exe was deleted, or moved away and
        // another one copied in its place. The service starts the tray of the new exe.
        if !self.exe.exists() {
            info!("executable is gone, exiting");
            return false;
        }
        let stamp = file_stamp(&self.exe);
        if stamp.is_some() && stamp != self.exe_stamp {
            info!("executable was replaced, exiting");
            return false;
        }
        if self.agent.connected() || mydesk_win::service::is_running() {
            self.service_misses = 0;
        } else {
            self.service_misses += 1;
            if self.service_misses >= SERVICE_GRACE_TICKS {
                info!("service is not running, exiting");
                return false;
            }
        }
        true
    }
}
