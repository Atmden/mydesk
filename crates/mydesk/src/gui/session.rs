//! A controller session: remote screen, toolbar, fullscreen, monitor selection,
//! clipboard sync and the file manager window. The session is drawn either in its own
//! OS window or as a tab of the common sessions window (see `App::tabs_ui`).

use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Event, Modifiers, MouseWheelUnit, PointerButton, Pos2, Rect, Sense, ViewportCommand,
    ViewportId,
};
use mydesk_core::codec::Dirty;
use mydesk_core::controller::{ControllerCommand, ControllerEvent, ControllerHandle, HostInfo};
use mydesk_core::files::{TransferProgress, TransferState};
use mydesk_core::util::format_id;
use mydesk_proto::messages::{KeyEvent, MouseButton, MouseEvent, ALL_MONITORS};

use super::files::FilesWindow;
use super::icon;
use super::keymap::{vk, VK_CONTROL, VK_MENU, VK_SHIFT};

const CLIPBOARD_POLL: Duration = Duration::from_millis(500);
const WHEEL_DELTA: f32 = 120.0;
/// In fullscreen the toolbar appears when the pointer touches the top edge.
const REVEAL_ZONE: f32 = 6.0;

/// The common window of the session tabs.
pub fn tabs_viewport() -> ViewportId {
    ViewportId::from_hash_of("session-tabs")
}

pub struct SessionView {
    uid: u64,
    viewport: ViewportId,
    handle: ControllerHandle,
    peer_id: String,
    info: Option<HostInfo>,
    texture: Option<egui::TextureHandle>,
    fit: bool,
    fullscreen: bool,
    /// Fullscreen toolbar area of the previous frame (keeps it open while hovered).
    toolbar_rect: Option<Rect>,
    sent_mods: Modifiers,
    pressed: HashSet<MouseButton>,
    last_pointer: Option<(i32, i32)>,
    closed: Option<String>,
    /// In its own OS window rather than a tab of the sessions window.
    windowed: bool,
    /// Set when the user moved the session between a tab and its own window.
    moved: bool,
    /// Keys go to the remote computer. Off: local shortcuts (Ctrl+Tab) work instead.
    capture_keyboard: bool,
    /// Set when the session is ended from the main window: the window goes away too.
    dismissed: bool,
    files: FilesWindow,
    transfers: BTreeMap<u32, TransferProgress>,
    clipboard: Option<arboard::Clipboard>,
    last_clipboard: Option<String>,
    last_clipboard_check: Instant,
}

impl SessionView {
    pub fn new(handle: ControllerHandle, peer_id: String, uid: u64, windowed: bool) -> Self {
        let mut clipboard = arboard::Clipboard::new().ok();
        let last_clipboard = clipboard.as_mut().and_then(|c| c.get_text().ok());
        Self {
            uid,
            viewport: ViewportId::from_hash_of(("session", uid)),
            handle,
            peer_id,
            info: None,
            texture: None,
            fit: true,
            fullscreen: false,
            toolbar_rect: None,
            sent_mods: Modifiers::NONE,
            pressed: HashSet::new(),
            last_pointer: None,
            closed: None,
            windowed,
            moved: false,
            capture_keyboard: true,
            dismissed: false,
            files: FilesWindow::default(),
            transfers: BTreeMap::new(),
            clipboard,
            last_clipboard,
            last_clipboard_check: Instant::now(),
        }
    }

    pub fn uid(&self) -> u64 {
        self.uid
    }

    pub fn peer_id(&self) -> &str {
        &self.peer_id
    }

    pub fn host_name(&self) -> Option<&str> {
        self.info.as_ref().map(|i| i.hostname.as_str())
    }

    pub fn closed_reason(&self) -> Option<&str> {
        self.closed.as_deref()
    }

    pub fn title(&self) -> String {
        match &self.info {
            Some(i) => format!("{} — {} — MyDesk", format_id(&self.peer_id), i.hostname),
            None => format!("{} — MyDesk", format_id(&self.peer_id)),
        }
    }

    pub fn is_windowed(&self) -> bool {
        self.windowed
    }

    /// Moves the session out of the tabs into its own window, or back.
    pub fn set_windowed(&mut self, ctx: &egui::Context, windowed: bool) {
        if self.windowed == windowed {
            return;
        }
        // The window the session leaves may stay (the tabs window): leave fullscreen.
        if self.fullscreen {
            let from = if self.windowed {
                self.viewport
            } else {
                tabs_viewport()
            };
            ctx.send_viewport_cmd_to(from, ViewportCommand::Fullscreen(false));
            self.fullscreen = false;
        }
        self.release_input();
        self.windowed = windowed;
        self.moved = true;
    }

    /// Whether the session was moved between a tab and a window since the last call.
    pub fn take_moved(&mut self) -> bool {
        std::mem::take(&mut self.moved)
    }

    pub fn captures_keyboard(&self) -> bool {
        self.capture_keyboard
    }

    pub fn is_dismissed(&self) -> bool {
        self.dismissed
    }

    /// The session's own window (only for windowed sessions).
    pub fn focus(&self, ctx: &egui::Context) {
        ctx.send_viewport_cmd_to(self.viewport, ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd_to(self.viewport, ViewportCommand::Focus);
    }

    pub fn disconnect(&self) {
        self.handle.send(ControllerCommand::Close);
    }

    /// Disconnects and closes the session window.
    pub fn dismiss(&mut self) {
        self.disconnect();
        self.dismissed = true;
    }

    /// Per-frame work that does not depend on whether the session is visible.
    pub fn tick(&mut self) {
        self.process_events();
        self.sync_clipboard();
    }

    /// Draws the session in its own window. Returns `false` once the window is closed.
    pub fn show_window(&mut self, ctx: &egui::Context) -> bool {
        let mut keep = true;
        let builder =
            icon::window(self.title(), [1280.0, 800.0]).with_min_inner_size([480.0, 320.0]);
        ctx.show_viewport_immediate(self.viewport, builder, |ctx, _class| {
            if icon::close_requested(ctx) {
                self.disconnect();
                keep = false;
                return;
            }
            keep = self.ui(ctx);
        });
        keep
    }

    /// The file manager window, if open.
    pub fn show_files(&mut self, ctx: &egui::Context) {
        if self.closed.is_none() && !self.dismissed {
            let sep = self
                .info
                .as_ref()
                .map(|i| i.path_separator())
                .unwrap_or('\\');
            let title = format!("Передача файлов — {}", format_id(&self.peer_id));
            self.files.show(
                ctx,
                ("files", self.uid),
                &title,
                &self.handle,
                sep,
                &self.transfers,
            );
        }
    }

    fn process_events(&mut self) {
        while let Ok(ev) = self.handle.events.try_recv() {
            match ev {
                ControllerEvent::HostInfo(info) => self.info = Some(info),
                ControllerEvent::Clipboard(text) => {
                    if let Some(cb) = &mut self.clipboard {
                        let _ = cb.set_text(text.clone());
                    }
                    self.last_clipboard = Some(text);
                }
                ControllerEvent::RemoteList {
                    req,
                    path,
                    entries,
                    error,
                } => self.files.on_remote_list(req, path, entries, error),
                ControllerEvent::Transfer(p) => {
                    if p.state == TransferState::Done {
                        self.files.on_transfer_done(&p, &self.handle);
                    }
                    let entry = self.transfers.entry(p.id).or_insert_with(|| p.clone());
                    let name = if p.name.is_empty() {
                        entry.name.clone()
                    } else {
                        p.name.clone()
                    };
                    *entry = TransferProgress { name, ..p };
                }
                ControllerEvent::Closed(reason) => self.closed = Some(reason),
            }
        }
    }

    fn sync_clipboard(&mut self) {
        if self.closed.is_some() || self.last_clipboard_check.elapsed() < CLIPBOARD_POLL {
            return;
        }
        self.last_clipboard_check = Instant::now();
        let Some(cb) = &mut self.clipboard else {
            return;
        };
        if let Ok(text) = cb.get_text() {
            if !text.is_empty() && self.last_clipboard.as_ref() != Some(&text) {
                self.last_clipboard = Some(text.clone());
                self.handle.send(ControllerCommand::Clipboard(text));
            }
        }
    }

    fn update_texture(&mut self, ctx: &egui::Context) {
        let mut fb = self.handle.frame.lock().unwrap();
        if fb.width == 0 {
            return;
        }
        let opts = egui::TextureOptions::LINEAR;
        let name = format!("remote-screen-{}", self.uid);
        match fb.take_dirty() {
            Dirty::None => {}
            Dirty::Full => {
                let img = egui::ColorImage::from_rgba_unmultiplied(
                    [fb.width as usize, fb.height as usize],
                    &fb.rgba,
                );
                match &mut self.texture {
                    Some(t) => t.set(img, opts),
                    None => self.texture = Some(ctx.load_texture(name, img, opts)),
                }
            }
            Dirty::Rect {
                x,
                y,
                width,
                height,
            } => match &mut self.texture {
                Some(t) => {
                    let img = egui::ColorImage::from_rgba_unmultiplied(
                        [width as usize, height as usize],
                        &fb.sub_image(x, y, width, height),
                    );
                    t.set_partial([x as usize, y as usize], img, opts);
                }
                None => {
                    let full = egui::ColorImage::from_rgba_unmultiplied(
                        [fb.width as usize, fb.height as usize],
                        &fb.rgba,
                    );
                    self.texture = Some(ctx.load_texture(name, full, opts));
                }
            },
        }
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        self.fullscreen = on;
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(on));
    }

    /// Session contents (toolbar and screen) in the panels of the current viewport.
    /// Returns `false` when the user leaves the session.
    pub fn ui(&mut self, ctx: &egui::Context) -> bool {
        self.update_texture(ctx);
        if let Some(fs) = ctx.input(|i| i.viewport().fullscreen) {
            self.fullscreen = fs;
        }
        // Keys belong to the remote computer: never let Tab focus a toolbar button that
        // a following Space/Enter would then click.
        ctx.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
        let mut keep = true;

        if !self.fullscreen {
            self.toolbar_rect = None;
            egui::TopBottomPanel::top("session-toolbar").show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| keep &= self.toolbar(ui));
            });
        } else {
            let pointer = ctx.input(|i| i.pointer.hover_pos());
            let reveal = pointer.is_some_and(|p| {
                p.y <= REVEAL_ZONE || self.toolbar_rect.is_some_and(|r| r.expand(8.0).contains(p))
            });
            if reveal {
                let area = egui::Area::new(egui::Id::new(("fs-toolbar", self.uid)))
                    .anchor(egui::Align2::CENTER_TOP, [0.0, 0.0])
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        egui::Frame::popup(ui.style()).show(ui, |ui| {
                            ui.horizontal(|ui| keep &= self.toolbar(ui));
                        });
                    });
                self.toolbar_rect = Some(area.response.rect);
            } else {
                self.toolbar_rect = None;
            }
        }

        if let Some(reason) = self.closed.clone() {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() / 3.0);
                    ui.heading("Сеанс завершён");
                    ui.label(reason);
                    ui.add_space(12.0);
                    let label = if self.windowed {
                        "Закрыть окно"
                    } else {
                        "Закрыть вкладку"
                    };
                    if ui.button(label).clicked() {
                        keep = false;
                    }
                });
            });
            return keep;
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(egui::Color32::from_gray(20)))
            .show(ctx, |ui| {
                let Some(tex) = &self.texture else {
                    ui.centered_and_justified(|ui| {
                        ui.spinner();
                    });
                    return;
                };
                let tex_size = tex.size_vec2();
                let id = tex.id();
                if self.fit {
                    let full = ui.available_rect_before_wrap();
                    let scale = (full.width() / tex_size.x).min(full.height() / tex_size.y);
                    let rect = Rect::from_center_size(full.center(), tex_size * scale);
                    let response = ui.allocate_rect(full, Sense::click_and_drag());
                    paint(ui, id, rect);
                    self.forward_input(ctx, rect, tex_size, response.hovered());
                } else {
                    let size = tex_size / ctx.pixels_per_point();
                    egui::ScrollArea::both()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let (rect, response) =
                                ui.allocate_exact_size(size, Sense::click_and_drag());
                            paint(ui, id, rect);
                            self.forward_input(ctx, rect, tex_size, response.hovered());
                        });
                }
            });
        keep
    }

    /// Toolbar contents; returns `false` when "disconnect" was pressed.
    fn toolbar(&mut self, ui: &mut egui::Ui) -> bool {
        let mut keep = true;
        ui.strong(format_id(&self.peer_id));
        if let Some(info) = &self.info {
            ui.label(format!("{} ({})", info.hostname, info.os));
            if info.displays.len() > 1 {
                ui.separator();
                ui.label("Экран:");
                for (i, d) in info.displays.iter().enumerate() {
                    let all = d.name == ALL_MONITORS;
                    let label = if all {
                        "Все".to_string()
                    } else {
                        format!("🖵 {}", i + 1)
                    };
                    let hint = if all {
                        format!("Все мониторы сразу ({}×{})", d.width, d.height)
                    } else {
                        format!(
                            "Монитор {} — {}×{}{}",
                            i + 1,
                            d.width,
                            d.height,
                            if d.primary { ", основной" } else { "" }
                        )
                    };
                    let current = i as u32 == info.current_display;
                    if ui
                        .selectable_label(current, label)
                        .on_hover_text(hint)
                        .clicked()
                        && !current
                    {
                        self.handle.send(ControllerCommand::SelectDisplay(i as u32));
                    }
                }
            }
        }
        ui.separator();
        if ui
            .button("Ctrl+Alt+Del")
            .on_hover_text("Работает при установленной на удалённом компьютере службе MyDesk")
            .clicked()
        {
            self.handle.send(ControllerCommand::CtrlAltDel);
        }
        ui.toggle_value(&mut self.files.open, "🗀 Файлы");
        ui.toggle_value(&mut self.capture_keyboard, "⌨ Клавиши")
            .on_hover_text(
                "Передавать нажатия клавиш на удалённый компьютер. \
                 Когда выключено, Ctrl+Tab и Ctrl+Shift+Tab переключают вкладки сеансов.",
            );
        if ui
            .button(if self.fit { "Вписать" } else { "1:1" })
            .on_hover_text("Масштаб: вписать в окно или пиксель в пиксель")
            .clicked()
        {
            self.fit = !self.fit;
        }
        let ctx = ui.ctx().clone();
        let (fs_label, fs_hint) = if self.fullscreen {
            ("⛶ Окно", "Выйти из полноэкранного режима")
        } else {
            (
                "⛶ Полный экран",
                "В полноэкранном режиме панель появляется у верхнего края экрана",
            )
        };
        if ui.button(fs_label).on_hover_text(fs_hint).clicked() {
            self.set_fullscreen(&ctx, !self.fullscreen);
        }
        let (move_label, move_hint) = if self.windowed {
            (
                "🗖 Во вкладку",
                "Перенести сеанс во вкладку общего окна сеансов",
            )
        } else {
            ("🗖 В отдельном окне", "Открыть сеанс в отдельном окне")
        };
        if ui.button(move_label).on_hover_text(move_hint).clicked() {
            self.set_windowed(&ctx, !self.windowed);
        }
        ui.separator();
        let label = if self.closed.is_some() {
            "Закрыть"
        } else {
            "Отключиться"
        };
        if ui.button(label).clicked() {
            self.disconnect();
            keep = false;
        }
        keep
    }

    fn forward_input(&mut self, ctx: &egui::Context, rect: Rect, tex: egui::Vec2, hovered: bool) {
        let (events, mods, focused) = ctx.input(|i| (i.events.clone(), i.modifiers, i.focused));
        let keyboard = self.capture_keyboard && focused && !ctx.wants_keyboard_input();
        // `hovered` is false while a popup or the fullscreen toolbar covers the image.
        let over_image = |p: Pos2| hovered && rect.contains(p);
        let to_remote = |p: Pos2| -> (i32, i32) {
            let x = ((p.x - rect.min.x) / rect.width() * tex.x).clamp(0.0, tex.x - 1.0);
            let y = ((p.y - rect.min.y) / rect.height() * tex.y).clamp(0.0, tex.y - 1.0);
            (x as i32, y as i32)
        };

        // Modifiers are not reported as key events by egui: send their transitions.
        let wanted = if keyboard { mods } else { Modifiers::NONE };
        for (was, now, code) in [
            (self.sent_mods.shift, wanted.shift, VK_SHIFT),
            (self.sent_mods.ctrl, wanted.ctrl, VK_CONTROL),
            (self.sent_mods.alt, wanted.alt, VK_MENU),
        ] {
            if was != now {
                self.key(code, now);
            }
        }
        self.sent_mods = wanted;
        if !focused {
            self.release_buttons();
        }

        for ev in events {
            match ev {
                Event::PointerMoved(pos) if over_image(pos) || !self.pressed.is_empty() => {
                    let p = to_remote(pos);
                    if self.last_pointer != Some(p) {
                        self.last_pointer = Some(p);
                        self.handle.send(ControllerCommand::Mouse(MouseEvent::Move {
                            x: p.0,
                            y: p.1,
                        }));
                    }
                }
                Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    ..
                } => {
                    let button = match button {
                        PointerButton::Primary => MouseButton::Left,
                        PointerButton::Secondary => MouseButton::Right,
                        PointerButton::Middle => MouseButton::Middle,
                        PointerButton::Extra1 => MouseButton::Back,
                        PointerButton::Extra2 => MouseButton::Forward,
                    };
                    // Presses only over the image; releases only for buttons we pressed.
                    if pressed && !over_image(pos) || !pressed && !self.pressed.remove(&button) {
                        continue;
                    }
                    if pressed {
                        self.pressed.insert(button);
                    }
                    let (x, y) = to_remote(pos);
                    self.handle
                        .send(ControllerCommand::Mouse(MouseEvent::Button {
                            button,
                            down: pressed,
                            x,
                            y,
                        }));
                }
                Event::MouseWheel { unit, delta, .. } if hovered => {
                    let factor = match unit {
                        MouseWheelUnit::Line => WHEEL_DELTA,
                        MouseWheelUnit::Point => WHEEL_DELTA / 50.0,
                        MouseWheelUnit::Page => WHEEL_DELTA * 3.0,
                    };
                    let dy = (delta.y * factor).round() as i32;
                    let dx = (-delta.x * factor).round() as i32;
                    if dx != 0 || dy != 0 {
                        self.handle
                            .send(ControllerCommand::Mouse(MouseEvent::Wheel { dx, dy }));
                    }
                }
                Event::Key {
                    key,
                    physical_key,
                    pressed,
                    ..
                } if keyboard => {
                    if let Some(code) = vk(physical_key.unwrap_or(key)) {
                        self.key(code, pressed);
                    }
                }
                // egui-winit turns these shortcuts into dedicated events instead of keys.
                Event::Copy if keyboard => self.tap(0x43),
                Event::Cut if keyboard => self.tap(0x58),
                Event::Paste(_) if keyboard => self.tap(0x56),
                _ => {}
            }
        }
    }

    /// Releases modifiers and mouse buttons held on the remote side, e.g. when the
    /// session tab is left.
    pub fn release_input(&mut self) {
        for (held, code) in [
            (self.sent_mods.shift, VK_SHIFT),
            (self.sent_mods.ctrl, VK_CONTROL),
            (self.sent_mods.alt, VK_MENU),
        ] {
            if held {
                self.key(code, false);
            }
        }
        self.sent_mods = Modifiers::NONE;
        self.release_buttons();
    }

    fn release_buttons(&mut self) {
        for button in std::mem::take(&mut self.pressed) {
            self.handle
                .send(ControllerCommand::Mouse(MouseEvent::Button {
                    button,
                    down: false,
                    x: -1,
                    y: -1,
                }));
        }
    }

    fn key(&self, code: u16, down: bool) {
        self.handle
            .send(ControllerCommand::Key(KeyEvent { vk: code, down }));
    }

    fn tap(&self, code: u16) {
        self.key(code, true);
        self.key(code, false);
    }
}

fn paint(ui: &egui::Ui, id: egui::TextureId, rect: Rect) {
    ui.painter().image(
        id,
        rect,
        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
        egui::Color32::WHITE,
    );
}
