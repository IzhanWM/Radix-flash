//! Port of `FileTreeStore` (Swift reference `ab8568d`).
//!
//! A store is an immutable scan tree in a compact arena: node records in one
//! array, children as spans into one child-index array, parent links, a
//! precomputed preorder and an ID index. Every mutation returns a new store;
//! untouched buffers are shared through `Arc`, so values are cheap to clone.
//!
//! A *logical scope* is a view rooted at a node inside the same backing
//! arena: only membership, the traversal order and sparse record and
//! child-order overrides (from shared-allocation re-ownership) belong to it.
//!
//! Directory totals are repaired along the ancestor chain of every change,
//! siblings are kept in display order (larger first, then Finder name order),
//! and shared allocation (hard links, clones) is rebalanced once per change.

mod unchanged;

use std::collections::{HashMap, HashSet};

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use crate::cancel::Cancelled;
use crate::collation::display_order;
pub use crate::node_ids::NodeIdIndex;
use crate::record::{ChildTotals, FileNodeRecord, RecordSpec};
use crate::shared_allocation::{AllocationSummaries, Rebalancer};
use crate::sort;
use crate::stats::{AggregateStats, AggregateStatsAccumulator};
use crate::tree::{NodeIndex, TreeView};

const NO_PARENT: u32 = u32::MAX;

type Check<'a> = &'a mut dyn FnMut() -> Result<(), Cancelled>;

#[inline]
fn every_256(offset: usize, check: &mut dyn FnMut() -> Result<(), Cancelled>) -> Result<(), Cancelled> {
    if offset.is_multiple_of(256) {
        check()
    } else {
        Ok(())
    }
}

fn index_from(offset: usize) -> NodeIndex {
    NodeIndex::from_raw(u32::try_from(offset).expect("FileTreeStore exceeds its node-index capacity"))
}

fn raw_from(offset: usize) -> u32 {
    index_from(offset).raw()
}

fn next_content_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, AtomicOrdering::Relaxed)
}

/// A node's children: `count` entries of the child-index array from `start`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChildSpan {
    pub start: u32,
    pub count: u32,
}

impl ChildSpan {
    const fn range(self) -> std::ops::Range<usize> {
        self.start as usize..self.start as usize + self.count as usize
    }
}

/// Errors from operations that splice trees together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// A replacement reuses a node ID that exists outside the replaced subtree.
    ReplacementIdCollision(String),
    /// Batch replacement targets must be disjoint.
    OverlappingReplacementTargets { ancestor: String, descendant: String },
    /// The cancellation check stopped the work.
    Cancelled,
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReplacementIdCollision(id) => write!(
                f,
                "The replacement tree reuses an existing node ID outside the replaced subtree: {id}."
            ),
            Self::OverlappingReplacementTargets { ancestor, descendant } => {
                write!(
                    f,
                    "Batch replacements must be disjoint, but {ancestor} contains {descendant}."
                )
            }
            Self::Cancelled => f.write_str("operation cancelled"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<Cancelled> for StoreError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

/// A set of node indices as a bitset.
#[derive(Clone, Debug, Default)]
pub struct NodeMembership {
    words: Vec<u64>,
}

impl NodeMembership {
    fn with_capacity(node_capacity: usize) -> Self {
        Self {
            words: vec![0; node_capacity.div_ceil(64)],
        }
    }

    fn insert(&mut self, index: NodeIndex) -> bool {
        let offset = index.as_usize();
        let mask = 1u64 << (offset & 63);
        let word = &mut self.words[offset >> 6];
        let inserted = *word & mask == 0;
        *word |= mask;
        inserted
    }

    /// Whether `index` is a member.
    #[must_use]
    pub fn contains(&self, index: NodeIndex) -> bool {
        let offset = index.as_usize();
        self.words
            .get(offset >> 6)
            .is_some_and(|word| word & (1u64 << (offset & 63)) != 0)
    }
}

/// Node indices resolved once for repeated ancestor queries.
#[derive(Clone, Debug, Default)]
pub struct PreparedNodeSet {
    indices: HashSet<NodeIndex>,
}

#[derive(Debug)]
struct Topology {
    root: NodeIndex,
    index_by_id: NodeIdIndex,
    parents: Vec<u32>,
    spans: Vec<ChildSpan>,
    child_indices: Vec<NodeIndex>,
    order: Vec<NodeIndex>,
}

impl Topology {
    fn index_by_id(nodes: &[FileNodeRecord]) -> NodeIdIndex {
        let mut index_by_id = NodeIdIndex::with_capacity(nodes.len());
        for offset in 0..nodes.len() {
            assert!(
                index_by_id.insert(index_from(offset), nodes),
                "Verified FileTreeStore contains duplicate node IDs."
            );
        }
        index_by_id
    }

    /// From per-node child lists and parents (indices are array offsets).
    fn from_lists(
        root: NodeIndex,
        nodes: &[FileNodeRecord],
        index_by_id: Option<NodeIdIndex>,
        child_lists: &[Vec<NodeIndex>],
        parents: &[Option<NodeIndex>],
        order: Vec<NodeIndex>,
    ) -> Self {
        assert_eq!(
            child_lists.len(),
            nodes.len(),
            "Verified child topology count does not match nodes."
        );
        assert_eq!(
            parents.len(),
            nodes.len(),
            "Verified parent topology count does not match nodes."
        );
        assert!(
            root.as_usize() < nodes.len(),
            "Verified root index is out of range."
        );
        let index_by_id = index_by_id.unwrap_or_else(|| Self::index_by_id(nodes));
        let parents = parents
            .iter()
            .map(|parent| parent.map_or(NO_PARENT, NodeIndex::raw))
            .collect();
        let mut spans = Vec::with_capacity(nodes.len());
        let mut child_indices = Vec::with_capacity(nodes.len().saturating_sub(1));
        for children in child_lists {
            let start = raw_from(child_indices.len());
            child_indices.extend_from_slice(children);
            spans.push(ChildSpan {
                start,
                count: raw_from(children.len()),
            });
        }
        Self {
            root,
            index_by_id,
            parents,
            spans,
            child_indices,
            order,
        }
    }

    fn from_csr(
        root: NodeIndex,
        nodes: &[FileNodeRecord],
        index_by_id: Option<NodeIdIndex>,
        parents: Vec<u32>,
        spans: Vec<ChildSpan>,
        child_indices: Vec<NodeIndex>,
        order: Vec<NodeIndex>,
    ) -> Self {
        assert_eq!(
            parents.len(),
            nodes.len(),
            "Verified parent topology count does not match nodes."
        );
        assert_eq!(
            spans.len(),
            nodes.len(),
            "Verified child topology count does not match nodes."
        );
        assert!(
            root.as_usize() < nodes.len(),
            "Verified root index is out of range."
        );
        assert_eq!(
            order.len(),
            nodes.len(),
            "Verified node order count does not match nodes."
        );
        assert_eq!(
            child_indices.len(),
            nodes.len().saturating_sub(1),
            "Verified child index count does not match nodes."
        );
        let index_by_id = match index_by_id {
            Some(index_by_id) => {
                assert_eq!(
                    index_by_id.len(),
                    nodes.len(),
                    "Verified node index count does not match nodes."
                );
                index_by_id
            }
            None => Self::index_by_id(nodes),
        };
        Self {
            root,
            index_by_id,
            parents,
            spans,
            child_indices,
            order,
        }
    }

    fn parent(&self, index: NodeIndex) -> Option<NodeIndex> {
        match self.parents.get(index.as_usize()) {
            Some(&raw) if raw != NO_PARENT => Some(NodeIndex::from_raw(raw)),
            _ => None,
        }
    }

    fn children(&self, index: NodeIndex) -> &[NodeIndex] {
        self.spans
            .get(index.as_usize())
            .map_or(&[], |span| &self.child_indices[span.range()])
    }

    fn preorder(
        root: NodeIndex,
        spans: &[ChildSpan],
        child_indices: &[NodeIndex],
        capacity: usize,
        check: Check<'_>,
    ) -> Result<Vec<NodeIndex>, Cancelled> {
        let mut result = Vec::with_capacity(capacity);
        let mut stack = vec![root];
        while let Some(index) = stack.pop() {
            every_256(result.len(), check)?;
            result.push(index);
            stack.extend(child_indices[spans[index.as_usize()].range()].iter().rev());
        }
        Ok(result)
    }

    fn preorder_included(
        root: NodeIndex,
        spans: &[ChildSpan],
        child_indices: &[NodeIndex],
        included: &[bool],
        capacity: usize,
        check: Check<'_>,
    ) -> Result<Vec<NodeIndex>, Cancelled> {
        assert_eq!(included.len(), spans.len());
        if !included[root.as_usize()] {
            return Ok(Vec::new());
        }
        let mut result = Vec::with_capacity(capacity);
        let mut stack = vec![root];
        while let Some(index) = stack.pop() {
            check()?;
            result.push(index);
            for (offset, &child) in child_indices[spans[index.as_usize()].range()]
                .iter()
                .rev()
                .enumerate()
            {
                every_256(offset, check)?;
                if included[child.as_usize()] {
                    stack.push(child);
                }
            }
        }
        Ok(result)
    }

    fn with_child_indices(&self, child_indices: Vec<NodeIndex>, order: Vec<NodeIndex>) -> Self {
        Self {
            root: self.root,
            index_by_id: self.index_by_id.clone(),
            parents: self.parents.clone(),
            spans: self.spans.clone(),
            child_indices,
            order,
        }
    }

    fn reordering_children(&self, parent: NodeIndex, reordered: &[NodeIndex]) -> Option<Self> {
        let existing = self.children(parent);
        let existing_set: HashSet<NodeIndex> = existing.iter().copied().collect();
        if existing.len() != reordered.len()
            || existing_set.len() != existing.len()
            || existing_set != reordered.iter().copied().collect()
        {
            return None;
        }
        let range = self.spans[parent.as_usize()].range();
        let mut child_indices = self.child_indices.clone();
        if existing != reordered {
            child_indices[range].copy_from_slice(reordered);
        }
        let order = Self::preorder(
            self.root,
            &self.spans,
            &child_indices,
            self.order.len(),
            &mut crate::cancel::never,
        )
        .ok()?;
        (order.len() == self.order.len()).then(|| self.with_child_indices(child_indices, order))
    }

    fn replacing_child_indices(
        &self,
        child_indices: Vec<NodeIndex>,
        check: Check<'_>,
    ) -> Result<Self, Cancelled> {
        assert_eq!(child_indices.len(), self.child_indices.len());
        let order = Self::preorder(self.root, &self.spans, &child_indices, self.order.len(), check)?;
        assert_eq!(order.len(), self.order.len());
        Ok(self.with_child_indices(child_indices, order))
    }
}

#[derive(Debug)]
struct LogicalScope {
    root: NodeIndex,
    membership: NodeMembership,
    order: Vec<NodeIndex>,
    replacement_records: HashMap<NodeIndex, FileNodeRecord>,
    reordered_children: HashMap<NodeIndex, Vec<NodeIndex>>,
}

/// A subtree to splice under a new root in [`FileTreeStore::combining`].
#[derive(Clone, Debug)]
pub struct SubtreeSource {
    root: FileNodeRecord,
    store: Option<FileTreeStore>,
}

impl SubtreeSource {
    /// A single node, without children.
    #[must_use]
    pub const fn node(node: FileNodeRecord) -> Self {
        Self {
            root: node,
            store: None,
        }
    }

    /// The subtree of `store` rooted at `node_id`, if that node exists.
    #[must_use]
    pub fn from_store(store: &FileTreeStore, node_id: &str) -> Option<Self> {
        let root = store.node_by_id(node_id)?.clone();
        Some(Self {
            root,
            store: Some(store.clone()),
        })
    }

    /// The subtree's root record.
    #[must_use]
    pub const fn root(&self) -> &FileNodeRecord {
        &self.root
    }
}

/// New contents for one folder in [`FileTreeStore::applying`].
#[derive(Clone, Debug)]
pub enum FolderUpdate {
    /// The folder's record and its children, in any order.
    Listing {
        folder: FileNodeRecord,
        children: Vec<FolderChild>,
    },
    /// A tree that takes the folder's place.
    Subtree(FileTreeStore),
}

/// A child in a [`FolderUpdate::Listing`].
#[derive(Clone, Debug)]
pub enum FolderChild {
    /// A node of the tree being updated, with everything below it.
    Existing(NodeIndex),
    Node(FileNodeRecord),
    Subtree(FileTreeStore),
}

/// A directory repair produced by [`repaired_affected_directories`].
struct DirectoryRepair {
    index: NodeIndex,
    source: FileNodeRecord,
    repaired: FileNodeRecord,
    ordered_children: Vec<NodeIndex>,
    did_reorder_children: bool,
}

/// An immutable scan tree; see the module documentation.
#[derive(Clone, Debug)]
pub struct FileTreeStore {
    content_id: u64,
    backing_storage_id: u64,
    root_id: String,
    nodes: Arc<Vec<FileNodeRecord>>,
    topology: Arc<Topology>,
    aggregate_stats: AggregateStats,
    scope: Option<Arc<LogicalScope>>,
    summarized_allocations: AllocationSummaries,
}

// MARK: - Construction

impl FileTreeStore {
    fn from_parts(
        root_id: String,
        nodes: Arc<Vec<FileNodeRecord>>,
        topology: Arc<Topology>,
        aggregate_stats: AggregateStats,
        summarized_allocations: AllocationSummaries,
        scope: Option<Arc<LogicalScope>>,
        backing_storage_id: Option<u64>,
    ) -> Self {
        let content_id = next_content_id();
        Self {
            content_id,
            backing_storage_id: backing_storage_id.unwrap_or(content_id),
            root_id,
            nodes,
            topology,
            aggregate_stats,
            scope,
            summarized_allocations,
        }
    }

    /// A store holding only `root`.
    #[must_use]
    pub fn with_root(root: FileNodeRecord) -> Self {
        let root_id = root.id.clone();
        Self::from_maps(
            &root_id,
            HashMap::from([(root_id.clone(), root)]),
            &HashMap::new(),
            None,
        )
    }

    /// Builds a store from child records per parent ID. Repeated node IDs keep
    /// their first occurrence (in traversal order), children are sorted into
    /// display order, and directory totals are repaired.
    #[must_use]
    pub fn from_children(
        root: FileNodeRecord,
        children_by_id: &HashMap<String, Vec<FileNodeRecord>>,
    ) -> Self {
        let root_id = root.id.clone();
        let mut nodes_by_id = HashMap::from([(root_id.clone(), root.clone())]);
        let mut child_ids_by_id: HashMap<String, Vec<String>> = HashMap::new();
        let mut seen: HashSet<String> = HashSet::from([root_id.clone()]);
        let mut stack = vec![root];
        while let Some(parent) = stack.pop() {
            let Some(input) = children_by_id.get(&parent.id) else {
                continue;
            };
            let mut children: Vec<FileNodeRecord> = input
                .iter()
                .filter(|child| seen.insert(child.id.clone()))
                .cloned()
                .collect();
            children.sort_by(display_order);
            child_ids_by_id.insert(
                parent.id.clone(),
                children.iter().map(|child| child.id.clone()).collect(),
            );
            for child in children {
                nodes_by_id.insert(child.id.clone(), child.clone());
                stack.push(child);
            }
        }
        Self::from_maps(&root_id, nodes_by_id, &child_ids_by_id, None)
    }

    /// Builds a store from records and child IDs per parent. Unknown,
    /// unreachable and repeated references are dropped. Directory totals are
    /// repaired, and `aggregate_stats` is only kept when nothing was dropped.
    ///
    /// # Panics
    /// If `root_id` is not in `nodes_by_id`.
    #[must_use]
    pub fn from_maps(
        root_id: &str,
        mut nodes_by_id: HashMap<String, FileNodeRecord>,
        child_ids_by_id: &HashMap<String, Vec<String>>,
        aggregate_stats: Option<AggregateStats>,
    ) -> Self {
        assert!(
            nodes_by_id.contains_key(root_id),
            "FileTreeStore root is missing from its nodes."
        );
        let input_node_count = nodes_by_id.len();

        // Sanitize: preorder from the root, each node reached at most once.
        let mut ordered_ids: Vec<String> = Vec::new();
        let mut child_id_lists: Vec<Vec<&str>> = Vec::new();
        let mut materialized: Vec<bool> = Vec::new();
        let mut visited: HashSet<&str> = HashSet::from([root_id]);
        let mut dropped_child = false;
        let mut sanitized_parent_count = 0usize;
        let mut stack: Vec<&str> = vec![root_id];
        while let Some(parent_id) = stack.pop() {
            ordered_ids.push(parent_id.to_owned());
            let mut kept: Vec<&str> = Vec::new();
            let mut is_materialized = false;
            if let Some(child_ids) = child_ids_by_id.get(parent_id) {
                is_materialized = nodes_by_id.get(parent_id).is_some_and(|node| node.is_directory);
                for child_id in child_ids {
                    if !nodes_by_id.contains_key(child_id.as_str()) || !visited.insert(child_id.as_str()) {
                        dropped_child = true;
                        continue;
                    }
                    kept.push(child_id.as_str());
                }
                if !kept.is_empty() {
                    sanitized_parent_count += 1;
                    stack.extend(kept.iter().rev());
                }
            }
            child_id_lists.push(kept);
            materialized.push(is_materialized);
        }
        let input_parent_count = child_ids_by_id.values().filter(|ids| !ids.is_empty()).count();
        let did_drop = ordered_ids.len() != input_node_count
            || dropped_child
            || sanitized_parent_count != input_parent_count;

        let index_by_id: HashMap<&str, NodeIndex> = ordered_ids
            .iter()
            .enumerate()
            .map(|(offset, id)| (id.as_str(), index_from(offset)))
            .collect();
        let mut nodes: Vec<FileNodeRecord> = ordered_ids
            .iter()
            .map(|id| nodes_by_id.remove(id).expect("ordered IDs are present"))
            .collect();
        let child_lists: Vec<Vec<NodeIndex>> = child_id_lists
            .iter()
            .map(|ids| ids.iter().map(|id| index_by_id[*id]).collect())
            .collect();
        let mut parents = vec![None; nodes.len()];
        for (offset, children) in child_lists.iter().enumerate() {
            for child in children {
                parents[child.as_usize()] = Some(index_from(offset));
            }
        }

        if did_drop || aggregate_stats.is_none() {
            for offset in (0..nodes.len()).rev() {
                if materialized[offset] && nodes[offset].is_directory {
                    let totals =
                        ChildTotals::from_children(child_lists[offset].iter().map(|c| &nodes[c.as_usize()]));
                    nodes[offset] = repairing_directory_record(&nodes[offset], totals);
                }
            }
        }

        let order = (0..nodes.len()).map(index_from).collect();
        let root = index_from(0);
        let topology = Topology::from_lists(root, &nodes, None, &child_lists, &parents, order);
        let aggregate_stats = match aggregate_stats {
            Some(stats) if !did_drop => stats,
            _ => computed_aggregate_stats(&nodes, &topology),
        };
        Self::from_parts(
            root_id.to_owned(),
            Arc::new(nodes),
            Arc::new(topology),
            aggregate_stats,
            AllocationSummaries::new(),
            None,
            None,
        )
    }

    /// Fast construction from scanner output: node indices are array offsets
    /// and child lists are already in display order.
    #[must_use]
    pub fn from_verified_lists(
        root: NodeIndex,
        nodes: Vec<FileNodeRecord>,
        child_lists: &[Vec<NodeIndex>],
        parents: &[Option<NodeIndex>],
        order: Vec<NodeIndex>,
        aggregate_stats: AggregateStats,
    ) -> Self {
        let topology = Topology::from_lists(root, &nodes, None, child_lists, parents, order);
        let root_id = nodes[root.as_usize()].id.clone();
        Self::from_parts(
            root_id,
            Arc::new(nodes),
            Arc::new(topology),
            aggregate_stats,
            AllocationSummaries::new(),
            None,
            None,
        )
    }

    /// Fast construction from scanner output already in the compact form.
    /// The preorder is computed when `order` is `None`.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    #[allow(clippy::too_many_arguments)]
    pub fn from_verified_spans(
        root: NodeIndex,
        nodes: Vec<FileNodeRecord>,
        index_by_id: Option<NodeIdIndex>,
        parents: Vec<u32>,
        spans: Vec<ChildSpan>,
        child_indices: Vec<NodeIndex>,
        order: Option<Vec<NodeIndex>>,
        aggregate_stats: AggregateStats,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Self, Cancelled> {
        let order = match order {
            Some(order) => order,
            None => Topology::preorder(root, &spans, &child_indices, nodes.len(), &mut check)?,
        };
        Ok(Self::verified_spans(
            root,
            nodes,
            index_by_id,
            parents,
            spans,
            child_indices,
            order,
            aggregate_stats,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn verified_spans(
        root: NodeIndex,
        nodes: Vec<FileNodeRecord>,
        index_by_id: Option<NodeIdIndex>,
        parents: Vec<u32>,
        spans: Vec<ChildSpan>,
        child_indices: Vec<NodeIndex>,
        order: Vec<NodeIndex>,
        aggregate_stats: AggregateStats,
    ) -> Self {
        let topology = Topology::from_csr(root, &nodes, index_by_id, parents, spans, child_indices, order);
        let root_id = nodes[root.as_usize()].id.clone();
        Self::from_parts(
            root_id,
            Arc::new(nodes),
            Arc::new(topology),
            aggregate_stats,
            AllocationSummaries::new(),
            None,
            None,
        )
    }

    /// Construction for imported archives whose topology and node index were
    /// validated while reading: repairs directory totals bottom-up and
    /// computes the stats.
    #[must_use]
    pub fn from_imported(
        root: NodeIndex,
        mut nodes: Vec<FileNodeRecord>,
        index_by_id: NodeIdIndex,
        parents: Vec<u32>,
        spans: Vec<ChildSpan>,
        child_indices: Vec<NodeIndex>,
        order: Vec<NodeIndex>,
    ) -> Self {
        let mut accumulator = AggregateStatsAccumulator::default();
        for &index in order.iter().rev() {
            let offset = index.as_usize();
            let span = spans[offset];
            if span.count > 0 && nodes[offset].is_directory {
                let totals = ChildTotals::from_children(
                    child_indices[span.range()].iter().map(|c| &nodes[c.as_usize()]),
                );
                nodes[offset] = repairing_directory_record(&nodes[offset], totals);
            }
            accumulator.include(&nodes[offset], span.count > 0);
        }
        let aggregate_stats = accumulator.stats(&nodes[root.as_usize()]);
        Self::verified_spans(
            root,
            nodes,
            Some(index_by_id),
            parents,
            spans,
            child_indices,
            order,
            aggregate_stats,
        )
    }

    /// A new root whose children are the given subtrees, in order. Each
    /// subtree is copied from its source store (or is a single node), sizes
    /// are repaired and shared allocation is rebalanced.
    ///
    /// # Errors
    /// [`StoreError::ReplacementIdCollision`] when two nodes share an ID, or
    /// [`StoreError::Cancelled`].
    pub fn combining(
        root: FileNodeRecord,
        subtrees: &[SubtreeSource],
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Self, StoreError> {
        if subtrees.is_empty() {
            return Ok(Self::with_root(root));
        }
        let check: Check<'_> = &mut check;
        let mut nodes = vec![root.clone()];
        let mut index_by_id = NodeIdIndex::default();
        index_by_id.insert(index_from(0), &nodes);
        let mut parents = vec![NO_PARENT];
        let mut order = vec![index_from(0)];
        let mut accumulator = AggregateStatsAccumulator::default();
        let mut allocations = Rebalancer::new();
        accumulator.include(&root, true);
        allocations.include(&root, index_from(0), &AllocationSummaries::new());

        let empty = AllocationSummaries::new();
        let mut stack: Vec<(usize, Option<NodeIndex>, u32)> = subtrees
            .iter()
            .enumerate()
            .rev()
            .map(|(ordinal, source)| {
                (
                    ordinal,
                    source.store.as_ref().and_then(|s| s.node_index(&source.root.id)),
                    0,
                )
            })
            .collect();
        while let Some((ordinal, source_index, parent)) = stack.pop() {
            every_256(nodes.len(), check)?;
            let source = &subtrees[ordinal];
            let (node, children): (&FileNodeRecord, &[NodeIndex]) = match (source_index, &source.store) {
                (Some(index), Some(store)) => {
                    let Some(node) = store.node(index) else { continue };
                    (node, store.active_children(index))
                }
                _ => (&source.root, &[]),
            };
            let index = index_from(nodes.len());
            nodes.push(node.clone());
            if !index_by_id.insert(index, &nodes) {
                return Err(StoreError::ReplacementIdCollision(node.id.clone()));
            }
            parents.push(parent);
            order.push(index);
            accumulator.include(node, !children.is_empty());
            let summaries = source
                .store
                .as_ref()
                .map_or(&empty, |store| &store.summarized_allocations);
            allocations.include(node, index, summaries);
            stack.extend(
                children
                    .iter()
                    .rev()
                    .map(|&child| (ordinal, Some(child), index.raw())),
            );
        }

        let combined = finalized_compacted_store(
            nodes,
            Some(index_by_id),
            parents,
            order,
            &[],
            &[],
            accumulator,
            &mut *check,
        )?;
        Ok(rebalanced_with(&allocations, combined, check)?)
    }
}

/// Recomputes every shared-allocation claim of `store` and applies the
/// resulting sizes (Swift `SharedAllocationDeduplicator.rebalancedStore`).
///
/// # Errors
/// Returns [`Cancelled`] when `check` does.
pub fn rebalanced_store(
    store: FileTreeStore,
    mut check: impl FnMut() -> Result<(), Cancelled>,
) -> Result<FileTreeStore, Cancelled> {
    let check: Check<'_> = &mut check;
    let mut allocations = Rebalancer::new();
    for (offset, &index) in store.indexed_node_indices().iter().enumerate() {
        every_256(offset, check)?;
        if let Some(node) = store.node(index) {
            allocations.include(node, index, &store.summarized_allocations);
        }
    }
    rebalanced_with(&allocations, store, check)
}

fn rebalanced_with(
    allocations: &Rebalancer,
    store: FileTreeStore,
    check: Check<'_>,
) -> Result<FileTreeStore, Cancelled> {
    let replacements = allocations.allocated_size_replacements(
        |index| {
            store
                .node(index)
                .expect("Shared-allocation claim index is out of range.")
        },
        &mut *check,
    )?;
    let mut result = store.replacing_allocated_sizes_inner(&replacements, check)?;
    result.summarized_allocations = allocations.summaries().clone();
    Ok(result)
}

fn computed_aggregate_stats(nodes: &[FileNodeRecord], topology: &Topology) -> AggregateStats {
    let mut accumulator = AggregateStatsAccumulator::default();
    for &index in &topology.order {
        let offset = index.as_usize();
        if let Some(node) = nodes.get(offset) {
            accumulator.include(node, topology.spans[offset].count > 0);
        }
    }
    accumulator.stats(&nodes[topology.root.as_usize()])
}

/// `node` with sizes, file count and accessibility from its children's totals.
fn repairing_directory_record(node: &FileNodeRecord, totals: ChildTotals) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: node.id.clone(),
        path: node.path.clone(),
        name: node.name.clone(),
        is_directory: node.is_directory,
        is_symbolic_link: node.is_symbolic_link,
        allocated_size: totals.allocated_size,
        unduplicated_allocated_size: None,
        data_allocated_size: None,
        logical_size: totals.logical_size,
        descendant_file_count: totals.descendant_file_count,
        last_modified: node.last_modified,
        file_identity: node.file_identity.clone(),
        link_count: node.link_count,
        clone_identity: node.clone_identity,
        may_share_data_blocks: node.may_share_data_blocks,
        is_package: node.is_package,
        is_accessible: node.is_self_accessible && totals.children_are_accessible,
        is_self_accessible: node.is_self_accessible,
        is_synthetic: node.is_synthetic,
        is_auto_summarized: node.is_auto_summarized,
    })
}

/// Whether `lhs` comes before `rhs`: display order, then original position.
fn precedes<'r>(
    lhs: (NodeIndex, usize),
    rhs: (NodeIndex, usize),
    node_at: &dyn Fn(NodeIndex) -> &'r FileNodeRecord,
) -> bool {
    display_order(node_at(lhs.0), node_at(rhs.0))
        .then(lhs.1.cmp(&rhs.1))
        .is_lt()
}

/// Re-sorts `children` after the changed ones moved: one changed child is
/// reinserted by binary search; several are sorted and merged with the
/// unchanged (still ordered) ones.
fn restoring_display_order_after_changes<'r>(
    children: &[NodeIndex],
    is_changed: &dyn Fn(NodeIndex) -> bool,
    node_at: &dyn Fn(NodeIndex) -> &'r FileNodeRecord,
    check: Check<'_>,
) -> Result<Vec<NodeIndex>, Cancelled> {
    let mut first_changed = None;
    let mut changed_count = 0usize;
    for (position, &child) in children.iter().enumerate() {
        every_256(position, check)?;
        if is_changed(child) {
            first_changed.get_or_insert(position);
            changed_count += 1;
        }
    }
    let Some(first_changed) = first_changed else {
        return Ok(children.to_vec());
    };
    if changed_count == 1 {
        let mut result = children.to_vec();
        let changed = (result.remove(first_changed), first_changed);
        check()?;
        let (mut lower, mut upper) = (0, result.len());
        while lower < upper {
            check()?;
            let candidate = lower + (upper - lower) / 2;
            let original = if candidate < first_changed {
                candidate
            } else {
                candidate + 1
            };
            if precedes(changed, (result[candidate], original), node_at) {
                upper = candidate;
            } else {
                lower = candidate + 1;
            }
        }
        result.insert(lower, changed.0);
        check()?;
        return Ok(result);
    }

    let mut unchanged = Vec::with_capacity(children.len() - changed_count);
    let mut changed = Vec::with_capacity(changed_count);
    for (position, &child) in children.iter().enumerate() {
        every_256(position, check)?;
        if is_changed(child) {
            changed.push((child, position));
        } else {
            unchanged.push((child, position));
        }
    }
    sort::sort_by(&mut changed, &mut *check, |lhs, rhs| {
        display_order(node_at(lhs.0), node_at(rhs.0)).then(lhs.1.cmp(&rhs.1))
    })?;
    let mut result = Vec::with_capacity(children.len());
    let (mut u, mut c) = (0, 0);
    while u < unchanged.len() || c < changed.len() {
        every_256(result.len(), check)?;
        let takes_unchanged =
            u < unchanged.len() && (c >= changed.len() || !precedes(changed[c], unchanged[u], node_at));
        if takes_unchanged {
            result.push(unchanged[u].0);
            u += 1;
        } else {
            result.push(changed[c].0);
            c += 1;
        }
    }
    Ok(result)
}

/// Repairs the directories in `directories` (preorder) bottom-up, re-sorting
/// children that changed and feeding each repair into its parent's.
fn repaired_affected_directories<'a>(
    directories: &[NodeIndex],
    is_changed: &dyn Fn(NodeIndex) -> bool,
    should_repair: &dyn Fn(NodeIndex) -> bool,
    base_record_at: &dyn Fn(NodeIndex) -> &'a FileNodeRecord,
    current_children: &dyn Fn(NodeIndex) -> Vec<NodeIndex>,
    check: Check<'_>,
) -> Result<Vec<DirectoryRepair>, Cancelled> {
    let mut applied: HashMap<NodeIndex, FileNodeRecord> = HashMap::new();
    let mut results = Vec::with_capacity(directories.len());
    for &index in directories.iter().rev() {
        check()?;
        let source = applied.get(&index).unwrap_or_else(|| base_record_at(index));
        if !source.is_directory || !should_repair(index) {
            continue;
        }
        let source = source.clone();
        let original = current_children(index);
        let record_at = |child: NodeIndex| applied.get(&child).unwrap_or_else(|| base_record_at(child));
        let ordered = restoring_display_order_after_changes(
            &original,
            &|child| is_changed(child) || applied.contains_key(&child),
            &record_at,
            &mut *check,
        )?;
        let mut child_records = Vec::with_capacity(ordered.len());
        for (offset, &child) in ordered.iter().enumerate() {
            every_256(offset, check)?;
            child_records.push(record_at(child));
        }
        let repaired = repairing_directory_record(&source, ChildTotals::from_children(child_records));
        let did_reorder_children = ordered != original;
        applied.insert(index, repaired.clone());
        results.push(DirectoryRepair {
            index,
            source,
            repaired,
            ordered_children: ordered,
            did_reorder_children,
        });
    }
    Ok(results)
}

/// Applies leaf allocated-size replacements and repairs every ancestor.
/// Returns whether anything changed.
fn apply_allocated_size_replacements(
    replacements: &[(NodeIndex, i64)],
    nodes: &mut [FileNodeRecord],
    root: NodeIndex,
    parents: &[u32],
    spans: &[ChildSpan],
    child_indices: &mut [NodeIndex],
    check: Check<'_>,
) -> Result<bool, Cancelled> {
    assert_eq!(parents.len(), nodes.len());
    assert_eq!(spans.len(), nodes.len());
    let mut changed = vec![false; nodes.len()];
    let mut changed_offsets = Vec::with_capacity(replacements.len());
    for &(index, allocated_size) in replacements {
        check()?;
        let offset = index.as_usize();
        assert!(
            offset < nodes.len(),
            "Allocated-size replacement index is out of range."
        );
        assert_eq!(
            spans[offset].count, 0,
            "Allocated-size replacement must target a leaf."
        );
        if nodes[offset].allocated_size == allocated_size {
            continue;
        }
        nodes[offset].allocated_size = allocated_size;
        if !changed[offset] {
            changed[offset] = true;
            changed_offsets.push(offset);
        }
    }
    if changed_offsets.is_empty() {
        return Ok(false);
    }
    let mut changed_count = changed_offsets.len();
    for &offset in &changed_offsets {
        let mut raw = parents[offset];
        while raw != NO_PARENT {
            check()?;
            let ancestor = raw as usize;
            if changed[ancestor] {
                break;
            }
            changed[ancestor] = true;
            changed_count += 1;
            raw = parents[ancestor];
        }
    }
    let changed_indices =
        Topology::preorder_included(root, spans, child_indices, &changed, changed_count, check)?;
    let repairs = {
        let nodes_view: &[FileNodeRecord] = nodes;
        let children_view: &[NodeIndex] = child_indices;
        repaired_affected_directories(
            &changed_indices,
            &|index| changed[index.as_usize()],
            &|index| spans[index.as_usize()].count > 0,
            &|index| &nodes_view[index.as_usize()],
            &|index| children_view[spans[index.as_usize()].range()].to_vec(),
            check,
        )?
    };
    for repair in repairs {
        let offset = repair.index.as_usize();
        nodes[offset] = repair.repaired;
        if repair.did_reorder_children {
            child_indices[spans[offset].range()].copy_from_slice(&repair.ordered_children);
        }
    }
    Ok(true)
}

/// Builds child spans from parent links, repairs the affected directories,
/// and assembles a store rooted at index 0.
#[allow(clippy::too_many_arguments)]
fn finalized_compacted_store(
    mut nodes: Vec<FileNodeRecord>,
    index_by_id: Option<NodeIdIndex>,
    parents: Vec<u32>,
    mut order: Vec<NodeIndex>,
    affected: &[NodeIndex],
    changed: &[NodeIndex],
    mut accumulator: AggregateStatsAccumulator,
    check: Check<'_>,
) -> Result<FileTreeStore, Cancelled> {
    let mut spans = vec![ChildSpan::default(); nodes.len()];
    for (offset, &parent) in parents.iter().enumerate() {
        every_256(offset, check)?;
        if parent != NO_PARENT {
            spans[parent as usize].count += 1;
        }
    }
    let mut child_count = 0usize;
    for (offset, span) in spans.iter_mut().enumerate() {
        every_256(offset, check)?;
        span.start = raw_from(child_count);
        child_count += span.count as usize;
    }
    let mut next: Vec<u32> = spans.iter().map(|span| span.start).collect();
    let mut child_indices = vec![index_from(0); child_count];
    for (offset, &parent) in parents.iter().enumerate() {
        if parent == NO_PARENT {
            continue;
        }
        every_256(offset, check)?;
        let slot = &mut next[parent as usize];
        child_indices[*slot as usize] = index_from(offset);
        *slot += 1;
    }

    let mut did_reorder = false;
    if !affected.is_empty() {
        let affected_set: HashSet<NodeIndex> = affected.iter().chain(changed).copied().collect();
        let repairs = {
            let nodes_view: &[FileNodeRecord] = &nodes;
            let children_view: &[NodeIndex] = &child_indices;
            let spans_view: &[ChildSpan] = &spans;
            repaired_affected_directories(
                affected,
                &|index| affected_set.contains(&index),
                &|_| true,
                &|index| &nodes_view[index.as_usize()],
                &|index| children_view[spans_view[index.as_usize()].range()].to_vec(),
                &mut *check,
            )?
        };
        for repair in repairs {
            let offset = repair.index.as_usize();
            accumulator.replace_accessibility(&repair.source, &repair.repaired);
            nodes[offset] = repair.repaired;
            if repair.did_reorder_children {
                child_indices[spans[offset].range()].copy_from_slice(&repair.ordered_children);
                did_reorder = true;
            }
        }
    }
    if did_reorder {
        order = Topology::preorder(index_from(0), &spans, &child_indices, nodes.len(), check)?;
    }
    check()?;
    let stats = accumulator.stats(&nodes[0]);
    Ok(FileTreeStore::verified_spans(
        index_from(0),
        nodes,
        index_by_id,
        parents,
        spans,
        child_indices,
        order,
        stats,
    ))
}

// MARK: - Queries

impl FileTreeStore {
    fn active_root(&self) -> NodeIndex {
        self.scope.as_ref().map_or(self.topology.root, |scope| scope.root)
    }

    fn active_order(&self) -> &[NodeIndex] {
        self.scope
            .as_ref()
            .map_or(&self.topology.order, |scope| &scope.order)
    }

    fn active_children(&self, index: NodeIndex) -> &[NodeIndex] {
        match &self.scope {
            None => {
                if index.as_usize() < self.nodes.len() {
                    self.topology.children(index)
                } else {
                    &[]
                }
            }
            Some(scope) => {
                if !scope.membership.contains(index) {
                    &[]
                } else if let Some(children) = scope.reordered_children.get(&index) {
                    children
                } else {
                    self.topology.children(index)
                }
            }
        }
    }

    /// Identity of this store's content; changes with every mutation.
    #[must_use]
    pub const fn content_id(&self) -> u64 {
        self.content_id
    }

    /// Shared by logical scopes over the same backing buffers.
    #[must_use]
    pub const fn backing_storage_id(&self) -> u64 {
        self.backing_storage_id
    }

    /// The root node's ID.
    #[must_use]
    pub fn root_id(&self) -> &str {
        &self.root_id
    }

    /// Snapshot-wide totals.
    #[must_use]
    pub const fn aggregate_stats(&self) -> &AggregateStats {
        &self.aggregate_stats
    }

    /// Hidden shared-allocation claims of summarized directories, by node ID.
    #[must_use]
    pub const fn summarized_allocations(&self) -> &AllocationSummaries {
        &self.summarized_allocations
    }

    /// Replaces the summarized-allocation map.
    pub fn set_summarized_allocations(&mut self, summaries: AllocationSummaries) {
        self.summarized_allocations = summaries;
    }

    /// The root record.
    ///
    /// # Panics
    /// Never for a well-formed store.
    #[must_use]
    pub fn root(&self) -> &FileNodeRecord {
        self.node(self.active_root())
            .expect("FileTreeStore root is missing from its node records.")
    }

    /// Number of visible nodes.
    #[must_use]
    pub fn node_count(&self) -> usize {
        self.scope
            .as_ref()
            .map_or(self.nodes.len(), |scope| scope.order.len())
    }

    /// Number of records in the backing arena.
    #[must_use]
    pub fn backing_node_capacity(&self) -> usize {
        self.nodes.len()
    }

    /// Whether this store is a logical scope over a larger arena.
    #[must_use]
    pub const fn is_logical_scope(&self) -> bool {
        self.scope.is_some()
    }

    /// The visible record at `index`.
    #[must_use]
    pub fn node(&self, index: NodeIndex) -> Option<&FileNodeRecord> {
        let record = self.nodes.get(index.as_usize())?;
        match &self.scope {
            None => Some(record),
            Some(scope) => {
                if !scope.membership.contains(index) {
                    return None;
                }
                Some(scope.replacement_records.get(&index).unwrap_or(record))
            }
        }
    }

    /// The visible node index for `id`. As in Swift, `id` may spell accents
    /// differently from the node: precomposed or decomposed.
    #[must_use]
    pub fn node_index(&self, id: &str) -> Option<NodeIndex> {
        let index_by_id = &self.topology.index_by_id;
        let index = index_by_id.find(id, &self.nodes)?;
        match &self.scope {
            Some(scope) if !scope.membership.contains(index) => None,
            _ => Some(index),
        }
    }

    /// The visible record for `id`.
    #[must_use]
    pub fn node_by_id(&self, id: &str) -> Option<&FileNodeRecord> {
        self.node(self.node_index(id)?)
    }

    /// The visible parent of `index`.
    #[must_use]
    pub fn parent_index(&self, index: NodeIndex) -> Option<NodeIndex> {
        match &self.scope {
            None => {
                if index.as_usize() >= self.nodes.len() || index == self.topology.root {
                    return None;
                }
                self.topology.parent(index)
            }
            Some(scope) => {
                if !scope.membership.contains(index) || index == scope.root {
                    return None;
                }
                self.topology
                    .parent(index)
                    .filter(|&parent| scope.membership.contains(parent))
            }
        }
    }

    /// The children of `index`, in display order.
    #[must_use]
    pub fn child_indices(&self, index: NodeIndex) -> &[NodeIndex] {
        self.active_children(index)
    }

    fn resolved(&self, id: Option<&str>) -> Option<NodeIndex> {
        self.node_index(id.unwrap_or(&self.root_id))
    }

    /// The parent's ID.
    #[must_use]
    pub fn parent_id(&self, id: &str) -> Option<&str> {
        self.parent(id).map(|parent| parent.id.as_str())
    }

    /// The parent record.
    #[must_use]
    pub fn parent(&self, id: &str) -> Option<&FileNodeRecord> {
        self.node(self.parent_index(self.node_index(id)?)?)
    }

    /// Child IDs of `id` (the root when `None`), in display order.
    #[must_use]
    pub fn child_ids(&self, id: Option<&str>) -> Vec<&str> {
        self.children(id)
            .into_iter()
            .map(|child| child.id.as_str())
            .collect()
    }

    /// Child records of `id` (the root when `None`), in display order.
    #[must_use]
    pub fn children(&self, id: Option<&str>) -> Vec<&FileNodeRecord> {
        self.children_prefix(id, usize::MAX)
    }

    /// At most `max_count` children of `id` (the root when `None`).
    #[must_use]
    pub fn children_prefix(&self, id: Option<&str>, max_count: usize) -> Vec<&FileNodeRecord> {
        let Some(parent) = self.resolved(id) else {
            return Vec::new();
        };
        self.active_children(parent)
            .iter()
            .filter_map(|&child| self.node(child))
            .take(max_count)
            .collect()
    }

    /// [`Self::children`] with a cancellation check per child.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn children_checked(
        &self,
        id: Option<&str>,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Vec<&FileNodeRecord>, Cancelled> {
        let Some(parent) = self.resolved(id) else {
            return Ok(Vec::new());
        };
        let children = self.active_children(parent);
        let mut result = Vec::with_capacity(children.len());
        for &child in children {
            check()?;
            if let Some(node) = self.node(child) {
                result.push(node);
            }
        }
        Ok(result)
    }

    /// Whether `id` (the root when `None`) has visible children.
    #[must_use]
    pub fn contains_children(&self, id: Option<&str>) -> bool {
        self.resolved(id)
            .is_some_and(|index| !self.active_children(index).is_empty())
    }

    /// Number of children of `id` (the root when `None`).
    #[must_use]
    pub fn child_count(&self, id: Option<&str>) -> usize {
        self.resolved(id)
            .map_or(0, |index| self.active_children(index).len())
    }

    /// Nodes in the subtree at `node_id`, counting at most `limit`.
    #[must_use]
    pub fn subtree_node_count(&self, node_id: &str, limit: usize) -> usize {
        if limit == 0 {
            return 0;
        }
        let Some(root) = self.node_index(node_id) else {
            return 0;
        };
        let mut count = 0;
        let mut stack = vec![root];
        while count < limit {
            let Some(index) = stack.pop() else { break };
            count += 1;
            // Enqueue only what could still be counted, so huge fan-outs stay small.
            let remaining = limit.saturating_sub(count + stack.len());
            if remaining == 0 {
                continue;
            }
            let children = self.active_children(index);
            stack.extend_from_slice(&children[..children.len().min(remaining)]);
        }
        count
    }

    /// Visible node indices in preorder.
    #[must_use]
    pub fn indexed_node_indices(&self) -> &[NodeIndex] {
        self.active_order()
    }

    /// Records from the root to `id`; just the root when `id` is unknown.
    #[must_use]
    pub fn path_to(&self, id: Option<&str>) -> Vec<&FileNodeRecord> {
        let Some(index) = id.and_then(|id| self.node_index(id)) else {
            return vec![self.root()];
        };
        let Some(record) = self.node(index) else {
            return vec![self.root()];
        };
        let mut result = vec![record];
        let mut cursor = index;
        while let Some(parent) = self.parent_index(cursor) {
            let Some(parent_record) = self.node(parent) else {
                break;
            };
            result.push(parent_record);
            cursor = parent;
        }
        result.reverse();
        result
    }

    /// Whether `ancestor_id` is `descendant_id` or one of its ancestors.
    #[must_use]
    pub fn is_ancestor(&self, ancestor_id: &str, descendant_id: &str) -> bool {
        let (Some(ancestor), Some(mut cursor)) =
            (self.node_index(ancestor_id), self.node_index(descendant_id))
        else {
            return false;
        };
        loop {
            if cursor == ancestor {
                return true;
            }
            match self.parent_index(cursor) {
                Some(parent) => cursor = parent,
                None => return false,
            }
        }
    }

    /// Every node in the subtrees rooted at `node_ids`.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn subtree_membership<S: AsRef<str>>(
        &self,
        node_ids: &[S],
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<NodeMembership, Cancelled> {
        let mut stack: Vec<NodeIndex> = node_ids
            .iter()
            .filter_map(|id| self.node_index(id.as_ref()))
            .collect();
        let mut membership =
            NodeMembership::with_capacity(if stack.is_empty() { 0 } else { self.nodes.len() });
        let mut visited = 0usize;
        while let Some(index) = stack.pop() {
            every_256(visited, &mut check)?;
            visited += 1;
            if membership.insert(index) {
                stack.extend_from_slice(self.active_children(index));
            }
        }
        Ok(membership)
    }

    /// Resolves `node_ids` for [`Self::has_ancestor`] and [`Self::is_node_or_descendant`].
    #[must_use]
    pub fn prepared_node_set<S: AsRef<str>>(&self, node_ids: impl IntoIterator<Item = S>) -> PreparedNodeSet {
        PreparedNodeSet {
            indices: node_ids
                .into_iter()
                .filter_map(|id| self.node_index(id.as_ref()))
                .collect(),
        }
    }

    /// Whether a strict ancestor of `node_id` is in `ancestors`.
    #[must_use]
    pub fn has_ancestor(&self, ancestors: &PreparedNodeSet, node_id: &str) -> bool {
        self.node_index(node_id)
            .is_some_and(|index| self.has_ancestor_index(&ancestors.indices, index))
    }

    fn has_ancestor_index(&self, ancestors: &HashSet<NodeIndex>, index: NodeIndex) -> bool {
        let mut cursor = index;
        while let Some(parent) = self.parent_index(cursor) {
            if ancestors.contains(&parent) {
                return true;
            }
            cursor = parent;
        }
        false
    }

    /// Whether `node_id` or one of its ancestors is in `ancestors`.
    #[must_use]
    pub fn is_node_or_descendant(&self, node_id: &str, ancestors: &PreparedNodeSet) -> bool {
        self.node_index(node_id).is_some_and(|index| {
            ancestors.indices.contains(&index) || self.has_ancestor_index(&ancestors.indices, index)
        })
    }

    /// The known IDs of `node_ids` that have no ancestor among them, first occurrence order.
    #[must_use]
    pub fn top_level_node_ids<S: AsRef<str>>(&self, node_ids: &[S]) -> Vec<String> {
        let candidates: HashSet<&str> = node_ids
            .iter()
            .map(AsRef::as_ref)
            .filter(|id| self.node_index(id).is_some())
            .collect();
        let prepared = self.prepared_node_set(candidates.iter().copied());
        let mut emitted = HashSet::new();
        let mut result = Vec::new();
        for id in node_ids.iter().map(AsRef::as_ref) {
            if candidates.contains(id) && !emitted.contains(id) && !self.has_ancestor(&prepared, id) {
                emitted.insert(id);
                result.push(id.to_owned());
            }
        }
        result
    }

    /// Visible records by ID (compatibility view).
    ///
    /// # Panics
    /// If two visible nodes share an ID.
    #[must_use]
    pub fn nodes_by_id(&self) -> HashMap<String, FileNodeRecord> {
        let mut result = HashMap::with_capacity(self.node_count());
        for &index in self.active_order() {
            if let Some(node) = self.node(index) {
                assert!(
                    result.insert(node.id.clone(), node.clone()).is_none(),
                    "FileTreeStore contains duplicate node IDs"
                );
            }
        }
        result
    }

    /// Child IDs by parent ID for parents with children (compatibility view).
    #[must_use]
    pub fn child_ids_by_id(&self) -> HashMap<String, Vec<String>> {
        let mut result = HashMap::new();
        for &index in self.active_order() {
            let children = self.active_children(index);
            if children.is_empty() {
                continue;
            }
            if let Some(parent) = self.node(index) {
                result.insert(
                    parent.id.clone(),
                    children
                        .iter()
                        .filter_map(|&child| self.node(child))
                        .map(|c| c.id.clone())
                        .collect(),
                );
            }
        }
        result
    }
}

impl TreeView for FileTreeStore {
    fn root(&self) -> NodeIndex {
        self.active_root()
    }

    fn node(&self, index: NodeIndex) -> &FileNodeRecord {
        Self::node(self, index).expect("visible node index")
    }

    fn children(&self, index: NodeIndex) -> &[NodeIndex] {
        self.active_children(index)
    }

    fn preorder(&self) -> impl Iterator<Item = NodeIndex> + '_ {
        self.active_order().iter().copied()
    }

    fn node_count(&self) -> usize {
        Self::node_count(self)
    }
}

// MARK: - Mutations

impl FileTreeStore {
    /// Replaces existing records and reorders one parent's children, keeping
    /// membership and parent links. `ordered_child_ids` must hold exactly the
    /// parent's current children.
    #[must_use]
    pub fn replacing_records_preserving_topology<S: AsRef<str>>(
        &self,
        replacements: Vec<FileNodeRecord>,
        ordered_child_ids: &[S],
        parent_id: &str,
        aggregate_stats: AggregateStats,
    ) -> Option<Self> {
        if replacements.is_empty() {
            return None;
        }
        let parent = self.node_index(parent_id)?;
        if self.scope.is_some() {
            return self
                .materialized(crate::cancel::never)
                .ok()?
                .replacing_records_preserving_topology(
                    replacements,
                    ordered_child_ids,
                    parent_id,
                    aggregate_stats,
                );
        }
        let mut seen = HashSet::new();
        let mut indexed = Vec::with_capacity(replacements.len());
        for replacement in replacements {
            if !seen.insert(replacement.id.clone()) {
                return None;
            }
            indexed.push((self.node_index(&replacement.id)?.as_usize(), replacement));
        }
        let reordered: Vec<NodeIndex> = ordered_child_ids
            .iter()
            .filter_map(|id| self.node_index(id.as_ref()))
            .collect();
        if reordered.len() != ordered_child_ids.len() {
            return None;
        }
        let topology = self.topology.reordering_children(parent, &reordered)?;
        let mut nodes = (*self.nodes).clone();
        for (offset, replacement) in indexed {
            nodes[offset] = replacement;
        }
        Some(Self::from_parts(
            self.root_id.clone(),
            Arc::new(nodes),
            Arc::new(topology),
            aggregate_stats,
            self.summarized_allocations.clone(),
            None,
            None,
        ))
    }

    /// Adds or removes one root-level leaf (such as a synthetic capacity
    /// node), replacing the root record and the root's child order.
    #[must_use]
    pub fn replacing_root_leaf<S: AsRef<str>>(
        &self,
        removing: Option<&str>,
        adding: Option<FileNodeRecord>,
        root: FileNodeRecord,
        ordered_child_ids: &[S],
        aggregate_stats: AggregateStats,
    ) -> Option<Self> {
        if root.id != self.root_id {
            return None;
        }
        let old_root = self.node_index(&self.root_id)?;
        if self.scope.is_some() {
            return self.materialized(crate::cancel::never).ok()?.replacing_root_leaf(
                removing,
                adding,
                root,
                ordered_child_ids,
                aggregate_stats,
            );
        }
        let mut expected: Vec<&str> = self
            .topology
            .children(old_root)
            .iter()
            .filter_map(|&c| self.node(c))
            .map(|n| n.id.as_str())
            .collect();
        let mut removed_index = None;
        if let Some(removed_id) = removing {
            let index = self.node_index(removed_id)?;
            if self.topology.parent(index) != Some(old_root) || !self.topology.children(index).is_empty() {
                return None;
            }
            removed_index = Some(index);
            expected.retain(|id| *id != removed_id);
        }
        if let Some(added) = &adding {
            if added.is_directory
                || Some(added.id.as_str()) == removing
                || self.node_index(&added.id).is_some()
            {
                return None;
            }
            expected.push(&added.id);
        }
        let ordered: Vec<&str> = ordered_child_ids.iter().map(AsRef::as_ref).collect();
        let ordered_set: HashSet<&str> = ordered.iter().copied().collect();
        if ordered.len() != expected.len()
            || ordered_set.len() != ordered.len()
            || ordered_set != expected.iter().copied().collect()
        {
            return None;
        }

        let mut remapped: Vec<Option<NodeIndex>> = vec![None; self.nodes.len()];
        let mut nodes = Vec::with_capacity(self.nodes.len() + 1);
        for (offset, record) in self.nodes.iter().enumerate() {
            let old_index = index_from(offset);
            if Some(old_index) == removed_index {
                continue;
            }
            remapped[offset] = Some(index_from(nodes.len()));
            nodes.push(if old_index == old_root {
                root.clone()
            } else {
                record.clone()
            });
        }
        let added_id = adding.as_ref().map(|added| added.id.clone());
        let added_index = adding.map(|added| {
            nodes.push(added);
            index_from(nodes.len() - 1)
        });
        let new_root = remapped[old_root.as_usize()]?;
        let mut parents: Vec<Option<NodeIndex>> = vec![None; nodes.len()];
        let mut child_lists: Vec<Vec<NodeIndex>> = vec![Vec::new(); nodes.len()];
        for old_offset in 0..self.nodes.len() {
            let Some(new_index) = remapped[old_offset] else {
                continue;
            };
            let old_index = index_from(old_offset);
            if let Some(old_parent) = self.topology.parent(old_index) {
                parents[new_index.as_usize()] = Some(remapped[old_parent.as_usize()]?);
            }
            child_lists[new_index.as_usize()] = self
                .topology
                .children(old_index)
                .iter()
                .filter_map(|c| remapped[c.as_usize()])
                .collect();
        }
        let root_children: Vec<NodeIndex> = ordered
            .iter()
            .filter_map(|id| {
                if Some(*id) == added_id.as_deref() {
                    return added_index;
                }
                remapped[self.node_index(id)?.as_usize()]
            })
            .collect();
        if root_children.len() != ordered.len() {
            return None;
        }
        for &child in &root_children {
            parents[child.as_usize()] = Some(new_root);
        }
        child_lists[new_root.as_usize()] = root_children;

        let mut order = Vec::with_capacity(nodes.len());
        let mut stack = vec![new_root];
        while let Some(index) = stack.pop() {
            order.push(index);
            stack.extend(child_lists[index.as_usize()].iter().rev());
        }
        if order.len() != nodes.len() {
            return None;
        }
        let mut result =
            Self::from_verified_lists(new_root, nodes, &child_lists, &parents, order, aggregate_stats);
        result.summarized_allocations = self.summarized_allocations.clone();
        Some(result)
    }

    /// Sets leaf allocated sizes and repairs ancestors and sibling order.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    ///
    /// # Panics
    /// If a replacement targets a node with children or an index out of range.
    pub fn replacing_allocated_sizes(
        &self,
        replacements: &[(NodeIndex, i64)],
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Self, Cancelled> {
        self.clone()
            .replacing_allocated_sizes_inner(replacements, &mut check)
    }

    fn replacing_allocated_sizes_inner(
        self,
        replacements: &[(NodeIndex, i64)],
        check: Check<'_>,
    ) -> Result<Self, Cancelled> {
        if replacements.is_empty() {
            return Ok(self);
        }
        if self.scope.is_some() {
            let mut by_id = Vec::with_capacity(replacements.len());
            for &(index, size) in replacements {
                check()?;
                let id = self
                    .node(index)
                    .expect("Allocated-size replacement index is out of range.")
                    .id
                    .clone();
                by_id.push((id, size));
            }
            let materialized = self.materialized_inner(&mut *check)?;
            let remapped: Vec<(NodeIndex, i64)> = by_id
                .iter()
                .map(|(id, size)| {
                    let index = materialized
                        .node_index(id)
                        .expect("Materialized scope is missing an allocated-size replacement.");
                    (index, *size)
                })
                .collect();
            return materialized.replacing_allocated_sizes_inner(&remapped, check);
        }

        let mut nodes = (*self.nodes).clone();
        let mut child_indices = self.topology.child_indices.clone();
        if !apply_allocated_size_replacements(
            replacements,
            &mut nodes,
            self.topology.root,
            &self.topology.parents,
            &self.topology.spans,
            &mut child_indices,
            &mut *check,
        )? {
            return Ok(self);
        }
        let root = &nodes[self.topology.root.as_usize()];
        let aggregate_stats = AggregateStats {
            total_allocated_size: root.allocated_size,
            total_logical_size: root.logical_size,
            ..self.aggregate_stats
        };
        let topology = self.topology.replacing_child_indices(child_indices, check)?;
        Ok(Self::from_parts(
            self.root_id.clone(),
            Arc::new(nodes),
            Arc::new(topology),
            aggregate_stats,
            self.summarized_allocations.clone(),
            None,
            None,
        ))
    }

    fn empty_root_node(&self) -> FileNodeRecord {
        let root = self.root();
        FileNodeRecord::new(RecordSpec {
            id: root.id.clone(),
            path: root.path.clone(),
            name: root.name.clone(),
            is_directory: root.is_directory,
            is_symbolic_link: root.is_symbolic_link,
            allocated_size: 0,
            unduplicated_allocated_size: Some(0),
            data_allocated_size: Some(0),
            logical_size: 0,
            descendant_file_count: 0,
            last_modified: root.last_modified,
            file_identity: root.file_identity.clone(),
            link_count: root.link_count,
            clone_identity: root.clone_identity,
            may_share_data_blocks: root.may_share_data_blocks,
            is_package: root.is_package,
            is_accessible: root.is_self_accessible,
            is_self_accessible: root.is_self_accessible,
            is_synthetic: root.is_synthetic,
            is_auto_summarized: root.is_auto_summarized,
        })
    }

    /// Removes the subtrees rooted at `node_ids` (descendants of other
    /// requested nodes are implied), repairing ancestors and rebalancing
    /// shared allocation. Removing the root leaves an empty root.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn removing_subtrees<S: AsRef<str>>(
        &self,
        node_ids: &[S],
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Self, Cancelled> {
        check()?;
        let removal_ids = self.top_level_node_ids(node_ids);
        if removal_ids.is_empty() {
            return Ok(self.clone());
        }
        if removal_ids.contains(&self.root_id) {
            return Ok(Self::with_root(self.empty_root_node()));
        }
        let roots: Vec<NodeIndex> = removal_ids.iter().filter_map(|id| self.node_index(id)).collect();
        if self.scope.is_some() {
            return self.compacted_subtree(self.active_root(), &roots, &mut check);
        }
        self.compacted_store_removing(&roots, &mut check)
    }

    fn compacted_store_removing(
        &self,
        removal_roots: &[NodeIndex],
        check: Check<'_>,
    ) -> Result<Self, Cancelled> {
        let topology = &self.topology;
        let count = self.nodes.len();
        let mut removed = vec![false; count];
        let mut removed_count = 0usize;
        for &root in removal_roots {
            let mut stack = vec![root];
            while let Some(index) = stack.pop() {
                check()?;
                if removed[index.as_usize()] {
                    continue;
                }
                removed[index.as_usize()] = true;
                removed_count += 1;
                stack.extend_from_slice(topology.children(index));
            }
        }
        if removed_count == 0 {
            return Ok(self.clone());
        }

        let mut affected = vec![false; count];
        let mut affected_count = 0usize;
        for &root in removal_roots {
            let mut cursor = topology.parent(root);
            while let Some(ancestor) = cursor {
                check()?;
                if affected[ancestor.as_usize()] {
                    break;
                }
                affected[ancestor.as_usize()] = true;
                affected_count += 1;
                cursor = topology.parent(ancestor);
            }
        }

        let affected_indices = Topology::preorder_included(
            topology.root,
            &topology.spans,
            &topology.child_indices,
            &affected,
            affected_count,
            &mut *check,
        )?;
        let repairs = repaired_affected_directories(
            &affected_indices,
            &|index| affected[index.as_usize()],
            &|_| true,
            &|index| &self.nodes[index.as_usize()],
            &|index| {
                topology
                    .children(index)
                    .iter()
                    .copied()
                    .filter(|c| !removed[c.as_usize()])
                    .collect()
            },
            &mut *check,
        )?;
        let mut repaired_by_offset: HashMap<usize, FileNodeRecord> = HashMap::with_capacity(affected_count);
        let mut reordered_by_offset: HashMap<usize, Vec<NodeIndex>> = HashMap::with_capacity(affected_count);
        for repair in repairs {
            repaired_by_offset.insert(repair.index.as_usize(), repair.repaired);
            reordered_by_offset.insert(repair.index.as_usize(), repair.ordered_children);
        }

        let retained = count - removed_count;
        let mut old_to_new = vec![NO_PARENT; count];
        let mut nodes = Vec::with_capacity(retained);
        let mut index_by_id = NodeIdIndex::with_capacity(retained);
        for old in (0..count).filter(|&old| !removed[old]) {
            every_256(old, check)?;
            let new_index = index_from(nodes.len());
            let record = repaired_by_offset
                .remove(&old)
                .unwrap_or_else(|| self.nodes[old].clone());
            old_to_new[old] = new_index.raw();
            nodes.push(record);
            assert!(
                index_by_id.insert(new_index, &nodes),
                "Subtree compaction produced duplicate node IDs."
            );
        }
        let new_root_raw = old_to_new[topology.root.as_usize()];
        assert_ne!(
            new_root_raw, NO_PARENT,
            "Subtree compaction removed the store root."
        );
        let new_root = NodeIndex::from_raw(new_root_raw);
        let mut parents = vec![NO_PARENT; retained];
        let mut spans = vec![ChildSpan::default(); retained];
        let mut child_indices = Vec::with_capacity(retained.saturating_sub(1));
        let mut accumulator = AggregateStatsAccumulator::default();
        let mut allocations = Rebalancer::new();
        for old in (0..count).filter(|&old| !removed[old]) {
            let new = old_to_new[old] as usize;
            every_256(new, check)?;
            let old_index = index_from(old);
            if let Some(old_parent) = topology.parent(old_index) {
                parents[new] = old_to_new[old_parent.as_usize()];
            }
            let start = child_indices.len();
            let source_children: &[NodeIndex] = reordered_by_offset
                .get(&old)
                .map_or_else(|| topology.children(old_index), Vec::as_slice);
            child_indices.extend(
                source_children
                    .iter()
                    .map(|c| old_to_new[c.as_usize()])
                    .filter(|&raw| raw != NO_PARENT)
                    .map(NodeIndex::from_raw),
            );
            let child_count = raw_from(child_indices.len() - start);
            spans[new] = ChildSpan {
                start: raw_from(start),
                count: child_count,
            };
            accumulator.include(&nodes[new], child_count > 0);
            allocations.include(&nodes[new], index_from(new), &self.summarized_allocations);
        }

        let replacements =
            allocations.allocated_size_replacements(|index| &nodes[index.as_usize()], &mut *check)?;
        apply_allocated_size_replacements(
            &replacements,
            &mut nodes,
            new_root,
            &parents,
            &spans,
            &mut child_indices,
            &mut *check,
        )?;
        let order = Topology::preorder(new_root, &spans, &child_indices, retained, check)?;
        assert_eq!(
            order.len(),
            retained,
            "Subtree compaction produced disconnected nodes."
        );
        let stats = accumulator.stats(&nodes[new_root.as_usize()]);
        let topology = Topology::from_csr(
            new_root,
            &nodes,
            Some(index_by_id),
            parents,
            spans,
            child_indices,
            order,
        );
        Ok(Self::from_parts(
            self.root_id.clone(),
            Arc::new(nodes),
            Arc::new(topology),
            stats,
            allocations.into_summaries(),
            None,
            None,
        ))
    }

    /// Replaces disjoint subtrees in one transaction: validates every
    /// replacement first, rebuilds the shared ancestor chain once, then
    /// rebalances shared allocation across the whole tree. Returns `None`
    /// when a target is unknown.
    ///
    /// Targets are processed in sorted ID order, so errors are deterministic.
    ///
    /// # Errors
    /// [`StoreError`] for overlapping targets, ID collisions or cancellation.
    pub fn replacing_subtrees(
        &self,
        replacements: &HashMap<String, Self>,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Option<Self>, StoreError> {
        self.replacing_subtrees_inner(replacements, &mut check)
    }

    fn replacing_subtrees_inner(
        &self,
        replacements: &HashMap<String, Self>,
        check: Check<'_>,
    ) -> Result<Option<Self>, StoreError> {
        check()?;
        if replacements.is_empty() {
            return Ok(Some(self.clone()));
        }
        if replacements.len() == 1
            && let Some(replacement) = replacements.get(&self.root_id)
            && replacement.root_id == self.root_id
        {
            return Ok(Some(rebalanced_store(replacement.clone(), &mut *check)?));
        }
        if self.scope.is_some() {
            return self
                .materialized_inner(&mut *check)?
                .replacing_subtrees_inner(replacements, check);
        }

        let topology = &self.topology;
        let mut target_ids: Vec<&String> = replacements.keys().collect();
        target_ids.sort();
        let mut target_indices = Vec::with_capacity(target_ids.len());
        let mut ordinal_by_index: HashMap<NodeIndex, usize> = HashMap::with_capacity(target_ids.len());
        for (ordinal, id) in target_ids.iter().enumerate() {
            let Some(index) = self.node_index(id) else {
                return Ok(None);
            };
            target_indices.push(index);
            ordinal_by_index.insert(index, ordinal);
        }
        for (ordinal, &target) in target_indices.iter().enumerate() {
            let mut cursor = topology.parent(target);
            while let Some(ancestor) = cursor {
                check()?;
                if let Some(&ancestor_ordinal) = ordinal_by_index.get(&ancestor) {
                    return Err(StoreError::OverlappingReplacementTargets {
                        ancestor: target_ids[ancestor_ordinal].clone(),
                        descendant: target_ids[ordinal].clone(),
                    });
                }
                cursor = topology.parent(ancestor);
            }
        }

        let updates = target_indices
            .iter()
            .zip(&target_ids)
            .map(|(&index, id)| (index, FolderUpdate::Subtree(replacements[*id].clone())))
            .collect();
        self.applying(&updates, check).map(Some)
    }

    /// Applies many folder updates in one pass, including updates to folders
    /// inside other updated folders, and assigns shared storage again across
    /// the whole tree. The updates name nodes by their index in this tree.
    ///
    /// # Errors
    /// [`StoreError::ReplacementIdCollision`] when the result would hold a
    /// path twice, or [`StoreError::Cancelled`].
    ///
    /// # Panics
    /// If this is a logical scope, whose folders are views of a larger tree.
    pub fn applying(
        &self,
        updates: &HashMap<NodeIndex, FolderUpdate>,
        check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Self, StoreError> {
        self.applying_with_progress(updates, &mut |_| {}, check)
    }

    /// As [`Self::applying`], and reports now and then which fraction is done.
    ///
    /// # Errors
    /// As [`Self::applying`].
    ///
    /// # Panics
    /// As [`Self::applying`].
    pub fn applying_with_progress(
        &self,
        updates: &HashMap<NodeIndex, FolderUpdate>,
        report: &mut dyn FnMut(f64),
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Self, StoreError> {
        assert!(
            self.scope.is_none(),
            "Folder updates refer to the indices of a materialized tree."
        );
        if updates.is_empty() {
            return Ok(self.clone());
        }
        let check: Check<'_> = &mut check;

        #[derive(Clone, Copy)]
        enum Source<'a> {
            Node(&'a FileNodeRecord),
            Tree(&'a FileTreeStore, NodeIndex),
        }
        let of_child = |child| match child {
            &FolderChild::Existing(index) => Source::Tree(self, index),
            FolderChild::Node(node) => Source::Node(node),
            FolderChild::Subtree(store) => Source::Tree(store, store.active_root()),
        };
        let mut is_updated = NodeMembership::with_capacity(self.nodes.len());
        for &index in updates.keys() {
            is_updated.insert(index);
        }

        let mut nodes: Vec<FileNodeRecord> = Vec::with_capacity(self.nodes.len());
        let mut parents = Vec::with_capacity(self.nodes.len());
        let mut index_by_id = NodeIdIndex::with_capacity(self.nodes.len());
        let mut changed = Vec::new();
        let mut accumulator = AggregateStatsAccumulator::default();
        let mut allocations = Rebalancer::new();
        let no_summaries = AllocationSummaries::new();
        // A changed entry may no longer be in its place among its siblings.
        let mut stack = vec![(Source::Tree(self, self.topology.root), NO_PARENT, false)];
        while let Some((mut source, parent, mut is_changed)) = stack.pop() {
            every_256(nodes.len(), check)?;
            if nodes.len().is_multiple_of(65_536) {
                // The shares of the three steps are those of a whole disk.
                #[allow(clippy::cast_precision_loss)]
                let fraction = nodes.len() as f64 / self.nodes.len() as f64;
                report(fraction.min(1.0) * 0.6);
            }
            let index = index_from(nodes.len());
            let mut listing = None;
            if let Source::Tree(store, existing) = source
                && std::ptr::eq(store, self)
                && is_updated.contains(existing)
                && let Some(update) = updates.get(&existing)
            {
                is_changed = true;
                match update {
                    FolderUpdate::Listing { folder, children } => listing = Some((folder, children)),
                    FolderUpdate::Subtree(store) => source = Source::Tree(store, store.active_root()),
                }
            }

            let (node, child_count, summaries) = match (listing, source) {
                (Some((folder, children)), _) => {
                    stack.extend(
                        children
                            .iter()
                            .rev()
                            .map(|child| (of_child(child), index.raw(), true)),
                    );
                    (folder, children.len(), &no_summaries)
                }
                (None, Source::Node(node)) => (node, 0, &no_summaries),
                (None, Source::Tree(store, source_index)) => {
                    let Some(node) = store.node(source_index) else {
                        continue;
                    };
                    let children = store.active_children(source_index);
                    stack.extend(
                        children
                            .iter()
                            .rev()
                            .map(|&child| (Source::Tree(store, child), index.raw(), false)),
                    );
                    (node, children.len(), &store.summarized_allocations)
                }
            };
            nodes.push(node.clone());
            if !index_by_id.insert(index, &nodes) {
                return Err(StoreError::ReplacementIdCollision(node.id.clone()));
            }
            parents.push(parent);
            accumulator.include(node, child_count > 0);
            allocations.include(node, index, summaries);
            if is_changed {
                changed.push(index);
            }
        }

        report(0.6);
        let allocated_sizes =
            allocations.allocated_size_replacements(|index| &nodes[index.as_usize()], &mut *check)?;
        for (index, allocated_size) in allocated_sizes {
            nodes[index.as_usize()].allocated_size = allocated_size;
            changed.push(index);
        }
        report(0.75);

        // Every folder above a change needs its totals and child order again,
        // and so does an updated folder itself, whose children were listed in
        // disk order.
        let mut is_affected = vec![false; nodes.len()];
        for index in &changed {
            let mut parent = parents[index.as_usize()];
            while parent != NO_PARENT && !is_affected[parent as usize] {
                is_affected[parent as usize] = true;
                parent = parents[parent as usize];
            }
        }
        let order: Vec<NodeIndex> = (0..nodes.len()).map(index_from).collect();
        let affected: Vec<NodeIndex> = order
            .iter()
            .copied()
            .filter(|index| is_affected[index.as_usize()])
            .collect();
        let mut updated = finalized_compacted_store(
            nodes,
            Some(index_by_id),
            parents,
            order,
            &affected,
            &changed,
            accumulator,
            check,
        )?;
        updated.summarized_allocations = allocations.into_summaries();
        Ok(updated)
    }

    /// This tree with `replacement` in place of the node `node_id`, or `None`
    /// if there is no such node.
    ///
    /// # Errors
    /// As [`Self::applying`].
    pub fn replacing_node(
        &self,
        node_id: &str,
        replacement: &Self,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Option<Self>, StoreError> {
        let tree = self.materialized(&mut check)?;
        let Some(index) = tree.node_index(node_id) else {
            return Ok(None);
        };
        if node_id == tree.root_id {
            return Ok(Some(replacement.clone()));
        }
        let updates = HashMap::from([(index, FolderUpdate::Subtree(replacement.clone()))]);
        tree.applying(&updates, check).map(Some)
    }

    /// An independently mutable compact store for the visible scope.
    /// Unscoped stores are returned as they are.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn materialized(&self, mut check: impl FnMut() -> Result<(), Cancelled>) -> Result<Self, Cancelled> {
        self.materialized_inner(&mut check)
    }

    fn materialized_inner(&self, check: Check<'_>) -> Result<Self, Cancelled> {
        if self.scope.is_none() {
            return Ok(self.clone());
        }
        check()?;
        let target = self
            .node_index(&self.root_id)
            .expect("Logical scope root is missing from its backing store.");
        self.compacted_subtree(target, &[], check)
    }

    /// A view rooted at `target_id` inside the same backing arena. Shared
    /// allocation is re-owned within the scope, so a hard link whose winner
    /// lies outside it gets its full size back.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn logical_scope(
        &self,
        target_id: &str,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Option<Self>, Cancelled> {
        let check: Check<'_> = &mut check;
        check()?;
        let Some(target) = self.node_index(target_id) else {
            return Ok(None);
        };
        let topology = &self.topology;
        let nodes = &self.nodes;
        let mut membership = NodeMembership::with_capacity(nodes.len());
        let mut order = Vec::new();
        let target_record = &nodes[target.as_usize()];
        if !topology.children(target).is_empty() {
            let estimate =
                usize::try_from(target_record.descendant_file_count.saturating_add(1)).unwrap_or(0);
            order.reserve(nodes.len().min(estimate));
        }
        let mut accumulator = AggregateStatsAccumulator::default();
        let mut allocations = Rebalancer::new();
        let mut stack = vec![target];
        while let Some(index) = stack.pop() {
            every_256(order.len(), check)?;
            let node = &nodes[index.as_usize()];
            let children = topology.children(index);
            membership.insert(index);
            order.push(index);
            accumulator.include(node, !children.is_empty());
            allocations.include(node, index, &self.summarized_allocations);
            for (offset, &child) in children.iter().rev().enumerate() {
                every_256(offset, check)?;
                stack.push(child);
            }
        }

        let replacements =
            allocations.allocated_size_replacements(|index| &nodes[index.as_usize()], &mut *check)?;
        let mut replacement_records: HashMap<NodeIndex, FileNodeRecord> =
            HashMap::with_capacity(replacements.len());
        let mut changed: HashSet<NodeIndex> = HashSet::with_capacity(replacements.len());
        let mut affected_dirs: HashSet<NodeIndex> = HashSet::new();
        for &(index, size) in &replacements {
            check()?;
            let mut record = nodes[index.as_usize()].clone();
            record.allocated_size = size;
            replacement_records.insert(index, record);
            changed.insert(index);
            let mut ancestor = topology.parent(index);
            while let Some(current) = ancestor {
                if !membership.contains(current) {
                    break;
                }
                check()?;
                affected_dirs.insert(current);
                if current == target {
                    break;
                }
                ancestor = topology.parent(current);
            }
        }

        let affected: Vec<NodeIndex> = order
            .iter()
            .copied()
            .filter(|index| affected_dirs.contains(index))
            .collect();
        let repairs = repaired_affected_directories(
            &affected,
            &|index| changed.contains(&index),
            &|_| true,
            &|index| {
                replacement_records
                    .get(&index)
                    .unwrap_or(&nodes[index.as_usize()])
            },
            &|index| topology.children(index).to_vec(),
            &mut *check,
        )?;
        let mut reordered: HashMap<NodeIndex, Vec<NodeIndex>> = HashMap::with_capacity(affected_dirs.len());
        for repair in repairs {
            if repair.repaired != repair.source {
                replacement_records.insert(repair.index, repair.repaired);
                changed.insert(repair.index);
            }
            if repair.did_reorder_children {
                reordered.insert(repair.index, repair.ordered_children);
            }
        }

        if !reordered.is_empty() {
            order.clear();
            stack = vec![target];
            while let Some(index) = stack.pop() {
                every_256(order.len(), check)?;
                order.push(index);
                match reordered.get(&index) {
                    Some(children) => stack.extend(children.iter().rev()),
                    None => stack.extend(topology.children(index).iter().rev()),
                }
            }
        }

        let scoped_root = replacement_records.get(&target).unwrap_or(target_record);
        let stats = accumulator.stats(scoped_root);
        let scope = LogicalScope {
            root: target,
            membership,
            order,
            replacement_records,
            reordered_children: reordered,
        };
        Ok(Some(Self::from_parts(
            target_id.to_owned(),
            Arc::clone(&self.nodes),
            Arc::clone(&self.topology),
            stats,
            allocations.into_summaries(),
            Some(Arc::new(scope)),
            Some(self.backing_storage_id),
        )))
    }

    /// A compact copy of the subtree at `target_id`, with shared allocation
    /// rebalanced within it.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn subtree(
        &self,
        target_id: &str,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Option<Self>, Cancelled> {
        check()?;
        let Some(target) = self.node_index(target_id) else {
            return Ok(None);
        };
        self.compacted_subtree(target, &[], &mut check).map(Some)
    }

    fn compacted_subtree(
        &self,
        target: NodeIndex,
        excluded_roots: &[NodeIndex],
        check: Check<'_>,
    ) -> Result<Self, Cancelled> {
        let topology = &self.topology;
        let mut excluded = None;
        let mut affected_membership = None;
        let mut affected_count = 0usize;
        if !excluded_roots.is_empty() {
            let mut excluded_set = NodeMembership::with_capacity(self.nodes.len());
            let mut affected_set = NodeMembership::with_capacity(self.nodes.len());
            for &root in excluded_roots {
                excluded_set.insert(root);
                let mut cursor = topology.parent(root);
                while let Some(ancestor) = cursor {
                    check()?;
                    if affected_set.insert(ancestor) {
                        affected_count += 1;
                    }
                    if ancestor == target {
                        break;
                    }
                    cursor = topology.parent(ancestor);
                }
            }
            excluded = Some(excluded_set);
            affected_membership = Some(affected_set);
        }

        let mut nodes = Vec::new();
        let mut parents = Vec::new();
        let mut order = Vec::new();
        let mut affected = Vec::with_capacity(affected_count);
        let mut accumulator = AggregateStatsAccumulator::default();
        let mut allocations = Rebalancer::new();
        let mut stack = vec![(target, NO_PARENT)];
        while let Some((source, parent)) = stack.pop() {
            every_256(nodes.len(), check)?;
            if excluded.as_ref().is_some_and(|set| set.contains(source)) {
                continue;
            }
            let index = index_from(nodes.len());
            let node = &self.nodes[source.as_usize()];
            let children = topology.children(source);
            nodes.push(node.clone());
            parents.push(parent);
            order.push(index);
            if affected_membership
                .as_ref()
                .is_some_and(|set| set.contains(source))
            {
                affected.push(index);
            }
            accumulator.include(node, !children.is_empty());
            allocations.include(node, index, &self.summarized_allocations);
            for (offset, &child) in children.iter().rev().enumerate() {
                every_256(offset, check)?;
                stack.push((child, index.raw()));
            }
        }
        let scoped = finalized_compacted_store(
            nodes,
            None,
            parents,
            order,
            &affected,
            &[],
            accumulator,
            &mut *check,
        )?;
        rebalanced_with(&allocations, scoped, check)
    }
}
