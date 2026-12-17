//! A summary of a multi-item selection (Swift
//! `InspectorSelectionSummary`).

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use radix_core::collation::localized_standard_compare;
use radix_core::record::FileNodeRecord;
use radix_core::store::FileTreeStore;

/// Counts, the deduplicated size and storage notes for selected items.
#[derive(Clone, Debug)]
pub struct SelectionSummary {
    /// The selected items still in the scan.
    pub nodes: Vec<FileNodeRecord>,
    /// The selected items not inside another selected item.
    pub top_level: Vec<FileNodeRecord>,
    /// The top-level items' allocated size, so nothing is counted twice.
    pub allocated_size: i64,
    pub overlapping: bool,
    /// Selected IDs no longer in the scan.
    pub missing: usize,
    pub folders: usize,
    pub packages: usize,
    pub files: usize,
    pub storage_categories: usize,
    pub shares_storage: bool,
    pub known_clones: bool,
}

impl SelectionSummary {
    #[must_use]
    pub fn new(selected_ids: &HashSet<String>, store: &FileTreeStore) -> Self {
        let nodes: Vec<FileNodeRecord> = selected_ids
            .iter()
            .filter_map(|id| store.node_by_id(id).cloned())
            .collect();
        let missing = selected_ids.len() - nodes.len();
        let mut summary = Self {
            nodes: Vec::new(),
            top_level: Vec::new(),
            allocated_size: 0,
            overlapping: false,
            missing,
            folders: 0,
            packages: 0,
            files: 0,
            storage_categories: 0,
            shares_storage: false,
            known_clones: false,
        };
        for node in &nodes {
            if node.is_synthetic {
                summary.storage_categories += 1;
            } else if node.is_package {
                summary.packages += 1;
            } else if node.is_directory {
                summary.folders += 1;
            } else {
                summary.files += 1;
            }
            if node.clone_identity.is_some() {
                summary.known_clones = true;
                summary.shares_storage = true;
            } else if node.may_share_data_blocks {
                summary.shares_storage = true;
            }
        }
        let present: Vec<&str> = nodes.iter().map(|node| node.id.as_str()).collect();
        let by_id: HashMap<&str, &FileNodeRecord> =
            nodes.iter().map(|node| (node.id.as_str(), node)).collect();
        summary.top_level = store
            .top_level_node_ids(&present)
            .iter()
            .filter_map(|id| by_id.get(id.as_str()).map(|node| (*node).clone()))
            .collect();
        summary.overlapping = summary.top_level.len() != nodes.len();
        summary.allocated_size = summary
            .top_level
            .iter()
            .fold(0i64, |total, node| total.saturating_add(node.allocated_size));
        summary.nodes = nodes;
        summary
    }

    /// Swift `selectionTitle`.
    #[must_use]
    pub fn title(&self) -> String {
        format!("{} Items Selected", self.nodes.len() + self.missing)
    }

    /// Swift `selectionBreakdown`.
    #[must_use]
    pub fn breakdown(&self) -> String {
        breakdown(self.folders, self.files, self.packages, self.storage_categories)
    }

    /// Swift `storageNotes`.
    #[must_use]
    pub fn storage_notes(&self) -> Vec<&'static str> {
        let mut notes = Vec::new();
        if self.overlapping {
            notes.push("Items inside another selected folder are included with that folder.");
        }
        if self.missing > 0 {
            notes.push(
                "Some selected items are no longer available in this scan and are excluded from totals.",
            );
        }
        notes
    }

    /// The selected items by allocated size, largest first, then by name;
    /// at most `limit` of them.
    #[must_use]
    pub fn largest(&self, limit: usize) -> Vec<&FileNodeRecord> {
        let mut nodes: Vec<&FileNodeRecord> = self.nodes.iter().collect();
        nodes.sort_by(|lhs, rhs| ordering(lhs, rhs));
        nodes.truncate(limit);
        nodes
    }

    /// The top-level items' IDs (what marking the selection marks).
    #[must_use]
    pub fn top_level_ids(&self) -> Vec<String> {
        self.top_level.iter().map(|node| node.id.clone()).collect()
    }
}

/// Swift `isOrderedBefore`: larger first, then Finder name order.
fn ordering(lhs: &FileNodeRecord, rhs: &FileNodeRecord) -> Ordering {
    rhs.allocated_size
        .cmp(&lhs.allocated_size)
        .then_with(|| localized_standard_compare(&lhs.name, &rhs.name))
}

fn breakdown(folders: usize, files: usize, packages: usize, storage_categories: usize) -> String {
    let mut components = Vec::new();
    if folders > 0 {
        components.push(format!("{folders} folders"));
    }
    if files > 0 {
        components.push(format!("{files} files"));
    }
    if packages > 0 {
        components.push(format!("{packages} packages"));
    }
    if storage_categories > 0 {
        components.push(format!("{storage_categories} storage categories"));
    }
    components.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breakdown_lists_only_present_kinds_in_swift_order() {
        assert_eq!(breakdown(2, 3, 0, 0), "2 folders · 3 files");
        assert_eq!(breakdown(0, 0, 1, 4), "1 packages · 4 storage categories");
        assert_eq!(breakdown(0, 0, 0, 0), "");
    }
}
