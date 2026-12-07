//! Two-pane file manager window shown during a session.

use std::collections::BTreeMap;
use std::path::PathBuf;

use eframe::egui;
use mydesk_core::controller::{ControllerCommand, ControllerHandle};
use mydesk_core::files::{join_path, list_dir, parent_path, TransferProgress, TransferState};
use mydesk_proto::messages::FileEntry;

use super::icon;

const LOCAL_SEP: char = std::path::MAIN_SEPARATOR;

#[derive(Default)]
struct Pane {
    path: String,
    entries: Vec<FileEntry>,
    error: Option<String>,
    selected: Option<String>,
}

pub struct FilesWindow {
    pub open: bool,
    local: Pane,
    remote: Pane,
    remote_req: u32,
    remote_loading: bool,
    started: bool,
}

impl Default for FilesWindow {
    fn default() -> Self {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_default();
        let mut w = Self {
            open: false,
            local: Pane {
                path: home,
                ..Default::default()
            },
            remote: Pane::default(),
            remote_req: 0,
            remote_loading: false,
            started: false,
        };
        w.refresh_local();
        w
    }
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["Б", "КБ", "МБ", "ГБ", "ТБ"];
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[0])
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

impl FilesWindow {
    fn refresh_local(&mut self) {
        match list_dir(&self.local.path) {
            Ok(e) => {
                self.local.entries = e;
                self.local.error = None;
            }
            Err(e) => {
                self.local.entries.clear();
                self.local.error = Some(format!("{e:#}"));
            }
        }
        self.local.selected = None;
    }

    fn refresh_remote(&mut self, handle: &ControllerHandle) {
        self.remote_req = handle.next_id();
        self.remote_loading = true;
        handle.send(ControllerCommand::ListRemote {
            req: self.remote_req,
            path: self.remote.path.clone(),
        });
    }

    pub fn on_remote_list(
        &mut self,
        req: u32,
        path: String,
        entries: Vec<FileEntry>,
        error: Option<String>,
    ) {
        if req != self.remote_req {
            return;
        }
        self.remote_loading = false;
        self.remote.path = path;
        self.remote.entries = entries;
        self.remote.error = error;
        self.remote.selected = None;
    }

    /// Refreshes the destination pane when a transfer finishes.
    pub fn on_transfer_done(&mut self, p: &TransferProgress, handle: &ControllerHandle) {
        if p.state != TransferState::Done || !self.open {
            return;
        }
        if p.outgoing {
            self.refresh_remote(handle);
        } else {
            self.refresh_local();
        }
    }

    /// Shows the file manager in its own OS window while `open`.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        id: impl std::hash::Hash,
        title: &str,
        handle: &ControllerHandle,
        remote_sep: char,
        transfers: &BTreeMap<u32, TransferProgress>,
    ) {
        if !self.open {
            return;
        }
        if !self.started {
            self.started = true;
            self.refresh_remote(handle);
        }
        let builder = icon::window(title, [860.0, 580.0]).with_min_inner_size([560.0, 360.0]);
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of(id),
            builder,
            |ctx, _class| {
                if icon::close_requested(ctx) {
                    self.open = false;
                    return;
                }
                if !transfers.is_empty() {
                    egui::TopBottomPanel::bottom("transfers")
                        .resizable(true)
                        .default_height(130.0)
                        .show(ctx, |ui| {
                            ui.strong("Передачи");
                            egui::ScrollArea::vertical()
                                .id_salt("transfers")
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    for p in transfers.values().rev() {
                                        transfer_row(ui, p);
                                    }
                                });
                        });
                }
                egui::CentralPanel::default().show(ctx, |ui| self.panes(ui, handle, remote_sep));
            },
        );
    }

    fn panes(&mut self, ui: &mut egui::Ui, handle: &ControllerHandle, remote_sep: char) {
        const MIDDLE: f32 = 120.0;
        let spacing = ui.spacing().item_spacing.x * 2.0;
        let pane_width = ((ui.available_width() - MIDDLE - spacing) / 2.0).max(180.0);
        let height = ui.available_height();
        let column = |align| egui::Layout::top_down(align);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                [pane_width, height].into(),
                column(egui::Align::Min),
                |ui| {
                    ui.set_width(pane_width);
                    ui.strong("Этот компьютер");
                    if let Some(nav) = pane_ui(ui, "local", &mut self.local, LOCAL_SEP, false) {
                        self.local.path = nav;
                        self.refresh_local();
                    }
                },
            );
            ui.allocate_ui_with_layout(
                [MIDDLE, height].into(),
                column(egui::Align::Center),
                |ui| {
                    ui.set_width(MIDDLE);
                    ui.add_space(height / 3.0);
                    let local_file = self.local.selected.as_ref().filter(|n| {
                        self.local
                            .entries
                            .iter()
                            .any(|e| &e.name == *n && !e.is_dir)
                    });
                    let can_upload = local_file.is_some() && !self.remote.path.is_empty();
                    if ui
                        .add_enabled(can_upload, egui::Button::new("Отправить ➡"))
                        .on_disabled_hover_text("Выберите файл слева и папку справа")
                        .clicked()
                    {
                        let name = local_file.cloned().unwrap_or_default();
                        handle.send(ControllerCommand::Upload {
                            id: handle.next_id(),
                            local: PathBuf::from(join_path(&self.local.path, &name, LOCAL_SEP)),
                            remote_dir: self.remote.path.clone(),
                        });
                    }
                    ui.add_space(8.0);
                    let remote_file = self.remote.selected.as_ref().filter(|n| {
                        self.remote
                            .entries
                            .iter()
                            .any(|e| &e.name == *n && !e.is_dir)
                    });
                    let can_download = remote_file.is_some() && !self.local.path.is_empty();
                    if ui
                        .add_enabled(can_download, egui::Button::new("⬅ Скачать"))
                        .on_disabled_hover_text("Выберите файл справа и папку слева")
                        .clicked()
                    {
                        let name = remote_file.cloned().unwrap_or_default();
                        handle.send(ControllerCommand::Download {
                            id: handle.next_id(),
                            remote: join_path(&self.remote.path, &name, remote_sep),
                            local_dir: PathBuf::from(&self.local.path),
                        });
                    }
                },
            );
            ui.allocate_ui_with_layout(
                [pane_width, height].into(),
                column(egui::Align::Min),
                |ui| {
                    ui.set_width(pane_width);
                    ui.horizontal(|ui| {
                        ui.strong("Удалённый компьютер");
                        if self.remote_loading {
                            ui.spinner();
                        }
                    });
                    if let Some(nav) = pane_ui(ui, "remote", &mut self.remote, remote_sep, true) {
                        self.remote.path = nav;
                        self.refresh_remote(handle);
                    }
                },
            );
        });
    }
}

/// Draws a pane; returns a path to navigate to.
fn pane_ui(
    ui: &mut egui::Ui,
    id: &str,
    pane: &mut Pane,
    sep: char,
    remote: bool,
) -> Option<String> {
    let mut nav = None;
    ui.horizontal(|ui| {
        if ui
            .add_enabled(!pane.path.is_empty(), egui::Button::new("⬆"))
            .on_hover_text("Вверх")
            .clicked()
        {
            nav = Some(parent_path(&pane.path, sep));
        }
        if ui.button("⟳").on_hover_text("Обновить").clicked() {
            nav = Some(pane.path.clone());
        }
        let shown = if pane.path.is_empty() {
            if remote || cfg!(windows) {
                "Диски".to_string()
            } else {
                "/".to_string()
            }
        } else {
            pane.path.clone()
        };
        ui.label(egui::RichText::new(shown).monospace());
    });
    if let Some(err) = &pane.error {
        ui.colored_label(ui.visuals().error_fg_color, err);
    }
    egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for e in &pane.entries {
                let label = if e.is_dir {
                    format!("🗀 {}", e.name)
                } else {
                    format!("🗋 {}   ({})", e.name, human_size(e.size))
                };
                let selected = pane.selected.as_deref() == Some(e.name.as_str());
                let r = ui.selectable_label(selected, label);
                if r.clicked() {
                    pane.selected = Some(e.name.clone());
                }
                if r.double_clicked() && e.is_dir {
                    nav = Some(join_path(&pane.path, &e.name, sep));
                }
            }
        });
    nav
}

fn transfer_row(ui: &mut egui::Ui, p: &TransferProgress) {
    ui.horizontal(|ui| {
        ui.label(if p.outgoing { "➡" } else { "⬅" });
        ui.label(&p.name);
        match &p.state {
            TransferState::Running => {
                let frac = if p.total == 0 {
                    0.0
                } else {
                    p.done as f32 / p.total as f32
                };
                ui.add(
                    egui::ProgressBar::new(frac)
                        .desired_width(200.0)
                        .text(format!("{} / {}", human_size(p.done), human_size(p.total))),
                );
            }
            TransferState::Done => {
                ui.label(format!("готово, {}", human_size(p.total)));
            }
            TransferState::Failed(e) => {
                ui.colored_label(ui.visuals().error_fg_color, format!("ошибка: {e}"));
            }
        }
    });
}
