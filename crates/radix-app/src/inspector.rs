//! The selection inspector (Swift `SelectionInspectorView` and its
//! sections): what the selected item is, how much it takes up, scan
//! warnings below it, and its largest children.

use eframe::egui;
use radix_core::format;
use radix_core::labels::item_kind;
use radix_core::record::{FileNodeRecord, ScanWarning};
use radix_core::snapshot::ScanSnapshot;

/// Swift `largestChildren(of:)`: the first children in display order.
const LARGEST_CHILDREN: usize = 3;

/// What the user did in the inspector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InspectorAction {
    Select(String),
    SelectAndFocus(String),
    AddToPile(String),
    RemoveFromPile(String),
    ReviewPile,
}

/// The selected item's relation to the Discard Pile.
#[derive(Clone, Debug, Default)]
pub struct PileStatus {
    /// The marked item covering the selection (itself or an ancestor).
    pub membership: Option<FileNodeRecord>,
    /// Why the selection cannot be marked, if it cannot.
    pub refusal: Option<&'static str>,
}

#[derive(Debug, Default)]
pub struct Inspector {
    shows_warnings: bool,
}

/// Swift `relevantWarnings(for:)`: warnings at or below the node's path.
fn relevant_warnings<'a>(snapshot: &'a ScanSnapshot, node: &FileNodeRecord) -> Vec<&'a ScanWarning> {
    if node.is_synthetic {
        return Vec::new();
    }
    let root = node.path.as_str();
    snapshot
        .scan_warnings
        .iter()
        .filter(|warning| {
            warning.path == root
                || (root == "/" && warning.path.starts_with('/'))
                || warning
                    .path
                    .strip_prefix(root)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
        .collect()
}

fn section(ui: &mut egui::Ui, title: &str, add_contents: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(10.0);
    if !title.is_empty() {
        ui.label(egui::RichText::new(title).small().strong().weak());
        ui.add_space(2.0);
    }
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.set_width(ui.available_width());
        add_contents(ui);
    });
}

impl Inspector {
    /// Draws the inspector for `selected_id`; returns what the user did.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &ScanSnapshot,
        selected_id: Option<&str>,
        pile: &PileStatus,
    ) -> Option<InspectorAction> {
        let Some(node) = selected_id.and_then(|id| snapshot.tree_store.node_by_id(id)) else {
            ui.add_space(ui.available_height() / 3.0);
            ui.vertical_centered(|ui| {
                ui.label(egui::RichText::new("Nothing Selected").strong());
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("Select an item in the disk map or file browser to inspect it.")
                        .weak(),
                );
            });
            return None;
        };
        let mut action = None;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            action = self.contents(ui, snapshot, node, pile);
        });
        action
    }

    fn contents(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &ScanSnapshot,
        node: &FileNodeRecord,
        pile: &PileStatus,
    ) -> Option<InspectorAction> {
        let store = &snapshot.tree_store;
        let mut action = None;

        section(ui, "", |ui| {
            ui.label(egui::RichText::new(&node.name).heading());
            if node.is_synthetic {
                ui.label(
                    egui::RichText::new(
                        "Estimated storage that macOS reports as used but that Radix could not attribute to a regular file path.",
                    )
                    .small()
                    .weak(),
                );
            } else {
                ui.add(egui::Label::new(egui::RichText::new(&node.path).small().weak()).truncate())
                    .on_hover_text(&node.path);
            }
        });

        section(ui, "Storage", |ui| {
            ui.label(
                egui::RichText::new(format::size(node.allocated_size))
                    .size(22.0)
                    .strong(),
            );
            ui.label(egui::RichText::new("Allocated").small().weak());
            ui.horizontal(|ui| {
                let parent = store.parent_id(&node.id).and_then(|id| store.node_by_id(id));
                if let Some(share) =
                    parent.and_then(|parent| format::percentage(node.allocated_size, parent.allocated_size))
                {
                    ui.label(egui::RichText::new(share).strong());
                    ui.label(egui::RichText::new("of parent").weak());
                    ui.add_space(12.0);
                }
                let scan = format::percentage(node.allocated_size, snapshot.root().allocated_size)
                    .unwrap_or_else(|| "—".to_owned());
                ui.label(egui::RichText::new(scan).strong());
                ui.label(egui::RichText::new("of scan").weak());
            });
        });

        if node.clone_identity.is_some() || node.may_share_data_blocks {
            let (title, message) = if node.clone_identity.is_some() {
                (
                    "Shared APFS storage",
                    "logical size. Radix counts shared bytes once across clones, so deleting this file may free less than its apparent size.",
                )
            } else {
                (
                    "May share APFS storage",
                    "logical size. Parts of this file may share storage; exact shared and reclaimable bytes aren’t available from macOS.",
                )
            };
            section(ui, "", |ui| {
                ui.label(egui::RichText::new(title).strong());
                ui.label(
                    egui::RichText::new(format!("{} {message}", format::size(node.logical_size)))
                        .small()
                        .weak(),
                );
            });
        }

        let warnings = relevant_warnings(snapshot, node);
        if !warnings.is_empty() {
            section(ui, "", |ui| {
                let noun = if warnings.len() == 1 { "item" } else { "items" };
                ui.label(
                    egui::RichText::new(format!("⚠ {} {noun} could not be read", warnings.len()))
                        .strong()
                        .color(ui.visuals().warn_fg_color),
                );
                ui.label(
                    egui::RichText::new(format!("Sizes inside “{}” may be incomplete.", node.name))
                        .small()
                        .weak(),
                );
                let toggle = if self.shows_warnings {
                    "Hide Warnings"
                } else {
                    "Show Warnings"
                };
                if ui.link(toggle).clicked() {
                    self.shows_warnings = !self.shows_warnings;
                }
                if self.shows_warnings {
                    for warning in &warnings {
                        ui.label(egui::RichText::new(&warning.path).small());
                        ui.label(egui::RichText::new(&warning.message).small().weak());
                    }
                }
            });
        }

        if node.is_auto_summarized {
            section(ui, "", |ui| {
                ui.label(
                    egui::RichText::new(
                        "Radix grouped this folder during the scan. Expand it to inspect individual items.",
                    )
                    .small()
                    .weak(),
                );
            });
        }

        if node.is_directory {
            let children: Vec<&FileNodeRecord> = store
                .children(Some(&node.id))
                .into_iter()
                .take(LARGEST_CHILDREN)
                .collect();
            if !children.is_empty() {
                section(ui, "Largest Children", |ui| {
                    for child in children {
                        let response = ui
                            .horizontal(|ui| {
                                let name = ui.add(
                                    egui::Label::new(&child.name)
                                        .truncate()
                                        .sense(egui::Sense::click()),
                                );
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    ui.label(
                                        egui::RichText::new(format::size(child.allocated_size))
                                            .small()
                                            .weak(),
                                    );
                                });
                                name
                            })
                            .inner;
                        if response.clicked() {
                            // Swift `selectLargestChild`: folders with children are focused.
                            action = Some(
                                if child.is_directory && store.contains_children(Some(&child.id)) {
                                    InspectorAction::SelectAndFocus(child.id.clone())
                                } else {
                                    InspectorAction::Select(child.id.clone())
                                },
                            );
                        }
                    }
                });
            }
        }

        // Swift `InspectorDiscardPileSection`, `InspectorAvailabilityNotice`
        // and the action bar.
        section(ui, "Discard Pile", |ui| match &pile.membership {
            Some(root) if root.id == node.id => {
                ui.label(egui::RichText::new("In Discard Pile").strong());
                if ui.button("Remove from Discard Pile").clicked() {
                    action = Some(InspectorAction::RemoveFromPile(node.id.clone()));
                }
            }
            Some(root) => {
                ui.label(
                    egui::RichText::new(format!(
                        "{} is in the Discard Pile, so this item is included with it.",
                        root.name
                    ))
                    .small()
                    .weak(),
                );
                if ui.button("Review Discard Pile").clicked() {
                    action = Some(InspectorAction::ReviewPile);
                }
            }
            None => {
                if let Some(refusal) = pile.refusal {
                    ui.label(egui::RichText::new(refusal).small().weak());
                } else if ui.button("Add to Discard Pile").on_hover_text("⇧⌘L").clicked() {
                    action = Some(InspectorAction::AddToPile(node.id.clone()));
                }
            }
        });

        if !node.is_synthetic {
            section(ui, "Details", |ui| {
                egui::Grid::new("inspector-details")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("Kind").weak());
                        ui.label(item_kind(node));
                        ui.end_row();
                        ui.label(egui::RichText::new("Modified").weak());
                        ui.label(format::date(node.last_modified));
                        ui.end_row();
                        if node.is_directory {
                            ui.label(egui::RichText::new("Files").weak());
                            ui.label(node.descendant_file_count.to_string());
                            ui.end_row();
                        }
                    });
            });
        }
        action
    }
}
