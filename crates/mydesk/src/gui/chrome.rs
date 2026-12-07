//! Window frame of the MyDesk windows.
//!
//! On Windows the windows are borderless by default: an own title bar (logo, title,
//! drag to move, minimize / maximize / close), resizing by the edges, corners rounded by
//! Windows 11. They are drawn with Direct3D (wgpu): with OpenGL some systems showed
//! borderless windows shifted by the size of the standard frame, so clicks landed above
//! the widgets. If Direct3D is not available, MyDesk starts with OpenGL and the standard
//! frame (`gui::run`); the main window then adds its own header under it.
//!
//! `MYDESK_SYSTEM_FRAME=1` forces the standard frame, `MYDESK_BORDERLESS=1` the own one.

use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui::{
    self, Align, Color32, CursorIcon, Id, Layout, Rect, ResizeDirection, Rounding, Sense,
    UiBuilder, Vec2, ViewportCommand,
};

use super::{icon, theme};

pub const TITLE_HEIGHT: f32 = 46.0;

static SYSTEM_FRAME: AtomicBool = AtomicBool::new(true);

/// Whether the standard system frame is used (see the module docs).
pub fn system_frame() -> bool {
    SYSTEM_FRAME.load(Ordering::Relaxed)
}

/// Chooses the frame for the windows created from now on.
pub fn set_system_frame(system: bool) {
    SYSTEM_FRAME.store(system, Ordering::Relaxed);
}

/// Frame forced by the environment: `Some(true)` for the standard one.
pub fn frame_override() -> Option<bool> {
    let set = |name| std::env::var(name).is_ok_and(|v| !v.is_empty() && v != "0");
    if set("MYDESK_SYSTEM_FRAME") {
        Some(true)
    } else if set("MYDESK_BORDERLESS") {
        Some(false)
    } else {
        None
    }
}

/// Viewport builder for a window drawn with [`show`].
pub fn builder(title: impl Into<String>, size: [f32; 2]) -> egui::ViewportBuilder {
    icon::window(title, size).with_decorations(system_frame())
}

pub struct Options<'a> {
    pub title: &'a str,
    pub logo: Option<egui::TextureId>,
    pub minimize: bool,
    pub maximize: bool,
    pub resizable: bool,
    /// With the system frame: show the own header bar (logo, title, extra widgets).
    pub header: bool,
}

/// Draws the window. `extra` adds widgets to the title bar (right-aligned, left of the
/// window buttons); `contents` fills the rest. Returns `true` if the close button was
/// pressed (the caller decides what closing means).
pub fn show(
    ctx: &egui::Context,
    opts: Options<'_>,
    extra: impl FnOnce(&mut egui::Ui),
    contents: impl FnOnce(&mut egui::Ui),
) -> bool {
    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    let own = !system_frame();
    let frame = egui::Frame::none().fill(theme::BG);
    let mut close = false;
    egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
        let app_rect = ui.max_rect();
        let height = if own || opts.header {
            TITLE_HEIGHT
        } else {
            0.0
        };
        let title_rect = Rect::from_min_max(
            app_rect.min,
            egui::pos2(app_rect.max.x, app_rect.min.y + height),
        );
        if height > 0.0 {
            close = title_bar(ui, title_rect, maximized, own, &opts, extra);
        }
        let content_rect =
            Rect::from_min_max(egui::pos2(app_rect.min.x, title_rect.max.y), app_rect.max);
        let mut content = ui.new_child(
            UiBuilder::new()
                .max_rect(content_rect)
                .layout(Layout::top_down(Align::Min)),
        );
        content.set_clip_rect(content_rect);
        contents(&mut content);
        if own && opts.resizable && !maximized {
            resize_edges(ui, app_rect);
            resize_grip(ui, app_rect);
        }
    });
    close
}

fn title_bar(
    ui: &mut egui::Ui,
    rect: Rect,
    maximized: bool,
    own: bool,
    opts: &Options<'_>,
    extra: impl FnOnce(&mut egui::Ui),
) -> bool {
    let painter = ui.painter();
    painter.rect_filled(rect, Rounding::ZERO, theme::PANEL);
    painter.line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        theme::stroke(1.0, theme::CARD_BORDER),
    );

    // Dragging the empty part of the bar moves the window.
    let drag = ui.interact(rect, Id::new("chrome-title"), Sense::click_and_drag());
    if own && drag.drag_started_by(egui::PointerButton::Primary) {
        ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
    }
    if own && opts.maximize && drag.double_clicked() {
        ui.ctx()
            .send_viewport_cmd(ViewportCommand::Maximized(!maximized));
    }

    let mut close = false;
    let inner = rect.shrink2(Vec2::new(14.0, 0.0));
    ui.allocate_new_ui(
        UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::left_to_right(Align::Center)),
        |ui| {
            if let Some(logo) = opts.logo {
                ui.add(
                    egui::Image::new(egui::load::SizedTexture::new(logo, Vec2::splat(24.0)))
                        .rounding(6.0),
                );
            }
            ui.label(theme::title(opts.title).size(15.5));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if !own {
                    extra(ui);
                    return;
                }
                if window_button(ui, Glyph::Close).clicked() {
                    close = true;
                }
                if opts.maximize
                    && window_button(
                        ui,
                        if maximized {
                            Glyph::Restore
                        } else {
                            Glyph::Maximize
                        },
                    )
                    .clicked()
                {
                    ui.ctx()
                        .send_viewport_cmd(ViewportCommand::Maximized(!maximized));
                }
                if opts.minimize && window_button(ui, Glyph::Minimize).clicked() {
                    ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true));
                }
                ui.add_space(6.0);
                extra(ui);
            });
        },
    );
    close
}

#[derive(Clone, Copy, PartialEq)]
enum Glyph {
    Minimize,
    Maximize,
    Restore,
    Close,
}

/// Title bar button with a painted glyph (no font dependency).
fn window_button(ui: &mut egui::Ui, glyph: Glyph) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(34.0, 28.0), Sense::click());
    let hovered = response.hovered();
    let painter = ui.painter();
    if hovered {
        let fill = if glyph == Glyph::Close {
            theme::RED
        } else {
            Color32::from_rgb(0x24, 0x34, 0x55)
        };
        painter.rect_filled(rect, Rounding::same(7.0), fill);
    }
    let color = if hovered {
        Color32::WHITE
    } else {
        theme::MUTED
    };
    let stroke = theme::stroke(1.3, color);
    let c = rect.center();
    let s = 5.0;
    match glyph {
        Glyph::Minimize => {
            painter.line_segment([c + Vec2::new(-s, 0.0), c + Vec2::new(s, 0.0)], stroke);
        }
        Glyph::Maximize => {
            painter.rect_stroke(
                Rect::from_center_size(c, Vec2::splat(2.0 * s)),
                Rounding::same(1.5),
                stroke,
            );
        }
        Glyph::Restore => {
            let back = Rect::from_center_size(c + Vec2::new(1.5, -1.5), Vec2::splat(1.6 * s));
            let front = Rect::from_center_size(c + Vec2::new(-1.5, 1.5), Vec2::splat(1.6 * s));
            painter.rect_stroke(back, Rounding::same(1.5), stroke);
            painter.rect_filled(front, Rounding::same(1.5), theme::PANEL);
            painter.rect_stroke(front, Rounding::same(1.5), stroke);
        }
        Glyph::Close => {
            painter.line_segment([c + Vec2::new(-s, -s), c + Vec2::new(s, s)], stroke);
            painter.line_segment([c + Vec2::new(-s, s), c + Vec2::new(s, -s)], stroke);
        }
    }
    response
}

/// Invisible strips along the window edges that resize it (a borderless window has no
/// system resize border).
fn resize_edges(ui: &mut egui::Ui, r: Rect) {
    use ResizeDirection::*;
    let w = 5.0;
    let c = 12.0;
    let zones = [
        (
            North,
            Rect::from_min_max(
                r.min + Vec2::new(c, 0.0),
                egui::pos2(r.max.x - c, r.min.y + w),
            ),
        ),
        (
            South,
            Rect::from_min_max(
                egui::pos2(r.min.x + c, r.max.y - w),
                r.max - Vec2::new(c, 0.0),
            ),
        ),
        (
            West,
            Rect::from_min_max(
                r.min + Vec2::new(0.0, c),
                egui::pos2(r.min.x + w, r.max.y - c),
            ),
        ),
        (
            East,
            Rect::from_min_max(
                egui::pos2(r.max.x - w, r.min.y + c),
                r.max - Vec2::new(0.0, c),
            ),
        ),
        (NorthWest, Rect::from_min_size(r.min, Vec2::splat(c))),
        (
            NorthEast,
            Rect::from_min_size(egui::pos2(r.max.x - c, r.min.y), Vec2::new(c, w)),
        ),
        (
            SouthWest,
            Rect::from_min_size(egui::pos2(r.min.x, r.max.y - c), Vec2::splat(c)),
        ),
    ];
    for (i, (dir, rect)) in zones.into_iter().enumerate() {
        let response = ui.interact(rect, Id::new(("chrome-edge", i)), Sense::drag());
        if response.hovered() || response.dragged() {
            ui.ctx().set_cursor_icon(match dir {
                North | South => CursorIcon::ResizeVertical,
                East | West => CursorIcon::ResizeHorizontal,
                NorthWest | SouthEast => CursorIcon::ResizeNwSe,
                NorthEast | SouthWest => CursorIcon::ResizeNeSw,
            });
        }
        if response.drag_started_by(egui::PointerButton::Primary) {
            ui.ctx()
                .send_viewport_cmd(ViewportCommand::BeginResize(dir));
        }
    }
}

/// Bottom-right corner that resizes the window.
fn resize_grip(ui: &mut egui::Ui, app_rect: Rect) {
    let size = 16.0;
    let rect = Rect::from_min_size(app_rect.max - Vec2::splat(size), Vec2::splat(size));
    let response = ui.interact(rect, Id::new("chrome-resize"), Sense::drag());
    if response.hovered() || response.dragged() {
        ui.ctx().set_cursor_icon(CursorIcon::ResizeNwSe);
    }
    if response.drag_started_by(egui::PointerButton::Primary) {
        ui.ctx()
            .send_viewport_cmd(ViewportCommand::BeginResize(ResizeDirection::SouthEast));
    }
    let painter = ui.painter();
    let color = theme::MUTED.gamma_multiply(0.6);
    for i in 1..=3 {
        let d = i as f32 * 4.0;
        painter.line_segment(
            [
                egui::pos2(rect.max.x - 3.0, rect.max.y - 3.0 - d),
                egui::pos2(rect.max.x - 3.0 - d, rect.max.y - 3.0),
            ],
            theme::stroke(1.0, color),
        );
    }
}
