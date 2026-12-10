//! Port of `DiscardPileState` and the pure Discard Pile operations of
//! `TrashFlowController`, plus its 50-level undo history.
//!
//! A mark remembers the node as scanned. It only applies to a later tree when
//! the node at the same path is still the same file (same identity, no
//! conflicting trash evidence); nodes without an identity only match inside
//! the tree they were marked in.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::record::{FileNodeRecord, Timestamp};
use crate::snapshot::ScanSnapshot;
use crate::store::FileTreeStore;

/// Undo levels kept for the Discard Pile (Swift `levelsOfUndo = 50`).
pub const UNDO_LEVELS: usize = 50;

/// How sure a mark is that a current node is the file it marked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityComparison {
    Same,
    Different,
    Unknown,
}

/// One marked node.
#[derive(Clone, Debug)]
pub struct Mark {
    pub node: FileNodeRecord,
    /// The tree content a node without an identity was marked in.
    pub unidentified_tree_id: Option<u64>,
    /// Changes after this time may be missing from the scan that recorded `node`.
    pub scanned_at: Timestamp,
}

impl PartialEq for Mark {
    fn eq(&self, other: &Self) -> bool {
        let lhs = self.node.file_identity.as_ref();
        let rhs = other.node.file_identity.as_ref();
        self.node == other.node
            && self.unidentified_tree_id == other.unidentified_tree_id
            && self.scanned_at == other.scanned_at
            && lhs.and_then(|identity| identity.birth_time())
                == rhs.and_then(|identity| identity.birth_time())
            && lhs.and_then(|identity| identity.trash_resource_identifier())
                == rhs.and_then(|identity| identity.trash_resource_identifier())
    }
}

impl Mark {
    /// Marks `node`; the tree ID is kept only when the node has no identity.
    #[must_use]
    pub fn new(node: FileNodeRecord, tree_id: Option<u64>, scanned_at: Timestamp) -> Self {
        let unidentified_tree_id = if node.file_identity.is_none() {
            tree_id
        } else {
            None
        };
        Self {
            node,
            unidentified_tree_id,
            scanned_at,
        }
    }

    /// Whether `current`, in the tree with content `tree_id`, is the marked file.
    #[must_use]
    pub fn matches(&self, current: &FileNodeRecord, tree_id: u64) -> bool {
        if self.node.id != current.id {
            return false;
        }
        if self.node.file_identity.is_none() {
            return self.unidentified_tree_id == Some(tree_id) && current.file_identity.is_none();
        }
        Self::matches_identity(&self.node, current)
    }

    /// Whether `current` is certainly the same file as `original`.
    #[must_use]
    pub fn matches_identity(original: &FileNodeRecord, current: &FileNodeRecord) -> bool {
        Self::compare_identity(original, current) == IdentityComparison::Same
    }

    /// Compares two records at the same path, bridging resource-identifier and
    /// device/inode identities where the evidence allows.
    #[must_use]
    pub fn compare_identity(original: &FileNodeRecord, current: &FileNodeRecord) -> IdentityComparison {
        if original.id != current.id {
            return IdentityComparison::Different;
        }
        let (Some(first), Some(second)) = (&original.file_identity, &current.file_identity) else {
            return if original.file_identity == current.file_identity {
                IdentityComparison::Same
            } else {
                IdentityComparison::Different
            };
        };
        if first.has_conflicting_trash_evidence(second) {
            return IdentityComparison::Different;
        }
        if first == second {
            return IdentityComparison::Same;
        }
        if original.is_symbolic_link
            || current.is_symbolic_link
            || first.is_file_system_identity() == second.is_file_system_identity()
        {
            return IdentityComparison::Different;
        }
        if let Some(identifier) = first.trash_resource_identifier()
            && Some(identifier) == second.trash_resource_identifier()
        {
            return IdentityComparison::Same;
        }
        if let (Some(lhs), Some(rhs)) = (first.darwin_identity(), second.darwin_identity()) {
            return if lhs == rhs {
                IdentityComparison::Same
            } else {
                IdentityComparison::Different
            };
        }
        if let (Some(lhs), Some(rhs)) = (
            first.scan_file_system_identity(),
            second.scan_file_system_identity(),
        ) {
            return if lhs == rhs {
                IdentityComparison::Same
            } else {
                IdentityComparison::Different
            };
        }
        IdentityComparison::Unknown
    }
}

/// The marked nodes, in marking order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiscardPileState {
    pub marks: Vec<Mark>,
}

/// The result of [`DiscardPileState::adding`].
#[derive(Clone, Debug, PartialEq)]
pub struct DiscardPileAddition {
    pub pile: DiscardPileState,
    pub matching_node_ids: HashSet<String>,
    pub added_node_ids: HashSet<String>,
}

impl DiscardPileState {
    #[must_use]
    pub const fn new(marks: Vec<Mark>) -> Self {
        Self { marks }
    }

    /// The marked records.
    pub fn nodes(&self) -> impl Iterator<Item = &FileNodeRecord> {
        self.marks.iter().map(|mark| &mark.node)
    }

    /// The marked node IDs, in order.
    pub fn node_ids(&self) -> impl Iterator<Item = &str> {
        self.marks.iter().map(|mark| mark.node.id.as_str())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    /// IDs of marks that still match nodes of a complete, live snapshot.
    #[must_use]
    pub fn matching_node_ids(&self, snapshot: Option<&ScanSnapshot>) -> HashSet<String> {
        let Some(snapshot) = snapshot.filter(|s| s.is_complete && s.source.allows_file_mutation()) else {
            return HashSet::new();
        };
        let tree = &snapshot.tree_store;
        self.marks
            .iter()
            .filter_map(|mark| {
                let current = tree.node_by_id(&mark.node.id)?;
                mark.matches(current, tree.content_id())
                    .then(|| current.id.clone())
            })
            .collect()
    }

    /// Marks `validated_nodes` from `snapshot`: a re-mark of a changed file
    /// replaces its mark; a matching mark below a marked directory is dropped
    /// when either was just marked (and the directory's mark is at least as
    /// well identified).
    #[must_use]
    pub fn adding(&self, validated_nodes: &[FileNodeRecord], snapshot: &ScanSnapshot) -> DiscardPileAddition {
        let tree = &snapshot.tree_store;
        let tree_id = tree.content_id();
        let mut updated = self.marks.clone();
        let mut offsets: HashMap<String, usize> = updated
            .iter()
            .enumerate()
            .map(|(offset, mark)| (mark.node.id.clone(), offset))
            .collect();
        let mut added = HashSet::new();
        for node in validated_nodes {
            let mark = Mark::new(node.clone(), Some(tree_id), snapshot.tree_read_started_at);
            if let Some(&offset) = offsets.get(&node.id) {
                if updated[offset].matches(node, tree_id) {
                    continue;
                }
                updated[offset] = mark;
            } else {
                offsets.insert(node.id.clone(), updated.len());
                updated.push(mark);
            }
            added.insert(node.id.clone());
        }

        let incoming: HashSet<&str> = validated_nodes.iter().map(|node| node.id.as_str()).collect();
        let matching = Self::new(updated.clone()).matching_node_ids(Some(snapshot));
        let mut retained_ids = matching.clone();
        let retained_marks = updated
            .iter()
            .filter(|mark| {
                if !matching.contains(&mark.node.id) {
                    return true;
                }
                let mut parent = tree.parent(&mark.node.id);
                while let Some(ancestor) = parent {
                    if matching.contains(&ancestor.id)
                        && let Some(&offset) = offsets.get(&ancestor.id)
                        && ancestor.is_directory
                        && !ancestor.is_symbolic_link
                        && (incoming.contains(ancestor.id.as_str())
                            || incoming.contains(mark.node.id.as_str()))
                        && (updated[offset].node.file_identity.is_some() || mark.node.file_identity.is_none())
                    {
                        retained_ids.remove(&mark.node.id);
                        added.remove(&mark.node.id);
                        return false;
                    }
                    parent = tree.parent(&ancestor.id);
                }
                true
            })
            .cloned()
            .collect();
        DiscardPileAddition {
            pile: Self::new(retained_marks),
            matching_node_ids: retained_ids,
            added_node_ids: added,
        }
    }

    /// The pile without marks for files that were moved away (to the Trash),
    /// and, with `include_snapshot_descendants`, without marks inside moved
    /// directories. `None` when nothing changes.
    #[must_use]
    pub fn removing_moved(
        &self,
        moved_nodes: &[FileNodeRecord],
        original_snapshot: Option<&ScanSnapshot>,
        include_snapshot_descendants: bool,
    ) -> Option<Self> {
        if self.is_empty() {
            return None;
        }
        let mut removed_by_id: HashMap<&str, &FileNodeRecord> = HashMap::new();
        for node in moved_nodes {
            removed_by_id.entry(node.id.as_str()).or_insert(node);
        }
        let tree = original_snapshot.map(|snapshot| &snapshot.tree_store);
        let removed_subtrees = tree.filter(|_| include_snapshot_descendants).map(|tree| {
            tree.prepared_node_set(moved_nodes.iter().filter_map(|node| {
                if !node.is_directory || node.is_symbolic_link {
                    return None;
                }
                let current = tree.node_by_id(&node.id)?;
                Mark::matches_identity(node, current).then_some(node.id.as_str())
            }))
        });
        let remaining: Vec<Mark> = self
            .marks
            .iter()
            .filter(|mark| {
                if let Some(node) = removed_by_id.get(mark.node.id.as_str()) {
                    return !Mark::matches_identity(&mark.node, node)
                        || (node.file_identity.is_none()
                            && mark.unidentified_tree_id != tree.map(FileTreeStore::content_id));
                }
                let (Some(tree), Some(removed)) = (tree, &removed_subtrees) else {
                    return true;
                };
                if !tree.is_node_or_descendant(&mark.node.id, removed) {
                    return true;
                }
                tree.node_by_id(&mark.node.id)
                    .is_none_or(|original| !mark.matches(original, tree.content_id()))
            })
            .cloned()
            .collect();
        (remaining != self.marks).then(|| Self::new(remaining))
    }

    /// The pile without marks for `node_ids`.
    #[must_use]
    pub fn removing_ids(&self, node_ids: &HashSet<String>) -> Self {
        Self::new(
            self.marks
                .iter()
                .filter(|mark| !node_ids.contains(&mark.node.id))
                .cloned()
                .collect(),
        )
    }
}

/// The nodes that are not inside another of `nodes` (first occurrence kept).
#[must_use]
pub fn top_level_trash_nodes(nodes: &[FileNodeRecord], store: Option<&FileTreeStore>) -> Vec<FileNodeRecord> {
    let Some(store) = store else { return nodes.to_vec() };
    let mut by_id: HashMap<&str, &FileNodeRecord> = HashMap::new();
    for node in nodes {
        by_id.entry(node.id.as_str()).or_insert(node);
    }
    let ids: Vec<&str> = nodes.iter().map(|node| node.id.as_str()).collect();
    store
        .top_level_node_ids(&ids)
        .iter()
        .filter_map(|id| by_id.get(id.as_str()).map(|node| (*node).clone()))
        .collect()
}

/// The Discard Pile with undo and redo (Swift `UndoManager` with
/// `levelsOfUndo = 50`; each change is one undo group).
#[derive(Clone, Debug, Default)]
pub struct DiscardPileHistory {
    current: DiscardPileState,
    undo: VecDeque<(DiscardPileState, String)>,
    redo: Vec<(DiscardPileState, String)>,
}

impl DiscardPileHistory {
    #[must_use]
    pub fn new(current: DiscardPileState) -> Self {
        Self {
            current,
            undo: VecDeque::new(),
            redo: Vec::new(),
        }
    }

    /// The current pile.
    #[must_use]
    pub const fn current(&self) -> &DiscardPileState {
        &self.current
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// The name of the change [`Self::undo`] would revert.
    #[must_use]
    pub fn undo_action_name(&self) -> Option<&str> {
        self.undo.back().map(|(_, name)| name.as_str())
    }

    /// The name of the change [`Self::redo`] would reapply.
    #[must_use]
    pub fn redo_action_name(&self) -> Option<&str> {
        self.redo.last().map(|(_, name)| name.as_str())
    }

    /// Applies an undoable change; returns whether the pile changed.
    pub fn change(&mut self, state: DiscardPileState, action_name: &str) -> bool {
        if state == self.current {
            return false;
        }
        let previous = std::mem::replace(&mut self.current, state);
        self.undo.push_back((previous, action_name.to_owned()));
        if self.undo.len() > UNDO_LEVELS {
            self.undo.pop_front();
        }
        self.redo.clear();
        true
    }

    /// Reverts the last change.
    pub fn undo(&mut self) -> bool {
        let Some((previous, name)) = self.undo.pop_back() else {
            return false;
        };
        let current = std::mem::replace(&mut self.current, previous);
        self.redo.push((current, name));
        if self.redo.len() > UNDO_LEVELS {
            self.redo.remove(0);
        }
        true
    }

    /// Reapplies the last undone change.
    pub fn redo(&mut self) -> bool {
        let Some((next, name)) = self.redo.pop() else {
            return false;
        };
        let current = std::mem::replace(&mut self.current, next);
        self.undo.push_back((current, name));
        if self.undo.len() > UNDO_LEVELS {
            self.undo.pop_front();
        }
        true
    }

    /// Drops all history.
    pub fn invalidate(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }

    /// Replaces the pile without undo, dropping history (Swift `replaceDiscardPile`).
    pub fn replace(&mut self, state: DiscardPileState) {
        self.invalidate();
        self.current = state;
    }

    /// Unmarks `node_ids` (undoable).
    pub fn remove_ids(&mut self, node_ids: &HashSet<String>) -> bool {
        if node_ids.is_empty() {
            return false;
        }
        let state = self.current.removing_ids(node_ids);
        self.change(state, "Remove from Discard Pile")
    }

    /// Unmarks everything (undoable).
    pub fn clear(&mut self) -> bool {
        self.change(DiscardPileState::default(), "Clear Discard Pile")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{FileIdentity, RecordSpec, ResourceEvidence};

    fn node(id: &str, identity: Option<FileIdentity>) -> FileNodeRecord {
        FileNodeRecord::new(RecordSpec {
            id: id.to_owned(),
            path: id.to_owned(),
            name: id.rsplit('/').next().unwrap_or(id).to_owned(),
            file_identity: identity,
            ..RecordSpec::default()
        })
    }

    #[test]
    fn identity_comparison_bridges_resource_identifiers_and_inodes() {
        let mut data = 42u64.to_le_bytes().to_vec();
        data.extend_from_slice(&7u64.to_le_bytes());
        let resource = node("/a", Some(FileIdentity::resource_identifier(data.clone())));
        let native = node(
            "/a",
            Some(FileIdentity::FileSystem {
                device: 1,
                inode: 42,
                resource_evidence: Some(ResourceEvidence::VolumeToken(7)),
                birth_time: None,
            }),
        );
        assert_eq!(
            Mark::compare_identity(&resource, &native),
            IdentityComparison::Same
        );
        let other_inode = node(
            "/a",
            Some(FileIdentity::FileSystem {
                device: 1,
                inode: 43,
                resource_evidence: Some(ResourceEvidence::VolumeToken(7)),
                birth_time: None,
            }),
        );
        assert_eq!(
            Mark::compare_identity(&resource, &other_inode),
            IdentityComparison::Different
        );
        let bare = node("/a", Some(FileIdentity::file_system(1, 42)));
        assert_eq!(
            Mark::compare_identity(&resource, &bare),
            IdentityComparison::Unknown
        );
        assert_eq!(
            Mark::compare_identity(&node("/a", None), &node("/a", None)),
            IdentityComparison::Same
        );
        assert_eq!(
            Mark::compare_identity(&node("/a", None), &node("/b", None)),
            IdentityComparison::Different
        );
    }

    #[test]
    fn unidentified_marks_match_only_their_tree() {
        let mark = Mark::new(node("/a", None), Some(5), Timestamp::from_reference_seconds(0.0));
        assert!(mark.matches(&node("/a", None), 5));
        assert!(!mark.matches(&node("/a", None), 6));
        let identified = Mark::new(
            node("/a", Some(FileIdentity::file_system(1, 1))),
            Some(5),
            Timestamp::from_reference_seconds(0.0),
        );
        assert_eq!(identified.unidentified_tree_id, None);
        assert!(identified.matches(&node("/a", Some(FileIdentity::file_system(1, 1))), 9));
    }

    #[test]
    fn history_keeps_fifty_levels_and_clears_redo_on_change() {
        let mut history = DiscardPileHistory::default();
        let at = Timestamp::from_reference_seconds(0.0);
        for index in 0..60 {
            let mut marks = history.current().marks.clone();
            marks.push(Mark::new(node(&format!("/n{index}"), None), Some(1), at));
            assert!(history.change(DiscardPileState::new(marks), "Add"));
        }
        let mut undone = 0;
        while history.undo() {
            undone += 1;
        }
        assert_eq!(undone, UNDO_LEVELS);
        assert_eq!(history.current().marks.len(), 10);
        assert!(history.redo());
        assert_eq!(history.current().marks.len(), 11);
        assert!(history.clear());
        assert!(!history.can_redo());
        assert_eq!(history.undo_action_name(), Some("Clear Discard Pile"));
        assert!(!history.change(DiscardPileState::default(), "Clear Discard Pile"));
        history.replace(DiscardPileState::default());
        assert!(!history.can_undo());
    }
}
