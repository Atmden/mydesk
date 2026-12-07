//! The MyDesk window: own ID and password, connecting to a partner, incoming approval
//! dialogs, settings, and the remote session view.

mod chrome;
mod files;
mod icon;
mod keymap;
mod session;
mod theme;

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use eframe::egui;
use egui::Color32;
use mydesk_core::auth::{Approver, BoxFuture, APPROVAL_TIMEOUT};
use mydesk_core::controller::{self, ControllerHandle};
use mydesk_core::platform::Platform;
use mydesk_core::rendezvous::{self, RendezvousConfig, RendezvousHandle, ServerStatus};
use mydesk_core::runtime::HostEvent;
use mydesk_core::util::{format_id, hostname, normalize_id};
use mydesk_proto::crypto::DeviceKeys;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::agent_link::AgentLink;
use crate::config::{config_path, load_or_create_keys, whitelist_add, Config, DEFAULT_SERVER};
use crate::history::{ago, History};
use crate::host::{status_text, HostPasswords, LocalHost};
use crate::ipc::GuiToAgent;
use crate::prefs::Prefs;
use crate::update::{self, Updater};
use session::{tabs_viewport, SessionView};
use theme::{caption, card, muted, title};

/// `updated`: started by the previous version after an update.
pub fn run(updated: bool) -> Result<()> {
    crate::logging::init_file(&std::env::temp_dir(), "mydesk-gui");
    // One window per Windows session: starting MyDesk again shows the open window.
    let Some(_instance) = acquire_instance(updated) else {
        #[cfg(windows)]
        mydesk_win::tray::focus_window("MyDesk");
        tracing::info!("already running, showing the open window");
        return Ok(());
    };
    // Set once the app is created: later errors are not about the renderer.
    let started = std::cell::Cell::new(false);
    let mut attempts = renderers().into_iter().peekable();
    while let Some((renderer, system_frame)) = attempts.next() {
        chrome::set_system_frame(system_frame);
        let options = eframe::NativeOptions {
            // The title is how the tray icon finds this window.
            viewport: chrome::builder("MyDesk", [880.0, 560.0]).with_min_inner_size([440.0, 400.0]),
            renderer,
            #[cfg(windows)]
            wgpu_options: eframe::egui_wgpu::WgpuConfiguration {
                supported_backends: wgpu::Backends::DX12,
                ..Default::default()
            },
            ..Default::default()
        };
        let result = eframe::run_native(
            "MyDesk",
            options,
            Box::new(|cc| {
                started.set(true);
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()?;
                Ok(Box::new(App::new(cc, rt, updated)?))
            }),
        );
        match result {
            Ok(()) => return Ok(()),
            Err(e) if !started.get() && attempts.peek().is_some() => {
                tracing::warn!("cannot start with {renderer:?}: {e}, trying the next renderer");
            }
            Err(e) => return Err(anyhow!("{e}")),
        }
    }
    Ok(())
}

/// Takes the one-window-per-session lock. After an update the previous version may still
/// be closing, so wait for it a little.
fn acquire_instance(updated: bool) -> Option<mydesk_win::NamedMutex> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(lock) = mydesk_win::NamedMutex::acquire(GUI_MUTEX) {
            update::cleanup();
            return Some(lock);
        }
        if !updated || Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Renderers to try in turn, with whether the standard window frame is used (see
/// `chrome`).
fn renderers() -> Vec<(eframe::Renderer, bool)> {
    let forced = chrome::frame_override();
    #[cfg(windows)]
    {
        vec![
            (eframe::Renderer::Wgpu, forced.unwrap_or(false)),
            (eframe::Renderer::Glow, true),
        ]
    }
    #[cfg(not(windows))]
    {
        vec![(eframe::Renderer::Glow, forced.unwrap_or(true))]
    }
}

const GUI_MUTEX: &str = "Local\\MyDeskGui";
/// Held by the window that hosts sessions itself; two hosts with the same device key
/// would push each other off the server.
const HOST_MUTEX: &str = "Global\\MyDeskLocalHost";

enum UiEvent {
    Approval {
        peer_id: String,
        peer_name: String,
        reply: oneshot::Sender<bool>,
    },
    Connected {
        handle: Box<ControllerHandle>,
        peer_id: String,
        /// Password to remember for this partner.
        remember: Option<String>,
    },
    ConnectFailed(String),
}

/// Approver used when the GUI hosts sessions itself (no service).
struct GuiApprover {
    tx: mpsc::UnboundedSender<UiEvent>,
    ctx: egui::Context,
    allowed: bool,
}

impl Approver for GuiApprover {
    fn available(&self) -> bool {
        self.allowed
    }

    fn approve(&self, peer_id: String, peer_name: String) -> BoxFuture<bool> {
        let (reply, rx) = oneshot::channel();
        let _ = self.tx.send(UiEvent::Approval {
            peer_id,
            peer_name,
            reply,
        });
        self.ctx.request_repaint();
        Box::pin(async move { rx.await.unwrap_or(false) })
    }
}

enum Mode {
    /// No hosting possible on this OS: outgoing connections only.
    ControllerOnly,
    /// This process hosts sessions.
    Local {
        host: LocalHost,
        passwords: Arc<HostPasswords>,
        events: broadcast::Receiver<HostEvent>,
        /// Released after the host has stopped (fields drop in order).
        _lock: mydesk_win::NamedMutex,
    },
    /// The service agent hosts sessions; the GUI talks to it over a pipe.
    Agent,
}

enum ApprovalReply {
    Local(oneshot::Sender<bool>),
    Agent(u64),
}

struct PendingApproval {
    uid: u64,
    peer_id: String,
    peer_name: String,
    created: Instant,
    reply: Option<ApprovalReply>,
}

struct Settings {
    server: String,
    direct_port: String,
    password: String,
    password_repeat: String,
    clear_password: bool,
    allow_interactive: bool,
    whitelist: Vec<String>,
    whitelist_new: String,
    error: Option<String>,
    permission_problem: bool,
    #[cfg_attr(not(windows), allow(dead_code))]
    service_installed: bool,
    /// New sessions open as tabs (`false`: in separate windows).
    session_tabs: bool,
}

struct App {
    rt: tokio::runtime::Runtime,
    ctx: egui::Context,
    config: Config,
    keys: Arc<DeviceKeys>,
    platform: Option<Arc<dyn Platform>>,
    ui_tx: mpsc::UnboundedSender<UiEvent>,
    ui_rx: mpsc::UnboundedReceiver<UiEvent>,
    agent: AgentLink,
    mode: Mode,
    /// Outgoing-only registration used when this process does not host.
    controller_rv: Option<(RendezvousHandle, CancellationToken)>,
    partner_id: String,
    partner_password: String,
    remember_password: bool,
    /// History entry being renamed: ID and the edited name.
    renaming: Option<(String, String)>,
    /// Move the keyboard focus into the rename field (once).
    focus_rename: bool,
    logo: egui::TextureHandle,
    /// The window size was checked against the monitor.
    fitted: bool,
    /// When the window corners were last applied (`mydesk_win::style_windows`).
    styled_windows: Option<Instant>,
    /// When starting to host in this process last failed.
    local_failed: Option<Instant>,
    /// Connection attempts in progress.
    connecting: usize,
    error: Option<String>,
    notices: Vec<(Instant, String)>,
    approvals: Vec<PendingApproval>,
    sessions: Vec<SessionView>,
    /// Session shown in the tabs window (`uid`).
    active_tab: Option<u64>,
    history: History,
    prefs: Prefs,
    /// Unique IDs for session and approval windows.
    next_uid: u64,
    settings: Option<Settings>,
    /// Visible results of the small buttons (copy, new password).
    feedback: Feedback,
    updater: Updater,
}

/// Feedback of the copy and new-password buttons: a check mark on the button, a toast
/// at the bottom of the window, the new password highlighted.
#[derive(Default)]
struct Feedback {
    copied_id: Option<Instant>,
    copied_password: Option<Instant>,
    /// New password requested: when, and the password at that moment.
    refreshing: Option<(Instant, String)>,
    refreshed: Option<Instant>,
    /// Last shown one-time password and when it changed.
    password: Option<(String, Instant)>,
    /// Message, whether it reports a success, when it appeared.
    toast: Option<(String, bool, Instant)>,
}

/// Longest wait for a new password from the service before the button stops spinning.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(3);
const TOAST_SECS: f32 = 2.2;

impl Feedback {
    fn state(done: Option<Instant>) -> theme::ToolState {
        match done {
            Some(t) => theme::ToolState::Done(t.elapsed().as_secs_f32()),
            None => theme::ToolState::Idle,
        }
    }

    fn toast(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), true, Instant::now()));
    }

    fn warn(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), false, Instant::now()));
    }

    /// Tracks the shown password: a change ends a pending refresh.
    fn password_shown(&mut self, otp: &str) {
        let changed = self.password.as_ref().is_some_and(|(p, _)| p != otp);
        if changed || self.password.is_none() {
            let now = Instant::now();
            // The first password shown is not a change.
            let since = if changed {
                now
            } else {
                now.checked_sub(Duration::from_secs(10)).unwrap_or(now)
            };
            self.password = Some((otp.to_string(), since));
        }
        if let Some((started, old)) = &self.refreshing {
            if old != otp {
                self.refreshing = None;
                self.refreshed = Some(Instant::now());
                self.toast("Создан новый одноразовый пароль");
            } else if started.elapsed() > REFRESH_TIMEOUT {
                self.refreshing = None;
                self.warn("Пароль не изменился: служба не ответила");
            }
        }
    }

    fn refresh_state(&self) -> theme::ToolState {
        match &self.refreshing {
            Some((t, _)) => theme::ToolState::Busy(t.elapsed().as_secs_f32()),
            None => Self::state(self.refreshed),
        }
    }

    /// Colour of the password text: accent right after it changed, fading back.
    fn password_color(&self) -> Color32 {
        let t = self
            .password
            .as_ref()
            .map_or(f32::MAX, |(_, t)| t.elapsed().as_secs_f32());
        let k = (1.0 - t / 1.6).clamp(0.0, 1.0);
        lerp_color(theme::TEXT, theme::GREEN, k)
    }

    /// Draws the toast over the bottom of the window.
    fn show_toast(&mut self, ctx: &egui::Context) {
        let Some((text, ok, at)) = &self.toast else {
            return;
        };
        let t = at.elapsed().as_secs_f32();
        if t > TOAST_SECS {
            self.toast = None;
            return;
        }
        let color = if *ok { theme::GREEN } else { theme::AMBER };
        let alpha = ((TOAST_SECS - t) / 0.35).min(t / 0.12).clamp(0.0, 1.0);
        egui::Area::new(egui::Id::new("toast"))
            .order(egui::Order::Tooltip)
            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -22.0))
            .interactable(false)
            .show(ctx, |ui| {
                ui.set_opacity(alpha);
                egui::Frame::none()
                    .fill(Color32::from_rgb(0x1c, 0x29, 0x44))
                    .stroke(theme::stroke(1.0, color.gamma_multiply(0.6)))
                    .rounding(egui::Rounding::same(10.0))
                    .shadow(egui::epaint::Shadow {
                        offset: egui::vec2(0.0, 4.0),
                        blur: 16.0,
                        spread: 0.0,
                        color: Color32::from_black_alpha(140),
                    })
                    .inner_margin(egui::Margin::symmetric(14.0, 8.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (rect, _) = ui
                                .allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                            if *ok {
                                theme::paint_icon(
                                    ui.painter(),
                                    theme::Icon::Check,
                                    rect.center(),
                                    6.5,
                                    0.0,
                                    color,
                                );
                            } else {
                                ui.painter().circle_filled(rect.center(), 4.0, color);
                            }
                            ui.label(egui::RichText::new(text).color(theme::TEXT));
                        });
                    });
            });
        ctx.request_repaint();
    }
}

fn lerp_color(a: Color32, b: Color32, k: f32) -> Color32 {
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * k).round() as u8;
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

impl App {
    fn new(
        cc: &eframe::CreationContext<'_>,
        rt: tokio::runtime::Runtime,
        updated: bool,
    ) -> Result<Self> {
        let ctx = cc.egui_ctx.clone();
        // Ctrl +/-/0 must reach the remote computer instead of zooming our UI.
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
        theme::install(&ctx);
        let logo = {
            let icon = icon::app_icon();
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [icon.width as usize, icon.height as usize],
                &icon.rgba,
            );
            ctx.load_texture("logo", img, egui::TextureOptions::LINEAR)
        };
        let keys = Arc::new(load_or_create_keys()?);
        let repaint = ctx.clone();
        let agent = AgentLink::start(&rt, Arc::new(move || repaint.request_repaint()));
        let repaint = ctx.clone();
        let updater = Updater::new(Arc::new(move || repaint.request_repaint()));
        // Give an installed agent a moment to answer before deciding who hosts.
        let platform = mydesk_win::platform();
        if platform.is_some() {
            let deadline = Instant::now() + Duration::from_millis(600);
            while !agent.connected() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let (ui_tx, ui_rx) = mpsc::unbounded_channel();
        let mut app = Self {
            rt,
            ctx,
            config: Config::load(),
            keys,
            platform,
            ui_tx,
            ui_rx,
            agent,
            mode: Mode::ControllerOnly,
            controller_rv: None,
            partner_id: String::new(),
            partner_password: String::new(),
            remember_password: false,
            renaming: None,
            focus_rename: false,
            logo,
            fitted: false,
            styled_windows: None,
            local_failed: None,
            connecting: 0,
            error: None,
            notices: Vec::new(),
            approvals: Vec::new(),
            sessions: Vec::new(),
            active_tab: None,
            history: History::load(),
            prefs: Prefs::load(),
            next_uid: 1,
            settings: None,
            feedback: Feedback::default(),
            updater,
        };
        if updated {
            app.feedback.toast(format!(
                "MyDesk обновлён до версии {}",
                update::CURRENT_VERSION
            ));
        }
        app.select_mode(true);
        Ok(app)
    }

    /// Chooses who hosts: the service agent if reachable, otherwise this process.
    fn select_mode(&mut self, force: bool) {
        let agent = self.agent.connected();
        let wanted_local = self.platform.is_some() && !agent;
        let is_local = matches!(self.mode, Mode::Local { .. });
        let is_agent = matches!(self.mode, Mode::Agent);
        if !force && wanted_local == is_local && (agent == is_agent || self.platform.is_none()) {
            return;
        }
        // Hosting failed recently (e.g. another window hosts): don't retry every frame.
        if !force
            && wanted_local
            && !agent
            && self
                .local_failed
                .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
        {
            return;
        }
        // Stop the previous hosting before starting a new one.
        self.mode = Mode::ControllerOnly;
        if let Some((_, cancel)) = self.controller_rv.take() {
            cancel.cancel();
        }
        if wanted_local {
            match self.start_local() {
                Ok(mode) => {
                    self.local_failed = None;
                    self.mode = mode;
                    return;
                }
                Err(e) => {
                    self.local_failed = Some(Instant::now());
                    self.error = Some(format!("Не удалось запустить приём подключений: {e:#}"))
                }
            }
        }
        if agent {
            self.mode = Mode::Agent;
        }
        let cancel = CancellationToken::new();
        let _guard = self.rt.enter();
        let (rv, _offers) = rendezvous::spawn(
            RendezvousConfig {
                server: self.config.server().to_string(),
                keys: self.keys.clone(),
                controller_only: true,
                direct_port: None,
            },
            cancel.clone(),
        );
        self.controller_rv = Some((rv, cancel));
    }

    fn start_local(&self) -> Result<Mode> {
        let platform = self
            .platform
            .clone()
            .ok_or_else(|| anyhow!("no platform"))?;
        let lock = mydesk_win::NamedMutex::acquire(HOST_MUTEX).ok_or_else(|| {
            anyhow!("подключения уже принимает окно MyDesk другого пользователя этого компьютера")
        })?;
        let passwords = Arc::new(HostPasswords::new(&self.config));
        let approver = Arc::new(GuiApprover {
            tx: self.ui_tx.clone(),
            ctx: self.ctx.clone(),
            allowed: self.config.allow_interactive,
        });
        let host = self.rt.block_on(LocalHost::start(
            &self.config,
            self.keys.clone(),
            platform,
            approver,
            passwords.clone(),
        ))?;
        let events = host.runtime.subscribe();
        Ok(Mode::Local {
            host,
            passwords,
            events,
            _lock: lock,
        })
    }

    fn rendezvous(&self) -> Option<RendezvousHandle> {
        match &self.mode {
            Mode::Local { host, .. } => Some(host.runtime.rendezvous.clone()),
            _ => self.controller_rv.as_ref().map(|(rv, _)| rv.clone()),
        }
    }

    fn uid(&mut self) -> u64 {
        self.next_uid += 1;
        self.next_uid
    }

    fn process_events(&mut self) {
        while let Ok(ev) = self.ui_rx.try_recv() {
            match ev {
                UiEvent::Approval {
                    peer_id,
                    peer_name,
                    reply,
                } => {
                    let uid = self.uid();
                    self.approvals.push(PendingApproval {
                        uid,
                        peer_id,
                        peer_name,
                        created: Instant::now(),
                        reply: Some(ApprovalReply::Local(reply)),
                    });
                }
                UiEvent::Connected {
                    handle,
                    peer_id,
                    remember,
                } => {
                    self.connecting = self.connecting.saturating_sub(1);
                    self.partner_password.clear();
                    self.history.record(&peer_id);
                    if let Some(pw) = remember {
                        if let Err(e) = self.history.set_password(&peer_id, Some(&pw)) {
                            self.error = Some(format!("Не удалось сохранить пароль: {e:#}"));
                        }
                    }
                    self.history.save();
                    let uid = self.uid();
                    let windowed = !self.prefs.session_tabs;
                    self.sessions
                        .push(SessionView::new(*handle, peer_id, uid, windowed));
                    if !windowed {
                        self.show_tab(uid);
                    }
                }
                UiEvent::ConnectFailed(e) => {
                    self.connecting = self.connecting.saturating_sub(1);
                    self.error = Some(e);
                }
            }
        }
        for (req, peer_id, peer_name) in self.agent.take_approvals() {
            // The agent repeats pending requests to newly connected windows.
            let known = self
                .approvals
                .iter()
                .any(|a| matches!(a.reply, Some(ApprovalReply::Agent(r)) if r == req));
            if known {
                continue;
            }
            let uid = self.uid();
            self.approvals.push(PendingApproval {
                uid,
                peer_id,
                peer_name,
                created: Instant::now(),
                reply: Some(ApprovalReply::Agent(req)),
            });
        }
        if let Mode::Local { events, .. } = &mut self.mode {
            while let Ok(ev) = events.try_recv() {
                let text = match ev {
                    HostEvent::SessionStarted { peer_id, peer_name } => {
                        format!("Подключился {} ({peer_name})", format_id(&peer_id))
                    }
                    HostEvent::SessionEnded { peer_id } => {
                        format!("Отключился {}", format_id(&peer_id))
                    }
                    HostEvent::AuthFailed { peer_id, reason } => {
                        format!("Отклонено подключение {}: {reason}", format_id(&peer_id))
                    }
                };
                self.notices.push((Instant::now(), text));
            }
        }
        self.notices
            .retain(|(t, _)| t.elapsed() < Duration::from_secs(30));
        if self.notices.len() > 4 {
            self.notices.drain(..self.notices.len() - 4);
        }
    }

    /// Connects to the ID in the partner field. An empty password field means the
    /// password remembered for this ID, if any.
    fn connect(&mut self) {
        let Some(rv) = self.rendezvous() else { return };
        let target = normalize_id(&self.partner_id);
        if target.is_empty() {
            return;
        }
        self.connecting += 1;
        self.error = None;
        let keys = self.keys.clone();
        let typed = self.partner_password.clone();
        let (password, saved) = if typed.is_empty() {
            match self.history.get(&target).and_then(|e| e.password()) {
                Some(pw) => (pw, true),
                None => (String::new(), false),
            }
        } else {
            (typed.clone(), false)
        };
        let remember = (self.remember_password && !typed.is_empty()).then_some(typed);
        let tx = self.ui_tx.clone();
        let ctx = self.ctx.clone();
        self.rt.spawn(async move {
            let pw = (!password.is_empty()).then_some(password.as_str());
            let result = controller::connect(&rv, &keys, &target, &hostname(), pw).await;
            let ev = match result {
                Ok(session) => {
                    let peer_id = session.peer_id.clone();
                    let repaint = ctx.clone();
                    let handle = session.spawn(Arc::new(move || repaint.request_repaint()));
                    UiEvent::Connected {
                        handle: Box::new(handle),
                        peer_id,
                        remember,
                    }
                }
                Err(e) if saved => UiEvent::ConnectFailed(format!(
                    "{e:#} (использован сохранённый пароль — введите пароль заново)"
                )),
                Err(e) => UiEvent::ConnectFailed(format!("{e:#}")),
            };
            let _ = tx.send(ev);
            ctx.request_repaint();
        });
    }

    fn reply_approval(&self, reply: ApprovalReply, accept: bool) {
        match reply {
            ApprovalReply::Local(tx) => {
                let _ = tx.send(accept);
            }
            ApprovalReply::Agent(req) => self.agent.send(GuiToAgent::Approval { req, accept }),
        }
    }

    /// Each incoming request gets its own always-on-top window.
    fn approvals_ui(&mut self, ctx: &egui::Context) {
        let logo = self.logo.id();
        let mut replies = Vec::new();
        for (i, a) in self.approvals.iter_mut().enumerate() {
            if a.created.elapsed() > APPROVAL_TIMEOUT {
                replies.push((i, false));
                continue;
            }
            let builder = chrome::builder("Входящее подключение — MyDesk", [480.0, 270.0])
                .with_resizable(false)
                .with_always_on_top();
            let id = egui::ViewportId::from_hash_of(("approval", a.uid));
            ctx.show_viewport_immediate(id, builder, |ctx, _class| {
                if icon::close_requested(ctx) {
                    replies.push((i, false));
                    return;
                }
                let opts = chrome::Options {
                    title: "Входящее подключение",
                    logo: Some(logo),
                    minimize: false,
                    maximize: false,
                    resizable: false,
                    header: false,
                };
                let closed = chrome::show(
                    ctx,
                    opts,
                    |_| {},
                    |ui| {
                        egui::Frame::none()
                            .inner_margin(egui::Margin::symmetric(18.0, 14.0))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    theme::avatar(ui, &a.peer_name, &a.peer_id, 44.0);
                                    ui.add_space(4.0);
                                    ui.vertical(|ui| {
                                        ui.label(title(&a.peer_name).size(17.0));
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "ID {}",
                                                format_id(&a.peer_id)
                                            ))
                                            .color(theme::TEXT),
                                        );
                                    });
                                });
                                ui.add_space(6.0);
                                ui.label(muted("Этот компьютер хочет управлять вашим экраном."));
                                let left = APPROVAL_TIMEOUT
                                    .saturating_sub(a.created.elapsed())
                                    .as_secs();
                                ui.small(muted(format!("Автоматический отказ через {left} с")));
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    let size = egui::vec2(150.0, 34.0);
                                    if ui
                                        .add(
                                            theme::filled_button("✔  Разрешить", theme::GREEN)
                                                .min_size(size),
                                        )
                                        .clicked()
                                    {
                                        replies.push((i, true));
                                    }
                                    if ui
                                        .add(egui::Button::new("✖  Отклонить").min_size(size))
                                        .clicked()
                                    {
                                        replies.push((i, false));
                                    }
                                });
                            });
                    },
                );
                if closed {
                    replies.push((i, false));
                }
            });
        }
        for (i, accept) in replies {
            if let Some(reply) = self.approvals[i].reply.take() {
                self.reply_approval(reply, accept);
            }
        }
        self.approvals.retain(|a| a.reply.is_some());
        if !self.approvals.is_empty() {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    /// Open sessions; returns `false` if there are none (nothing drawn).
    fn sessions_ui(&mut self, ui: &mut egui::Ui) -> bool {
        if self.sessions.is_empty() {
            return false;
        }
        let ctx = ui.ctx().clone();
        let history = &self.history;
        let mut show_tab = None;
        card(ui, |ui| {
            ui.label(title(format!("Открытые сеансы · {}", self.sessions.len())));
            ui.add_space(4.0);
            for s in &mut self.sessions {
                ui.horizontal(|ui| {
                    let name = session_name(history, s);
                    theme::avatar(ui, &name, s.peer_id(), 30.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.label(egui::RichText::new(&name).family(theme::bold()));
                        match s.closed_reason() {
                            Some(r) => {
                                ui.label(egui::RichText::new(r).size(12.0).color(theme::AMBER))
                            }
                            None => ui.label(
                                muted(format!(
                                    "{} · {}",
                                    format_id(s.peer_id()),
                                    s.host_name().unwrap_or("подключение…")
                                ))
                                .size(12.0),
                            ),
                        };
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let closed = s.closed_reason().is_some();
                        let label = if closed {
                            "Закрыть"
                        } else {
                            "Отключиться"
                        };
                        if ui.button(label).clicked() {
                            s.dismiss();
                        }
                        if ui.button("Показать").clicked() {
                            if s.is_windowed() {
                                s.focus(&ctx);
                            } else {
                                show_tab = Some(s.uid());
                            }
                        }
                    });
                });
            }
        });
        if let Some(uid) = show_tab {
            self.show_tab(uid);
        }
        true
    }

    /// Makes `uid` the current tab and brings the tabs window to the front.
    fn show_tab(&mut self, uid: u64) {
        self.select_tab(uid);
        self.ctx
            .send_viewport_cmd_to(tabs_viewport(), egui::ViewportCommand::Minimized(false));
        self.ctx
            .send_viewport_cmd_to(tabs_viewport(), egui::ViewportCommand::Focus);
    }

    /// Switches the tabs window to `uid`; keys and buttons held in the old tab are
    /// released on its remote computer.
    fn select_tab(&mut self, uid: u64) {
        if self.active_tab == Some(uid) {
            return;
        }
        if let Some(old) = self
            .sessions
            .iter_mut()
            .find(|s| Some(s.uid()) == self.active_tab)
        {
            old.release_input();
        }
        self.active_tab = Some(uid);
    }

    /// Sessions not moved to their own windows, as tabs of one window. Ctrl+Tab
    /// switches tabs only while the current session does not capture the keyboard.
    fn tabs_ui(&mut self, ctx: &egui::Context) {
        let tabs: Vec<u64> = self
            .sessions
            .iter()
            .filter(|s| !s.is_windowed())
            .map(|s| s.uid())
            .collect();
        let Some(&last) = tabs.last() else {
            self.active_tab = None;
            return;
        };
        let active = match self.active_tab {
            Some(uid) if tabs.contains(&uid) => uid,
            _ => last,
        };
        self.active_tab = Some(active);
        let history = &self.history;
        let sessions = &mut self.sessions;
        let Some(current) = sessions.iter().position(|s| s.uid() == active) else {
            return;
        };
        let builder = icon::window(sessions[current].title(), [1280.0, 800.0])
            .with_min_inner_size([480.0, 320.0]);
        let mut action = None;
        ctx.show_viewport_immediate(tabs_viewport(), builder, |ctx, _class| {
            if icon::close_requested(ctx) {
                action = Some(TabAction::CloseAll);
                return;
            }
            if !sessions[current].captures_keyboard() {
                let back = ctx.input_mut(|i| {
                    i.consume_key(
                        egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
                        egui::Key::Tab,
                    )
                });
                let forward = !back
                    && ctx.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::Tab));
                if back || forward {
                    let pos = tabs.iter().position(|&u| u == active).unwrap_or(0);
                    let next = if forward {
                        (pos + 1) % tabs.len()
                    } else {
                        (pos + tabs.len() - 1) % tabs.len()
                    };
                    action = Some(TabAction::Select(tabs[next]));
                }
            }
            // In fullscreen the remote screen takes the whole window.
            if !ctx.input(|i| i.viewport().fullscreen.unwrap_or(false)) {
                egui::TopBottomPanel::top("session-tabs")
                    .frame(
                        egui::Frame::none()
                            .fill(theme::PANEL)
                            .inner_margin(egui::Margin::symmetric(6.0, 4.0)),
                    )
                    .show(ctx, |ui| {
                        egui::ScrollArea::horizontal().show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                for s in sessions.iter().filter(|s| !s.is_windowed()) {
                                    let name = session_name(history, s);
                                    if let Some(a) = tab(ui, s, &name, s.uid() == active) {
                                        action = Some(a);
                                    }
                                }
                            });
                        });
                    });
            }
            if !sessions[current].ui(ctx) {
                action = Some(TabAction::Close(active));
            }
        });
        match action {
            Some(TabAction::Select(uid)) => self.select_tab(uid),
            Some(TabAction::Detach(uid)) => {
                if let Some(s) = self.sessions.iter_mut().find(|s| s.uid() == uid) {
                    s.set_windowed(ctx, true);
                }
            }
            Some(TabAction::Close(uid)) => {
                if let Some(s) = self.sessions.iter_mut().find(|s| s.uid() == uid) {
                    s.dismiss();
                }
            }
            Some(TabAction::CloseAll) => {
                for s in self.sessions.iter_mut().filter(|s| !s.is_windowed()) {
                    s.dismiss();
                }
            }
            None => {}
        }
    }

    fn main_ui(&mut self, ctx: &egui::Context) {
        let rv = self.rendezvous();
        let status = rv.as_ref().map(|r| r.status());
        let server = self.config.server().to_string();
        let mut open_settings = false;
        let opts = chrome::Options {
            title: "MyDesk",
            logo: Some(self.logo.id()),
            minimize: true,
            maximize: true,
            resizable: true,
            header: true,
        };
        let close = chrome::show(
            ctx,
            opts,
            |ui| {
                if theme::tool_button(ui, theme::Icon::Gear, theme::ToolState::Idle)
                    .on_hover_text("Настройки")
                    .clicked()
                {
                    open_settings = true;
                }
                let (color, text) = match &status {
                    Some(ServerStatus::Online { .. }) => (theme::GREEN, "Сервер подключён"),
                    Some(ServerStatus::Connecting) => (theme::AMBER, "Подключение…"),
                    Some(ServerStatus::Offline { .. }) if server.is_empty() => {
                        (theme::AMBER, "Сервер не задан")
                    }
                    Some(ServerStatus::Offline { .. }) => (theme::RED, "Нет связи"),
                    None => (Color32::GRAY, "—"),
                };
                let hint = match &status {
                    Some(s) => format!("{}\nСервер: {server}", status_text(s)),
                    None => format!("Сервер: {server}"),
                };
                theme::pill(ui, color, text).on_hover_text(hint);
            },
            |ui| self.main_contents(ui, rv.as_ref(), status.as_ref()),
        );
        self.feedback.show_toast(ctx);
        if open_settings {
            self.open_settings();
        }
        if close {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn this_computer_ui(&mut self, ui: &mut egui::Ui, rv: Option<&RendezvousHandle>) {
        let agent_status = matches!(self.mode, Mode::Agent).then(|| self.agent.status());
        let my_id = agent_status
            .as_ref()
            .and_then(|s| s.id.clone())
            .or_else(|| rv.and_then(|r| r.my_id()));
        let (otp, active) = match &self.mode {
            Mode::Local {
                host, passwords, ..
            } => (Some(passwords.one_time()), host.runtime.active_sessions()),
            Mode::Agent => {
                let s = agent_status.clone().unwrap_or_default();
                (Some(s.one_time_password), s.active_sessions)
            }
            Mode::ControllerOnly => (None, 0),
        };
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(title("Этот компьютер"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (color, text, hint) = match self.mode {
                        Mode::Agent => (
                            theme::TEAL,
                            "Служба",
                            "Подключения принимает служба MyDesk, в том числе когда окно закрыто",
                        ),
                        Mode::Local { .. } => (
                            theme::AMBER,
                            "Без службы",
                            "Подключения принимаются, пока открыто это окно. \
                             Служба устанавливается в настройках.",
                        ),
                        Mode::ControllerOnly => (
                            Color32::GRAY,
                            "Только управление",
                            "Приём подключений доступен только в Windows",
                        ),
                    };
                    theme::pill(ui, color, text).on_hover_text(hint);
                });
            });
            ui.add_space(6.0);
            // The password goes under the ID when both do not fit side by side.
            let side_by_side = otp.is_none() || ui.available_width() >= 420.0;
            let layout = if side_by_side {
                egui::Layout::left_to_right(egui::Align::Min)
            } else {
                egui::Layout::top_down(egui::Align::Min)
            };
            ui.with_layout(layout, |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    caption(ui, "Ваш ID");
                    ui.horizontal(|ui| {
                        let id_text = my_id
                            .as_deref()
                            .map(format_id)
                            .unwrap_or_else(|| "— — —".into());
                        ui.label(
                            egui::RichText::new(&id_text)
                                .size(30.0)
                                .monospace()
                                .strong()
                                .color(Color32::WHITE),
                        );
                        let copy = ui
                            .add_enabled_ui(my_id.is_some(), |ui| {
                                theme::tool_button(
                                    ui,
                                    theme::Icon::Copy,
                                    Feedback::state(self.feedback.copied_id),
                                )
                            })
                            .inner
                            .on_hover_text("Копировать ID");
                        if copy.clicked() {
                            ui.ctx().copy_text(my_id.clone().unwrap_or_default());
                            self.feedback.copied_id = Some(Instant::now());
                            self.feedback.toast("ID скопирован в буфер обмена");
                        }
                    });
                });
                if let Some(otp) = &otp {
                    self.feedback.password_shown(otp);
                    ui.add_space(if side_by_side { 18.0 } else { 2.0 });
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        caption(ui, "Пароль");
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.label(
                                egui::RichText::new(otp)
                                    .size(21.0)
                                    .monospace()
                                    .color(self.feedback.password_color()),
                            );
                            ui.add_space(4.0);
                            if theme::tool_button(
                                ui,
                                theme::Icon::Copy,
                                Feedback::state(self.feedback.copied_password),
                            )
                            .on_hover_text("Копировать пароль")
                            .clicked()
                            {
                                ui.ctx().copy_text(otp.clone());
                                self.feedback.copied_password = Some(Instant::now());
                                self.feedback.toast("Пароль скопирован в буфер обмена");
                            }
                            if theme::tool_button(
                                ui,
                                theme::Icon::Refresh,
                                self.feedback.refresh_state(),
                            )
                            .on_hover_text("Новый одноразовый пароль")
                            .clicked()
                                && self.feedback.refreshing.is_none()
                            {
                                self.feedback.refreshing = Some((Instant::now(), otp.clone()));
                                self.feedback.refreshed = None;
                                match &self.mode {
                                    Mode::Local { passwords, .. } => passwords.regenerate(),
                                    Mode::Agent => self.agent.send(GuiToAgent::RefreshPassword),
                                    Mode::ControllerOnly => {}
                                }
                            }
                        });
                    });
                }
            });
            if otp.is_none() {
                ui.label(muted("Приём подключений доступен только в Windows.").size(12.5));
            }
            if active > 0 {
                ui.add_space(4.0);
                egui::Frame::none()
                    .fill(theme::AMBER.linear_multiply(0.12))
                    .rounding(egui::Rounding::same(8.0))
                    .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "К этому компьютеру подключено сеансов: {active}"
                                ))
                                .color(theme::AMBER),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add(theme::filled_button("Отключить всех", theme::RED))
                                        .clicked()
                                    {
                                        match &self.mode {
                                            Mode::Local { host, .. } => {
                                                host.runtime.disconnect_all()
                                            }
                                            Mode::Agent => {
                                                self.agent.send(GuiToAgent::DisconnectAll)
                                            }
                                            Mode::ControllerOnly => {}
                                        }
                                    }
                                },
                            );
                        });
                    });
            }
            for (_, n) in &self.notices {
                ui.label(muted(n).size(12.5));
            }
        });
    }

    fn connect_ui(&mut self, ui: &mut egui::Ui, status: Option<&ServerStatus>, fill: bool) {
        let online = matches!(status, Some(ServerStatus::Online { .. }));
        let target = normalize_id(&self.partner_id);
        let saved = self.history.get(&target).is_some_and(|e| e.has_password());
        card(ui, |ui| {
            if fill {
                ui.set_min_height(ui.available_height());
            }
            ui.label(title("Управлять удалённым компьютером"));
            ui.add_space(6.0);
            caption(ui, "ID партнёра");
            let id_edit = ui.add(
                egui::TextEdit::singleline(&mut self.partner_id)
                    .hint_text("123 456 789")
                    .font(egui::FontId::monospace(19.0))
                    .margin(egui::Margin::symmetric(10.0, 7.0))
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(2.0);
            caption(ui, "Пароль");
            let hint = if saved {
                "сохранённый пароль"
            } else {
                "пусто — запросить подтверждение"
            };
            let pw_edit = ui.add(
                egui::TextEdit::singleline(&mut self.partner_password)
                    .password(true)
                    .hint_text(hint)
                    .margin(egui::Margin::symmetric(10.0, 7.0))
                    .desired_width(f32::INFINITY),
            );
            let enter = (id_edit.lost_focus() || pw_edit.lost_focus())
                && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let can = online && !target.is_empty();
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.remember_password, "Запомнить пароль")
                    .on_hover_text(
                        "Пароль сохранится в истории подключений (в зашифрованном виде) \
                         и подставится при следующем подключении",
                    );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            can,
                            theme::primary_button("Подключиться  ➜")
                                .min_size(egui::vec2(160.0, 34.0)),
                        )
                        .clicked()
                        || (enter && can)
                    {
                        self.connect();
                    }
                    if self.connecting > 0 {
                        ui.spinner();
                    }
                });
            });
            if let Some(err) = &self.error {
                ui.add_space(4.0);
                ui.colored_label(ui.visuals().error_fg_color, err);
            }
        });
    }

    /// Two columns (this computer and connecting | sessions and history) when the window
    /// is wide enough, otherwise one scrolling column.
    fn main_contents(
        &mut self,
        ui: &mut egui::Ui,
        rv: Option<&RendezvousHandle>,
        status: Option<&ServerStatus>,
    ) {
        let online = matches!(status, Some(ServerStatus::Online { .. }));
        let margin = egui::Margin::symmetric(16.0, 14.0);
        if ui.available_width() >= 760.0 {
            egui::Frame::none().inner_margin(margin).show(ui, |ui| {
                if self.update_banner(ui) {
                    ui.add_space(12.0);
                }
                let (mut left, mut right) = theme::columns(ui, 14.0);
                self.this_computer_ui(&mut left, rv);
                left.add_space(12.0);
                self.connect_ui(&mut left, status, true);
                if self.sessions_ui(&mut right) {
                    right.add_space(12.0);
                }
                self.history_ui(&mut right, online, true);
            });
        } else {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    egui::Frame::none().inner_margin(margin).show(ui, |ui| {
                        if self.update_banner(ui) {
                            ui.add_space(12.0);
                        }
                        self.this_computer_ui(ui, rv);
                        ui.add_space(12.0);
                        self.connect_ui(ui, status, false);
                        if self.sessions_ui(ui) {
                            ui.add_space(12.0);
                        }
                        self.history_ui(ui, online, false);
                    });
                });
        }
    }

    fn history_ui(&mut self, ui: &mut egui::Ui, online: bool, fill: bool) {
        if self.history.entries.is_empty() {
            if fill {
                card(ui, |ui| {
                    ui.set_min_height(ui.available_height());
                    ui.label(title("Недавние подключения"));
                    ui.label(
                        muted("Здесь появятся компьютеры, к которым вы подключались.").size(12.5),
                    );
                });
            }
            return;
        }
        enum Action {
            Pick(String),
            Connect(String),
            Remove(String),
            StartRename(String, String),
            Rename(String, String),
            CancelRename,
            ForgetPassword(String),
        }
        if !fill {
            ui.add_space(12.0);
        }
        let current = normalize_id(&self.partner_id);
        let mut action = None;
        card(ui, |ui| {
            if fill {
                ui.set_min_height(ui.available_height());
            }
            ui.label(title("Недавние подключения"));
            ui.label(muted("Щелчок подставляет ID, двойной щелчок — подключается.").size(12.5));
            ui.add_space(2.0);
            let height = if fill {
                ui.available_height()
            } else {
                f32::INFINITY
            };
            egui::ScrollArea::vertical()
                .id_salt("history")
                .max_height(height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
            for e in &self.history.entries {
                let renaming = self
                    .renaming
                    .as_mut()
                    .filter(|(id, _)| *id == e.id)
                    .map(|(_, text)| text);
                let row = egui::Frame::none()
                    .rounding(egui::Rounding::same(10.0))
                    .inner_margin(egui::Margin::symmetric(8.0, 6.0))
                    .fill(if current == e.id {
                        theme::ROW_HOVER
                    } else {
                        Color32::TRANSPARENT
                    })
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            theme::avatar(ui, &e.title(), &e.id, 34.0);
                            // Room for the ➜ and ⋯ buttons: long names are cut, not
                            // pushed under them.
                            let text_width = (ui.available_width() - 96.0).max(60.0);
                            let text_rect = ui
                                .vertical(|ui| {
                                    ui.set_max_width(text_width);
                                    ui.spacing_mut().item_spacing.y = 0.0;
                                    if let Some(text) = renaming {
                                        ui.horizontal(|ui| {
                                            let r = ui.add(
                                                egui::TextEdit::singleline(text)
                                                    .hint_text("Название компьютера")
                                                    .desired_width(180.0),
                                            );
                                            if std::mem::take(&mut self.focus_rename) {
                                                r.request_focus();
                                            }
                                            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                                                action = Some(Action::CancelRename);
                                            } else if r.lost_focus()
                                                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                            {
                                                action =
                                                    Some(Action::Rename(e.id.clone(), text.clone()));
                                            }
                                            if theme::tool_button(ui, theme::Icon::Check, theme::ToolState::Idle)
                                                .on_hover_text("Сохранить")
                                                .clicked()
                                            {
                                                action =
                                                    Some(Action::Rename(e.id.clone(), text.clone()));
                                            }
                                            if theme::tool_button(ui, theme::Icon::Close, theme::ToolState::Idle)
                                                .on_hover_text("Отмена")
                                                .clicked()
                                            {
                                                action = Some(Action::CancelRename);
                                            }
                                        });
                                    } else {
                                        ui.horizontal(|ui| {
                                            if e.has_password() {
                                                ui.set_max_width(text_width - 18.0);
                                            }
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(e.title())
                                                        .family(theme::bold())
                                                        .color(theme::TEXT),
                                                )
                                                .truncate(),
                                            );
                                            if e.has_password() {
                                                ui.label(egui::RichText::new("🔑").size(11.0))
                                                    .on_hover_text("Пароль сохранён");
                                            }
                                        });
                                    }
                                    let mut details = vec![format_id(&e.id)];
                                    if !e.alias.is_empty() && !e.name.is_empty() {
                                        details.push(e.name.clone());
                                    }
                                    details.push(ago(e.last));
                                    let details = details.join(" · ");
                                    ui.add(egui::Label::new(muted(details).size(12.0)).truncate());
                                })
                                .response
                                .rect;
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.menu_button(
                                        egui::RichText::new("⋯").size(16.0).color(theme::MUTED),
                                        |ui| {
                                            ui.set_min_width(190.0);
                                            if ui.button("✏  Переименовать").clicked() {
                                                action = Some(Action::StartRename(
                                                    e.id.clone(),
                                                    e.alias.clone(),
                                                ));
                                                ui.close_menu();
                                            }
                                            if e.has_password()
                                                && ui.button("🔑  Забыть пароль").clicked()
                                            {
                                                action = Some(Action::ForgetPassword(e.id.clone()));
                                                ui.close_menu();
                                            }
                                            if ui.button("🗑  Удалить из истории").clicked() {
                                                action = Some(Action::Remove(e.id.clone()));
                                                ui.close_menu();
                                            }
                                        },
                                    );
                                    if ui
                                        .add_enabled(
                                            online,
                                            theme::primary_button("➜")
                                                .min_size(egui::vec2(36.0, 28.0)),
                                        )
                                        .on_hover_text(if e.has_password() {
                                            "Подключиться с сохранённым паролем (или с паролем из поля «Пароль»)"
                                        } else {
                                            "Подключиться с паролем из поля «Пароль»; пустой — запросить подтверждение"
                                        })
                                        .clicked()
                                    {
                                        action = Some(Action::Connect(e.id.clone()));
                                    }
                                },
                            );
                            text_rect
                        })
                        .inner
                    });
                if action.is_none() && self.renaming.is_none() {
                    let r = ui.interact(
                        row.inner,
                        egui::Id::new(("history-row", &e.id)),
                        egui::Sense::click(),
                    );
                    if r.double_clicked() && online {
                        action = Some(Action::Connect(e.id.clone()));
                    } else if r.clicked() {
                        action = Some(Action::Pick(e.id.clone()));
                    }
                    if r.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                }
            }
                });
        });
        match action {
            Some(Action::Pick(id)) => self.partner_id = format_id(&id),
            Some(Action::Connect(id)) => {
                self.partner_id = format_id(&id);
                self.connect();
            }
            Some(Action::Remove(id)) => {
                self.history.remove(&id);
                self.history.save();
            }
            Some(Action::StartRename(id, alias)) => {
                self.renaming = Some((id, alias));
                self.focus_rename = true;
            }
            Some(Action::Rename(id, alias)) => {
                self.history.set_alias(&id, &alias);
                self.history.save();
                self.renaming = None;
            }
            Some(Action::CancelRename) => self.renaming = None,
            Some(Action::ForgetPassword(id)) => {
                let _ = self.history.set_password(&id, None);
                self.history.save();
            }
            None => {}
        }
    }

    fn open_settings(&mut self) {
        #[cfg(windows)]
        let service_installed = mydesk_win::service::is_installed();
        #[cfg(not(windows))]
        let service_installed = false;
        self.settings = Some(Settings {
            server: self.config.server.clone(),
            direct_port: self.config.direct_port.to_string(),
            password: String::new(),
            password_repeat: String::new(),
            clear_password: false,
            allow_interactive: self.config.allow_interactive,
            whitelist: self.config.whitelist.clone(),
            whitelist_new: String::new(),
            error: None,
            permission_problem: false,
            service_installed,
            session_tabs: self.prefs.session_tabs,
        });
    }

    fn settings_ui(&mut self, ctx: &egui::Context) {
        let Some(s) = &mut self.settings else { return };
        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        let has_password = !self.config.permanent_password.is_empty();
        let history = &self.history;
        let updater = &mut self.updater;
        let logo = self.logo.id();
        let builder = chrome::builder("Настройки — MyDesk", [900.0, 600.0])
            .with_min_inner_size([480.0, 360.0]);
        let id = egui::ViewportId::from_hash_of("settings");
        ctx.show_viewport_immediate(id, builder, |ctx, _class| {
            if icon::close_requested(ctx) {
                open = false;
                return;
            }
            let opts = chrome::Options {
                title: "Настройки",
                logo: Some(logo),
                minimize: false,
                maximize: true,
                resizable: true,
                header: false,
            };
            let closed = chrome::show(
                ctx,
                opts,
                |_| {},
                |ui| {
                    // Buttons at the bottom, the settings take the rest.
                    ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                        egui::Frame::none()
                            .fill(theme::PANEL)
                            .inner_margin(egui::Margin::symmetric(16.0, 10.0))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(muted(config_path().display().to_string()).size(11.5))
                                        .on_hover_text("Файл настроек");
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.button("Отмена").clicked() {
                                                cancel = true;
                                            }
                                            if ui
                                                .add(
                                                    theme::primary_button("Сохранить")
                                                        .min_size(egui::vec2(110.0, 30.0)),
                                                )
                                                .clicked()
                                            {
                                                save = true;
                                            }
                                        },
                                    );
                                });
                                #[cfg(windows)]
                                if s.permission_problem
                                    && ui
                                        .button("Перезапустить MyDesk от имени администратора")
                                        .clicked()
                                {
                                    match mydesk_win::elevate::run_self_elevated("") {
                                        Ok(()) => ctx.send_viewport_cmd_to(
                                            egui::ViewportId::ROOT,
                                            egui::ViewportCommand::Close,
                                        ),
                                        Err(e) => s.error = Some(format!("{e:#}")),
                                    }
                                }
                                if let Some(err) = &s.error {
                                    ui.colored_label(ui.visuals().error_fg_color, err);
                                }
                            });
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            let wide = ui.available_width() >= 760.0;
                            let margin = egui::Margin::symmetric(16.0, 14.0);
                            if wide {
                                egui::Frame::none().inner_margin(margin).show(ui, |ui| {
                                    settings_contents(ui, s, has_password, history, updater, true)
                                });
                            } else {
                                egui::ScrollArea::vertical()
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        egui::Frame::none().inner_margin(margin).show(ui, |ui| {
                                            settings_contents(
                                                ui,
                                                s,
                                                has_password,
                                                history,
                                                updater,
                                                false,
                                            )
                                        });
                                    });
                            }
                        });
                    });
                },
            );
            if closed {
                open = false;
            }
        });
        if save {
            self.save_settings();
        } else if cancel || !open {
            self.settings = None;
        }
    }

    fn save_settings(&mut self) {
        let Some(s) = &mut self.settings else { return };
        let Ok(direct_port) = s.direct_port.trim().parse::<u16>() else {
            s.error = Some("Неверный номер порта".into());
            return;
        };
        if s.password != s.password_repeat {
            s.error = Some("Пароли не совпадают".into());
            return;
        }
        if !s.password.is_empty() && s.password.chars().count() < 8 {
            s.error = Some("Постоянный пароль должен быть не короче 8 символов".into());
            return;
        }
        // An ID typed but not added yet is most likely meant to be added.
        if !s.whitelist_new.trim().is_empty() {
            if whitelist_add(&mut s.whitelist, &s.whitelist_new).is_none() {
                s.error = Some("ID в белом списке должен состоять из цифр".into());
                return;
            }
            s.whitelist_new.clear();
        }
        if s.session_tabs != self.prefs.session_tabs {
            let prefs = Prefs {
                session_tabs: s.session_tabs,
            };
            if let Err(e) = prefs.save() {
                s.error = Some(format!("Не удалось сохранить настройки окон: {e}"));
                return;
            }
            self.prefs = prefs;
        }
        let mut new = self.config.clone();
        new.set_server(&s.server);
        new.direct_port = direct_port;
        new.allow_interactive = s.allow_interactive;
        new.whitelist = s.whitelist.clone();
        if s.clear_password {
            new.permanent_password.clear();
        } else if !s.password.is_empty() {
            if let Err(e) = new.set_permanent_password(&s.password) {
                s.error = Some(format!("Не удалось зашифровать пароль: {e:#}"));
                return;
            }
        }
        if let Err(e) = new.save() {
            s.permission_problem = e.kind() == std::io::ErrorKind::PermissionDenied;
            s.error = Some(if s.permission_problem {
                format!(
                    "Нет прав на запись {}. Настройки, общие со службой, меняются от имени администратора.",
                    config_path().display()
                )
            } else {
                format!("Не удалось сохранить настройки: {e}")
            });
            return;
        }
        let restart = new.server() != self.config.server()
            || new.direct_port != self.config.direct_port
            || new.allow_interactive != self.config.allow_interactive;
        self.config = new;
        self.settings = None;
        self.agent.send(GuiToAgent::ReloadConfig);
        match &self.mode {
            // Only the password or the whitelist changed: keep running sessions.
            Mode::Local { passwords, .. } if !restart => passwords.update(&self.config),
            _ => self.select_mode(true),
        }
    }
}

/// Contents of the settings window: two columns when there is room, one otherwise.
fn settings_contents(
    ui: &mut egui::Ui,
    s: &mut Settings,
    has_password: bool,
    history: &History,
    updater: &mut Updater,
    wide: bool,
) {
    if wide {
        let (mut left, mut right) = theme::columns(ui, 14.0);
        server_card(&mut left, s);
        left.add_space(12.0);
        sessions_card(&mut left, s);
        left.add_space(12.0);
        access_card(&mut left, s, has_password, true);
        #[cfg(windows)]
        {
            service_card(&mut right, s);
            right.add_space(12.0);
        }
        if update::SUPPORTED {
            update_card(&mut right, updater);
            right.add_space(12.0);
        }
        whitelist_card(&mut right, s, history, true);
    } else {
        server_card(ui, s);
        ui.add_space(12.0);
        sessions_card(ui, s);
        ui.add_space(12.0);
        access_card(ui, s, has_password, false);
        ui.add_space(12.0);
        whitelist_card(ui, s, history, false);
        #[cfg(windows)]
        {
            ui.add_space(12.0);
            service_card(ui, s);
        }
        if update::SUPPORTED {
            ui.add_space(12.0);
            update_card(ui, updater);
        }
    }
}

/// Current version and a manual update check.
fn update_card(ui: &mut egui::Ui, updater: &mut Updater) {
    let state = updater.state();
    card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(title("Обновления"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                theme::pill(
                    ui,
                    theme::ACCENT,
                    &format!("версия {}", update::CURRENT_VERSION),
                );
            });
        });
        let (text, error) = match &state {
            update::State::Idle => (String::new(), false),
            update::State::Checking => ("Проверка…".to_string(), false),
            update::State::UpToDate => ("Установлена последняя версия.".to_string(), false),
            update::State::Available(r) => (format!("Доступна версия {}.", r.version), false),
            update::State::Downloading { version, .. } => {
                (format!("Загрузка версии {version}…"), false)
            }
            update::State::Installing { version } => {
                (format!("Установка версии {version}…"), false)
            }
            update::State::Ready { .. } => ("Перезапуск…".to_string(), false),
            update::State::Failed { error, .. } => (error.clone(), true),
        };
        if !text.is_empty() {
            if error {
                ui.colored_label(ui.visuals().error_fg_color, text);
            } else {
                ui.label(muted(text).size(12.5));
            }
        }
        ui.horizontal(|ui| {
            let busy = matches!(
                state,
                update::State::Checking
                    | update::State::Downloading { .. }
                    | update::State::Installing { .. }
                    | update::State::Ready { .. }
            );
            if ui
                .add_enabled(!busy, egui::Button::new("Проверить обновления"))
                .clicked()
            {
                updater.check();
            }
            let available = matches!(
                state,
                update::State::Available(_)
                    | update::State::Failed {
                        release: Some(_),
                        ..
                    }
            );
            if available && ui.add(theme::primary_button("Обновить")).clicked() {
                updater.install();
            }
        });
    });
}

fn server_card(ui: &mut egui::Ui, s: &mut Settings) {
    card(ui, |ui| {
        ui.label(title("Сервер"));
        caption(ui, "Адрес сервера");
        // The button first (right-aligned), the field takes the rest of the row.
        let row = egui::vec2(ui.available_width(), ui.spacing().interact_size.y + 4.0);
        ui.allocate_ui_with_layout(
            row,
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                if !DEFAULT_SERVER.is_empty()
                    && ui
                        .add_enabled(
                            !s.server.trim().is_empty(),
                            egui::Button::new("По умолчанию"),
                        )
                        .on_hover_text(format!("Вернуть встроенный сервер {DEFAULT_SERVER}"))
                        .clicked()
                {
                    s.server.clear();
                }
                // `desired_width` excludes the field's inner margins (2 × 8).
                let width = (ui.available_width() - 16.0).max(80.0);
                ui.add(
                    theme::input(egui::TextEdit::singleline(&mut s.server))
                        .hint_text(if DEFAULT_SERVER.is_empty() {
                            "desk.example.com"
                        } else {
                            DEFAULT_SERVER
                        })
                        .desired_width(width),
                )
                .on_hover_text(if DEFAULT_SERVER.is_empty() {
                    "host[:порт] сервера MyDesk."
                } else {
                    "host[:порт]. Пусто — встроенный сервер."
                });
            },
        );
        caption(ui, "Порт прямых подключений");
        ui.add(theme::input(egui::TextEdit::singleline(&mut s.direct_port)).desired_width(90.0))
            .on_hover_text(
                "Для подключений внутри локальной сети без сервера-ретранслятора. 0 — отключить.",
            );
    });
}

/// Where new remote sessions open.
fn sessions_card(ui: &mut egui::Ui, s: &mut Settings) {
    card(ui, |ui| {
        ui.label(title("Окна сеансов"));
        ui.horizontal(|ui| {
            ui.radio_value(&mut s.session_tabs, true, "Вкладки");
            ui.radio_value(&mut s.session_tabs, false, "Окна");
        });
        ui.label(
            muted(if s.session_tabs {
                "Новые сеансы открываются вкладками одного окна. Любую вкладку можно \
                 открыть в отдельном окне."
            } else {
                "Каждый новый сеанс открывается в отдельном окне. Окно можно \
                 перенести во вкладку общего окна."
            })
            .size(12.5),
        );
    });
}

fn access_card(ui: &mut egui::Ui, s: &mut Settings, has_password: bool, fill: bool) {
    card(ui, |ui| {
        if fill {
            ui.set_min_height(ui.available_height());
        }
        ui.label(title("Доступ к этому компьютеру"));
        caption(ui, "Постоянный пароль");
        ui.horizontal(|ui| {
            let width = (ui.available_width() - ui.spacing().item_spacing.x) / 2.0 - 16.0;
            ui.add(
                theme::input(egui::TextEdit::singleline(&mut s.password))
                    .password(true)
                    .hint_text(if has_password {
                        "задан — оставьте пустым"
                    } else {
                        "не задан"
                    })
                    .desired_width(width),
            );
            ui.add(
                theme::input(egui::TextEdit::singleline(&mut s.password_repeat))
                    .password(true)
                    .hint_text("повторите пароль")
                    .desired_width(width),
            );
        });
        ui.label(muted("Для доступа без человека у компьютера. Не короче 8 символов.").size(12.0));
        if has_password {
            ui.checkbox(&mut s.clear_password, "Удалить постоянный пароль");
        }
        ui.checkbox(
            &mut s.allow_interactive,
            "Разрешать подключение с подтверждением без пароля",
        );
    });
}

fn whitelist_card(ui: &mut egui::Ui, s: &mut Settings, history: &History, fill: bool) {
    card(ui, |ui| {
        if fill {
            ui.set_min_height(ui.available_height());
        }
        ui.label(title("Белый список"));
        ui.label(
            muted(
                "Компьютеры с этими ID подключаются без пароля и без подтверждения. \
                 ID партнёра показан в его окне MyDesk.",
            )
            .size(12.5),
        );
        let mut remove = None;
        // Keep room for the "add" row below the list.
        let list_height = if fill {
            (ui.available_height() - 90.0).max(60.0)
        } else {
            f32::INFINITY
        };
        egui::ScrollArea::vertical()
            .id_salt("whitelist")
            .max_height(list_height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for (i, id) in s.whitelist.iter().enumerate() {
                    ui.horizontal(|ui| {
                        let name = history.get(id).map(|e| e.title());
                        theme::avatar(ui, name.as_deref().unwrap_or(id), id, 26.0);
                        ui.label(
                            egui::RichText::new(format_id(id))
                                .monospace()
                                .color(theme::TEXT),
                        );
                        if let Some(name) = name.filter(|n| *n != format_id(id)) {
                            ui.label(muted(name));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::tool_button(ui, theme::Icon::Close, theme::ToolState::Idle)
                                .on_hover_text("Удалить из белого списка")
                                .clicked()
                            {
                                remove = Some(i);
                            }
                        });
                    });
                }
            });
        if let Some(i) = remove {
            s.whitelist.remove(i);
        }
        if s.whitelist.is_empty() {
            ui.label(muted("Список пуст.").size(12.5));
        }
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 270.0).max(100.0);
            let r = ui.add(
                theme::input(egui::TextEdit::singleline(&mut s.whitelist_new))
                    .hint_text("ID партнёра")
                    .font(egui::TextStyle::Monospace)
                    .desired_width(width),
            );
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.button("Добавить").clicked() || enter {
                match whitelist_add(&mut s.whitelist, &s.whitelist_new) {
                    Some(_) => {
                        s.whitelist_new.clear();
                        s.error = None;
                    }
                    None => s.error = Some("ID должен состоять из цифр".into()),
                }
            }
            let candidates: Vec<_> = history
                .entries
                .iter()
                .filter(|e| !s.whitelist.contains(&e.id))
                .collect();
            if !candidates.is_empty() {
                ui.menu_button("Из истории ▾", |ui| {
                    ui.set_min_width(240.0);
                    for e in candidates {
                        if ui
                            .button(format!("{}  ·  {}", format_id(&e.id), e.title()))
                            .clicked()
                        {
                            s.whitelist.push(e.id.clone());
                            ui.close_menu();
                        }
                    }
                });
            }
        });
    });
}

#[cfg(windows)]
fn service_card(ui: &mut egui::Ui, s: &mut Settings) {
    card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(title("Служба Windows"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if s.service_installed {
                    theme::pill(ui, theme::GREEN, "установлена");
                } else {
                    theme::pill(ui, Color32::GRAY, "не установлена");
                }
            });
        });
        ui.label(
            muted(if s.service_installed {
                "Доступ без присутствия пользователя, экран входа и UAC. \
                 Значок MyDesk находится в области уведомлений."
            } else {
                "Без службы подключения принимаются, только пока открыто это окно. \
                 При установке программа копируется в Program Files и запускается \
                 вместе с Windows."
            })
            .size(12.5),
        );
        if s.service_installed {
            ui.label(
                muted(format!(
                    "Программа: {}",
                    mydesk_win::service::installed_exe().display()
                ))
                .size(11.5),
            );
        }
        ui.horizontal(|ui| {
            if !s.service_installed && ui.add(theme::primary_button("Установить службу")).clicked()
            {
                s.error = mydesk_win::elevate::run_self_elevated("service install")
                    .err()
                    .map(|e| format!("{e:#}"));
            }
            if s.service_installed
                && ui
                    .button("Переустановить")
                    .on_hover_text("Обновить установленную программу этой версией")
                    .clicked()
            {
                s.error = mydesk_win::elevate::run_self_elevated("service install")
                    .err()
                    .map(|e| format!("{e:#}"));
            }
            if s.service_installed && ui.button("Удалить службу").clicked() {
                s.error = mydesk_win::elevate::run_self_elevated("service uninstall")
                    .err()
                    .map(|e| format!("{e:#}"));
            }
            if ui.button("Проверить").clicked() {
                s.service_installed = mydesk_win::service::is_installed();
            }
        });
    });
}

impl App {
    /// The «new version» block at the top of the main window; whether it was shown.
    fn update_banner(&mut self, ui: &mut egui::Ui) -> bool {
        let Some(state) = self.updater.banner() else {
            return false;
        };
        let service = matches!(self.mode, Mode::Agent);
        let mut note = String::from("MyDesk перезапустится");
        if !self.sessions.is_empty() {
            note.push_str(", открытые сеансы будут закрыты");
        }
        note.push('.');
        if service {
            note.push_str(" Обновится и служба MyDesk: Windows запросит права администратора.");
        }
        let mut install = false;
        let mut later = false;
        card(ui, |ui| match &state {
            update::State::Available(r) => {
                ui.label(title(format!("Доступна новая версия MyDesk {}", r.version)));
                let date = if r.date.is_empty() {
                    String::new()
                } else {
                    format!(" от {}", r.date)
                };
                ui.label(
                    muted(format!(
                        "Установлена версия {}, на сайте — {}{date}. {note}",
                        update::CURRENT_VERSION,
                        r.version
                    ))
                    .size(12.5),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    install = ui.add(theme::primary_button("Обновить")).clicked();
                    later = ui.button("Позже").clicked();
                });
            }
            update::State::Downloading {
                version,
                done,
                total,
            } => {
                ui.label(title(format!("Загрузка MyDesk {version}…")));
                ui.add_space(4.0);
                let mb = |b: u64| b as f64 / 1_048_576.0;
                ui.add(
                    egui::ProgressBar::new(*done as f32 / (*total).max(1) as f32).text(format!(
                        "{:.1} из {:.1} МБ",
                        mb(*done),
                        mb(*total)
                    )),
                );
            }
            update::State::Installing { version } => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(title(format!("Установка MyDesk {version}…")));
                });
                if service {
                    ui.label(
                        muted("Подтвердите запрос прав администратора, чтобы обновить службу.")
                            .size(12.5),
                    );
                }
            }
            update::State::Failed {
                release: Some(r),
                error,
            } => {
                ui.label(title(format!(
                    "Не удалось обновить MyDesk до версии {}",
                    r.version
                )));
                ui.colored_label(ui.visuals().error_fg_color, error);
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    install = ui.add(theme::primary_button("Повторить")).clicked();
                    later = ui.button("Позже").clicked();
                });
            }
            _ => {}
        });
        if install {
            self.updater.install();
        }
        if later {
            self.updater.dismiss();
        }
        true
    }

    /// Starts the updated exe and closes this window (the new one waits for it).
    fn restart(&mut self, ctx: &egui::Context, exe: &std::path::Path) {
        match std::process::Command::new(exe)
            .args(["gui", "--updated"])
            .spawn()
        {
            Ok(_) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Err(e) => {
                self.error = Some(format!(
                    "Обновление установлено, но MyDesk не перезапустился ({e}). \
                     Запустите {} вручную.",
                    exe.display()
                ))
            }
        }
    }

    /// Shrinks the main window once if it does not fit the monitor (small laptop screens,
    /// large scaling).
    fn fit_to_screen(&mut self, ctx: &egui::Context) {
        if self.fitted {
            return;
        }
        let (monitor, inner) = ctx.input(|i| (i.viewport().monitor_size, i.viewport().inner_rect));
        let (Some(monitor), Some(inner)) = (monitor, inner) else {
            return;
        };
        self.fitted = true;
        // Room for the title bar and the taskbar.
        let max_h = (monitor.y - 110.0).max(400.0);
        if inner.height() > max_h {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                inner.width(),
                max_h,
            )));
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                (monitor.x - inner.width()).max(0.0) / 2.0,
                10.0,
            )));
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.fit_to_screen(ctx);
        // New windows (settings, requests, sessions) get system rounded corners.
        if self
            .styled_windows
            .is_none_or(|t| t.elapsed() > Duration::from_millis(700))
        {
            self.styled_windows = Some(Instant::now());
            mydesk_win::style_windows();
        }
        self.process_events();
        self.updater.tick();
        if let Some(exe) = self.updater.take_ready() {
            self.restart(ctx, &exe);
        }
        self.select_mode(false);
        self.main_ui(ctx);
        self.settings_ui(ctx);
        self.approvals_ui(ctx);
        // Sessions live in their own windows or as tabs of one window; closed ones are
        // dropped.
        for s in &mut self.sessions {
            s.tick();
        }
        self.sessions
            .retain_mut(|s| !s.is_dismissed() && (!s.is_windowed() || s.show_window(ctx)));
        let mut moved_to_tabs = None;
        for s in &mut self.sessions {
            if s.take_moved() && !s.is_windowed() {
                moved_to_tabs = Some(s.uid());
            }
        }
        if let Some(uid) = moved_to_tabs {
            self.show_tab(uid);
        }
        self.tabs_ui(ctx);
        self.sessions.retain(|s| !s.is_dismissed());
        for s in &mut self.sessions {
            s.show_files(ctx);
        }
        // Remember the computer names reported by hosts.
        let mut renamed = false;
        for s in &self.sessions {
            if let Some(name) = s.host_name() {
                renamed |= self.history.set_name(s.peer_id(), name);
            }
        }
        if renamed {
            self.history.save();
        }
        ctx.request_repaint_after(Duration::from_secs(1));
    }
}

enum TabAction {
    Select(u64),
    Detach(u64),
    Close(u64),
    /// The tabs window was closed: all its sessions end.
    CloseAll,
}

/// The user's name for the partner, else the computer name, else the ID.
fn session_name(history: &History, s: &SessionView) -> String {
    history
        .get(s.peer_id())
        .map(|e| e.title())
        .or_else(|| s.host_name().map(str::to_string))
        .unwrap_or_else(|| format_id(s.peer_id()))
}

/// One tab: state dot, name and ID, «open in a separate window» and close buttons.
fn tab(ui: &mut egui::Ui, s: &SessionView, name: &str, selected: bool) -> Option<TabAction> {
    let mut action = None;
    let (color, state) = match s.closed_reason() {
        Some(reason) => (theme::RED, reason.to_string()),
        None if s.host_name().is_some() => (theme::GREEN, "Подключено".to_string()),
        None => (theme::AMBER, "Подключение…".to_string()),
    };
    let id = format_id(s.peer_id());
    let short: String = if name.chars().count() > 24 {
        name.chars().take(23).chain(['…']).collect()
    } else {
        name.to_string()
    };
    egui::Frame::none()
        .fill(if selected {
            theme::CARD
        } else {
            Color32::TRANSPARENT
        })
        .stroke(if selected {
            theme::stroke(1.0, theme::CARD_BORDER)
        } else {
            egui::Stroke::NONE
        })
        .rounding(egui::Rounding::same(6.0))
        .inner_margin(egui::Margin::symmetric(8.0, 2.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (dot, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                ui.painter().circle_filled(dot.center(), 4.0, color);
                let mut text = egui::text::LayoutJob::default();
                let color = if selected { theme::TEXT } else { theme::MUTED };
                text.append(
                    &short,
                    0.0,
                    egui::TextFormat::simple(egui::FontId::proportional(14.0), color),
                );
                if name != id {
                    text.append(
                        &id,
                        8.0,
                        egui::TextFormat::simple(egui::FontId::proportional(12.0), theme::MUTED),
                    );
                }
                let label = ui
                    .add(
                        egui::Label::new(text)
                            .sense(egui::Sense::click())
                            .selectable(false),
                    )
                    .on_hover_text(format!("{name} · {id}\n{state}"));
                if label.clicked() {
                    action = Some(TabAction::Select(s.uid()));
                }
                label.context_menu(|ui| {
                    if ui.button("🗖 Открыть в отдельном окне").clicked() {
                        action = Some(TabAction::Detach(s.uid()));
                        ui.close_menu();
                    }
                    let close = if s.closed_reason().is_some() {
                        "Закрыть вкладку"
                    } else {
                        "Отключиться"
                    };
                    if ui.button(close).clicked() {
                        action = Some(TabAction::Close(s.uid()));
                        ui.close_menu();
                    }
                });
                if ui
                    .add(egui::Button::new("🗖").small().frame(false))
                    .on_hover_text("Открыть в отдельном окне")
                    .clicked()
                {
                    action = Some(TabAction::Detach(s.uid()));
                }
                let close_hint = if s.closed_reason().is_some() {
                    "Закрыть вкладку"
                } else {
                    "Отключиться и закрыть вкладку"
                };
                if ui
                    .add(egui::Button::new("×").small().frame(false))
                    .on_hover_text(close_hint)
                    .clicked()
                {
                    action = Some(TabAction::Close(s.uid()));
                }
            });
        });
    action
}
