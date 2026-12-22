//! The main window: scan a folder, then explore it as a disk map and a
//! file table with breadcrumbs (the first M6 slice).

use std::collections::HashSet;
use std::sync::Arc;

use eframe::egui;
use radix_core::format;
use radix_core::navigation::NavigationState;
use radix_core::record::FileNodeRecord;
use radix_core::snapshot::ScanSnapshot;

use crate::archive::{ArchiveController, ArchiveOutcome, ArchiveRequest, ArchiveSheet};
use crate::chart_view::{ChartAction, ChartKind, ChartSettings, ChartView};
use crate::comparison::{CompareSetup, ComparisonAction, ComparisonView};
use crate::discard_pile::{DiscardPile, PileDrag, PileEvent, TrashOutcome};
use crate::file_table::{FileTable, SearchScope, TableAction};
use crate::go_to_path::{GoToPath, GoToPathAction};
use crate::inspector::{Inspector, InspectorAction, PileStatus};
use crate::menus::{self, Command, MenuState};
use crate::onboarding::Onboarding;
use crate::prefs::Preferences;
use crate::scan::{ScanController, ScanOutcome, scan_target};
use crate::scan_cache::{
    COMPLETED_SCAN_CACHE_MAX_TOTAL_NODE_COUNT, ScopeOutcome, SidebarResolution, SidebarScanCache,
};
use crate::settings::{SettingsWindow, theme_preference};
use crate::sidebar::{Sidebar, SidebarAction};
use crate::usage_stats::{UsageStats, UsageStatsStore};

/// Swift `WorkspaceSplitView`'s default share for the disk map.
const WORKSPACE_TOP_FRACTION: f32 = 0.56;

/// A finished scan being explored, with the focus, selection and focus
/// history (Swift `NavigationState`).
struct Loaded {
    snapshot: Arc<ScanSnapshot>,
    nav: NavigationState,
}

impl Loaded {
    fn new(snapshot: Arc<ScanSnapshot>, nav: &NavigationState) -> Self {
        let nav = nav.applying_scan_context(Some(&*snapshot), false);
        Self { snapshot, nav }
    }

    /// The focused folder's ID (the root when nothing is focused).
    fn focus_id(&self) -> &str {
        self.nav
            .focused_node_id
            .as_deref()
            .unwrap_or_else(|| self.snapshot.root().id.as_str())
    }

    fn selected_id(&self) -> Option<&str> {
        self.nav.selected_node_id.as_deref()
    }

    fn focus(&self) -> &FileNodeRecord {
        self.snapshot
            .tree_store
            .node_by_id(self.focus_id())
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
    pile: DiscardPile,
    preferences: Preferences,
    settings: SettingsWindow,
    /// Swift `AppModel.usageStats`.
    usage: UsageStatsStore,
    onboarding: Onboarding,
    go_to_path: GoToPath,
    preferences_path: Option<std::path::PathBuf>,
    /// The path of the target being scanned or explored.
    active_path: Option<String>,
    status: Option<String>,
    renderer: String,
    show_about: bool,
    show_inspector: bool,
    /// Where a rescan of the explored target should return to.
    restore_navigation: Option<RestoredNavigation>,
    /// The folder being rescanned, when the running scan is one.
    folder_rescan: Option<FolderRescan>,
    archive: ArchiveController,
    /// Saves a snapshot after each full scan, without a progress window.
    autosave: ArchiveController,
    archive_sheet: ArchiveSheet,
    compare_setup: CompareSetup,
    /// A comparison on screen in place of the workspace.
    comparison: Option<ComparisonView>,
    /// Whether the running archive operation is an import.
    archive_is_import: bool,
    /// Finished scans of sidebar targets, shown again without a scan.
    scan_cache: SidebarScanCache,
}

/// A rescan of one folder of the explored scan, spliced into it when done
/// (Swift `ScanCoordinator.rescanFolder`).
#[derive(Debug)]
struct FolderRescan {
    snapshot_id: radix_core::snapshot::SnapshotId,
    node_id: String,
}

/// The navigation to keep across a rescan. Node IDs are paths, so they
/// carry over to the new scan where they still exist.
#[derive(Debug)]
struct RestoredNavigation {
    target_id: String,
    nav: NavigationState,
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
        let preferences = preferences_path
            .as_deref()
            .map(Preferences::load)
            .unwrap_or_default();
        creation
            .egui_ctx
            .set_theme(theme_preference(preferences.appearance));
        let chart_settings = chart_settings(&preferences);
        let onboarding = Onboarding::new(&preferences);
        let mut app = Self {
            path_input: initial_path.clone().unwrap_or(default_path),
            scan: ScanController::default(),
            loaded: None,
            chart: ChartView::new(creation.egui_ctx.clone(), chart_settings),
            table: FileTable::new(creation.egui_ctx.clone()),
            inspector: Inspector::default(),
            sidebar: Sidebar::new(),
            pile: DiscardPile::default(),
            preferences,
            settings: SettingsWindow::default(),
            usage: UsageStatsStore::load_default(),
            onboarding,
            go_to_path: GoToPath::default(),
            preferences_path,
            active_path: None,
            status: None,
            renderer,
            show_about: false,
            show_inspector: true,
            restore_navigation: None,
            folder_rescan: None,
            archive: ArchiveController::default(),
            autosave: ArchiveController::default(),
            archive_sheet: ArchiveSheet::default(),
            compare_setup: CompareSetup::default(),
            comparison: None,
            archive_is_import: false,
            scan_cache: SidebarScanCache::new(COMPLETED_SCAN_CACHE_MAX_TOTAL_NODE_COUNT),
        };
        if let Some(path) = initial_path {
            app.start_scan(&creation.egui_ctx, scan_target(&path));
        }
        app
    }

    /// Scans `target`, recording it in Recent Scans (Swift `prepareForScan`).
    fn start_scan(&mut self, ctx: &egui::Context, target: radix_core::snapshot::ScanTarget) {
        self.start_scan_from(ctx, target, None);
    }

    /// [`Self::start_scan`], rescanning incrementally from `baseline` when
    /// given (Swift `startScan(_:options:baseline:)`).
    fn start_scan_from(
        &mut self,
        ctx: &egui::Context,
        target: radix_core::snapshot::ScanTarget,
        baseline: Option<Arc<ScanSnapshot>>,
    ) {
        let ctx = ctx.clone();
        self.status = None;
        self.restore_navigation = None;
        self.folder_rescan = None;
        self.comparison = None;
        self.path_input.clone_from(&target.path);
        self.active_path = Some(target.path.clone());
        self.preferences.record_recent_target(&target);
        self.save_preferences();
        let options = self.preferences.scan_options();
        self.scan_cache.cancel_pending_sidebar_target_restore();
        self.scan_cache.prepare_for_scan_start(&target, &options);
        let notify = move || ctx.request_repaint();
        match baseline {
            Some(baseline) => self.scan.start_rescan(target, options, baseline, notify),
            None => self.scan.start(target, options, notify),
        }
    }

    /// Swift `updateUsageStats`: records into the usage stats and saves them.
    fn record_usage(&mut self, update: impl FnOnce(&mut UsageStats)) {
        if let Err(error) = self.usage.update(update) {
            self.status = Some(format!("Could not save stats: {error}"));
        }
    }

    fn save_preferences(&mut self) {
        if let Some(path) = &self.preferences_path
            && let Err(error) = self.preferences.save(path)
        {
            self.status = Some(format!("Could not save preferences: {error}"));
        }
    }

    /// Swift `autosaveSnapshot`: after a complete full scan, saves a
    /// snapshot to the autosave folder, keeping earlier ones.
    fn autosave_snapshot(&mut self, ctx: &egui::Context, snapshot: &Arc<ScanSnapshot>) {
        let scan = &self.preferences.scan;
        let Some(folder) = scan
            .snapshot_autosave_folder
            .as_deref()
            .map(std::path::PathBuf::from)
        else {
            return;
        };
        let volume = snapshot.target.kind == radix_core::snapshot::ScanTargetKind::Volume;
        if !snapshot.is_complete || (scan.autosave_volumes_only && !volume) || self.autosave.is_running() {
            return;
        }
        if !folder.is_dir() {
            self.status = Some(format!(
                "The snapshot folder “{}” is unavailable. Reconnect the drive or choose another folder in Settings.",
                folder.display()
            ));
            return;
        }
        let destination = radix_archive::autosave_destination(
            &folder,
            snapshot,
            radix_core::snapshot::now(),
            crate::archive::local_utc_offset_seconds(),
        );
        let repaint = ctx.clone();
        self.autosave.export(Arc::clone(snapshot), destination, move || {
            repaint.request_repaint()
        });
    }

    fn poll_archive(&mut self) {
        match self.autosave.poll() {
            Some(ArchiveOutcome::Exported(path)) => {
                self.status = Some(format!("Snapshot saved to {}.", path.display()));
            }
            Some(ArchiveOutcome::Failed(message)) => {
                self.status = Some(format!("Snapshot autosave failed: {message}"));
            }
            _ => {}
        }
        match self.archive.poll() {
            Some(ArchiveOutcome::Exported(path)) => {
                self.status = Some(format!("Exported the snapshot to {}.", path.display()));
            }
            Some(ArchiveOutcome::Imported(snapshot)) => {
                let snapshot: Arc<ScanSnapshot> = Arc::from(snapshot);
                // Swift `restoreImportedSnapshot`: imports are never cached.
                self.scan_cache.cancel_pending_sidebar_target_restore();
                self.scan_cache.clear_active_scan_tracking();
                self.scan_cache.clear_displayed_snapshot();
                self.path_input.clone_from(&snapshot.target.path);
                self.active_path = Some(snapshot.target.path.clone());
                self.restore_navigation = None;
                self.folder_rescan = None;
                self.comparison = None;
                self.loaded = Some(Loaded::new(snapshot, &NavigationState::empty()));
                self.chart.reset();
                self.table.reset();
                self.status = Some("Opened a saved scan. Removal actions are unavailable.".to_owned());
            }
            Some(ArchiveOutcome::Failed(message)) => {
                self.archive_sheet.show_failure(self.archive_is_import, message);
            }
            Some(ArchiveOutcome::Cancelled) | None => {}
        }
    }

    fn poll_scan(&mut self, ctx: &egui::Context) {
        let folder_rescan = self.folder_rescan.take();
        match self.scan.poll() {
            Some(ScanOutcome::Finished(snapshot)) if folder_rescan.is_some() => {
                if let Some(rescan) = folder_rescan {
                    self.apply_folder_rescan(ctx, &rescan, *snapshot);
                }
            }
            Some(ScanOutcome::Finished(snapshot)) => {
                let restored = self
                    .restore_navigation
                    .take()
                    .filter(|restore| restore.target_id == snapshot.target.id);
                let snapshot: Arc<ScanSnapshot> = Arc::from(snapshot);
                // Swift `onScanFinished`; folder rescans spliced in place
                // are not counted, as in Swift.
                self.record_usage(|stats| stats.record_completed_scan(&snapshot));
                self.scan_cache.handle_completed_scan_snapshot(&snapshot);
                self.autosave_snapshot(ctx, &snapshot);
                self.loaded = Some(match restored {
                    // A missing focus moves to its nearest surviving
                    // ancestor; history is cleared.
                    Some(restore) => Loaded {
                        nav: restore.nav.reconciling_after_snapshot_applied(Some(&*snapshot)),
                        snapshot,
                    },
                    None => Loaded::new(snapshot, &NavigationState::empty()),
                });
                self.chart.reset();
                self.table.reset();
            }
            Some(ScanOutcome::Cancelled) => {
                self.scan_cache.clear_active_scan_tracking();
                self.status = Some("Scan stopped.".to_owned());
            }
            Some(ScanOutcome::Failed(message)) => {
                self.scan_cache.clear_active_scan_tracking();
                self.status = Some(format!("Scan failed: {message}"));
            }
            None => self.folder_rescan = folder_rescan,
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
            ui.separator();
            let can_go = self.loaded.is_some() && !self.scan.is_running();
            if ui
                .add_enabled(can_go, egui::Button::new("Rescan"))
                .on_hover_text("⌘R")
                .clicked()
            {
                self.rescan(ui.ctx());
            }
            if ui
                .add_enabled(can_go, egui::Button::new("Go to Path…"))
                .on_hover_text("⇧⌘G")
                .clicked()
            {
                self.open_go_to_path();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("About").clicked() {
                    self.show_about = !self.show_about;
                }
                if ui.button("Settings").on_hover_text("⌘,").clicked() {
                    self.settings.is_open = !self.settings.is_open;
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
        let mut target = None;
        let mut step = None;
        let path = loaded.snapshot.tree_store.path_to(Some(loaded.focus_id()));
        ui.horizontal_wrapped(|ui| {
            let can_go_back = !loaded.nav.focus_back_stack.is_empty();
            let can_go_forward = !loaded.nav.focus_forward_stack.is_empty();
            if ui
                .add_enabled(can_go_back, egui::Button::new("‹").small())
                .on_hover_text("Back (⌘[)")
                .clicked()
            {
                step = Some(Navigation::Back);
            }
            if ui
                .add_enabled(can_go_forward, egui::Button::new("›").small())
                .on_hover_text("Forward (⌘])")
                .clicked()
            {
                step = Some(Navigation::Forward);
            }
            ui.add_space(6.0);
            for (index, node) in path.iter().enumerate() {
                if index > 0 {
                    ui.label("›");
                }
                let is_focus = node.id == loaded.focus_id();
                if ui.selectable_label(is_focus, &node.name).clicked() && !is_focus {
                    target = Some(node.id.clone());
                }
            }
        });
        if let Some(id) = target {
            loaded.nav = loaded.nav.focusing(Some(id.as_str()), true);
        }
        match step {
            Some(Navigation::Back) => loaded.nav = loaded.nav.navigating_back(),
            Some(Navigation::Forward) => loaded.nav = loaded.nav.navigating_forward(),
            _ => {}
        }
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
        let ctx = ui.ctx().clone();
        self.poll_scan(&ctx);
        self.poll_sidebar_scope(&ctx);
        self.poll_archive();
        self.pile.set_read_only(self.preferences.read_only_mode);
        let mut actions: Vec<AppAction> = Vec::new();

        actions.extend(menus::consume_shortcuts(&ctx).into_iter().map(AppAction::Command));

        let menu_state = self.menu_state();
        if let Some(command) = egui::Panel::top("menu")
            .show(ui, |ui| menus::menu_bar(ui, menu_state))
            .inner
        {
            actions.push(AppAction::Command(command));
        }

        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(4.0);
            self.toolbar(ui);
            ui.add_space(4.0);
        });

        let recent = self.preferences.available_recent_targets();
        let pile_summary = self
            .loaded
            .as_ref()
            .map(|loaded| self.pile.summary_text(&loaded.snapshot));
        let sidebar = &self.sidebar;
        let active_path = self.active_path.as_deref();
        if let Some(action) = egui::Panel::left("sidebar")
            .resizable(true)
            .default_size(220.0)
            .size_range(180.0..=320.0)
            .show(ui, |ui| sidebar.show(ui, &recent, active_path, pile_summary))
            .inner
        {
            actions.push(AppAction::Sidebar(action));
        }

        let on_screen = self.loaded.as_ref().map(|loaded| Arc::clone(&loaded.snapshot));
        if let Some(view) = self.comparison.as_mut() {
            if let Some(action) = egui::CentralPanel::default()
                .show(ui, |ui| view.show(ui, on_screen.as_deref()))
                .inner
            {
                actions.push(AppAction::Comparison(action));
            }
        } else if let Some(loaded) = self.loaded.as_mut() {
            let queued = self.pile.root_ids(&loaded.snapshot);
            egui::Panel::top("location").show(ui, |ui| {
                ui.add_space(2.0);
                Self::breadcrumbs(loaded, ui);
                ui.add_space(2.0);
            });

            let pile_status = loaded
                .selected_id()
                .and_then(|id| loaded.snapshot.tree_store.node_by_id(id))
                .map(|node| PileStatus {
                    membership: self.pile.membership(node, &loaded.snapshot),
                    refusal: self.pile.refusal(node, &loaded.snapshot),
                    all_marked: false,
                    read_only: false,
                })
                .unwrap_or_default();
            let selected_ids = &loaded.nav.selected_node_ids;
            let store = &loaded.snapshot.tree_store;
            let pile_status = PileStatus {
                // A marked item or a marked ancestor covers each one.
                all_marked: selected_ids.len() > 1
                    && selected_ids.iter().all(|id| {
                        store
                            .path_to(Some(id))
                            .iter()
                            .any(|ancestor| queued.contains(&ancestor.id))
                    }),
                read_only: self.pile.is_read_only(),
                ..pile_status
            };
            let inspector = &mut self.inspector;
            if self.show_inspector
                && let Some(action) = egui::Panel::right("inspector")
                    .resizable(true)
                    .default_size(330.0)
                    .size_range(300.0..=380.0)
                    .show(ui, |ui| {
                        inspector.show(
                            ui,
                            &loaded.snapshot,
                            loaded.selected_id(),
                            &loaded.nav.selected_node_ids,
                            &pile_status,
                        )
                    })
                    .inner
            {
                actions.push(AppAction::Inspector(action));
            }

            let table = &mut self.table;
            let chart = &mut self.chart;
            egui::CentralPanel::default().show(ui, |ui| {
                // Swift `WorkspaceSplitView`: the chart takes the top 56 %.
                let table_height = ui.available_height() * (1.0 - WORKSPACE_TOP_FRACTION);
                let table_action = egui::Panel::bottom("table")
                    .resizable(true)
                    .default_size(table_height)
                    .min_size(160.0)
                    .show(ui, |ui| {
                        ui.add_space(4.0);
                        table.show(
                            ui,
                            &loaded.snapshot,
                            loaded.focus_id(),
                            loaded.selected_id(),
                            &loaded.nav.selected_node_ids,
                            &queued,
                        )
                    })
                    .inner;
                if let Some(action) = table_action {
                    actions.push(AppAction::Table(action));
                }
                if let Some(action) = chart.show(
                    ui,
                    &loaded.snapshot,
                    loaded.focus_id(),
                    loaded.selected_id(),
                    &queued,
                ) {
                    actions.push(AppAction::Chart(action));
                }
            });

            if let Some(PileEvent::Trashed(outcome)) = self.pile.show_review(&ctx, &loaded.snapshot) {
                actions.push(AppAction::Trashed(outcome));
            }
            if let Some(PileEvent::Trashed(outcome)) =
                self.pile.show_cloud_confirmation(&ctx, &loaded.snapshot)
            {
                actions.push(AppAction::Trashed(outcome));
            }
            if let Some(action) = self.go_to_path.show(&ctx, &loaded.snapshot) {
                actions.push(AppAction::WentToPath(action));
            }
        } else {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.label(if self.scan.is_running() {
                        "Scanning…"
                    } else {
                        "Choose a folder and press Scan."
                    });
                });
            });
        }
        self.about(&ctx);
        if let Some(request) = self.archive_sheet.show(&ctx) {
            actions.push(AppAction::Archive(request));
        }
        self.archive.show_progress(&ctx);
        let current = self.loaded.as_ref().map(|loaded| Arc::clone(&loaded.snapshot));
        if let Some(view) = self.compare_setup.show(&ctx, current.as_ref()) {
            self.comparison = Some(view);
        }
        let is_scanning = self.scan.is_running();
        if self
            .settings
            .show(&ctx, &mut self.preferences, &mut self.usage, is_scanning)
        {
            actions.push(AppAction::SettingsChanged);
        }
        if std::mem::take(&mut self.settings.show_welcome_requested) {
            self.onboarding.present(&mut self.preferences);
        }
        if self.onboarding.show(&ctx, &mut self.preferences) {
            self.save_preferences();
        }

        // What is being dragged to the Discard Pile follows the pointer.
        if let Some(drag) = egui::DragAndDrop::payload::<PileDrag>(&ctx)
            && let Some(pointer) = ctx.input(|input| input.pointer.latest_pos())
        {
            egui::Area::new(egui::Id::unique("pile-drag"))
                .order(egui::Order::Tooltip)
                .fixed_pos(pointer + egui::vec2(14.0, 14.0))
                .interactable(false)
                .show(&ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.label(drag.label());
                    });
                });
        }

        // Actions change what the panels show, so draw again.
        if !actions.is_empty() {
            ctx.request_repaint();
        }
        for action in actions {
            self.apply(&ctx, action);
        }
    }
}

/// The disk map settings from the preferences.
const fn chart_settings(preferences: &Preferences) -> ChartSettings {
    ChartSettings {
        max_rendered_depth: preferences.scan.max_rendered_depth,
        show_free_space: preferences.scan.show_free_space,
    }
}

/// Something the user did, applied after the frame's panels are drawn.
#[derive(Debug)]
enum AppAction {
    Sidebar(SidebarAction),
    Inspector(InspectorAction),
    Table(TableAction),
    Chart(ChartAction),
    Trashed(TrashOutcome),
    Command(Command),
    Archive(ArchiveRequest),
    Comparison(ComparisonAction),
    SettingsChanged,
    WentToPath(GoToPathAction),
}

impl RadixApp {
    fn add_to_pile(&mut self, node_id: &str) {
        self.add_many_to_pile(&[node_id.to_owned()]);
    }

    /// Marks the items with `node_ids` that are still in the scan; items
    /// inside another one are covered by it.
    fn add_many_to_pile(&mut self, node_ids: &[String]) {
        let Some(loaded) = &self.loaded else { return };
        if self.pile.is_read_only() {
            // Swift `FileActionError.readOnlyMode`.
            self.status = Some(crate::discard_pile::READ_ONLY_MODE_MESSAGE.to_owned());
            return;
        }
        let store = &loaded.snapshot.tree_store;
        let nodes: Vec<FileNodeRecord> = store
            .top_level_node_ids(node_ids)
            .iter()
            .filter_map(|id| store.node_by_id(id).cloned())
            .collect();
        if !nodes.is_empty() {
            self.pile.add(&nodes, &loaded.snapshot);
        }
    }

    /// Scans the explored target again through the incremental scan
    /// service, keeping the focus and selection where they still exist
    /// (Swift `rescanEntireScan`).
    fn rescan(&mut self, ctx: &egui::Context) {
        let Some(loaded) = &self.loaded else { return };
        if self.scan.is_running() || self.pile.has_pending_dialog() {
            return;
        }
        let restore = RestoredNavigation {
            target_id: loaded.snapshot.target.id.clone(),
            nav: loaded.nav.clone(),
        };
        let target = loaded.snapshot.target.clone();
        let baseline = Arc::clone(&loaded.snapshot);
        self.start_scan_from(ctx, target, Some(baseline));
        self.restore_navigation = Some(restore);
    }

    fn menu_state(&self) -> MenuState {
        MenuState {
            has_scan: self.loaded.is_some(),
            is_scanning: self.scan.is_running(),
            has_selection: self
                .loaded
                .as_ref()
                .is_some_and(|loaded| loaded.selected_id().is_some()),
            can_undo: self.pile.can_undo(),
            can_redo: self.pile.can_redo(),
            shows_inspector: self.show_inspector,
            shows_treemap: self.chart.kind == ChartKind::Treemap,
            can_go_back: self
                .loaded
                .as_ref()
                .is_some_and(|loaded| !loaded.nav.focus_back_stack.is_empty()),
            can_go_forward: self
                .loaded
                .as_ref()
                .is_some_and(|loaded| !loaded.nav.focus_forward_stack.is_empty()),
        }
    }

    /// Runs a menu command or its shortcut.
    fn run(&mut self, ctx: &egui::Context, command: Command) {
        match command {
            Command::Rescan => self.rescan_current_folder(ctx),
            Command::RescanEntireScan => self.rescan(ctx),
            Command::StopScan => {
                // Swift `stopScan`.
                self.scan_cache.cancel_pending_sidebar_target_restore();
                self.scan_cache.clear_active_scan_tracking();
                if self.loaded.is_none() {
                    self.scan_cache.clear_displayed_snapshot();
                }
                self.scan.cancel();
            }
            Command::AddSelectionToPile => {
                let ids: Vec<String> = self
                    .loaded
                    .as_ref()
                    .map(|loaded| loaded.nav.selected_node_ids.iter().cloned().collect())
                    .unwrap_or_default();
                self.add_many_to_pile(&ids);
            }
            Command::ReviewPile => {
                if self.loaded.is_some() {
                    self.pile.shows_review = true;
                }
            }
            Command::UndoPile => {
                self.pile.undo();
            }
            Command::RedoPile => {
                self.pile.redo();
            }
            Command::SearchCurrentContents => self.table.focus_search(SearchScope::CurrentFolder),
            Command::SearchEntireScan => self.table.focus_search(SearchScope::EntireScan),
            Command::ShowSunburst => self.chart.kind = ChartKind::Sunburst,
            Command::ShowTreemap => self.chart.kind = ChartKind::Treemap,
            Command::ToggleInspector => self.show_inspector = !self.show_inspector,
            Command::GoToPath => self.open_go_to_path(),
            Command::GoToParent => self.apply_navigation(Some(Navigation::FocusParent)),
            Command::ZoomIntoSelection => {
                // Swift `zoomIntoSelection`: only folders with shown contents.
                let target = self.loaded.as_ref().and_then(|loaded| {
                    let id = loaded.selected_id()?;
                    let store = &loaded.snapshot.tree_store;
                    let node = store.node_by_id(id)?;
                    (node.is_directory && store.contains_children(Some(id))).then(|| id.to_owned())
                });
                if let Some(id) = target {
                    self.apply_navigation(Some(Navigation::Focus(id)));
                }
            }
            Command::BackToScanRoot => self.apply_navigation(Some(Navigation::Root)),
            Command::Back => self.apply_navigation(Some(Navigation::Back)),
            Command::Forward => self.apply_navigation(Some(Navigation::Forward)),
            Command::Settings => self.settings.is_open = !self.settings.is_open,
            Command::ExportSnapshot => {
                if let Some(loaded) = &self.loaded
                    && !self.scan.is_running()
                    && !self.archive.is_running()
                {
                    self.archive_sheet.open_export(&loaded.snapshot);
                }
            }
            Command::CompareScans => {
                if !self.scan.is_running() && !self.compare_setup.is_comparing() {
                    self.compare_setup.open(self.loaded.is_some());
                }
            }
            Command::ImportSnapshot => {
                if !self.scan.is_running() && !self.archive.is_running() {
                    self.archive_sheet.open_import();
                }
            }
            Command::About => self.show_about = !self.show_about,
        }
    }

    /// Swift `AppModel.rescan`: rescans the focused folder and splices it
    /// into the scan; at the scan root, rescans everything.
    fn rescan_current_folder(&mut self, ctx: &egui::Context) {
        let Some(loaded) = &self.loaded else { return };
        if self.scan.is_running() || self.pile.has_pending_dialog() {
            return;
        }
        let focus = loaded.focus();
        let options = loaded.snapshot.scan_options.clone();
        let (Some(mut options), false) = (
            options,
            focus.id == loaded.snapshot.root().id || !focus.is_directory || focus.is_synthetic,
        ) else {
            self.rescan(ctx);
            return;
        };
        // Swift `startFolderRescan`: exclusions stay relative to the scan
        // root, and summary depth shifts to the folder's depth.
        if options.exclusion_root_path.is_none() {
            options.exclusion_root_path = Some(loaded.snapshot.target.path.clone());
        }
        let options =
            radix_scan::policy::subtree_scan_options(&options, &focus.path, &loaded.snapshot.target);
        let target = radix_core::snapshot::ScanTarget::from_path(
            &focus.path,
            Some(radix_core::snapshot::ScanTargetKind::Folder),
            None,
        );
        let behavior_target = loaded.snapshot.target.clone();
        let rescan = FolderRescan {
            snapshot_id: loaded.snapshot.id,
            node_id: focus.id.clone(),
        };
        self.status = None;
        let repaint = ctx.clone();
        self.scan
            .start_preserving(target, options, behavior_target, move || {
                repaint.request_repaint()
            });
        self.folder_rescan = Some(rescan);
    }

    /// Splices a finished folder rescan into the scan it came from (Swift
    /// `replacingNodeForSubtreeRescan`). Shared APFS allocations span
    /// folders, so a subtree that has them needs a full rescan.
    fn apply_folder_rescan(&mut self, ctx: &egui::Context, rescan: &FolderRescan, replacement: ScanSnapshot) {
        let Some(loaded) = self.loaded.as_mut() else {
            return;
        };
        if loaded.snapshot.id != rescan.snapshot_id {
            return;
        }
        let no_preserved = HashSet::new();
        let has_shared_allocations = |store: &radix_core::store::FileTreeStore, id: &str| {
            store
                .subtree_contains_shared_allocation_metadata(id, None, &no_preserved, || Ok(()))
                .unwrap_or(true)
        };
        if has_shared_allocations(&loaded.snapshot.tree_store, &rescan.node_id)
            || has_shared_allocations(&replacement.tree_store, &replacement.root().id)
        {
            self.rescan(ctx);
            return;
        }
        let warnings = replacement.scan_warnings.clone();
        match loaded
            .snapshot
            .replacing_node(&rescan.node_id, replacement.tree_store, &warnings, || Ok(()))
        {
            Ok(Some(updated)) => {
                // Volume capacity is kept; the full rescan refreshes it.
                let updated = updated.updated_after_subtree_rescan(radix_core::snapshot::now(), None, false);
                loaded.snapshot = Arc::new(updated);
                loaded.nav = loaded
                    .nav
                    .reconciling_after_snapshot_applied(Some(&*loaded.snapshot));
                // The sidebar cache keeps the updated scan (Swift publishes
                // it as the completed snapshot).
                self.scan_cache.handle_completed_scan_snapshot(&loaded.snapshot);
                self.chart.reset();
                self.table.reset();
            }
            Ok(None) => self.status = Some("The folder is no longer in this scan.".to_owned()),
            Err(error) => self.status = Some(format!("Could not update the folder: {error}")),
        }
    }

    /// Reveal in Finder; a failure shows in the status line.
    fn reveal(&mut self, path: &str) {
        if let Err(error) = radix_platform::reveal(&[path]) {
            self.status = Some(format!("Could not reveal {path}: {error}"));
        }
    }

    /// Swift `presentGoToPath`: only with a scan, no scan running, and no
    /// other sheet open.
    fn open_go_to_path(&mut self) {
        let Some(loaded) = &self.loaded else { return };
        if self.scan.is_running()
            || self.pile.shows_review
            || self.pile.has_pending_dialog()
            || self.go_to_path.is_open()
            || self.archive_sheet.is_open()
        {
            return;
        }
        self.go_to_path
            .open(Arc::clone(&loaded.snapshot), loaded.focus_id());
    }

    fn apply(&mut self, ctx: &egui::Context, action: AppAction) {
        match action {
            AppAction::Sidebar(SidebarAction::Scan(target)) => self.select_sidebar_target(ctx, target),
            AppAction::Sidebar(SidebarAction::RemoveRecent(path)) => {
                self.preferences.remove_recent_target(&path);
                self.save_preferences();
            }
            AppAction::Sidebar(SidebarAction::AddToPile(ids)) => self.add_many_to_pile(&ids),
            AppAction::Sidebar(SidebarAction::ReviewPile)
            | AppAction::Inspector(InspectorAction::ReviewPile) => {
                self.pile.shows_review = true;
            }
            AppAction::Inspector(InspectorAction::AddToPile(id))
            | AppAction::Table(TableAction::AddToPile(id)) => {
                self.add_to_pile(&id);
            }
            AppAction::Inspector(InspectorAction::AddManyToPile(ids)) => self.add_many_to_pile(&ids),
            AppAction::Inspector(InspectorAction::RemoveFromPile(id)) => self.pile.remove(&id),
            AppAction::Inspector(InspectorAction::RevealInFinder(path))
            | AppAction::Table(TableAction::RevealInFinder(path)) => self.reveal(&path),
            AppAction::Trashed(outcome) => self.apply_trash(&outcome),
            AppAction::Command(command) => self.run(ctx, command),
            AppAction::Comparison(ComparisonAction::BackToScan) => self.comparison = None,
            AppAction::Comparison(ComparisonAction::ShowInBrowser(id)) => {
                // Swift `revealComparison`: back to the scan, selected in
                // its folder.
                self.comparison = None;
                self.table.show_current_contents();
                self.apply_navigation(Some(Navigation::Reveal(id)));
            }
            AppAction::Comparison(ComparisonAction::Reveal(path)) => self.reveal(&path),
            AppAction::Archive(ArchiveRequest::Export(path)) => {
                if let Some(loaded) = &self.loaded {
                    let repaint = ctx.clone();
                    self.archive_is_import = false;
                    self.archive.export(Arc::clone(&loaded.snapshot), path, move || {
                        repaint.request_repaint()
                    });
                }
            }
            AppAction::Archive(ArchiveRequest::Import(path)) => {
                // The imported snapshot replaces whatever is being scanned.
                self.scan.cancel();
                let repaint = ctx.clone();
                self.archive_is_import = true;
                self.archive.import(path, move || repaint.request_repaint());
            }
            AppAction::WentToPath(GoToPathAction::Focus(id)) => {
                self.table.show_current_contents();
                self.apply_navigation(Some(Navigation::Focus(id)));
            }
            AppAction::WentToPath(GoToPathAction::Reveal(id)) => {
                self.table.show_current_contents();
                self.apply_navigation(Some(Navigation::Reveal(id)));
            }
            AppAction::SettingsChanged => {
                self.save_preferences();
                ctx.set_theme(theme_preference(self.preferences.appearance));
                self.chart.set_settings(chart_settings(&self.preferences));
            }
            AppAction::Inspector(action) => self.apply_navigation(Navigation::from_inspector(action)),
            AppAction::Table(action) => self.apply_navigation(Navigation::from_table(action)),
            AppAction::Chart(action) => {
                // Swift `onSegmentClick`: a sunburst click that selects or zooms.
                if self.chart.kind == ChartKind::Sunburst
                    && matches!(
                        action,
                        ChartAction::Select(_) | ChartAction::ToggleSelect(_) | ChartAction::Focus(_)
                    )
                {
                    self.record_usage(UsageStats::record_sunburst_segment_click);
                }
                self.apply_navigation(Navigation::from_chart(action));
            }
        }
    }

    /// Removes the items now in the Trash from the snapshot (Swift
    /// `replaceOptimisticTrashVisibility`, without the reconciling rescan).
    fn apply_trash(&mut self, outcome: &TrashOutcome) {
        // Swift `recordTrashMove`, counted in the tree the items were in.
        let tree = self.loaded.as_ref().map(|loaded| Arc::clone(&loaded.snapshot));
        self.record_usage(|stats| {
            stats.record_trash_move(&outcome.moved, tree.as_ref().map(|snapshot| &snapshot.tree_store));
        });
        if !outcome.moved.is_empty() {
            // Swift `reconcileRemovedFiles`: kept scans may show the moved
            // items, and the shown one does until they are removed from it.
            self.scan_cache.clear_cache();
            if let Some(loaded) = &self.loaded {
                self.scan_cache
                    .invalidate_displayed_nodes(&outcome.moved, &loaded.snapshot);
            }
        }
        let Some(loaded) = self.loaded.as_mut() else {
            return;
        };
        let ids: Vec<&str> = outcome.moved.iter().map(|node| node.id.as_str()).collect();
        if let Ok(Some(updated)) = loaded.snapshot.removing_nodes(&ids, || Ok(())) {
            loaded.snapshot = Arc::new(updated);
            // Swift `reconcileAfterSnapshotApplied`: a focus that went to
            // the Trash moves to its nearest surviving ancestor (the moved
            // item's parent), and focus history is cleared.
            loaded.nav = loaded
                .nav
                .reconciling_after_snapshot_applied(Some(&*loaded.snapshot));
            self.chart.reset();
            self.table.reset();
        }
    }

    fn apply_navigation(&mut self, navigation: Option<Navigation>) {
        let (Some(loaded), Some(navigation)) = (self.loaded.as_mut(), navigation) else {
            return;
        };
        let nav = &loaded.nav;
        loaded.nav = match navigation {
            Navigation::Select(id) => nav.selecting(Some(id.as_str())),
            Navigation::Toggle(id) => {
                let mut ids = nav.selected_node_ids.clone();
                if !ids.remove(&id) {
                    ids.insert(id.clone());
                }
                if ids.is_empty() {
                    nav.selecting(None)
                } else {
                    let primary = ids.contains(&id).then_some(id.as_str());
                    nav.selecting_many(&ids, primary)
                }
            }
            Navigation::SelectMany(ids, primary) => nav.selecting_many(&ids, Some(primary.as_str())),
            Navigation::Focus(id) => nav.focusing(Some(id.as_str()), true),
            Navigation::SelectAndFocus(id) => nav.selecting_and_focusing(&id),
            Navigation::Reveal(id) => nav.revealing(&id),
            Navigation::FocusParent => nav.navigating_to_parent(),
            Navigation::Back => nav.navigating_back(),
            Navigation::Forward => nav.navigating_forward(),
            Navigation::Root => nav.resetting_focus_to_root(),
        };
    }
}

/// The sidebar scan cache (Swift `selectSidebarTargetNow` and
/// `restoreSidebarSnapshot`).
impl RadixApp {
    /// Shows a sidebar target from the shown or a kept scan when one has
    /// it; otherwise scans it.
    fn select_sidebar_target(&mut self, ctx: &egui::Context, target: radix_core::snapshot::ScanTarget) {
        // Choosing the row being scanned again keeps that scan going.
        if self.scan.is_running()
            && self.folder_rescan.is_none()
            && self.active_path.as_deref() == Some(target.path.as_str())
        {
            return;
        }
        self.scan_cache.cancel_pending_sidebar_target_restore();
        self.active_path = Some(target.path.clone());
        let options = self.preferences.scan_options();
        // While a scan runs, Swift shows its progress, not the last scan.
        let current = if self.scan.is_running() {
            None
        } else {
            self.loaded.as_ref().map(|loaded| Arc::clone(&loaded.snapshot))
        };
        let repaint = ctx.clone();
        let resolution = self.scan_cache.apply_cached_or_contained_sidebar_target(
            &target,
            &options,
            current.as_ref(),
            move || repaint.request_repaint(),
        );
        match resolution {
            SidebarResolution::Current | SidebarResolution::Scoping => {}
            SidebarResolution::Restore(snapshot) => self.restore_sidebar_snapshot(snapshot),
            SidebarResolution::Scan => self.start_scan(ctx, target),
        }
    }

    /// Takes a scope of a kept scan once derived.
    fn poll_sidebar_scope(&mut self, ctx: &egui::Context) {
        let active_path = self.active_path.clone();
        let outcome = self
            .scan_cache
            .poll_sidebar_scope(|target| active_path.as_deref() == Some(target.path.as_str()));
        match outcome {
            Some(ScopeOutcome::Restore(snapshot)) => self.restore_sidebar_snapshot(snapshot),
            Some(ScopeOutcome::Scan(target)) => self.start_scan(ctx, target),
            None => {}
        }
    }

    /// Shows a finished snapshot as a completed scan of its target (Swift
    /// `ScanCoordinator.restoreCompletedSnapshot`), stopping any scan.
    fn restore_sidebar_snapshot(&mut self, snapshot: Arc<ScanSnapshot>) {
        if self.scan.is_running() {
            // Dropping the controller cancels the scan and ignores its result.
            self.scan = ScanController::default();
        }
        self.status = None;
        self.restore_navigation = None;
        self.folder_rescan = None;
        self.comparison = None;
        self.path_input.clone_from(&snapshot.target.path);
        self.active_path = Some(snapshot.target.path.clone());
        self.preferences.record_recent_target(&snapshot.target);
        self.save_preferences();
        self.scan_cache.handle_completed_scan_snapshot(&snapshot);
        self.loaded = Some(Loaded::new(snapshot, &NavigationState::empty()));
        self.chart.reset();
        self.table.reset();
    }
}

/// Selection and focus changes from any panel.
enum Navigation {
    Select(String),
    /// Add to the selection or take out (⌘-click).
    Toggle(String),
    SelectMany(HashSet<String>, String),
    Focus(String),
    SelectAndFocus(String),
    Reveal(String),
    FocusParent,
    Back,
    Forward,
    Root,
}

impl Navigation {
    fn from_inspector(action: InspectorAction) -> Option<Self> {
        match action {
            InspectorAction::Select(id) => Some(Self::Select(id)),
            InspectorAction::SelectAndFocus(id) => Some(Self::SelectAndFocus(id)),
            _ => None,
        }
    }

    fn from_table(action: TableAction) -> Option<Self> {
        match action {
            TableAction::Select(id) => Some(Self::Select(id)),
            TableAction::SelectMany(ids, primary) => Some(Self::SelectMany(ids, primary)),
            TableAction::Focus(id) => Some(Self::Focus(id)),
            TableAction::Reveal(id) => Some(Self::Reveal(id)),
            TableAction::AddToPile(_) | TableAction::RevealInFinder(_) => None,
        }
    }

    fn from_chart(action: ChartAction) -> Option<Self> {
        Some(match action {
            ChartAction::Select(id) => Self::Select(id),
            ChartAction::ToggleSelect(id) => Self::Toggle(id),
            ChartAction::Focus(id) => Self::Focus(id),
            ChartAction::FocusParent => Self::FocusParent,
        })
    }
}
