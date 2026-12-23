//! A minimal immutable scan tree.
//!
//! Children are stored in CSR form (one flat index array plus a span per
//! node), and a preorder (parent before children, children in display order)
//! is precomputed, matching the Swift `FileTreeTopologyArena`.
//!
//! This is the M0 stand-in. M1 replaces it with the full `FileTreeStore` port
//! (compact records, logical scopes, subtree replacement); code that only
//! reads a tree should depend on [`TreeView`] so it survives that change.

use std::cmp::Ordering;

use crate::record::FileNodeRecord;

/// Index of a node in a tree. Trees hold at most `u32::MAX` nodes, the same
/// limit as the Swift app and the archive format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct NodeIndex(u32);

impl NodeIndex {
    /// The index as a `usize`, for slice access.
    #[must_use]
    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }

    /// An index from its raw `u32` value.
    #[must_use]
    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    /// The raw `u32` value.
    #[must_use]
    pub const fn raw(self) -> u32 {
        self.0
    }

    fn from_len(len: usize) -> Self {
        Self(u32::try_from(len).expect("scan tree exceeds u32::MAX nodes"))
    }
}

/// Read-only access to a scan tree.
pub trait TreeView {
    /// The root node.
    fn root(&self) -> NodeIndex;
    /// The record for `index`.
    fn node(&self, index: NodeIndex) -> &FileNodeRecord;
    /// The children of `index`, in display order.
    fn children(&self, index: NodeIndex) -> &[NodeIndex];
    /// All nodes, parent before children, children in display order.
    fn preorder(&self) -> impl Iterator<Item = NodeIndex> + '_;
    /// Number of nodes.
    fn node_count(&self) -> usize;
}

/// An immutable scan tree.
#[derive(Clone, Debug)]
pub struct FileTree {
    records: Vec<FileNodeRecord>,
    child_spans: Vec<(u32, u32)>,
    child_indices: Vec<NodeIndex>,
    preorder: Vec<NodeIndex>,
    root: NodeIndex,
}

impl FileTree {
    /// A tree holding only `root`.
    #[must_use]
    pub fn single(root: FileNodeRecord) -> Self {
        TreeBuilder::new(root).build()
    }

    /// All records, in index order.
    #[must_use]
    pub fn records(&self) -> &[FileNodeRecord] {
        &self.records
    }
}

impl TreeView for FileTree {
    fn root(&self) -> NodeIndex {
        self.root
    }

    fn node(&self, index: NodeIndex) -> &FileNodeRecord {
        &self.records[index.as_usize()]
    }

    fn children(&self, index: NodeIndex) -> &[NodeIndex] {
        let (start, count) = self.child_spans[index.as_usize()];
        &self.child_indices[start as usize..(start + count) as usize]
    }

    fn preorder(&self) -> impl Iterator<Item = NodeIndex> + '_ {
        self.preorder.iter().copied()
    }

    fn node_count(&self) -> usize {
        self.records.len()
    }
}

/// Builds a [`FileTree`] incrementally. The root is index 0.
#[derive(Clone, Debug)]
pub struct TreeBuilder {
    records: Vec<FileNodeRecord>,
    children: Vec<Vec<NodeIndex>>,
}

impl TreeBuilder {
    /// Starts a tree with `root` at index 0.
    #[must_use]
    pub fn new(root: FileNodeRecord) -> Self {
        Self {
            records: vec![root],
            children: vec![Vec::new()],
        }
    }

    /// The root index.
    #[must_use]
    pub const fn root(&self) -> NodeIndex {
        NodeIndex(0)
    }

    /// Appends `record` as the last child of `parent`.
    ///
    /// # Panics
    /// If the tree would exceed `u32::MAX` nodes.
    pub fn push_child(&mut self, parent: NodeIndex, record: FileNodeRecord) -> NodeIndex {
        let index = NodeIndex::from_len(self.records.len());
        self.records.push(record);
        self.children.push(Vec::new());
        self.children[parent.as_usize()].push(index);
        index
    }

    /// The record at `index`.
    #[must_use]
    pub fn record(&self, index: NodeIndex) -> &FileNodeRecord {
        &self.records[index.as_usize()]
    }

    /// Replaces the record at `index`, for example to fill in directory
    /// totals once its children are known.
    pub fn set_record(&mut self, index: NodeIndex, record: FileNodeRecord) {
        self.records[index.as_usize()] = record;
    }

    /// The children of `index` in their current order.
    #[must_use]
    pub fn children(&self, index: NodeIndex) -> &[NodeIndex] {
        &self.children[index.as_usize()]
    }

    /// Reorders the children of `index` with a stable sort.
    pub fn sort_children_by(
        &mut self,
        index: NodeIndex,
        mut compare: impl FnMut(&FileNodeRecord, &FileNodeRecord) -> Ordering,
    ) {
        let mut children = std::mem::take(&mut self.children[index.as_usize()]);
        children.sort_by(|lhs, rhs| compare(&self.records[lhs.as_usize()], &self.records[rhs.as_usize()]));
        self.children[index.as_usize()] = children;
    }

    /// Number of nodes so far.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Always false: a builder holds at least the root.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Freezes the tree.
    #[must_use]
    pub fn build(self) -> FileTree {
        let node_count = self.records.len();
        let mut child_spans = Vec::with_capacity(node_count);
        let mut child_indices = Vec::with_capacity(node_count.saturating_sub(1));
        for children in &self.children {
            let start = NodeIndex::from_len(child_indices.len()).raw();
            let count = NodeIndex::from_len(children.len()).raw();
            child_spans.push((start, count));
            child_indices.extend_from_slice(children);
        }

        let root = NodeIndex(0);
        let mut preorder = Vec::with_capacity(node_count);
        let mut stack = vec![root];
        while let Some(index) = stack.pop() {
            preorder.push(index);
            let (start, count) = child_spans[index.as_usize()];
            stack.extend(
                child_indices[start as usize..(start + count) as usize]
                    .iter()
                    .rev(),
            );
        }

        FileTree {
            records: self.records,
            child_spans,
            child_indices,
            preorder,
            root,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::RecordSpec;

    fn named(name: &str) -> FileNodeRecord {
        FileNodeRecord::new(RecordSpec {
            id: name.into(),
            name: name.into(),
            ..RecordSpec::default()
        })
    }

    #[test]
    fn preorder_visits_parents_before_children_in_child_order() {
        let mut builder = TreeBuilder::new(named("root"));
        let a = builder.push_child(builder.root(), named("a"));
        let b = builder.push_child(builder.root(), named("b"));
        builder.push_child(a, named("a1"));
        builder.push_child(a, named("a2"));
        builder.push_child(b, named("b1"));
        let tree = builder.build();

        let order: Vec<&str> = tree
            .preorder()
            .map(|index| tree.node(index).name.as_str())
            .collect();
        assert_eq!(order, ["root", "a", "a1", "a2", "b", "b1"]);
        assert_eq!(tree.children(tree.root()).len(), 2);
        assert_eq!(tree.node_count(), 6);
    }

    #[test]
    fn sorting_children_changes_preorder() {
        let mut builder = TreeBuilder::new(named("root"));
        builder.push_child(builder.root(), named("b"));
        builder.push_child(builder.root(), named("a"));
        builder.sort_children_by(builder.root(), |lhs, rhs| lhs.name.cmp(&rhs.name));
        let tree = builder.build();

        let order: Vec<&str> = tree
            .preorder()
            .map(|index| tree.node(index).name.as_str())
            .collect();
        assert_eq!(order, ["root", "a", "b"]);
    }
}
