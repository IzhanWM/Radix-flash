//! Hard links and clones among the files that changed (Swift
//! `IncrementalRescan.SharedFiles`).

use std::collections::{HashMap, HashSet};

use radix_core::NodeIndex;
use radix_core::parallel::map_chunks;
use radix_core::record::{CloneIdentity, FileIdentity, FileNodeRecord};
use radix_core::shared_allocation::HardLinkPaths;
use radix_core::store::{FileTreeStore, FolderChild, FolderUpdate};

use super::{IncrementalRescanFallbackReason as Reason, Interruption};
use crate::summary::SharedCancellationCheck;

/// Changed files that share storage with others. An event names one path of a
/// hard-linked file, though the change shows at each. Clones keep their own
/// sizes, but whether one still has a counterpart depends on the others.
#[derive(Default)]
pub(super) struct SharedFiles {
    /// Needed without the log, which names the source of each clone.
    pub(super) looks_up_clone_sources: bool,
    changed_hard_links: HashSet<FileIdentity>,
    changed_clones: HashSet<CloneIdentity>,
    unresolved_hard_links: HashSet<FileIdentity>,
    unresolved_clones: HashSet<CloneIdentity>,
    files_needing_trace: HashSet<FileIdentity>,
}

impl SharedFiles {
    pub(super) fn looking_up_clone_sources() -> Self {
        Self {
            looks_up_clone_sources: true,
            ..Self::default()
        }
    }

    /// Records the files that `update` changes at the folder `index` of `tree`.
    pub(super) fn record_update(
        &mut self,
        update: &FolderUpdate,
        index: NodeIndex,
        tree: &FileTreeStore,
        check: &SharedCancellationCheck,
    ) -> Result<(), Interruption> {
        let children = match update {
            FolderUpdate::Subtree(store) => {
                self.record_files(index, tree, Some(store), check)?;
                return self.record_store(store, Some(tree), check);
            }
            FolderUpdate::Listing { children, .. } => children,
        };
        let kept_folders: HashSet<NodeIndex> = children
            .iter()
            .filter_map(|child| match child {
                FolderChild::Existing(index) => Some(*index),
                FolderChild::Node(_) | FolderChild::Subtree(_) => None,
            })
            .collect();
        let mut previous_files: HashMap<&str, &FileNodeRecord> = HashMap::new();
        for &child in tree.child_indices(index) {
            if kept_folders.contains(&child) {
                continue;
            }
            let Some(node) = tree.node(child) else { continue };
            if node.is_directory {
                self.record_files(child, tree, None, check)?;
            } else {
                previous_files.insert(&node.id, node);
            }
        }
        for child in children {
            match child {
                FolderChild::Existing(_) => {}
                FolderChild::Subtree(store) => self.record_store(store, None, check)?,
                FolderChild::Node(node) => {
                    let previous = previous_files.remove(node.id.as_str());
                    if previous.is_some_and(|previous| is_same_file(previous, node)) {
                        continue;
                    }
                    if let Some(previous) = previous {
                        self.record_node(previous);
                    }
                    self.record_node(node);
                }
            }
        }
        for previous in previous_files.values() {
            self.record_node(previous);
        }
        Ok(())
    }

    fn record_store(
        &mut self,
        store: &FileTreeStore,
        missing_from: Option<&FileTreeStore>,
        check: &SharedCancellationCheck,
    ) -> Result<(), Interruption> {
        match store.node_index(store.root_id()) {
            Some(root) => self.record_files(root, store, missing_from, check),
            None => Ok(()),
        }
    }

    fn record_files(
        &mut self,
        root: NodeIndex,
        store: &FileTreeStore,
        missing_from: Option<&FileTreeStore>,
        check: &SharedCancellationCheck,
    ) -> Result<(), Interruption> {
        let mut stack = vec![root];
        while let Some(index) = stack.pop() {
            check()?;
            let children = store.child_indices(index);
            stack.extend_from_slice(children);
            let Some(node) = store.node(index) else { continue };
            if children.is_empty()
                && let Some(summary) = store.summarized_allocations().get(&node.id)
            {
                for identity in summary.claims().summarized_hard_links().keys() {
                    self.record_hard_link(identity.comparable());
                }
                for clone in summary.claims().clone_identities() {
                    self.record_clone(clone);
                }
            }
            let is_shared = !node.is_directory && (node.link_count > 1 || node.clone_identity.is_some());
            if is_shared
                && !missing_from
                    .and_then(|other| other.node_by_id(&node.id))
                    .is_some_and(|known| is_same_file(known, node))
            {
                self.record_node(node);
            }
        }
        Ok(())
    }

    fn record_node(&mut self, node: &FileNodeRecord) {
        if node.is_directory {
            return;
        }
        if node.link_count > 1
            && let Some(identity) = &node.file_identity
        {
            self.record_hard_link(identity.comparable());
        }
        if let Some(clone) = node.clone_identity {
            self.record_clone(clone);
        }
    }

    /// Asks for a full scan unless either tree shows the file.
    pub(super) fn require_trace(&mut self, file: FileIdentity) {
        self.files_needing_trace.insert(file);
    }

    /// `hard_link` is a comparable identity.
    pub(super) fn record_hard_link(&mut self, hard_link: FileIdentity) {
        if self.changed_hard_links.insert(hard_link.clone()) {
            self.unresolved_hard_links.insert(hard_link);
        }
    }

    fn record_clone(&mut self, clone: CloneIdentity) {
        if self.changed_clones.insert(clone) {
            self.unresolved_clones.insert(clone);
        }
    }

    pub(super) fn take_unresolved(&mut self) -> (HashSet<FileIdentity>, HashSet<CloneIdentity>) {
        (
            std::mem::take(&mut self.unresolved_hard_links),
            std::mem::take(&mut self.unresolved_clones),
        )
    }

    /// A path may be hidden in a summarized folder, where a file that had one
    /// path left no trace. Its size would then count twice.
    pub(super) fn check_all_paths_are_known(
        &self,
        updated: &FileTreeStore,
        previous: &FileTreeStore,
        check: &SharedCancellationCheck,
    ) -> Result<(), Interruption> {
        if self.changed_hard_links.is_empty() {
            return Ok(());
        }
        let missing_before = self.missing_path_counts(previous, check)?;
        let missing_after = self.missing_path_counts(updated, check)?;
        let has_trace = |file| missing_before.contains_key(file) || missing_after.contains_key(file);
        let gained_missing_path = missing_after
            .iter()
            .any(|(identity, &count)| count > missing_before.get(identity).copied().unwrap_or(0).max(0));
        if gained_missing_path || !self.files_needing_trace.iter().all(has_trace) {
            return Err(Reason::SharedAllocationTopologyChanged.into());
        }
        Ok(())
    }

    fn missing_path_counts(
        &self,
        store: &FileTreeStore,
        check: &SharedCancellationCheck,
    ) -> Result<HashMap<FileIdentity, i64>, Interruption> {
        let mut files: HashMap<FileIdentity, HardLinkPaths> = HashMap::new();
        let found = nodes_where(store, check, |node| {
            !node.is_directory
                && node.link_count > 1
                && node
                    .file_identity
                    .as_ref()
                    .is_some_and(|identity| self.changed_hard_links.contains(&identity.comparable()))
        })?;
        for node in found.into_iter().filter_map(|index| store.node(index)) {
            if let Some(identity) = &node.file_identity {
                files
                    .entry(identity.comparable())
                    .or_default()
                    .add(HardLinkPaths::one_of(node.link_count));
            }
        }
        for summary in store.summarized_allocations().values() {
            for (identity, paths) in summary.claims().summarized_hard_links() {
                let identity = identity.comparable();
                if self.changed_hard_links.contains(&identity) {
                    files.entry(identity).or_default().add(paths);
                }
            }
        }
        Ok(files
            .into_iter()
            .map(|(identity, paths)| (identity, paths.missing_path_count()))
            .collect())
    }
}

fn is_same_file(first: &FileNodeRecord, second: &FileNodeRecord) -> bool {
    first.file_identity == second.file_identity
        && first.link_count == second.link_count
        && first.clone_identity == second.clone_identity
        && first.unduplicated_allocated_size == second.unduplicated_allocated_size
        && first.logical_size == second.logical_size
        && first.last_modified == second.last_modified
        && first.is_self_accessible == second.is_self_accessible
}

/// The nodes that satisfy `predicate`, which runs on several threads.
pub(super) fn nodes_where(
    store: &FileTreeStore,
    check: &SharedCancellationCheck,
    predicate: impl Fn(&FileNodeRecord) -> bool + Sync,
) -> Result<Vec<NodeIndex>, Interruption> {
    let chunks: Vec<&[NodeIndex]> = store.indexed_node_indices().chunks(65_536).collect();
    let found = map_chunks(chunks.len(), &mut || check(), |chunk| {
        chunks[chunk]
            .iter()
            .copied()
            .filter(|&index| store.node(index).is_some_and(&predicate))
            .collect::<Vec<_>>()
    })?;
    Ok(found.concat())
}
