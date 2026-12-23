//! A comparison as one binary block (Swift `ScanComparison`). The app reads
//! the items themselves from the two trees.
//!
//! - The growth and shrinkage of all rows, `i64` each.
//! - The rows: a count, then for each the kind; the item's index in the
//!   earlier and the later tree; its size there (`i64` each); its relative
//!   path; and where it moved from, empty if it didn't.
//! - The top-level paths of the change tree: a count, then the paths.
//! - The change tree's nodes: a count, then for each its relative path, name
//!   and parent's path (empty at the top); the count and paths of its
//!   children; the kind of its own change; its index in both trees; growth and
//!   shrinkage; and for each kind how many items changed that way (`u64`), a
//!   `u32` that tells whether they grew (1) or shrank (2) at all, and by how
//!   much (`i64` each).
//!
//! Kinds are `u32` positions in `ScanComparisonChangeKind::ALL_CASES`. Kinds
//! and indices are [`NO_NODE`] when there is none.

use radix_core::comparison::{ScanComparison, ScanComparisonAggregateChange, ScanComparisonChangeKind};
use radix_core::record::FileNodeRecord;
use radix_core::store::FileTreeStore;

use crate::handle::{NO_NODE, raw};
use crate::tree::Block;

fn kind(kind: Option<ScanComparisonChangeKind>) -> u32 {
    kind.and_then(|kind| {
        (0..)
            .zip(ScanComparisonChangeKind::ALL_CASES)
            .find_map(|(position, case)| (case == kind).then_some(position))
    })
    .unwrap_or(NO_NODE)
}

pub(crate) fn encode_comparison(
    comparison: &ScanComparison,
    before: &FileTreeStore,
    after: &FileTreeStore,
) -> Vec<u8> {
    let mut block = Block::default();
    let index = |node: Option<&FileNodeRecord>, store: &FileTreeStore| {
        raw(node.and_then(|node| store.node_index(&node.id)))
    };
    block.i64(comparison.summary.gross_increased_allocated_size);
    block.i64(comparison.summary.gross_reclaimed_allocated_size);
    block.u64(comparison.rows.len() as u64);
    for row in &comparison.rows {
        block.u32(kind(Some(row.kind)));
        block.u32(index(row.before_node.as_ref(), before));
        block.u32(index(row.after_node.as_ref(), after));
        block.i64(row.before_allocated_size.unwrap_or(0));
        block.i64(row.after_allocated_size.unwrap_or(0));
        block.bytes(row.relative_path.as_bytes());
        block.bytes(
            row.moved_from_relative_path
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
        );
    }
    let tree = &comparison.change_tree;
    paths(&mut block, &tree.root_paths);
    block.u64(tree.nodes_by_path.len() as u64);
    for node in tree.nodes_by_path.values() {
        block.bytes(node.relative_path.as_bytes());
        block.bytes(node.name.as_bytes());
        block.bytes(node.parent_path.as_deref().unwrap_or_default().as_bytes());
        paths(&mut block, &node.child_paths);
        block.u32(kind(node.direct_change_kind));
        block.u32(index(node.before_node.as_ref(), before));
        block.u32(index(node.after_node.as_ref(), after));
        sizes(&mut block, node);
    }
    block.0
}

fn paths(block: &mut Block, paths: &[String]) {
    block.u64(paths.len() as u64);
    for path in paths {
        block.bytes(path.as_bytes());
    }
}

fn sizes(block: &mut Block, node: &ScanComparisonAggregateChange) {
    block.i64(node.increased_allocated_size);
    block.i64(node.reclaimed_allocated_size);
    for kind in ScanComparisonChangeKind::ALL_CASES {
        let increase = node.increased_allocated_size_by_kind.get(&kind);
        let decrease = node.reclaimed_allocated_size_by_kind.get(&kind);
        block.u64(node.change_count(kind) as u64);
        block.u32(u32::from(increase.is_some()) | u32::from(decrease.is_some()) << 1);
        block.i64(increase.copied().unwrap_or(0));
        block.i64(decrease.copied().unwrap_or(0));
    }
}
