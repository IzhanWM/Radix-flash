//! Whether a folder that was read again is still the same.

use std::collections::HashSet;
use std::sync::Arc;

use crate::cancel::{Cancelled, check_every_256};
use crate::record::FileNodeRecord;
use crate::shared_allocation::AllocationSummary;
use crate::store::FileTreeStore;

impl FileTreeStore {
    /// Whether `contents`, a new scan of the folder that is its root, found
    /// the same items there as this tree has.
    ///
    /// Space shared with files elsewhere is only assigned in the whole tree.
    /// That can change the allocated size of any item, the totals of a folder
    /// and the order of its children, so none of these count.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn has_unchanged_folder(
        &self,
        contents: &Self,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<bool, Cancelled> {
        let root = contents
            .node_index(contents.root_id())
            .expect("a tree has its root");
        let mut pending = vec![root];
        let mut visited = 0;
        while let Some(new_index) = pending.pop() {
            check_every_256(visited, &mut check)?;
            let Some(new) = contents.node(new_index) else {
                return Ok(false);
            };
            let Some((old_index, old)) = self
                .node_index(&new.id)
                .and_then(|index| Some((index, self.node(index)?)))
            else {
                return Ok(false);
            };
            let new_children = contents.child_indices(new_index);
            // The size of a package depends on which of its files share space.
            if !is_unchanged(old, new, !new_children.is_empty())
                || !are_same_summaries(
                    self.summarized_allocations().get(&new.id),
                    contents.summarized_allocations().get(&new.id),
                )
            {
                return Ok(false);
            }
            let old_children = self.child_indices(old_index);
            if old_children.len() != new_children.len() {
                return Ok(false);
            }
            let old_ids: HashSet<&str> = old_children
                .iter()
                .filter_map(|&index| self.node(index))
                .map(|child| child.id.as_str())
                .collect();
            let have_same_ids = new_children
                .iter()
                .filter_map(|&index| contents.node(index))
                .all(|child| old_ids.contains(child.id.as_str()));
            if !have_same_ids {
                return Ok(false);
            }
            pending.extend_from_slice(new_children);
            visited += 1;
        }
        Ok(true)
    }
}

/// Whether both hold the same files, which threads can find in any order.
fn are_same_summaries(old: Option<&Arc<AllocationSummary>>, new: Option<&Arc<AllocationSummary>>) -> bool {
    let (old, new) = match (old, new) {
        (None, None) => return true,
        (Some(old), Some(new)) => (old, new),
        _ => return false,
    };
    let members = |summary: &AllocationSummary| {
        let mut members = summary.claims().summarized_members().to_vec();
        members.sort_by(|lhs, rhs| lhs.path.cmp(&rhs.path));
        members
    };
    Arc::ptr_eq(old, new)
        || old.minimum_allocated_size() == new.minimum_allocated_size() && members(old) == members(new)
}

/// Compares everything but the sizes that depend on the rest of the tree.
fn is_unchanged(old: &FileNodeRecord, new: &FileNodeRecord, has_children: bool) -> bool {
    let mut old = old.clone();
    old.allocated_size = new.allocated_size;
    if has_children {
        old.unduplicated_allocated_size = new.unduplicated_allocated_size;
        old.data_allocated_size = new.data_allocated_size;
    }
    // Equal identities can still differ in what the app checks before it
    // moves an item to the Trash.
    let evidence = |node: &FileNodeRecord| {
        node.file_identity.as_ref().map(|identity| {
            (
                identity.birth_time(),
                identity.trash_resource_identifier().map(<[u8]>::to_vec),
            )
        })
    };
    old == *new && evidence(&old) == evidence(new)
}
