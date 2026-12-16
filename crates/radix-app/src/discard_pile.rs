//! The Discard Pile: items marked for review before moving them to the
//! Trash (Swift `DiscardPileState`, `TrashFlowController` and
//! `DiscardPileReviewSheet`). Marks are undoable; moving to the Trash asks
//! first and never touches protected locations.

use std::collections::HashSet;

use eframe::egui;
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

/// Something the app must apply to its snapshot.
#[derive(Debug)]
pub enum PileEvent {
    Trashed(TrashOutcome),
}

pub struct DiscardPile {
    history: DiscardPileHistory,
    policy: TrashSafetyPolicy,
    pub shows_review: bool,
    confirming_clear: bool,
    confirming_trash: bool,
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
            shows_review: false,
            confirming_clear: false,
            confirming_trash: false,
            report: None,
        }
    }
}

impl DiscardPile {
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
        if node.is_synthetic {
            Some("This item does not represent a regular file path.")
        } else if node.id == snapshot.root().id {
            Some("The scanned folder or volume itself cannot be added to the Discard Pile.")
        } else if self.policy.block_reason(&node.path).is_some() {
            Some("This location is protected from removal.")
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
    pub fn add(&mut self, nodes: &[FileNodeRecord], snapshot: &ScanSnapshot) -> usize {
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

    pub fn undo(&mut self) -> bool {
        self.history.undo()
    }

    pub fn redo(&mut self) -> bool {
        self.history.redo()
    }

    /// Moves the marked items (top-level ones only) to the Trash and drops
    /// their marks.
    fn move_to_trash(&mut self, snapshot: &ScanSnapshot) -> TrashOutcome {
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
                        if ui.button("Move to Trash…").clicked() {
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
                event = Some(PileEvent::Trashed(self.move_to_trash(snapshot)));
            }
        }
        event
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
