//! Compare Scans (Swift `ScanComparisonSetupSheet` and
//! `ScanComparisonView`): pick an earlier and a later scan of the same
//! location, compare them on a worker thread with
//! `radix_core::comparison`, and list what was added, removed, grew,
//! shrank or moved. This is Swift's "All Changes" mode; the grouped
//! "significant contributors" tree comes later.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;

use eframe::egui;
use radix_archive::ScanArchiveService;
use radix_core::Cancelled;
use radix_core::browser::SortOrder;
use radix_core::comparison::{
    ComparedSnapshotSummary, ScanComparison, ScanComparisonChangeKind, ScanComparisonChangeTreeNode,
    ScanComparisonChangeTreeNodeId, ScanComparisonChangeTreeProjection, ScanComparisonConfidence,
    ScanComparisonRow, ScanComparisonRowComparator, ScanComparisonRowField, ScanComparisonRowQuery,
    ScanComparisonSearchIndex, ScanComparisonService,
};
use radix_core::format;
use radix_core::record::FileNodeRecord;
use radix_core::snapshot::ScanSnapshot;

const INCREASE_COLOR: egui::Color32 = egui::Color32::from_rgb(220, 72, 60);
const DECREASE_COLOR: egui::Color32 = egui::Color32::from_rgb(52, 168, 90);

// MARK: - Setup

/// Where one side of the comparison comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    Current,
    Saved(String),
}

impl Source {
    const fn is_current(&self) -> bool {
        matches!(self, Self::Current)
    }
}

/// A finished comparison and its search index.
pub struct ComparisonResult {
    comparison: ScanComparison,
    search_index: ScanComparisonSearchIndex,
}

impl std::fmt::Debug for ComparisonResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ComparisonResult")
            .field("rows", &self.comparison.rows.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct Job {
    cancel: Arc<AtomicBool>,
    receiver: Receiver<Result<Box<ComparisonResult>, String>>,
    thread: Option<JoinHandle<()>>,
}

/// The Compare Scans sheet and the comparison it starts.
#[derive(Debug)]
pub struct CompareSetup {
    pub is_open: bool,
    before: Source,
    after: Source,
    before_path: String,
    after_path: String,
    error: Option<String>,
    job: Option<Job>,
}

impl Default for CompareSetup {
    fn default() -> Self {
        Self {
            is_open: false,
            before: Source::Saved(String::new()),
            after: Source::Current,
            before_path: String::new(),
            after_path: String::new(),
            error: None,
            job: None,
        }
    }
}

/// Swift `normalizedRootPath`: the standardized path without a trailing
/// slash (except for `/`).
fn normalized_root_path(path: &str) -> String {
    let standardized = radix_core::path::standardized_path(path);
    if standardized.len() > 1 {
        standardized.trim_end_matches('/').to_owned()
    } else {
        standardized
    }
}

/// Swift `ScanComparisonSetup.validationMessage`.
fn validation_message(before: &ScanSnapshot, after: &ScanSnapshot) -> Option<&'static str> {
    if before.id == after.id {
        return Some("Choose two different scans.");
    }
    if before.target.kind != after.target.kind
        || normalized_root_path(&before.target.path) != normalized_root_path(&after.target.path)
    {
        return Some("Choose scans of the same location.");
    }
    let date = |snapshot: &ScanSnapshot| snapshot.finished_at.unwrap_or(snapshot.started_at);
    if date(before) > date(after) {
        return Some("The earlier scan must precede the later scan.");
    }
    None
}

/// Loads one side: the current scan or a saved one.
fn load(
    source: &Source,
    current: Option<&Arc<ScanSnapshot>>,
    check: &mut dyn FnMut() -> Result<(), Cancelled>,
) -> Result<Arc<ScanSnapshot>, String> {
    match source {
        Source::Current => current
            .cloned()
            .ok_or_else(|| "There is no current scan.".to_owned()),
        Source::Saved(path) => ScanArchiveService::new()
            .import_snapshot(std::path::Path::new(path), None, check)
            .map(|imported| Arc::new(imported.snapshot))
            .map_err(|error| format!("{path}: {error}")),
    }
}

impl CompareSetup {
    pub fn open(&mut self, has_current_scan: bool) {
        self.is_open = true;
        self.error = None;
        if !has_current_scan && self.after.is_current() {
            self.after = Source::Saved(self.after_path.clone());
        }
    }

    #[must_use]
    pub const fn is_comparing(&self) -> bool {
        self.job.is_some()
    }

    /// Starts comparing on a worker thread.
    fn start(&mut self, current: Option<Arc<ScanSnapshot>>, notify: impl Fn() + Send + 'static) {
        let before = self.before.clone();
        let after = self.after.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let thread_cancel = Arc::clone(&cancel);
        let (sender, receiver) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("radix-compare".to_owned())
            .spawn(move || {
                let check = || {
                    if thread_cancel.load(Ordering::Relaxed) {
                        Err(Cancelled)
                    } else {
                        Ok(())
                    }
                };
                let mut check_mut = check;
                let result = (|| {
                    let before = load(&before, current.as_ref(), &mut check_mut)?;
                    let after = load(&after, current.as_ref(), &mut check_mut)?;
                    if let Some(message) = validation_message(&before, &after) {
                        return Err(message.to_owned());
                    }
                    let comparison = ScanComparisonService::new()
                        .compare(&before, &after, check)
                        .map_err(|_| "Comparison stopped.".to_owned())?;
                    let search_index = ScanComparisonSearchIndex::new(&comparison.rows, check)
                        .map_err(|_| "Comparison stopped.".to_owned())?;
                    Ok(Box::new(ComparisonResult {
                        comparison,
                        search_index,
                    }))
                })();
                let _ = sender.send(result);
                notify();
            })
            .expect("spawning the comparison thread");
        self.error = None;
        self.job = Some(Job {
            cancel,
            receiver,
            thread: Some(thread),
        });
    }

    /// The finished comparison, once there is one; errors show in the sheet.
    pub fn poll(&mut self) -> Option<ComparisonView> {
        let job = self.job.as_mut()?;
        let result = job.receiver.try_recv().ok()?;
        if let Some(thread) = job.thread.take() {
            let _ = thread.join();
        }
        let cancelled = job.cancel.load(Ordering::Relaxed);
        self.job = None;
        match result {
            Ok(result) => {
                self.is_open = false;
                Some(ComparisonView::new(*result))
            }
            Err(_) if cancelled => None,
            Err(message) => {
                self.error = Some(message);
                None
            }
        }
    }

    fn source_editor(
        ui: &mut egui::Ui,
        title: &str,
        source: &mut Source,
        path: &mut String,
        has_current: bool,
    ) {
        ui.vertical(|ui| {
            ui.set_width(330.0);
            ui.strong(title);
            ui.add_enabled_ui(has_current, |ui| {
                if ui.radio(source.is_current(), "Current Scan").clicked() {
                    *source = Source::Current;
                }
            });
            if ui.radio(!source.is_current(), "Saved Scan").clicked() {
                *source = Source::Saved(path.clone());
            }
            ui.add_enabled_ui(!source.is_current(), |ui| {
                let field = ui.add(
                    egui::TextEdit::singleline(path)
                        .hint_text("/path/to/scan.radixscan")
                        .desired_width(320.0),
                );
                if field.changed() && !source.is_current() {
                    *source = Source::Saved(path.trim().to_owned());
                }
            });
        });
    }

    /// The setup sheet; returns a comparison once one finishes.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        current: Option<&Arc<ScanSnapshot>>,
    ) -> Option<ComparisonView> {
        let finished = self.poll();
        if !self.is_open {
            return finished;
        }
        let has_current = current.is_some();
        let comparing = self.job.is_some();
        let mut compare = false;
        let mut cancel = false;
        egui::Modal::new(egui::Id::unique("compare-setup")).show(ctx, |ui| {
            ui.set_width(720.0);
            ui.heading("Compare Scans");
            ui.label(
                egui::RichText::new(
                    "Choose two scans of the same location. Coverage differences will be identified.",
                )
                .weak(),
            );
            ui.separator();
            ui.add_enabled_ui(!comparing, |ui| {
                ui.horizontal(|ui| {
                    Self::source_editor(
                        ui,
                        "Earlier",
                        &mut self.before,
                        &mut self.before_path,
                        has_current,
                    );
                    if ui.button("⇄").on_hover_text("Swap Earlier and Later").clicked() {
                        std::mem::swap(&mut self.before, &mut self.after);
                        std::mem::swap(&mut self.before_path, &mut self.after_path);
                    }
                    Self::source_editor(ui, "Later", &mut self.after, &mut self.after_path, has_current);
                });
            });
            ui.separator();
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            ui.horizontal(|ui| {
                if comparing {
                    ui.spinner();
                    ui.label("Comparing…");
                    if ui.button("Stop").clicked() {
                        cancel = true;
                    }
                } else {
                    let ready = [&self.before, &self.after].iter().all(|source| match source {
                        Source::Current => has_current,
                        Source::Saved(path) => !path.trim().is_empty(),
                    });
                    if ui.add_enabled(ready, egui::Button::new("Compare")).clicked() {
                        compare = true;
                    }
                    if ui.button("Cancel").clicked() {
                        self.is_open = false;
                    }
                }
            });
        });
        if cancel && let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Relaxed);
        }
        if compare {
            if self.before == self.after {
                self.error = Some("Choose two different scans.".to_owned());
            } else {
                let repaint = ctx.clone();
                self.start(current.cloned(), move || repaint.request_repaint());
            }
        }
        finished
    }
}

// MARK: - Result view

/// What the comparison view asks the app to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComparisonAction {
    BackToScan,
    /// Show the item (by node ID) in the scan's file browser.
    ShowInBrowser(String),
    /// Reveal the item (by path) in Finder.
    Reveal(String),
}

/// Swift `currentScanNode`: the item as recorded by the side of the
/// comparison that is the scan on screen.
fn current_scan_node<'a>(
    comparison: &ScanComparison,
    current: Option<&ScanSnapshot>,
    before: Option<&'a FileNodeRecord>,
    after: Option<&'a FileNodeRecord>,
) -> Option<&'a FileNodeRecord> {
    let current = current?;
    if comparison.after.id == current.id
        && let Some(node) = after
    {
        return Some(node);
    }
    if comparison.before.id == current.id
        && let Some(node) = before
    {
        return Some(node);
    }
    None
}

/// What an item's menu and primary action can do (Swift
/// `canRevealComparisonNodeInFinder`, `canShowComparisonNodeInBrowser`).
struct ItemActions {
    reveal_path: Option<String>,
    browser_id: Option<String>,
    copy_path: Option<String>,
}

impl ItemActions {
    fn new(
        comparison: &ScanComparison,
        current: Option<&ScanSnapshot>,
        before: Option<&FileNodeRecord>,
        after: Option<&FileNodeRecord>,
        file_path: Option<&str>,
    ) -> Self {
        let node = current_scan_node(comparison, current, before, after);
        Self {
            browser_id: node
                .filter(|node| {
                    current.is_some_and(|current| current.tree_store.node_by_id(&node.id).is_some())
                })
                .map(|node| node.id.clone()),
            reveal_path: node.map(|node| node.path.clone()),
            copy_path: file_path.map(str::to_owned),
        }
    }

    /// The Reveal in Finder, Show in File Browser and Copy Path items.
    fn menu(&self, ui: &mut egui::Ui, action: &mut Option<ComparisonAction>) {
        // Existence is checked only when the menu is open.
        let revealable = self
            .reveal_path
            .as_deref()
            .filter(|path| radix_platform::exists(path));
        if ui
            .add_enabled(revealable.is_some(), egui::Button::new("Reveal in Finder"))
            .clicked()
        {
            *action = revealable.map(|path| ComparisonAction::Reveal(path.to_owned()));
            ui.close();
        }
        if ui
            .add_enabled(
                self.browser_id.is_some(),
                egui::Button::new("Show in File Browser"),
            )
            .clicked()
        {
            *action = self.browser_id.clone().map(ComparisonAction::ShowInBrowser);
            ui.close();
        }
        if ui
            .add_enabled(self.copy_path.is_some(), egui::Button::new("Copy Path"))
            .clicked()
        {
            if let Some(path) = &self.copy_path {
                ui.ctx().copy_text(path.clone());
            }
            ui.close();
        }
    }
}

/// The rows shown for the current filters and sort.
#[derive(Debug)]
struct DisplayedRows {
    query: ScanComparisonRowQuery,
    rows: Vec<ScanComparisonRow>,
}

/// A finished comparison on screen (Swift `ScanComparisonView`).
pub struct ComparisonView {
    result: ComparisonResult,
    kinds: HashSet<ScanComparisonChangeKind>,
    search_text: String,
    sort: Vec<ScanComparisonRowComparator>,
    displayed: Option<DisplayedRows>,
    selected_row: Option<String>,
    mode: DisplayMode,
    /// The significant-contributors tree for the selected kinds.
    projection: Option<ScanComparisonChangeTreeProjection>,
    expanded: HashSet<ScanComparisonChangeTreeNodeId>,
    /// "Show All Changes" for one location: the All Changes path filter.
    focused_location: Option<String>,
}

/// Swift `ScanComparisonDisplayMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DisplayMode {
    Significant,
    AllChanges,
}

/// The tree rows currently visible: each node and its depth.
fn visible_nodes<'a>(
    nodes: &'a [ScanComparisonChangeTreeNode],
    expanded: &HashSet<ScanComparisonChangeTreeNodeId>,
    depth: usize,
    out: &mut Vec<(usize, &'a ScanComparisonChangeTreeNode)>,
) {
    for node in nodes {
        out.push((depth, node));
        if expanded.contains(&node.id)
            && let Some(children) = &node.children
        {
            visible_nodes(children, expanded, depth + 1, out);
        }
    }
}

/// Swift `aggregateChangeLabel(for:)`: the kind for a single direct
/// change, else whether the summarized changes grew or shrank.
fn aggregate_change_label(
    node: &ScanComparisonChangeTreeNode,
    kinds: &HashSet<ScanComparisonChangeKind>,
) -> &'static str {
    if node.is_remainder {
        return "-";
    }
    if node.affected_count == 1
        && let Some(kind) = node.direct_change_kind.filter(|kind| kinds.contains(kind))
    {
        return kind.title();
    }
    match node.allocated_delta.signum() {
        1 => ScanComparisonChangeKind::Grew.title(),
        -1 => ScanComparisonChangeKind::Shrank.title(),
        _ => "–",
    }
}

impl std::fmt::Debug for ComparisonView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ComparisonView")
            .field("result", &self.result)
            .finish_non_exhaustive()
    }
}

fn signed_size(size: i64) -> String {
    match size.signum() {
        0 => format::size(0),
        1 => format!("+{}", format::size(size)),
        _ => format!("-{}", format::size(size.saturating_abs())),
    }
}

fn signed_count(count: i64) -> String {
    match count.signum() {
        0 => "0".to_owned(),
        1 => format!("+{count}"),
        _ => format!("-{}", count.saturating_abs()),
    }
}

fn delta_color(ui: &egui::Ui, delta: i64) -> egui::Color32 {
    match delta.signum() {
        1 => INCREASE_COLOR,
        -1 => DECREASE_COLOR,
        _ => ui.visuals().weak_text_color(),
    }
}

/// Swift `changeHeadline`.
fn change_headline(delta: i64) -> String {
    match delta.signum() {
        1 => format!("Storage increased by {}", format::size(delta)),
        -1 => format!("Storage decreased by {}", format::size(delta.saturating_abs())),
        _ => "No net storage change".to_owned(),
    }
}

/// Swift `itemLocation(for:)`: the move, else the parent path, else the kind.
fn item_location(row: &ScanComparisonRow) -> String {
    if let Some(from) = &row.moved_from_relative_path {
        return format!("{from} → {}", row.relative_path);
    }
    match row.relative_path.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => parent.to_owned(),
        _ => row.item_kind.clone(),
    }
}

/// The columns and the sort each one applies first (Swift's
/// `sortUsing:` descriptors).
const COLUMNS: [(&str, ScanComparisonRowField, SortOrder); 5] = [
    ("Item", ScanComparisonRowField::RelativePath, SortOrder::Forward),
    ("Change", ScanComparisonRowField::ChangeKind, SortOrder::Forward),
    ("Increase", ScanComparisonRowField::Increase, SortOrder::Reverse),
    ("Decrease", ScanComparisonRowField::Decrease, SortOrder::Reverse),
    (
        "Net Change",
        ScanComparisonRowField::AllocatedDelta,
        SortOrder::Forward,
    ),
];

impl ComparisonView {
    fn new(result: ComparisonResult) -> Self {
        Self {
            result,
            kinds: ScanComparisonChangeKind::all(),
            search_text: String::new(),
            sort: ScanComparisonRowComparator::DEFAULT_SORT_ORDER.to_vec(),
            displayed: None,
            selected_row: None,
            mode: DisplayMode::Significant,
            projection: None,
            expanded: HashSet::new(),
            focused_location: None,
        }
    }

    /// Swift `effectiveDisplayMode`: searching always lists all changes.
    fn effective_mode(&self) -> DisplayMode {
        if self.search_text.trim().is_empty() {
            self.mode
        } else {
            DisplayMode::AllChanges
        }
    }

    /// Rebuilds the contributors tree when the selected kinds changed.
    fn refresh_projection(&mut self) {
        if self
            .projection
            .as_ref()
            .is_some_and(|projection| projection.change_kinds == self.kinds)
        {
            return;
        }
        self.projection = self
            .result
            .comparison
            .change_tree
            .significant_projection(&self.kinds, || Ok(()))
            .ok();
    }

    /// Swift `significantStatusText`.
    fn significant_status(&self) -> String {
        let Some(projection) = &self.projection else {
            return String::new();
        };
        if self.kinds.is_empty() {
            return "No change types selected.".to_owned();
        }
        if projection.hidden_root_count == 0 {
            return "Showing all meaningful contributors; expand folders to trace their source.".to_owned();
        }
        format!(
            "Listed items account for {:.0}% of the selected impact. Other smaller changes: {}",
            projection.represented_fraction() * 100.0,
            projection.grouped_affected_count
        )
    }

    /// Swift `showAllChanges(for:)`.
    fn show_all_changes(&mut self, node: &ScanComparisonChangeTreeNode) {
        self.mode = DisplayMode::AllChanges;
        self.focused_location = (!node.relative_path.is_empty()).then(|| node.relative_path.clone());
    }

    fn significant_table(
        &mut self,
        ui: &mut egui::Ui,
        current: Option<&ScanSnapshot>,
    ) -> Option<ComparisonAction> {
        let Some(projection) = &self.projection else {
            return None;
        };
        let comparison = &self.result.comparison;
        let mut action = None;
        let mut rows = Vec::new();
        visible_nodes(&projection.roots, &self.expanded, 0, &mut rows);
        let kinds = &self.kinds;
        let mut toggled = None;
        let mut show_all = None;
        let row_height = ui.text_style_height(&egui::TextStyle::Body) * 2.2 + 6.0;
        egui_extras::TableBuilder::new(ui)
            .id_salt("comparison-tree")
            .striped(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(egui_extras::Column::remainder().at_least(260.0).clip(true))
            .column(egui_extras::Column::auto().at_least(90.0))
            .column(egui_extras::Column::auto().at_least(100.0))
            .column(egui_extras::Column::auto().at_least(100.0))
            .column(egui_extras::Column::auto().at_least(100.0))
            .header(24.0, |mut header| {
                for (title, _, _) in COLUMNS {
                    header.col(|ui| {
                        ui.strong(title);
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, rows.len(), |mut row| {
                    let (depth, node) = rows[row.index()];
                    let has_children = node
                        .children
                        .as_ref()
                        .is_some_and(|children| !children.is_empty());
                    row.col(|ui| {
                        #[allow(clippy::cast_precision_loss)]
                        ui.add_space(depth as f32 * 16.0);
                        if has_children {
                            let arrow = if self.expanded.contains(&node.id) {
                                "▾"
                            } else {
                                "▸"
                            };
                            if ui.small_button(arrow).clicked() {
                                toggled = Some(node.id.clone());
                            }
                        } else {
                            ui.add_space(20.0);
                        }
                        ui.vertical(|ui| {
                            let name = egui::RichText::new(node.name.as_str());
                            ui.add(
                                egui::Label::new(if node.is_remainder { name.weak() } else { name })
                                    .truncate(),
                            );
                            let detail = if node.is_remainder {
                                "Switch to All Changes to inspect every item".to_owned()
                            } else {
                                match node.relative_path.rsplit_once('/') {
                                    Some((parent, _)) if !parent.is_empty() => parent.to_owned(),
                                    _ => (if node.is_directory { "Folder" } else { "Item" }).to_owned(),
                                }
                            };
                            ui.add(egui::Label::new(egui::RichText::new(detail).small().weak()).truncate());
                        });
                    });
                    row.col(|ui| {
                        ui.label(aggregate_change_label(node, kinds));
                    });
                    row.col(|ui| {
                        if node.increased_allocated_size == 0 {
                            ui.label(egui::RichText::new("–").weak());
                        } else {
                            ui.colored_label(
                                INCREASE_COLOR,
                                format!("+{}", format::size(node.increased_allocated_size)),
                            );
                        }
                    });
                    row.col(|ui| {
                        if node.reclaimed_allocated_size == 0 {
                            ui.label(egui::RichText::new("–").weak());
                        } else {
                            ui.colored_label(
                                DECREASE_COLOR,
                                format!("−{}", format::size(node.reclaimed_allocated_size)),
                            );
                        }
                    });
                    row.col(|ui| {
                        let color = delta_color(ui, node.allocated_delta);
                        ui.colored_label(color, signed_size(node.allocated_delta));
                    });
                    let response = row.response();
                    let item = (!node.is_remainder).then(|| {
                        ItemActions::new(
                            comparison,
                            current,
                            node.before_node.as_ref(),
                            node.after_node.as_ref(),
                            node.file_path(),
                        )
                    });
                    // Swift's primary action: a remainder lists its changes;
                    // an item shows in the file browser; otherwise a folder
                    // opens here.
                    if response.double_clicked() {
                        if node.is_remainder {
                            show_all = Some(node.clone());
                        } else if let Some(id) = item.as_ref().and_then(|item| item.browser_id.clone()) {
                            action = Some(ComparisonAction::ShowInBrowser(id));
                        } else if has_children {
                            toggled = Some(node.id.clone());
                        }
                    }
                    response.context_menu(|ui| {
                        if ui.button("Show All Changes").clicked() {
                            show_all = Some(node.clone());
                            ui.close();
                        }
                        if let Some(item) = &item {
                            ui.separator();
                            item.menu(ui, &mut action);
                        }
                    });
                });
            });
        if let Some(id) = toggled
            && !self.expanded.remove(&id)
        {
            self.expanded.insert(id);
        }
        if let Some(node) = show_all {
            self.show_all_changes(&node);
        }
        action
    }

    fn query(&self) -> ScanComparisonRowQuery {
        let mut query = ScanComparisonRowQuery::new(self.search_text.clone(), self.sort.clone());
        query.change_kinds = self.kinds.clone();
        query.path_prefix.clone_from(&self.focused_location);
        query
    }

    /// Refilters only when the filters or sort changed.
    fn refresh_rows(&mut self) {
        let query = self.query();
        if self
            .displayed
            .as_ref()
            .is_some_and(|displayed| displayed.query == query)
        {
            return;
        }
        let rows = query
            .applying(
                &self.result.comparison.rows,
                Some(&self.result.search_index),
                || Ok(()),
            )
            .unwrap_or_default();
        self.displayed = Some(DisplayedRows { query, rows });
    }

    fn toggle_sort(&mut self, field: ScanComparisonRowField, initial: SortOrder) {
        let order = match self.sort.first() {
            Some(current) if current.field == field => match current.order {
                SortOrder::Forward => SortOrder::Reverse,
                SortOrder::Reverse => SortOrder::Forward,
            },
            _ => initial,
        };
        self.sort = vec![ScanComparisonRowComparator::with_order(field, order)];
    }

    fn header(&self, ui: &mut egui::Ui) {
        let comparison = &self.result.comparison;
        let summary = &comparison.summary;
        ui.heading("Storage Changes");
        ui.label(
            egui::RichText::new(change_headline(summary.allocated_delta()))
                .size(20.0)
                .strong()
                .color(delta_color(ui, summary.allocated_delta())),
        );
        ui.horizontal_wrapped(|ui| {
            let side = |ui: &mut egui::Ui, title: &str, snapshot: &ComparedSnapshotSummary| {
                ui.label(egui::RichText::new(title).weak());
                ui.label(egui::RichText::new(&snapshot.display_name).strong());
                ui.label(
                    egui::RichText::new(format!("· {}", format::date(Some(snapshot.comparison_date()))))
                        .weak(),
                );
            };
            side(ui, "Earlier", &comparison.before);
            ui.label("→");
            side(ui, "Later", &comparison.after);
            ui.add_space(12.0);
            ui.label(
                egui::RichText::new(format!(
                    "{} added or grew  •  {} reclaimed",
                    signed_size(summary.gross_increased_allocated_size),
                    format::size(summary.gross_reclaimed_allocated_size)
                ))
                .small()
                .weak(),
            );
        });
        // Swift `coverageBanner`.
        let coverage = &comparison.coverage;
        let (color, message) = match coverage.confidence {
            ScanComparisonConfidence::High => (
                DECREASE_COLOR,
                "Comparable: same location, matching scan settings, and complete scans.".to_owned(),
            ),
            ScanComparisonConfidence::Limited => {
                let warnings = coverage.before_warning_count + coverage.after_warning_count;
                let message = if warnings > 0 {
                    format!(
                        "Limited coverage: {warnings} unreadable locations. Missing entries below them are not necessarily deleted."
                    )
                } else {
                    "Limited coverage: scan settings are unavailable for one or both scans.".to_owned()
                };
                (ui.visuals().warn_fg_color, message)
            }
            ScanComparisonConfidence::Low => (
                ui.visuals().error_fg_color,
                "Forensic comparison only: scan coverage or settings differ, so totals may not be directly comparable."
                    .to_owned(),
            ),
        };
        ui.colored_label(color, egui::RichText::new(message).small());
        // Swift `metricStrip`.
        ui.horizontal(|ui| {
            let metric = |ui: &mut egui::Ui, title: &str, value: String| {
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new(title).small().weak());
                    ui.label(egui::RichText::new(value).strong());
                });
                ui.add_space(14.0);
            };
            metric(ui, "Files", signed_count(summary.file_count_delta()));
            metric(ui, "Folders", signed_count(summary.directory_count_delta()));
            metric(ui, "Size Changed", summary.changed_count().to_string());
            metric(ui, "Warnings", signed_count(summary.warning_count_delta()));
        });
    }

    fn filters(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.mode, DisplayMode::Significant, "Significant");
            ui.selectable_value(&mut self.mode, DisplayMode::AllChanges, "All Changes");
            ui.separator();
            ui.add(
                egui::TextEdit::singleline(&mut self.search_text)
                    .hint_text("Search")
                    .desired_width(200.0),
            );
            ui.label("Show");
            for kind in ScanComparisonChangeKind::ALL_CASES {
                let mut shown = self.kinds.contains(&kind);
                if ui.checkbox(&mut shown, kind.title()).changed() {
                    if shown {
                        self.kinds.insert(kind);
                    } else {
                        self.kinds.remove(&kind);
                    }
                }
            }
            if ui.small_button("Select All").clicked() {
                self.kinds = ScanComparisonChangeKind::all();
            }
            if ui.small_button("Clear").clicked() {
                self.kinds.clear();
            }
        });
        ui.horizontal(|ui| {
            if let Some(location) = self.focused_location.clone()
                && ui
                    .small_button(format!("✕ {location}"))
                    .on_hover_text("Clear location filter")
                    .clicked()
            {
                self.focused_location = None;
            }
            let status = if self.effective_mode() == DisplayMode::Significant {
                self.significant_status()
            } else {
                let shown = self
                    .displayed
                    .as_ref()
                    .map_or(0, |displayed| displayed.rows.len());
                let mut status = format!(
                    "Filesystem changes shown: {shown} of {}",
                    self.result.comparison.rows.len()
                );
                if !self.search_text.trim().is_empty() && self.mode == DisplayMode::Significant {
                    status.push_str("  Search uses All Changes.");
                }
                status
            };
            ui.label(egui::RichText::new(status).small().weak());
        });
    }

    fn table(&mut self, ui: &mut egui::Ui, current: Option<&ScanSnapshot>) -> Option<ComparisonAction> {
        let Some(displayed) = &self.displayed else {
            return None;
        };
        let comparison = &self.result.comparison;
        let mut action = None;
        let rows = &displayed.rows;
        let sort = self.sort.first().copied();
        let selected = self.selected_row.clone();
        let mut clicked_header = None;
        let mut clicked_row = None;
        let row_height = ui.text_style_height(&egui::TextStyle::Body) * 2.2 + 6.0;
        egui_extras::TableBuilder::new(ui)
            .striped(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(egui_extras::Column::remainder().at_least(260.0).clip(true))
            .column(egui_extras::Column::auto().at_least(90.0))
            .column(egui_extras::Column::auto().at_least(100.0))
            .column(egui_extras::Column::auto().at_least(100.0))
            .column(egui_extras::Column::auto().at_least(100.0))
            .header(24.0, |mut header| {
                for (title, field, initial) in COLUMNS {
                    header.col(|ui| {
                        let arrow = match sort {
                            Some(current) if current.field == field => match current.order {
                                SortOrder::Forward => " ▲",
                                SortOrder::Reverse => " ▼",
                            },
                            _ => "",
                        };
                        if ui
                            .add(
                                egui::Button::new(egui::RichText::new(format!("{title}{arrow}")).strong())
                                    .frame(false),
                            )
                            .clicked()
                        {
                            clicked_header = Some((field, initial));
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, rows.len(), |mut row| {
                    let item = &rows[row.index()];
                    row.set_selected(selected.as_deref() == Some(item.id.as_str()));
                    row.col(|ui| {
                        ui.vertical(|ui| {
                            ui.add(egui::Label::new(item.name.as_str()).truncate());
                            ui.add(
                                egui::Label::new(egui::RichText::new(item_location(item)).small().weak())
                                    .truncate(),
                            );
                        });
                    });
                    row.col(|ui| {
                        ui.label(item.kind.title());
                    });
                    let delta = item.allocated_delta();
                    row.col(|ui| {
                        if delta > 0 {
                            ui.colored_label(INCREASE_COLOR, format!("+{}", format::size(delta)));
                        } else {
                            ui.label(egui::RichText::new("–").weak());
                        }
                    });
                    row.col(|ui| {
                        if delta < 0 {
                            ui.colored_label(
                                DECREASE_COLOR,
                                format!("−{}", format::size(delta.saturating_abs())),
                            );
                        } else {
                            ui.label(egui::RichText::new("–").weak());
                        }
                    });
                    row.col(|ui| {
                        let color = delta_color(ui, delta);
                        ui.colored_label(color, signed_size(delta));
                    });
                    let response = row.response();
                    if response.clicked() {
                        clicked_row = Some(item.id.clone());
                    }
                    let actions = ItemActions::new(
                        comparison,
                        current,
                        item.before_node.as_ref(),
                        item.after_node.as_ref(),
                        item.file_path(),
                    );
                    // Swift's primary action reveals the item in Finder.
                    if response.double_clicked()
                        && let Some(path) = actions
                            .reveal_path
                            .as_deref()
                            .filter(|path| radix_platform::exists(path))
                    {
                        action = Some(ComparisonAction::Reveal(path.to_owned()));
                    }
                    let response = response.on_hover_text(item.relative_path.as_str());
                    response.context_menu(|ui| actions.menu(ui, &mut action));
                });
            });
        if let Some((field, initial)) = clicked_header {
            self.toggle_sort(field, initial);
        }
        if let Some(id) = clicked_row {
            self.selected_row = Some(id);
        }
        action
    }

    /// Draws the comparison in the workspace area.
    /// `current` is the scan on screen, which item actions refer to.
    pub fn show(&mut self, ui: &mut egui::Ui, current: Option<&ScanSnapshot>) -> Option<ComparisonAction> {
        let mut action = None;
        if ui.button("‹ Back to Scan").clicked() {
            action = Some(ComparisonAction::BackToScan);
        }
        ui.add_space(4.0);
        self.header(ui);
        ui.separator();
        self.refresh_projection();
        self.refresh_rows();
        self.filters(ui);
        ui.add_space(4.0);
        let has_tree = self
            .projection
            .as_ref()
            .is_some_and(|projection| !projection.roots.is_empty());
        let item_action = if self.effective_mode() == DisplayMode::Significant && has_tree {
            self.significant_table(ui, current)
        } else {
            self.table(ui, current)
        };
        action.or(item_action)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn signed_values_match_swift() {
        assert_eq!(signed_count(0), "0");
        assert_eq!(signed_count(3), "+3");
        assert_eq!(signed_count(-3), "-3");
        assert!(signed_size(1).starts_with('+'));
        assert!(signed_size(-1).starts_with('-'));
        assert_eq!(change_headline(0), "No net storage change");
    }

    #[test]
    fn root_paths_compare_without_trailing_slashes() {
        assert_eq!(normalized_root_path("/Users/me/"), "/Users/me");
        assert_eq!(normalized_root_path("/"), "/");
    }

    #[test]
    fn saved_paths_keep_their_text() {
        let path = PathBuf::from("/tmp/a.radixscan");
        assert_eq!(
            Source::Saved(path.display().to_string()),
            Source::Saved("/tmp/a.radixscan".to_owned())
        );
    }
}
