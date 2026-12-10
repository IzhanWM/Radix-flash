use std::cmp::Ordering;
use std::collections::HashSet;

use crate::browser::query::FileBrowserQuery;
use crate::browser::sorting::{
    FileNodeTableComparator, SortField, compare_optional_dates, displayed_file_count,
};
use crate::cancel::{Cancelled, check_every_256};
use crate::collation::localized_standard_compare;
use crate::labels::{display_name, item_kind};
use crate::record::FileNodeRecord;
use crate::sort;
use crate::store::FileTreeStore;

/// Whether a package's contents are hidden from the table: a non-summarized
/// package with content whose children are not in the store.
#[must_use]
pub fn package_contents_are_hidden(node: &FileNodeRecord, store: Option<&FileTreeStore>) -> bool {
    node.is_package
        && node.is_directory
        && !node.is_auto_summarized
        && (node.descendant_file_count > 0 || node.allocated_size > 0 || node.logical_size > 0)
        && store.is_none_or(|store| !store.contains_children(Some(&node.id)))
}

/// `nodes` without those in (or below) `hidden_node_ids`, such as the Discard Pile.
///
/// # Errors
/// Returns [`Cancelled`] when `check` does.
pub fn visible_nodes(
    nodes: Vec<FileNodeRecord>,
    hidden_node_ids: &HashSet<String>,
    store: Option<&FileTreeStore>,
    mut check: impl FnMut() -> Result<(), Cancelled>,
) -> Result<Vec<FileNodeRecord>, Cancelled> {
    let Some(store) = store.filter(|_| !hidden_node_ids.is_empty()) else {
        check()?;
        return Ok(nodes);
    };
    let hidden = store.prepared_node_set(hidden_node_ids.iter());
    let mut visible = Vec::with_capacity(nodes.len());
    for (offset, node) in nodes.into_iter().enumerate() {
        check_every_256(offset, &mut check)?;
        if !store.is_node_or_descendant(&node.id, &hidden) {
            visible.push(node);
        }
    }
    check()?;
    Ok(visible)
}

/// The current folder's rows: filtered by `query` when it is active, then sorted.
///
/// # Errors
/// Returns [`Cancelled`] when `check` does.
pub fn filtered_and_sorted_current_contents(
    nodes: Vec<FileNodeRecord>,
    query: &FileBrowserQuery,
    sort_order: &[FileNodeTableComparator],
    store: Option<&FileTreeStore>,
    mut check: impl FnMut() -> Result<(), Cancelled>,
) -> Result<Vec<FileNodeRecord>, Cancelled> {
    if !query.is_active() {
        check()?;
        return sorted(nodes, sort_order, store, check);
    }
    let prepared = query.prepared();
    let mut filtered = Vec::with_capacity(nodes.len().min(256));
    for (offset, node) in nodes.into_iter().enumerate() {
        check_every_256(offset, &mut check)?;
        if prepared.matches(&node) {
            filtered.push(node);
        }
    }
    check()?;
    sorted(filtered, sort_order, store, check)
}

/// Sorts by the descriptors in turn, then by name, then by ID. An empty
/// `sort_order` keeps the input order.
///
/// # Errors
/// Returns [`Cancelled`] when `check` does.
pub fn sorted(
    nodes: Vec<FileNodeRecord>,
    sort_order: &[FileNodeTableComparator],
    store: Option<&FileTreeStore>,
    mut check: impl FnMut() -> Result<(), Cancelled>,
) -> Result<Vec<FileNodeRecord>, Cancelled> {
    check()?;
    if sort_order.is_empty() {
        return Ok(nodes);
    }
    let prepares_kind = sort_order.iter().any(|c| c.field == SortField::ItemKind);
    let prepares_count = sort_order
        .iter()
        .any(|c| c.field == SortField::DescendantFileCount);
    let mut indices = Vec::with_capacity(nodes.len());
    let mut kinds = Vec::new();
    let mut counts = Vec::new();
    for (offset, node) in nodes.iter().enumerate() {
        check_every_256(offset, &mut check)?;
        indices.push(offset);
        if prepares_kind {
            kinds.push(item_kind(node));
        }
        if prepares_count {
            counts.push(displayed_file_count(node, store));
        }
    }
    check()?;

    let compare_names = |lhs: usize, rhs: usize| {
        localized_standard_compare(display_name(&nodes[lhs]), display_name(&nodes[rhs]))
    };
    sort::sort_by(&mut indices, &mut check, |&lhs, &rhs| {
        for comparator in sort_order {
            let result = match comparator.field {
                SortField::Name => compare_names(lhs, rhs),
                SortField::AllocatedSize => nodes[lhs].allocated_size.cmp(&nodes[rhs].allocated_size),
                SortField::ItemKind => localized_standard_compare(kinds[lhs], kinds[rhs]),
                SortField::DescendantFileCount => counts[lhs].cmp(&counts[rhs]),
                SortField::LastModified => {
                    compare_optional_dates(nodes[lhs].last_modified, nodes[rhs].last_modified)
                }
            };
            match comparator.order.apply(result) {
                Ordering::Equal => {}
                decided => return decided,
            }
        }
        compare_names(lhs, rhs).then_with(|| localized_standard_compare(&nodes[lhs].id, &nodes[rhs].id))
    })?;
    check()?;

    let mut slots: Vec<Option<FileNodeRecord>> = nodes.into_iter().map(Some).collect();
    let mut result = Vec::with_capacity(slots.len());
    for (step, index) in indices.into_iter().enumerate() {
        check_every_256(step, &mut check)?;
        result.push(slots[index].take().expect("each index appears once"));
    }
    check()?;
    Ok(result)
}
