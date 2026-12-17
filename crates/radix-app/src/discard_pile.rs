//! The Discard Pile: items marked for review before moving them to the
//! Trash (Swift `DiscardPileState`, `TrashFlowController` and
//! `DiscardPileReviewSheet`). Marks are undoable; moving to the Trash asks
//! first and never touches protected locations.

use std::collections::{HashMap, HashSet};

use eframe::egui;
use radix_core::cloud::{self, CloudStorageImpact};
use radix_core::discard::{DiscardPileHistory, DiscardPileState, top_level_trash_nodes};
use radix_core::format;
use radix_core::record::FileNodeRecord;
use radix_core::snapshot::ScanSnapshot;
use radix_core::trash::TrashSafetyPolicy;
use radix_scan::engine::default_mounted_file_systems;

/// What a Trash move did.
#[derive(Debug, Default)]
pub struct TrashOutcome {
    /// The nodes now in the Trash.
    pub moved: Vec<FileNodeRecord>,
    /// Items that could not be moved, with the reason.
    pub failures: Vec<(String, String)>,
}

/// The IDs of items being dragged to the Discard Pile (the drag-and-drop
/// payload; Swift drags rows onto `DiscardPileSidebarButton`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PileDrag(pub Vec<String>);

impl PileDrag {
    /// "name" for one item, "N items" for more.
    #[must_use]
    pub fn label(&self) -> String {
        match self.0.as_slice() {
            [one] => one
                .rsplit('/')
                .find(|part| !part.is_empty())
                .unwrap_or(one)
                .to_owned(),
            many => format!("{} items", many.len()),
        }
    }
}

/// Something the app must apply to its snapshot.
#[derive(Debug)]
pub enum PileEvent {
    Trashed(TrashOutcome),
}

/// What a cloud-storage confirmation is for (Swift
/// `PendingCloudFileAction.Kind`, without Delete Permanently yet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloudActionKind {
    AddToDiscardPile,
    MoveToTrash,
}

/// An action waiting for the cloud-storage confirmation.
#[derive(Debug)]
struct PendingCloudAction {
    kind: CloudActionKind,
    /// The nodes to mark; empty for a Trash move, which takes the marks.
    nodes: Vec<FileNodeRecord>,
    count: usize,
    impact: CloudStorageImpact,
}

/// Swift `AppModel.cloudStorageImpact(of:)`: any item stored in the cloud
/// wins over items that contain cloud storage. Each cloud root is checked
/// on disk at most once.
fn cloud_storage_impact<'a>(paths: impl IntoIterator<Item = &'a str>) -> Option<CloudStorageImpact> {
    let mut existence: HashMap<String, bool> = HashMap::new();
    let mut contains_cloud_storage = false;
    for path in paths {
        let impact = cloud::impact(path, |root| {
            *existence
                .entry(root.to_owned())
                .or_insert_with(|| std::path::Path::new(root).exists())
        });
        match impact {
            Some(CloudStorageImpact::StoredInCloud) => return Some(CloudStorageImpact::StoredInCloud),
            Some(CloudStorageImpact::ContainsCloudStorage) => contains_cloud_storage = true,
            None => {}
        }
    }
    contains_cloud_storage.then_some(CloudStorageImpact::ContainsCloudStorage)
}

/// Swift `ContentView.cloudFileConfirmationTitle`.
const fn cloud_title(kind: CloudActionKind, single: bool) -> &'static str {
    match (kind, single) {
        (CloudActionKind::AddToDiscardPile, true) => "Add Cloud Item to Discard Pile?",
        (CloudActionKind::AddToDiscardPile, false) => "Add Cloud Items to Discard Pile?",
        (CloudActionKind::MoveToTrash, true) => "Move Cloud Item to Trash?",
        (CloudActionKind::MoveToTrash, false) => "Move Cloud Items to Trash?",
    }
}

/// Swift `ContentView.cloudFileConfirmationMessage`.
const fn cloud_message(kind: CloudActionKind, impact: CloudStorageImpact) -> &'static str {
    match (kind, impact) {
        (CloudActionKind::AddToDiscardPile, CloudStorageImpact::StoredInCloud) => {
            "This selection is stored in cloud storage. If you later move it to the Trash, it may also be deleted from the cloud and other synced devices."
        }
        (CloudActionKind::MoveToTrash, CloudStorageImpact::StoredInCloud) => {
            "This selection is stored in cloud storage. Moving it to the Trash may also delete it from the cloud and other synced devices."
        }
        (CloudActionKind::AddToDiscardPile, CloudStorageImpact::ContainsCloudStorage) => {
            "This selection contains a cloud storage folder. If you later move it to the Trash, cloud files inside it may also be deleted from the cloud and other synced devices."
        }
        (CloudActionKind::MoveToTrash, CloudStorageImpact::ContainsCloudStorage) => {
            "This selection contains a cloud storage folder. Moving it to the Trash may also delete cloud files inside it from the cloud and other synced devices."
        }
    }
}

/// Swift `FileActionError.readOnlyMode` (also the inspector's
/// `InspectorAvailabilityNoticeKind.readOnlyMode` message).
pub const READ_ONLY_MODE_MESSAGE: &str =
    "Read-only mode is enabled. Turn it off in Settings to use file cleanup actions.";

pub struct DiscardPile {
    history: DiscardPileHistory,
    policy: TrashSafetyPolicy,
    /// Swift `TrashFlowController.isReadOnlyMode`: no marking, undo, redo
    /// or Trash moves; removing marks still works.
    read_only: bool,
    pub shows_review: bool,
    confirming_clear: bool,
    confirming_trash: bool,
    pending_cloud: Option<PendingCloudAction>,
    report: Option<String>,
}

impl std::fmt::Debug for DiscardPile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscardPile")
            .field("marks", &self.history.current().marks.len())
            .finish_non_exhaustive()
    }
}

impl Default for DiscardPile {
    fn default() -> Self {
        let mounts: Vec<String> = default_mounted_file_systems()
            .into_iter()
            .map(|mount| mount.mount_path)
            .collect();
        Self {
            history: DiscardPileHistory::new(DiscardPileState::default()),
            policy: TrashSafetyPolicy::live(&mounts),
            read_only: false,
            shows_review: false,
            confirming_clear: false,
            confirming_trash: false,
            pending_cloud: None,
            report: None,
        }
    }
}

impl DiscardPile {
    /// Swift `TrashFlowController.setReadOnlyMode`: turning it on drops a
    /// waiting Trash or cloud confirmation.
    pub fn set_read_only(&mut self, is_enabled: bool) {
        if is_enabled == self.read_only {
            return;
        }
        self.read_only = is_enabled;
        if is_enabled {
            self.confirming_trash = false;
            self.pending_cloud = None;
        }
    }

    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// IDs of marks that apply to `snapshot` (Swift `matchingNodeIDs`).
    #[must_use]
    pub fn root_ids(&self, snapshot: &ScanSnapshot) -> HashSet<String> {
        self.history.current().matching_node_ids(Some(snapshot))
    }

    /// The marked nodes of `snapshot`, in marking order.
    #[must_use]
    pub fn nodes(&self, snapshot: &ScanSnapshot) -> Vec<FileNodeRecord> {
        let ids = self.root_ids(snapshot);
        self.history
            .current()
            .node_ids()
            .filter(|id| ids.contains(*id))
            .filter_map(|id| snapshot.tree_store.node_by_id(id).cloned())
            .collect()
    }

    /// Swift `DiscardPileSummary.markedItemsText`.
    #[must_use]
    pub fn summary_text(&self, snapshot: &ScanSnapshot) -> Option<String> {
        let nodes = self.nodes(snapshot);
        if nodes.is_empty() {
            return None;
        }
        let size = nodes
            .iter()
            .fold(0i64, |total, node| total.saturating_add(node.allocated_size));
        let noun = if nodes.len() == 1 { "item" } else { "items" };
        Some(format!("{} {noun} • {}", nodes.len(), format::size(size)))
    }

    /// Why `node` cannot be marked, if it cannot (Swift
    /// `FileNodeActionAvailability.canMoveToTrash` and its notices).
    #[must_use]
    pub fn refusal(&self, node: &FileNodeRecord, snapshot: &ScanSnapshot) -> Option<&'static str> {
        if snapshot.source.is_imported() {
            // Swift `InspectorAvailabilityNoticeKind.savedScan`.
            Some("This selection comes from a saved scan. Removal actions are unavailable.")
        } else if node.is_synthetic {
            Some("This item does not represent a regular file path.")
        } else if node.id == snapshot.root().id {
            Some("The scanned folder or volume itself cannot be added to the Discard Pile.")
        } else if self.policy.block_reason(&node.path).is_some() {
            Some("This location is protected from removal.")
        } else if self.read_only {
            // Swift `SelectionInspectorView.availabilityNotice(for:)`.
            Some(READ_ONLY_MODE_MESSAGE)
        } else {
            None
        }
    }

    /// The mark that covers `node` (itself or an ancestor), if any.
    #[must_use]
    pub fn membership(&self, node: &FileNodeRecord, snapshot: &ScanSnapshot) -> Option<FileNodeRecord> {
        let ids = self.root_ids(snapshot);
        snapshot
            .tree_store
            .path_to(Some(&node.id))
            .into_iter()
            .rev()
            .find(|ancestor| ids.contains(&ancestor.id))
            .cloned()
    }

    /// Marks the nodes that may be marked; returns how many were added.
    /// Items in or containing cloud storage wait for a confirmation first
    /// and count as none added until then.
    pub fn add(&mut self, nodes: &[FileNodeRecord], snapshot: &ScanSnapshot) -> usize {
        self.add_checked(nodes, snapshot, false)
    }

    /// Whether a confirmation of the pile's is waiting for the user.
    #[must_use]
    pub const fn has_pending_dialog(&self) -> bool {
        self.pending_cloud.is_some() || self.confirming_clear || self.confirming_trash
    }

    fn add_checked(
        &mut self,
        nodes: &[FileNodeRecord],
        snapshot: &ScanSnapshot,
        cloud_warning_accepted: bool,
    ) -> usize {
        let allowed: Vec<FileNodeRecord> = nodes
            .iter()
            .filter(|node| self.refusal(node, snapshot).is_none())
            .cloned()
            .collect();
        if allowed.is_empty() {
            return 0;
        }
        let addition = self.history.current().adding(&allowed, snapshot);
        let added = addition.added_node_ids.len();
        if !cloud_warning_accepted {
            let impact = cloud_storage_impact(
                allowed
                    .iter()
                    .filter(|node| addition.added_node_ids.contains(&node.id))
                    .map(|node| node.path.as_str()),
            );
            if let Some(impact) = impact {
                self.pending_cloud = Some(PendingCloudAction {
                    kind: CloudActionKind::AddToDiscardPile,
                    count: allowed.len(),
                    nodes: allowed,
                    impact,
                });
                return 0;
            }
        }
        if added > 0 {
            self.history.change(addition.pile, "Add to Discard Pile");
        }
        added
    }

    pub fn remove(&mut self, node_id: &str) {
        let ids = HashSet::from([node_id.to_owned()]);
        let pile = self.history.current().removing_ids(&ids);
        self.history.change(pile, "Remove from Discard Pile");
    }

    /// Swift `canUndoDiscardPileChange` (off in read-only mode).
    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.read_only && self.history.can_undo()
    }

    /// Swift `canRedoDiscardPileChange` (off in read-only mode).
    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.read_only && self.history.can_redo()
    }

    pub fn undo(&mut self) -> bool {
        !self.read_only && self.history.undo()
    }

    pub fn redo(&mut self) -> bool {
        !self.read_only && self.history.redo()
    }

    /// Moves the marked items (top-level ones only) to the Trash and drops
    /// their marks.
    fn move_to_trash(&mut self, snapshot: &ScanSnapshot) -> TrashOutcome {
        if self.read_only {
            self.report = Some(READ_ONLY_MODE_MESSAGE.to_owned());
            return TrashOutcome::default();
        }
        let nodes = top_level_trash_nodes(&self.nodes(snapshot), Some(&snapshot.tree_store));
        let mut outcome = TrashOutcome::default();
        for node in nodes {
            if let Some(reason) = self.refusal(&node, snapshot) {
                outcome.failures.push((node.path.clone(), reason.to_owned()));
                continue;
            }
            match radix_platform::move_to_trash(&node.path) {
                Ok(_) => outcome.moved.push(node),
                Err(error) => outcome.failures.push((node.path.clone(), error.to_string())),
            }
        }
        if let Some(pile) = self
            .history
            .current()
            .removing_moved(&outcome.moved, Some(snapshot), true)
        {
            self.history.replace(pile);
        }
        self.history.invalidate();
        let moved_text = match outcome.moved.len() {
            1 => "Moved 1 item to the Trash.".to_owned(),
            count => format!("Moved {count} items to the Trash."),
        };
        self.report = Some(if outcome.failures.is_empty() {
            moved_text
        } else {
            let failures: Vec<String> = outcome
                .failures
                .iter()
                .map(|(path, reason)| format!("{path}: {reason}"))
                .collect();
            format!("{moved_text}\nCould not move:\n{}", failures.join("\n"))
        });
        outcome
    }

    /// The review window; returns what the app must apply.
    pub fn show_review(&mut self, ctx: &egui::Context, snapshot: &ScanSnapshot) -> Option<PileEvent> {
        if !self.shows_review {
            return None;
        }
        let nodes = self.nodes(snapshot);
        let mut open = true;
        let mut event = None;
        let mut removed = None;
        egui::Window::new("Discard Pile")
            .open(&mut open)
            .default_size([560.0, 420.0])
            .collapsible(false)
            .show(ctx, |ui| {
                ui.label(egui::RichText::new(self.summary_text(snapshot).unwrap_or_else(|| "Empty".to_owned())).weak());
                if let Some(report) = &self.report {
                    ui.label(report);
                }
                ui.separator();
                egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                    if nodes.is_empty() {
                        ui.label(egui::RichText::new("Add items from the disk map, the table or the inspector to review them here.").weak());
                    }
                    for node in &nodes {
                        ui.horizontal(|ui| {
                            if ui.small_button("−").on_hover_text(format!("Remove {} from Discard Pile", node.name)).clicked() {
                                removed = Some(node.id.clone());
                            }
                            ui.vertical(|ui| {
                                ui.label(&node.name);
                                ui.label(egui::RichText::new(&node.path).small().weak());
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(format::size(node.allocated_size));
                            });
                        });
                    }
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(!nodes.is_empty(), |ui| {
                        if ui.button("Remove All Marks…").clicked() {
                            self.confirming_clear = true;
                        }
                        // Swift `canMoveDiscardPileToTrash`.
                        if ui
                            .add_enabled(!self.read_only, egui::Button::new("Move to Trash…"))
                            .clicked()
                        {
                            self.confirming_trash = true;
                        }
                    });
                });
            });
        if let Some(id) = removed {
            self.remove(&id);
        }
        if !open {
            self.shows_review = false;
            self.report = None;
        }

        if self.confirming_clear {
            modal(
                ctx,
                "Remove All Marks?",
                "This removes all marked items from the Discard Pile. Files on disk are unchanged.",
                "Remove All Marks",
                |confirmed| {
                    if confirmed {
                        let pile = DiscardPileState::default();
                        self.history.change(pile, "Clear Discard Pile");
                    }
                    self.confirming_clear = false;
                },
            );
        }
        if self.confirming_trash {
            let count = top_level_trash_nodes(&nodes, Some(&snapshot.tree_store)).len();
            let message = if count == 1 {
                format!(
                    "Radix will ask the system to move {} to the Trash.",
                    nodes[0].name
                )
            } else {
                format!("Radix will ask the system to move {count} selected items to the Trash.")
            };
            let action = format!("Move {count} Items to Trash");
            let mut confirmed_trash = false;
            modal(ctx, "Move to Trash?", &message, &action, |confirmed| {
                confirmed_trash = confirmed;
                self.confirming_trash = false;
            });
            if confirmed_trash {
                // Swift asks a second time before moving cloud items.
                let top_level = top_level_trash_nodes(&nodes, Some(&snapshot.tree_store));
                if let Some(impact) = cloud_storage_impact(top_level.iter().map(|node| node.path.as_str())) {
                    self.pending_cloud = Some(PendingCloudAction {
                        kind: CloudActionKind::MoveToTrash,
                        nodes: Vec::new(),
                        count: top_level.len(),
                        impact,
                    });
                } else {
                    event = Some(PileEvent::Trashed(self.move_to_trash(snapshot)));
                }
            }
        }
        event
    }
}

impl DiscardPile {
    /// The cloud-storage confirmation, shown whether or not the review
    /// window is open; returns what the app must apply.
    pub fn show_cloud_confirmation(
        &mut self,
        ctx: &egui::Context,
        snapshot: &ScanSnapshot,
    ) -> Option<PileEvent> {
        let pending = self.pending_cloud.as_ref()?;
        let title = cloud_title(pending.kind, pending.count == 1);
        let message = cloud_message(pending.kind, pending.impact);
        let action = match pending.kind {
            CloudActionKind::AddToDiscardPile => "Add to Discard Pile",
            CloudActionKind::MoveToTrash => "Move to Trash",
        };
        let mut decision = None;
        modal(ctx, title, message, action, |confirmed| {
            decision = Some(confirmed)
        });
        let confirmed = decision?;
        let pending = self.pending_cloud.take()?;
        if !confirmed {
            return None;
        }
        match pending.kind {
            CloudActionKind::AddToDiscardPile => {
                self.add_checked(&pending.nodes, snapshot, true);
                None
            }
            CloudActionKind::MoveToTrash => Some(PileEvent::Trashed(self.move_to_trash(snapshot))),
        }
    }
}

/// A small confirmation dialog; `done(true)` when confirmed.
fn modal(ctx: &egui::Context, title: &str, message: &str, action: &str, done: impl FnOnce(bool)) {
    let mut result = None;
    egui::Modal::new(egui::Id::unique(("confirm", title))).show(ctx, |ui| {
        ui.set_width(380.0);
        ui.heading(title);
        ui.add_space(6.0);
        ui.label(message);
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if ui.button(action).clicked() {
                result = Some(true);
            }
            if ui.button("Cancel").clicked() {
                result = Some(false);
            }
        });
    });
    if let Some(confirmed) = result {
        done(confirmed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_in_cloud_wins_over_containing_cloud_storage() {
        assert_eq!(cloud_storage_impact(["/tmp/radix-not-cloud"]), None);
        assert_eq!(
            cloud_storage_impact([
                "/tmp/radix-not-cloud",
                "/Users/someone/Library/CloudStorage/Drive/a"
            ]),
            Some(CloudStorageImpact::StoredInCloud)
        );
    }

    #[test]
    fn drag_label_names_one_item_and_counts_more() {
        assert_eq!(PileDrag(vec!["/Users/me/Movies".into()]).label(), "Movies");
        assert_eq!(PileDrag(vec!["/a".into(), "/b".into()]).label(), "2 items");
        assert_eq!(PileDrag(vec!["/".into()]).label(), "/");
    }

    #[test]
    fn cloud_texts_follow_the_count() {
        assert_eq!(
            cloud_title(CloudActionKind::MoveToTrash, true),
            "Move Cloud Item to Trash?"
        );
        assert_eq!(
            cloud_title(CloudActionKind::AddToDiscardPile, false),
            "Add Cloud Items to Discard Pile?"
        );
    }
}
