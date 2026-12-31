use std::cmp::Ordering;
use std::collections::HashSet;

use crate::browser::query::FileBrowserQuery;
use crate::browser::sorting::{
    FileNodeTableComparator, SortField, compare_optional_dates, displayed_file_count,
};
use crate::cancel::{Cancelled, check_every_256};
use crate::collation::localized_standard_compare;
use crate::labels::{ItemKind, KindTitles, display_name};
use crate::record::FileNodeRecord;
use crate::sort;
use crate::store::FileTreeStore;
use crate::tree::NodeIndex;

/// How the table shows its rows.
#[derive(Clone, Copy, Debug)]
pub struct TableOrder<'a> {
    /// Sort descriptors, the first one deciding first. None keeps the rows as they come.
    pub comparators: &'a [FileNodeTableComparator],
    /// The names of the kinds, for sorting and searching by them.
    pub kind_titles: &'a KindTitles,
}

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

/// The rows of the current folder: `nodes`, which must be in `store`, without
/// those in (or below) `hidden_node_ids`, such as the Discard Pile; filtered by
/// `query` when it is active, then sorted.
///
/// # Errors
/// Returns [`Cancelled`] when `check` does.
pub fn folder_contents(
    store: &FileTreeStore,
    nodes: &[NodeIndex],
    query: &FileBrowserQuery,
    order: TableOrder<'_>,
    hidden_node_ids: &HashSet<String>,
    mut check: impl FnMut() -> Result<(), Cancelled>,
) -> Result<Vec<NodeIndex>, Cancelled> {
    check()?;
    let hidden = store.prepared_node_set(hidden_node_ids.iter());
    let prepared = query.is_active().then(|| query.prepared());
    let mut visible = Vec::with_capacity(nodes.len());
    for (offset, &index) in nodes.iter().enumerate() {
        check_every_256(offset, &mut check)?;
        let Some(node) = store.node(index) else { continue };
        if (hidden_node_ids.is_empty() || !store.is_node_or_descendant(&node.id, &hidden))
            && prepared
                .as_ref()
                .is_none_or(|query| query.matches(node, order.kind_titles))
        {
            visible.push(index);
        }
    }
    sorted(store, visible, order, check)
}

/// Sorts by the descriptors in turn, then by name, then by ID.
///
/// # Errors
/// Returns [`Cancelled`] when `check` does.
pub fn sorted(
    store: &FileTreeStore,
    mut rows: Vec<NodeIndex>,
    order: TableOrder<'_>,
    mut check: impl FnMut() -> Result<(), Cancelled>,
) -> Result<Vec<NodeIndex>, Cancelled> {
    check()?;
    if order.comparators.is_empty() {
        return Ok(rows);
    }
    let mut nodes = Vec::with_capacity(rows.len());
    for (offset, &index) in rows.iter().enumerate() {
        check_every_256(offset, &mut check)?;
        nodes.push(store.node(index).expect("rows are nodes of the store"));
    }
    let counts: Vec<i64> = if order
        .comparators
        .iter()
        .any(|comparator| comparator.field == SortField::DescendantFileCount)
    {
        nodes
            .iter()
            .map(|node| displayed_file_count(node, Some(store)))
            .collect()
    } else {
        Vec::new()
    };
    let kind_ranks = kind_ranks(order.kind_titles);

    let compare_names = |lhs: usize, rhs: usize| {
        localized_standard_compare(display_name(nodes[lhs]), display_name(nodes[rhs]))
    };
    let kind_rank = |row: usize| kind_ranks[ItemKind::of(nodes[row]) as usize];
    let mut offsets: Vec<usize> = (0..rows.len()).collect();
    sort::sort_by(&mut offsets, &mut check, |&lhs, &rhs| {
        for comparator in order.comparators {
            let result = match comparator.field {
                SortField::Name => compare_names(lhs, rhs),
                SortField::AllocatedSize => nodes[lhs].allocated_size.cmp(&nodes[rhs].allocated_size),
                SortField::ItemKind => kind_rank(lhs).cmp(&kind_rank(rhs)),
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
    rows = offsets.into_iter().map(|offset| rows[offset]).collect();
    check()?;
    Ok(rows)
}

/// Kinds as numbers that sort like their titles. Equal titles are equal here.
fn kind_ranks(titles: &KindTitles) -> [usize; ItemKind::COUNT] {
    std::array::from_fn(|kind| {
        titles
            .0
            .iter()
            .filter(|title| localized_standard_compare(title, &titles.0[kind]) == Ordering::Less)
            .count()
    })
}
