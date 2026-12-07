//! Application icon for windows (the exe icon itself is embedded by build.rs).

use std::sync::{Arc, OnceLock};

use eframe::egui;

const ICON_SIZE: u32 = 64;

pub fn app_icon() -> Arc<egui::IconData> {
    static ICON: OnceLock<Arc<egui::IconData>> = OnceLock::new();
    ICON.get_or_init(|| {
        Arc::new(egui::IconData {
            rgba: include_bytes!("../../assets/icon-64.rgba").to_vec(),
            width: ICON_SIZE,
            height: ICON_SIZE,
        })
    })
    .clone()
}

/// Builder for a MyDesk OS window.
pub fn window(title: impl Into<String>, size: [f32; 2]) -> egui::ViewportBuilder {
    egui::ViewportBuilder::default()
        .with_title(title)
        .with_inner_size(size)
        .with_icon(app_icon())
}

pub fn close_requested(ctx: &egui::Context) -> bool {
    ctx.input(|i| i.viewport().close_requested())
}
