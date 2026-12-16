//! The main window: scan a folder, then explore it as a disk map and a
//! file table with breadcrumbs (the first M6 slice).

use std::sync::Arc;

use eframe::egui;
use radix_core::format;
use radix_core::record::FileNodeRecord;
use radix_core::snapshot::ScanSnapshot;

use crate::chart_view::{ChartAction, ChartKind, ChartView};
use crate::file_table::{FileTable, TableAction};
use crate::inspector::{Inspector, InspectorAction};
use crate::prefs::Preferences;
use crate::scan::{ScanController, ScanOutcome, scan_target};
use crate::sidebar::{Sidebar, SidebarAction};

/// Swift `WorkspaceSplitView`'s default share for the disk map.
const WORKSPACE_TOP_FRACTION: f32 = 0.56;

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
    table: FileTable,
    inspector: Inspector,
    sidebar: Sidebar,
    preferences: Preferences,
    preferences_path: Option<std::path::PathBuf>,
    /// The path of the target being scanned or explored.
    active_path: Option<String>,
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
        let preferences_path = Preferences::default_path();
        let mut app = Self {
            path_input: initial_path.clone().unwrap_or(default_path),
            scan: ScanController::default(),
            loaded: None,
            chart: ChartView::new(creation.egui_ctx.clone()),
            table: FileTable::new(creation.egui_ctx.clone()),
            inspector: Inspector::default(),
            sidebar: Sidebar::new(),
            preferences: preferences_path
                .as_deref()
                .map(Preferences::load)
                .unwrap_or_default(),
            preferences_path,
            active_path: None,
            status: None,
            renderer,
            show_about: false,
        };
        if let Some(path) = initial_path {
            app.start_scan(&creation.egui_ctx, scan_target(&path));
        }
        app
    }

    /// Scans `target`, recording it in Recent Scans (Swift `prepareForScan`).
    fn start_scan(&mut self, ctx: &egui::Context, target: radix_core::snapshot::ScanTarget) {
        let ctx = ctx.clone();
        self.status = None;
        self.path_input.clone_from(&target.path);
        self.active_path = Some(target.path.clone());
        self.preferences.record_recent_target(&target);
        self.save_preferences();
        self.scan.start(target, self.preferences.scan_options(), move || {
            ctx.request_repaint()
        });
    }

    fn save_preferences(&mut self) {
        if let Some(path) = &self.preferences_path
            && let Err(error) = self.preferences.save(path)
        {
            self.status = Some(format!("Could not save preferences: {error}"));
        }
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
                self.table.reset();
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
            } else if (ui.button("Scan").clicked() || submitted) && !self.path_input.trim().is_empty() {
                let target = scan_target(self.path_input.trim());
                self.start_scan(ui.ctx(), target);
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

        let recent = self.preferences.available_recent_targets();
        let sidebar_action = egui::Panel::left("sidebar")
            .resizable(true)
            .default_size(220.0)
            .size_range(180.0..=320.0)
            .show(ui, |ui| {
                self.sidebar.show(ui, &recent, self.active_path.as_deref())
            })
            .inner;
        match sidebar_action {
            Some(SidebarAction::Scan(target)) => self.start_scan(&ctx, target),
            Some(SidebarAction::RemoveRecent(path)) => {
                self.preferences.remove_recent_target(&path);
                self.save_preferences();
            }
            None => {}
        }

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

        egui::Panel::right("inspector")
            .resizable(true)
            .default_size(330.0)
            .size_range(300.0..=380.0)
            .show(ui, |ui| {
                match self
                    .inspector
                    .show(ui, &loaded.snapshot, loaded.selected_id.as_deref())
                {
                    Some(InspectorAction::Select(id)) => loaded.selected_id = Some(id),
                    Some(InspectorAction::SelectAndFocus(id)) => {
                        loaded.focus_id.clone_from(&id);
                        loaded.selected_id = Some(id);
                    }
                    None => {}
                }
            });

        let table = &mut self.table;
        let chart = &mut self.chart;
        egui::CentralPanel::default().show(ui, |ui| {
            // Swift `WorkspaceSplitView`: the chart takes the top 56 %.
            let table_height = ui.available_height() * (1.0 - WORKSPACE_TOP_FRACTION);
            egui::Panel::bottom("table")
                .resizable(true)
                .default_size(table_height)
                .min_size(160.0)
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    let action = table.show(
                        ui,
                        &loaded.snapshot,
                        &loaded.focus_id,
                        loaded.selected_id.as_deref(),
                    );
                    match action {
                        Some(TableAction::Select(id)) => loaded.selected_id = Some(id),
                        Some(TableAction::Focus(id)) => {
                            loaded.focus_id = id;
                            loaded.selected_id = None;
                        }
                        Some(TableAction::Reveal(id)) => {
                            if let Some(parent) = loaded.snapshot.tree_store.parent_id(&id) {
                                loaded.focus_id = parent.to_owned();
                            }
                            loaded.selected_id = Some(id);
                        }
                        None => {}
                    }
                });
            let action = chart.show(
                ui,
                &loaded.snapshot,
                &loaded.focus_id,
                loaded.selected_id.as_deref(),
            );
            match action {
                Some(ChartAction::Select(id)) => loaded.selected_id = Some(id),
                Some(ChartAction::Focus(id)) => {
                    loaded.focus_id = id;
                    loaded.selected_id = None;
                }
                Some(ChartAction::FocusParent) => {
                    if let Some(parent) = loaded.snapshot.tree_store.parent_id(&loaded.focus_id) {
                        loaded.focus_id = parent.to_owned();
                        loaded.selected_id = None;
                    }
                }
                None => {}
            }
        });
        self.about(&ctx);
    }
}
