//! The main window: scan a folder, then explore it as a disk map and a
//! file table with breadcrumbs (the first M6 slice).

use std::sync::Arc;

use eframe::egui;
use radix_core::format;
use radix_core::labels::item_kind;
use radix_core::record::FileNodeRecord;
use radix_core::snapshot::{ScanOptions, ScanSnapshot};

use crate::chart_view::{ChartKind, ChartView};
use crate::scan::{ScanController, ScanOutcome, scan_target};

/// A finished scan being explored.
struct Loaded {
    snapshot: Arc<ScanSnapshot>,
    focus_id: String,
    selected_id: Option<String>,
}

impl Loaded {
    fn focus(&self) -> &FileNodeRecord {
        self.snapshot
            .tree_store
            .node_by_id(&self.focus_id)
            .unwrap_or_else(|| self.snapshot.root())
    }
}

pub struct RadixApp {
    path_input: String,
    scan: ScanController,
    loaded: Option<Loaded>,
    chart: ChartView,
    status: Option<String>,
    renderer: String,
    show_about: bool,
}

impl std::fmt::Debug for RadixApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RadixApp")
            .field("path_input", &self.path_input)
            .field("is_scanning", &self.scan.is_running())
            .finish_non_exhaustive()
    }
}

impl RadixApp {
    pub fn new(creation: &eframe::CreationContext<'_>, initial_path: Option<String>) -> Self {
        let renderer = creation.wgpu_render_state.as_ref().map_or_else(
            || "unknown".to_owned(),
            |state| {
                let info = state.adapter.get_info();
                format!("{} ({:?})", info.name, info.backend)
            },
        );
        let default_path =
            std::env::home_dir().map_or_else(|| "/".to_owned(), |home| home.display().to_string());
        let mut app = Self {
            path_input: initial_path.clone().unwrap_or(default_path),
            scan: ScanController::default(),
            loaded: None,
            chart: ChartView::new(creation.egui_ctx.clone()),
            status: None,
            renderer,
            show_about: false,
        };
        if initial_path.is_some() {
            app.start_scan(&creation.egui_ctx);
        }
        app
    }

    fn start_scan(&mut self, ctx: &egui::Context) {
        let path = self.path_input.trim().to_owned();
        if path.is_empty() {
            return;
        }
        let ctx = ctx.clone();
        self.status = None;
        self.scan
            .start(scan_target(&path), ScanOptions::default(), move || {
                ctx.request_repaint()
            });
    }

    fn poll_scan(&mut self) {
        match self.scan.poll() {
            Some(ScanOutcome::Finished(snapshot)) => {
                let focus_id = snapshot.root().id.clone();
                self.loaded = Some(Loaded {
                    snapshot: Arc::from(snapshot),
                    focus_id,
                    selected_id: None,
                });
                self.chart.reset();
            }
            Some(ScanOutcome::Cancelled) => self.status = Some("Scan stopped.".to_owned()),
            Some(ScanOutcome::Failed(message)) => self.status = Some(format!("Scan failed: {message}")),
            None => {}
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.path_input)
                    .hint_text("Folder to scan")
                    .desired_width(420.0),
            );
            let submitted = field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            if self.scan.is_running() {
                if ui.button("Stop").clicked() {
                    self.scan.cancel();
                }
            } else if ui.button("Scan").clicked() || submitted {
                self.start_scan(ui.ctx());
            }
            ui.separator();
            for kind in [ChartKind::Sunburst, ChartKind::Treemap] {
                ui.selectable_value(&mut self.chart.kind, kind, kind.label());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("About").clicked() {
                    self.show_about = !self.show_about;
                }
            });
        });
        if let Some(progress) = self.scan.progress() {
            let fraction = progress.progress_fraction.clamp(0.0, 1.0);
            #[allow(clippy::cast_possible_truncation)]
            let bar = egui::ProgressBar::new(fraction as f32)
                .show_percentage()
                .text(format!(
                    "{} files · {} · {}",
                    progress.files_visited,
                    format::size(progress.bytes_discovered),
                    progress.current_path
                ));
            ui.add(bar);
        } else if self.scan.is_running() {
            ui.add(egui::ProgressBar::new(0.0).animate(true).text("Starting scan…"));
        }
        if let Some(status) = &self.status {
            ui.label(status);
        }
    }

    fn breadcrumbs(loaded: &mut Loaded, ui: &mut egui::Ui) {
        let path = loaded.snapshot.tree_store.path_to(Some(&loaded.focus_id));
        ui.horizontal_wrapped(|ui| {
            for (index, node) in path.iter().enumerate() {
                if index > 0 {
                    ui.label("›");
                }
                let is_focus = node.id == loaded.focus_id;
                if ui.selectable_label(is_focus, &node.name).clicked() && !is_focus {
                    loaded.focus_id = node.id.clone();
                }
            }
        });
        let focus = loaded.focus();
        let root = loaded.snapshot.root();
        let share = format::percentage(focus.allocated_size, root.allocated_size)
            .map(|percentage| format!(" · {percentage} of {}", root.name))
            .unwrap_or_default();
        ui.label(
            egui::RichText::new(format!(
                "{}{share} · {} files · {} warnings",
                format::size(focus.allocated_size),
                focus.descendant_file_count,
                loaded.snapshot.scan_warnings.len()
            ))
            .weak(),
        );
    }

    fn table(loaded: &mut Loaded, ui: &mut egui::Ui) {
        let focus = loaded.focus().clone();
        let children: Vec<FileNodeRecord> = loaded
            .snapshot
            .tree_store
            .children(Some(&focus.id))
            .into_iter()
            .cloned()
            .collect();
        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
        egui_extras::TableBuilder::new(ui)
            .striped(true)
            .sense(egui::Sense::click())
            .column(egui_extras::Column::remainder().at_least(160.0).clip(true))
            .column(egui_extras::Column::auto().at_least(80.0))
            .column(egui_extras::Column::auto().at_least(56.0))
            .column(egui_extras::Column::auto().at_least(80.0))
            .header(row_height, |mut header| {
                for title in ["Name", "Size", "%", "Kind"] {
                    header.col(|ui| {
                        ui.strong(title);
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, children.len(), |mut row| {
                    let child = &children[row.index()];
                    row.set_selected(loaded.selected_id.as_deref() == Some(child.id.as_str()));
                    row.col(|ui| {
                        ui.label(&child.name);
                    });
                    row.col(|ui| {
                        ui.label(format::size(child.allocated_size));
                    });
                    row.col(|ui| {
                        ui.label(
                            format::percentage(child.allocated_size, focus.allocated_size)
                                .unwrap_or_default(),
                        );
                    });
                    row.col(|ui| {
                        ui.label(item_kind(child));
                    });
                    let response = row.response();
                    if response.double_clicked() && child.is_directory {
                        loaded.focus_id = child.id.clone();
                        loaded.selected_id = None;
                    } else if response.clicked() {
                        loaded.selected_id = Some(child.id.clone());
                    }
                });
            });
    }

    fn about(&mut self, ctx: &egui::Context) {
        let mut open = self.show_about;
        egui::Window::new("About Radix Flash")
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                egui::Grid::new("build-info")
                    .num_columns(2)
                    .striped(true)
                    .show(ui, |ui| {
                        for (label, value) in crate::build_info::rows(&self.renderer) {
                            ui.label(label);
                            ui.monospace(value);
                            ui.end_row();
                        }
                    });
            });
        self.show_about = open;
    }
}

impl eframe::App for RadixApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_scan();
        let ctx = ui.ctx().clone();

        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(4.0);
            self.toolbar(ui);
            ui.add_space(4.0);
        });

        let Some(loaded) = self.loaded.as_mut() else {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.label(if self.scan.is_running() {
                        "Scanning…"
                    } else {
                        "Choose a folder and press Scan."
                    });
                });
            });
            self.about(&ctx);
            return;
        };

        egui::Panel::top("location").show(ui, |ui| {
            ui.add_space(2.0);
            Self::breadcrumbs(loaded, ui);
            ui.add_space(2.0);
        });

        egui::Panel::right("table")
            .resizable(true)
            .default_size(520.0)
            .min_size(320.0)
            .show(ui, |ui| Self::table(loaded, ui));

        egui::CentralPanel::default().show(ui, |ui| {
            let action = self.chart.show(
                ui,
                &loaded.snapshot,
                &loaded.focus_id,
                loaded.selected_id.as_deref(),
            );
            if let Some(action) = action {
                match action {
                    crate::chart_view::ChartAction::Select(id) => loaded.selected_id = Some(id),
                    crate::chart_view::ChartAction::Focus(id) => {
                        loaded.focus_id = id;
                        loaded.selected_id = None;
                    }
                    crate::chart_view::ChartAction::FocusParent => {
                        if let Some(parent) = loaded.snapshot.tree_store.parent_id(&loaded.focus_id) {
                            loaded.focus_id = parent.to_owned();
                            loaded.selected_id = None;
                        }
                    }
                }
            }
        });
        self.about(&ctx);
    }
}
