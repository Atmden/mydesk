//! Look of the MyDesk windows: the dark blue palette of the site, system fonts and a few
//! reusable widgets (cards, captions, accent buttons, status pills).

use eframe::egui::{
    self, Color32, FontData, FontDefinitions, FontFamily, FontId, Margin, RichText, Rounding,
    Stroke, TextStyle, Vec2,
};

pub const BG: Color32 = Color32::from_rgb(0x0b, 0x12, 0x20);
pub const PANEL: Color32 = Color32::from_rgb(0x0f, 0x18, 0x2b);
pub const CARD: Color32 = Color32::from_rgb(0x13, 0x1d, 0x32);
pub const CARD_BORDER: Color32 = Color32::from_rgb(0x22, 0x2f, 0x49);
pub const ROW_HOVER: Color32 = Color32::from_rgb(0x19, 0x26, 0x40);
pub const INPUT_BG: Color32 = Color32::from_rgb(0x0a, 0x10, 0x1d);
pub const TEXT: Color32 = Color32::from_rgb(0xe8, 0xee, 0xf9);
pub const MUTED: Color32 = Color32::from_rgb(0x8d, 0x9b, 0xb5);
pub const ACCENT: Color32 = Color32::from_rgb(0x3b, 0x82, 0xf6);
pub const TEAL: Color32 = Color32::from_rgb(0x14, 0xb8, 0xa6);
pub const GREEN: Color32 = Color32::from_rgb(0x22, 0xc5, 0x5e);
pub const AMBER: Color32 = Color32::from_rgb(0xf5, 0x9e, 0x0b);
pub const RED: Color32 = Color32::from_rgb(0xef, 0x44, 0x44);

/// Font family for headings and accent buttons (a semibold face when available).
pub fn bold() -> FontFamily {
    FontFamily::Name("bold".into())
}

/// `Stroke::new` with a plain `f32` width (its generic width trips float inference).
pub fn stroke(width: f32, color: Color32) -> Stroke {
    Stroke::new(width, color)
}

/// First readable font file of `candidates`.
fn load_font(candidates: &[String]) -> Option<FontData> {
    candidates
        .iter()
        .find_map(|p| std::fs::read(p).ok())
        .map(FontData::from_owned)
}

fn fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    let win = |f: &str| format!("{windir}\\Fonts\\{f}");
    let (regular, semibold, mono) = (
        [
            win("segoeui.ttf"),
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf".into(),
        ],
        [
            win("seguisb.ttf"),
            win("segoeuib.ttf"),
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf".into(),
        ],
        [
            win("consola.ttf"),
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf".into(),
        ],
    );
    // egui's built-in fonts stay as fallbacks (they carry the icon glyphs).
    let fallback_prop = fonts.families[&FontFamily::Proportional].clone();
    let mut bold_family = fallback_prop.clone();
    if let Some(f) = load_font(&regular) {
        fonts.font_data.insert("ui".into(), f);
        fonts
            .families
            .get_mut(&FontFamily::Proportional)
            .unwrap()
            .insert(0, "ui".into());
        bold_family.insert(0, "ui".into());
    }
    if let Some(f) = load_font(&semibold) {
        fonts.font_data.insert("ui-bold".into(), f);
        bold_family.insert(0, "ui-bold".into());
    }
    // Arrows and similar symbols (➜ ⋯ ▾) exist only in egui's monospace font.
    for family in [
        &mut bold_family,
        fonts.families.get_mut(&FontFamily::Proportional).unwrap(),
    ] {
        family.push("Hack".into());
    }
    fonts.families.insert(bold(), bold_family);
    if let Some(f) = load_font(&mono) {
        fonts.font_data.insert("mono".into(), f);
        fonts
            .families
            .get_mut(&FontFamily::Monospace)
            .unwrap()
            .insert(0, "mono".into());
    }
    fonts
}

pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(fonts());
    // Always dark: eframe would otherwise switch to egui's light style on Windows with a
    // light system theme.
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Heading, FontId::new(19.0, bold())),
            (TextStyle::Body, FontId::new(14.5, FontFamily::Proportional)),
            (
                TextStyle::Button,
                FontId::new(14.5, FontFamily::Proportional),
            ),
            (
                TextStyle::Small,
                FontId::new(12.0, FontFamily::Proportional),
            ),
            (
                TextStyle::Monospace,
                FontId::new(14.0, FontFamily::Monospace),
            ),
        ]
        .into();
        let s = &mut style.spacing;
        s.item_spacing = Vec2::new(8.0, 8.0);
        s.button_padding = Vec2::new(12.0, 5.0);
        s.interact_size = Vec2::new(36.0, 28.0);
        s.window_margin = Margin::same(14.0);
        s.menu_margin = Margin::same(6.0);
        s.combo_height = 300.0;
        // Always visible, reasonably bright scroll bars that reserve their own space.
        s.scroll = egui::style::ScrollStyle {
            floating: true,
            bar_width: 8.0,
            floating_allocated_width: 10.0,
            bar_inner_margin: 2.0,
            foreground_color: true,
            dormant_background_opacity: 0.25,
            active_background_opacity: 0.4,
            interact_background_opacity: 0.6,
            dormant_handle_opacity: 0.4,
            active_handle_opacity: 0.6,
            interact_handle_opacity: 0.85,
            ..egui::style::ScrollStyle::floating()
        };
        s.icon_width = 16.0;
        s.icon_width_inner = 9.0;

        let v = &mut style.visuals;
        *v = egui::Visuals::dark();
        v.override_text_color = None;
        v.panel_fill = BG;
        v.window_fill = PANEL;
        v.extreme_bg_color = INPUT_BG;
        v.faint_bg_color = ROW_HOVER;
        v.code_bg_color = INPUT_BG;
        v.window_rounding = Rounding::same(12.0);
        v.menu_rounding = Rounding::same(10.0);
        v.window_stroke = stroke(1.0, CARD_BORDER);
        v.hyperlink_color = TEAL;
        v.error_fg_color = Color32::from_rgb(0xf8, 0x71, 0x71);
        v.warn_fg_color = AMBER;
        v.selection.bg_fill = ACCENT.linear_multiply(0.45);
        v.selection.stroke = stroke(1.0, TEXT);
        v.text_cursor.stroke = stroke(2.0, ACCENT);
        v.popup_shadow.color = Color32::from_black_alpha(120);
        v.window_shadow.color = Color32::from_black_alpha(120);

        let rounding = Rounding::same(6.0);
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = CARD;
        w.noninteractive.weak_bg_fill = CARD;
        w.noninteractive.bg_stroke = stroke(1.0, CARD_BORDER);
        w.noninteractive.fg_stroke = stroke(1.0, Color32::from_rgb(0xc8, 0xd2, 0xe3));
        w.noninteractive.rounding = rounding;

        w.inactive.bg_fill = Color32::from_rgb(0x1c, 0x29, 0x44);
        w.inactive.weak_bg_fill = Color32::from_rgb(0x1c, 0x29, 0x44);
        w.inactive.bg_stroke = stroke(1.0, Color32::from_rgb(0x2a, 0x3a, 0x5a));
        w.inactive.fg_stroke = stroke(1.0, TEXT);
        w.inactive.rounding = rounding;
        w.inactive.expansion = 0.0;

        w.hovered.bg_fill = Color32::from_rgb(0x24, 0x34, 0x55);
        w.hovered.weak_bg_fill = Color32::from_rgb(0x24, 0x34, 0x55);
        w.hovered.bg_stroke = stroke(1.0, Color32::from_rgb(0x4a, 0x6f, 0xb0));
        w.hovered.fg_stroke = stroke(1.5, Color32::WHITE);
        w.hovered.rounding = rounding;
        w.hovered.expansion = 0.0;

        w.active.bg_fill = Color32::from_rgb(0x2c, 0x40, 0x68);
        w.active.weak_bg_fill = Color32::from_rgb(0x2c, 0x40, 0x68);
        w.active.bg_stroke = stroke(1.0, ACCENT);
        w.active.fg_stroke = stroke(1.5, Color32::WHITE);
        w.active.rounding = rounding;
        w.active.expansion = 0.0;

        w.open = w.active;
    });
}

/// A rounded block on the window background; takes the full available width.
pub fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::none()
        .fill(CARD)
        .stroke(stroke(1.0, CARD_BORDER))
        .rounding(Rounding::same(14.0))
        .inner_margin(Margin::symmetric(18.0, 16.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

pub fn title(text: impl Into<String>) -> RichText {
    RichText::new(text).family(bold()).size(16.0).color(TEXT)
}

/// Small upper-case label above a value or a field.
pub fn caption(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text.to_uppercase())
            .size(11.0)
            .color(MUTED)
            .extra_letter_spacing(0.8),
    );
}

pub fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text).color(MUTED)
}

/// Filled button in `color` with white text.
pub fn filled_button(text: impl Into<String>, color: Color32) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text).family(bold()).color(Color32::WHITE))
        .fill(color)
        .stroke(Stroke::NONE)
}

pub fn primary_button(text: impl Into<String>) -> egui::Button<'static> {
    filled_button(text, ACCENT)
}

/// Text field with comfortable padding.
pub fn input(edit: egui::TextEdit<'_>) -> egui::TextEdit<'_> {
    edit.margin(Margin::symmetric(8.0, 5.0))
}

/// Icons of [`tool_button`], painted (no font dependency).
#[derive(Clone, Copy, PartialEq)]
pub enum Icon {
    Copy,
    Refresh,
    Check,
    Close,
    Gear,
}

/// What a [`tool_button`] shows besides its icon.
#[derive(Clone, Copy, PartialEq)]
pub enum ToolState {
    Idle,
    /// The action is running: the icon spins (`t` is the time since the click, s).
    Busy(f32),
    /// The action succeeded `t` seconds ago: a green check mark for a moment.
    Done(f32),
}

/// How long [`ToolState::Done`] is shown.
pub const DONE_SECS: f32 = 1.4;

/// Square icon button with hover, press and result feedback.
pub fn tool_button(ui: &mut egui::Ui, icon: Icon, state: ToolState) -> egui::Response {
    let size = Vec2::splat(30.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let enabled = ui.is_enabled();
    let hovered = enabled && response.hovered();
    let pressed = hovered && response.is_pointer_button_down_on();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let done = match state {
        ToolState::Done(t) if t < DONE_SECS => Some(1.0 - t / DONE_SECS),
        _ => None,
    };
    let fill = if let Some(k) = done {
        GREEN.gamma_multiply(0.22 * k.min(1.0))
    } else if pressed {
        Color32::from_rgb(0x2c, 0x40, 0x68)
    } else if hovered {
        Color32::from_rgb(0x24, 0x34, 0x55)
    } else {
        Color32::TRANSPARENT
    };
    let painter = ui.painter();
    painter.rect_filled(rect, Rounding::same(8.0), fill);
    if hovered && done.is_none() {
        painter.rect_stroke(
            rect,
            Rounding::same(8.0),
            stroke(1.0, Color32::from_rgb(0x3a, 0x55, 0x85)),
        );
    }
    let color = if done.is_some() {
        GREEN
    } else if !enabled {
        MUTED.gamma_multiply(0.4)
    } else if hovered || matches!(state, ToolState::Busy(_)) {
        Color32::WHITE
    } else {
        MUTED
    };
    let scale = if pressed { 0.85 } else { 1.0 };
    let center = rect.center()
        + if pressed {
            Vec2::new(0.0, 0.5)
        } else {
            Vec2::ZERO
        };
    let icon = if done.is_some() { Icon::Check } else { icon };
    let spin = match state {
        ToolState::Busy(t) => t * std::f32::consts::TAU * 1.6,
        _ => 0.0,
    };
    paint_icon(painter, icon, center, 7.0 * scale, spin, color);
    if done.is_some() || matches!(state, ToolState::Busy(_)) {
        ui.ctx().request_repaint();
    }
    response
}

/// Paints `icon` of radius `r` around `c`.
pub fn paint_icon(
    painter: &egui::Painter,
    icon: Icon,
    c: egui::Pos2,
    r: f32,
    angle: f32,
    color: Color32,
) {
    let line = stroke(1.6, color);
    match icon {
        Icon::Copy => {
            let back =
                egui::Rect::from_min_size(c + Vec2::new(-r, -r), Vec2::new(r * 1.35, r * 1.55));
            let front = back.translate(Vec2::splat(r * 0.65));
            // Only the part of the back sheet that the front one does not cover.
            let g = 2.0;
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(front.min.x - g, back.max.y),
                    back.left_bottom(),
                    back.left_top(),
                    back.right_top(),
                    egui::pos2(back.max.x, front.min.y - g),
                ],
                line,
            ));
            painter.rect_stroke(front, Rounding::same(2.5), line);
        }
        Icon::Refresh => {
            let (start, end) = (0.35_f32, 5.4_f32);
            let n = 24;
            let point = |a: f32| {
                let a = a + angle;
                c + Vec2::new(a.cos(), a.sin()) * r
            };
            let points: Vec<_> = (0..=n)
                .map(|i| point(start + (end - start) * i as f32 / n as f32))
                .collect();
            painter.add(egui::Shape::line(points, line));
            // Arrow head at the end of the arc, along its direction.
            let tip = point(end);
            let a = end + angle;
            let tangent = Vec2::new(-a.sin(), a.cos());
            let normal = Vec2::new(a.cos(), a.sin());
            let h = r * 0.6;
            painter.add(egui::Shape::convex_polygon(
                vec![
                    tip + tangent * h,
                    tip - normal * h * 0.75,
                    tip + normal * h * 0.75,
                ],
                color,
                Stroke::NONE,
            ));
        }
        Icon::Check => {
            painter.add(egui::Shape::line(
                vec![
                    c + Vec2::new(-r * 0.8, 0.0),
                    c + Vec2::new(-r * 0.25, r * 0.6),
                    c + Vec2::new(r * 0.85, -r * 0.6),
                ],
                stroke(2.0, color),
            ));
        }
        Icon::Close => {
            let d = r * 0.65;
            painter.line_segment([c + Vec2::new(-d, -d), c + Vec2::new(d, d)], line);
            painter.line_segment([c + Vec2::new(-d, d), c + Vec2::new(d, -d)], line);
        }
        Icon::Gear => {
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::FRAC_PI_4 + angle;
                let dir = Vec2::new(a.cos(), a.sin());
                painter.line_segment([c + dir * r * 0.6, c + dir * r * 1.05], stroke(2.4, color));
            }
            painter.circle_stroke(c, r * 0.62, stroke(1.8, color));
            painter.circle_filled(c, r * 0.22, color);
        }
    }
}

/// Coloured dot followed by text, on a dark rounded background.
pub fn pill(ui: &mut egui::Ui, color: Color32, text: &str) -> egui::Response {
    let [r, g, b, _] = color.to_array();
    egui::Frame::none()
        .fill(Color32::from_rgba_unmultiplied(r, g, b, 28))
        .stroke(stroke(1.0, Color32::from_rgba_unmultiplied(r, g, b, 60)))
        .rounding(Rounding::same(20.0))
        .inner_margin(Margin::symmetric(10.0, 3.0))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.horizontal(|ui| {
                // Right-to-left parents reverse the order: the dot must stay first.
                let rtl = ui.layout().prefer_right_to_left();
                let label = |ui: &mut egui::Ui| {
                    ui.label(RichText::new(text).size(12.5).color(TEXT));
                };
                if rtl {
                    label(ui);
                }
                let (dot, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                ui.painter().circle_filled(dot.center(), 4.0, color);
                if !rtl {
                    label(ui);
                }
            });
        })
        .response
}

/// Round badge with the first letter of `name`; the colour is derived from `seed`.
pub fn avatar(ui: &mut egui::Ui, name: &str, seed: &str, size: f32) {
    const COLORS: [Color32; 6] = [
        Color32::from_rgb(0x3b, 0x82, 0xf6),
        Color32::from_rgb(0x14, 0xb8, 0xa6),
        Color32::from_rgb(0x8b, 0x5c, 0xf6),
        Color32::from_rgb(0xf5, 0x9e, 0x0b),
        Color32::from_rgb(0xec, 0x48, 0x99),
        Color32::from_rgb(0x22, 0xc5, 0x5e),
    ];
    let hash = seed
        .bytes()
        .fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(b as usize));
    let color = COLORS[hash % COLORS.len()];
    let letter = name
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().collect::<String>())
        .unwrap_or_else(|| "?".into());
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    let painter = ui.painter();
    painter.circle_filled(rect.center(), size / 2.0, color.linear_multiply(0.25));
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        letter,
        FontId::new(size * 0.45, bold()),
        color,
    );
}

/// Splits the remaining space of `ui` into two equal columns (laid out top-down) and
/// reserves it in `ui`.
pub fn columns(ui: &mut egui::Ui, gap: f32) -> (egui::Ui, egui::Ui) {
    let rect = ui.available_rect_before_wrap();
    let width = (rect.width() - gap) / 2.0;
    let column = |x: f32| {
        egui::Rect::from_min_size(egui::pos2(x, rect.min.y), Vec2::new(width, rect.height()))
    };
    let layout = egui::Layout::top_down(egui::Align::Min);
    let left = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(column(rect.min.x))
            .layout(layout),
    );
    let right = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(column(rect.min.x + width + gap))
            .layout(layout),
    );
    ui.allocate_rect(rect, egui::Sense::hover());
    (left, right)
}
