//! A scan tree the app holds by its address.
//!
//! A [`Tree`] never changes once made: operations that change a tree return
//! a new one. Any thread may read it, several at once. The app frees each
//! tree once, with [`radix_tree_free`].
//!
//! Nodes are named by their index, a `u32` that only means something in one
//! tree; [`NO_NODE`] stands for none. Single nodes are read with small direct
//! calls; everything larger goes through [`radix_tree_call`].

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Mutex, PoisonError};

use radix_charts::color::ColorToken;
use radix_charts::geometry::Size;
use radix_charts::overlay::{DiscardPileVisualizationOverlay, DiscardPileVisualizationOverlayRole as Role};
use radix_charts::source::{DiskMapTreeStore, Space};
use radix_charts::{sunburst, treemap};
use radix_core::browser::{
    AllocatedSizeFilter, FileBrowserQuery, FileNodeTableComparator, FileSearchService, ItemKindFilter,
    SizeRelation, SortField, SortOrder, TableOrder, folder_contents,
};
use radix_core::comparison::ScanComparisonService;
use radix_core::labels::KindTitles;
use radix_core::record::ScanWarning;
use radix_core::store::{FileTreeStore, StoreError};
use radix_core::volume::reconciled_store;
use radix_core::{Cancelled, NodeIndex};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::comparison::encode_comparison;
use crate::message::{ComparedScan, Comparison, Reconciliation};
use crate::tree::{Block, IdentityParts, decode, node_flags};
use crate::{Status, snapshot};

/// No such node.
pub const NO_NODE: u32 = u32::MAX;
/// 8-byte words [`radix_tree_info`] writes.
pub const INFO_WORDS: usize = 10;
/// 8-byte words [`radix_tree_node`] writes.
pub const NODE_WORDS: usize = 22;

/// A scan tree and its search index.
#[derive(Debug)]
pub struct Tree {
    store: FileTreeStore,
    search: Mutex<FileSearchService>,
}

// The app reads trees from several threads.
const _: () = {
    const fn shared<T: Send + Sync>() {}
    shared::<Tree>();
};

impl Tree {
    /// Moves `store` to the heap; the address must reach
    /// [`radix_tree_free`] once.
    #[must_use]
    pub fn into_address(store: FileTreeStore) -> u64 {
        let tree = Box::new(Self {
            store,
            search: Mutex::default(),
        });
        Box::into_raw(tree) as u64
    }

    pub(crate) const fn store(&self) -> &FileTreeStore {
        &self.store
    }
}

/// What [`radix_tree_call`] does. Requests are JSON, results as noted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Operation {
    /// [`NodeIds`]; a new tree's address.
    Remove = 1,
    /// [`NodeId`]; a new tree's address, or nothing if there is no such node.
    Scope = 2,
    /// [`Layout`]; segments.
    Treemap = 3,
    /// [`Layout`]; segments.
    Sunburst = 4,
    /// [`Search`]; `u32` node indices.
    Search = 5,
    /// No request or result; frees the search index.
    DropSearchIndex = 6,
    /// [`FolderContents`]; `u32` node indices.
    FolderContents = 7,
    /// No request; one byte if the other tree, a new scan of a folder, found
    /// the same there as this tree has, and nothing otherwise.
    HasUnchangedFolder = 8,
    /// [`Comparison`] with the other tree, that of a later scan; the block that
    /// [`crate::comparison`] describes.
    Compare = 9,
    /// [`NodeId`]; the address of a new tree with the other one in that node's
    /// place, or nothing if there is no such node.
    Replace = 10,
    /// [`Marks`]; JSON [`MarkedNodes`].
    MarkNodes = 11,
    /// [`Reconciliation`]; a new tree's address.
    ReconcileCapacity = 12,
}

impl Operation {
    fn new(value: u32) -> Option<Self> {
        [
            Self::Remove,
            Self::Scope,
            Self::Treemap,
            Self::Sunburst,
            Self::Search,
            Self::DropSearchIndex,
            Self::FolderContents,
            Self::HasUnchangedFolder,
            Self::Compare,
            Self::Replace,
            Self::MarkNodes,
            Self::ReconcileCapacity,
        ]
        .into_iter()
        .find(|operation| *operation as u32 == value)
    }
}

/// Nodes by ID.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeIds {
    pub node_ids: Vec<String>,
}

/// One node by ID.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeId {
    pub node_id: String,
}

/// A chart to lay out.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Layout {
    pub root_id: String,
    pub depth_limit: usize,
    /// Only the treemap depends on the size.
    #[serde(default)]
    pub width: f64,
    #[serde(default)]
    pub height: f64,
    /// The smallest angle or tile area of an item that is drawn on its own.
    pub minimum: Option<f64>,
    pub volume_space: Option<VolumeSpace>,
}

/// The rest of a volume, to show next to the scan of its files.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeSpace {
    pub free: SpaceNode,
    /// Space in use that no item accounts for.
    pub unlisted: Option<SpaceNode>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceNode {
    pub bytes: i64,
    pub name: String,
}

/// Items in the Discard Pile or on their way to the Trash, to mark in a chart.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Marks {
    pub rendered_node_ids: HashSet<String>,
    /// The folders whose small items the chart groups.
    pub aggregate_container_node_ids: HashSet<String>,
    pub queued_root_node_ids: HashSet<String>,
    pub moving_root_node_ids: HashSet<String>,
    pub volume_space: Option<VolumeSpace>,
}

/// Swift `DiscardPileVisualizationOverlay`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkedNodes {
    pub queued: HashSet<String>,
    pub queued_roots: HashSet<String>,
    pub containing_queued: HashSet<String>,
    pub moving: HashSet<String>,
    pub moving_roots: HashSet<String>,
    pub containing_moving: HashSet<String>,
    pub aggregate_roles: HashMap<String, &'static str>,
}

impl Marks {
    fn nodes(&self, store: &FileTreeStore) -> MarkedNodes {
        let overlay = DiscardPileVisualizationOverlay::new(
            &self.rendered_node_ids,
            &self.aggregate_container_node_ids,
            &self.queued_root_node_ids,
            &self.moving_root_node_ids,
            &chart_tree(store, self.volume_space.as_ref()),
        );
        let role = |role: &Role| match role {
            Role::QueuedRoot => "queuedRoot",
            Role::QueuedDescendant => "queuedDescendant",
            Role::ContainsQueuedItem => "containsQueuedItem",
            Role::MovingToTrashRoot => "movingToTrashRoot",
            Role::MovingToTrashDescendant => "movingToTrashDescendant",
            Role::ContainsMovingToTrashItem => "containsMovingToTrashItem",
        };
        MarkedNodes {
            aggregate_roles: overlay
                .aggregate_roles()
                .iter()
                .map(|(id, value)| (id.clone(), role(value)))
                .collect(),
            queued: overlay.queued_node_ids,
            queued_roots: overlay.queued_root_node_ids,
            containing_queued: overlay.containing_queued_node_ids,
            moving: overlay.moving_to_trash_node_ids,
            moving_roots: overlay.moving_to_trash_root_node_ids,
            containing_moving: overlay.containing_moving_to_trash_node_ids,
        }
    }
}

/// The rows of a folder, or of a list of nodes.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderContents {
    /// The folder, unless `nodes` says which rows there are.
    pub folder: Option<u32>,
    #[serde(default)]
    pub nodes: Vec<NodeIndexValue>,
    pub search: Search,
}

/// A node index in JSON.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(transparent)]
pub struct NodeIndexValue(pub u32);

/// What the file table shows, and in which order.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Search {
    pub text: String,
    pub item_kind: Option<Kind>,
    pub size_relation: Option<Relation>,
    #[serde(default)]
    pub size_bytes: i64,
    pub sort: Vec<Sort>,
    pub hidden_node_ids: HashSet<String>,
    /// The names of the kinds in the app's language, in the order of
    /// [`radix_core::labels::ItemKind`].
    pub kind_titles: [String; 6],
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    File,
    Folder,
    Package,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Relation {
    GreaterThan,
    AtLeast,
    LessThan,
    AtMost,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sort {
    pub field: Field,
    pub is_reversed: bool,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Field {
    Name,
    AllocatedSize,
    ItemKind,
    DescendantFileCount,
    LastModified,
}

/// Whether the caller wants the operation to stop.
pub type CancelledCallback = extern "C" fn(context: *mut c_void) -> bool;
/// Receives a result, or why there is none; the bytes are only valid during
/// the call.
pub type OutputCallback =
    extern "C" fn(context: *mut c_void, is_failure: bool, bytes: *const u8, length: usize);

/// Frees a tree.
///
/// # Safety
/// `tree` is null or a tree that has not been freed and that no other call
/// is using.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_tree_free(tree: *mut Tree) {
    if !tree.is_null() {
        // SAFETY: it came from `Tree::into_address` and is freed once.
        drop(unsafe { Box::from_raw(tree) });
    }
}

/// Writes the node count, the bound every index is below, the root's index,
/// the six aggregate stats in the order of the tree block, and the address of
/// the node indices (as many as nodes, `u32` each, in display preorder).
///
/// # Safety
/// `tree` is live and `words` has room for [`INFO_WORDS`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_tree_info(tree: *const Tree, words: *mut u64) {
    // SAFETY: live, as the caller promises.
    let store = unsafe { &(*tree).store };
    let stats = store.aggregate_stats();
    let order = store.indexed_node_indices();
    let info: [u64; INFO_WORDS] = [
        store.node_count() as u64,
        store.backing_node_capacity() as u64,
        u64::from(raw(store.node_index(store.root_id()))),
        stats.total_allocated_size.cast_unsigned(),
        stats.total_logical_size.cast_unsigned(),
        stats.file_count.cast_unsigned(),
        stats.directory_count.cast_unsigned(),
        stats.accessible_item_count.cast_unsigned(),
        stats.inaccessible_item_count.cast_unsigned(),
        order.as_ptr() as u64,
    ];
    // SAFETY: there is room, as the caller promises.
    unsafe { std::ptr::copy_nonoverlapping(info.as_ptr(), words, INFO_WORDS) };
}

/// Writes one node: its flags (as in [`crate::tree`]), the 13 values of
/// [`crate::tree::WIDE_COLUMNS`], then the address and length of its ID,
/// name, path and identity bytes, valid as long as the tree. Returns whether
/// the node exists.
///
/// # Safety
/// `tree` is live and `words` has room for [`NODE_WORDS`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_tree_node(tree: *const Tree, index: u32, words: *mut u64) -> bool {
    // SAFETY: live, as the caller promises.
    let store = unsafe { &(*tree).store };
    let Some(node) = store.node(NodeIndex::from_raw(index)) else {
        return false;
    };
    let identity = IdentityParts::new(node.file_identity.as_ref());
    let values: [u64; NODE_WORDS] = [
        u64::from(node_flags(node) | identity.flags),
        node.allocated_size.cast_unsigned(),
        node.unduplicated_allocated_size.cast_unsigned(),
        node.data_allocated_size.cast_unsigned(),
        node.logical_size.cast_unsigned(),
        node.descendant_file_count.cast_unsigned(),
        node.last_modified.map_or(0, |date| date.bit_pattern()),
        node.link_count,
        node.clone_identity.map_or(0, |clone| clone.device),
        node.clone_identity.map_or(0, |clone| clone.clone_id),
        identity.device,
        identity.inode,
        identity.volume_token,
        identity.birth_time,
        node.id.as_ptr() as u64,
        node.id.len() as u64,
        node.name.as_ptr() as u64,
        node.name.len() as u64,
        node.path.as_ptr() as u64,
        node.path.len() as u64,
        identity.bytes.as_ptr() as u64,
        identity.bytes.len() as u64,
    ];
    // SAFETY: there is room, as the caller promises.
    unsafe { std::ptr::copy_nonoverlapping(values.as_ptr(), words, NODE_WORDS) };
    true
}

/// The index of the node with this UTF-8 ID, or [`NO_NODE`].
///
/// # Safety
/// `tree` is live and `id` points at `length` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_tree_find(tree: *const Tree, id: *const u8, length: usize) -> u32 {
    // SAFETY: live and readable, as the caller promises.
    let (store, id) = unsafe { (&(*tree).store, bytes(id, length)) };
    raw(std::str::from_utf8(id).ok().and_then(|id| store.node_index(id)))
}

/// The node's parent, or [`NO_NODE`] for the root and unknown nodes.
///
/// # Safety
/// `tree` is live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_tree_parent(tree: *const Tree, index: u32) -> u32 {
    // SAFETY: live, as the caller promises.
    let store = unsafe { &(*tree).store };
    let index = NodeIndex::from_raw(index);
    if store.node(index).is_none() {
        return NO_NODE;
    }
    raw(store.parent_index(index))
}

/// Writes the address of the node's child indices, in display order and valid
/// as long as the tree, and returns how many there are.
///
/// # Safety
/// `tree` is live and `children` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_tree_children(
    tree: *const Tree,
    index: u32,
    children: *mut *const NodeIndex,
) -> usize {
    // SAFETY: live, as the caller promises.
    let store = unsafe { &(*tree).store };
    let index = NodeIndex::from_raw(index);
    if store.node(index).is_none() {
        return 0;
    }
    let indices = store.child_indices(index);
    // SAFETY: writable, as the caller promises.
    unsafe { *children = indices.as_ptr() };
    indices.len()
}

/// Makes a tree from the block that [`decode`] describes, for scans the app
/// makes up, as in its settings and tests. `output` gets the tree's address or
/// says why there is none.
///
/// # Safety
/// `block` points at `length` readable bytes and `output` accepts `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_tree_new(
    block: *const u8,
    length: usize,
    context: *mut c_void,
    output: OutputCallback,
) -> i32 {
    // SAFETY: readable, as the caller promises.
    let block = unsafe { bytes(block, length) };
    // A panic must not unwind into Swift.
    let tree = catch_unwind(AssertUnwindSafe(|| decode(block).map(new_tree)));
    if let Ok(Some(address)) = tree {
        output(context, false, address.as_ptr(), address.len());
        return Status::Finished as i32;
    }
    let message = "the tree is malformed";
    output(context, true, message.as_ptr(), message.len());
    Status::Failed as i32
}

/// Runs an [`Operation`] on the calling thread and returns a [`Status`]. Both
/// callbacks are only called on this thread, before the function returns; a
/// failure is text.
///
/// # Safety
/// `tree` is live for the call, `other` is too or null, `request` points at `length` readable bytes,
/// and both callbacks accept `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_tree_call(
    tree: *const Tree,
    other: *const Tree,
    operation: u32,
    request: *const u8,
    length: usize,
    context: *mut c_void,
    is_cancelled: CancelledCallback,
    output: OutputCallback,
) -> i32 {
    // SAFETY: live and readable, as the caller promises.
    let (tree, other, request) = unsafe { (&*tree, other.as_ref(), bytes(request, length)) };
    let mut check = || {
        if is_cancelled(context) {
            Err(Cancelled)
        } else {
            Ok(())
        }
    };
    // A panic must not unwind into Swift.
    let result = catch_unwind(AssertUnwindSafe(|| {
        let operation = Operation::new(operation).ok_or_else(|| Error::new("unknown operation"))?;
        tree.run(operation, other, request, &mut check)
    }));
    let message = match result {
        Ok(Ok(result)) => {
            if let Some(result) = result {
                output(context, false, result.as_ptr(), result.len());
            }
            return Status::Finished as i32;
        }
        Ok(Err(Error::Cancelled)) => return Status::Cancelled as i32,
        Ok(Err(Error::Failed(message))) => message,
        Err(_) => "the engine stopped unexpectedly".to_owned(),
    };
    output(context, true, message.as_ptr(), message.len());
    Status::Failed as i32
}

enum Error {
    Cancelled,
    Failed(String),
}

impl Error {
    fn new(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }
}

impl From<Cancelled> for Error {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl From<StoreError> for Error {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Cancelled => Self::Cancelled,
            error => Self::Failed(error.to_string()),
        }
    }
}

type Check<'a> = &'a mut dyn FnMut() -> Result<(), Cancelled>;

impl Tree {
    fn run(
        &self,
        operation: Operation,
        other: Option<&Self>,
        request: &[u8],
        check: Check<'_>,
    ) -> Result<Option<Vec<u8>>, Error> {
        check()?;
        let store = &self.store;
        let other = || {
            other
                .map(Self::store)
                .ok_or_else(|| Error::new("the other tree is missing"))
        };
        Ok(match operation {
            Operation::Remove => {
                let NodeIds { node_ids } = parse(request)?;
                Some(new_tree(store.removing_subtrees(&node_ids, check)?))
            }
            Operation::Scope => {
                let NodeId { node_id } = parse(request)?;
                store.logical_scope(&node_id, check)?.map(new_tree)
            }
            Operation::Treemap => {
                let layout: Layout = parse(request)?;
                let segments = treemap::segments(
                    &chart_tree(store, layout.volume_space.as_ref()),
                    &layout.root_id,
                    layout.depth_limit,
                    Size::new(layout.width, layout.height),
                    layout.minimum.unwrap_or(treemap::DEFAULT_MINIMUM_TILE_AREA),
                    check,
                )?;
                Some(encode_treemap(&segments))
            }
            Operation::Sunburst => {
                let layout: Layout = parse(request)?;
                let segments = sunburst::segments(
                    &chart_tree(store, layout.volume_space.as_ref()),
                    &layout.root_id,
                    layout.depth_limit,
                    layout.minimum.unwrap_or(sunburst::DEFAULT_MINIMUM_ANGLE),
                    check,
                )?;
                Some(encode_sunburst(&segments))
            }
            Operation::Search => {
                let search: Search = parse(request)?;
                let (sort_order, kind_titles) = (search.sort_order(), search.kind_titles());
                let nodes = self
                    .search
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .search(
                        store,
                        &search.query(),
                        TableOrder {
                            comparators: &sort_order,
                            kind_titles: &kind_titles,
                        },
                        &search.hidden_node_ids,
                        check,
                    )?;
                Some(encode_indices(&nodes))
            }
            Operation::FolderContents => {
                let FolderContents {
                    folder,
                    nodes,
                    search,
                } = parse(request)?;
                let (sort_order, kind_titles) = (search.sort_order(), search.kind_titles());
                let nodes: Vec<NodeIndex> = nodes
                    .into_iter()
                    .map(|NodeIndexValue(index)| NodeIndex::from_raw(index))
                    .collect();
                let rows = folder_contents(
                    store,
                    folder.map_or(nodes.as_slice(), |folder| {
                        store.child_indices(NodeIndex::from_raw(folder))
                    }),
                    &search.query(),
                    TableOrder {
                        comparators: &sort_order,
                        kind_titles: &kind_titles,
                    },
                    &search.hidden_node_ids,
                    check,
                )?;
                Some(encode_indices(&rows))
            }
            Operation::HasUnchangedFolder => store.has_unchanged_folder(other()?, check)?.then(|| vec![1]),
            Operation::DropSearchIndex => {
                *self.search.lock().unwrap_or_else(PoisonError::into_inner) = FileSearchService::new();
                None
            }
            Operation::Compare => {
                let Comparison { before, after } = parse(request)?;
                let snapshot = |scan: ComparedScan, store| {
                    let warnings = scan.warnings.into_iter().map(ScanWarning::from).collect();
                    snapshot(&scan.target.into(), store, warnings, HashMap::new())
                };
                let (before, after) = (snapshot(before, store), snapshot(after, other()?));
                let check = RefCell::new(check);
                let comparison =
                    ScanComparisonService::new().compare(&before, &after, || check.borrow_mut()())?;
                Some(encode_comparison(&comparison, store, &after.tree_store))
            }
            Operation::Replace => {
                let NodeId { node_id } = parse(request)?;
                store.replacing_node(&node_id, other()?, check)?.map(new_tree)
            }
            Operation::MarkNodes => {
                let marks: Marks = parse(request)?;
                Some(crate::json(&marks.nodes(store)))
            }
            Operation::ReconcileCapacity => {
                let Reconciliation {
                    target,
                    capacity,
                    has_active_exclusions,
                } = parse(request)?;
                Some(new_tree(reconciled_store(
                    store,
                    &target.into(),
                    Some(&capacity.into()),
                    has_active_exclusions,
                )))
            }
        })
    }
}

fn chart_tree(store: &FileTreeStore, space: Option<&VolumeSpace>) -> DiskMapTreeStore {
    let node = |space: &SpaceNode| Space {
        bytes: space.bytes,
        name: space.name.clone(),
    };
    match space {
        None => DiskMapTreeStore::new(store.clone()),
        Some(space) => DiskMapTreeStore::with_volume_space(
            store.clone(),
            node(&space.free),
            space.unlisted.as_ref().map(node),
        ),
    }
}

fn encode_indices(nodes: &[NodeIndex]) -> Vec<u8> {
    let mut block = Block::default();
    for index in nodes {
        block.u32(index.raw());
    }
    block.0
}

impl Search {
    fn query(&self) -> FileBrowserQuery {
        FileBrowserQuery {
            text: self.text.clone(),
            item_kind: self.item_kind.map(|kind| match kind {
                Kind::File => ItemKindFilter::File,
                Kind::Folder => ItemKindFilter::Folder,
                Kind::Package => ItemKindFilter::Package,
            }),
            allocated_size: self.size_relation.map(|relation| AllocatedSizeFilter {
                relation: match relation {
                    Relation::GreaterThan => SizeRelation::GreaterThan,
                    Relation::AtLeast => SizeRelation::AtLeast,
                    Relation::LessThan => SizeRelation::LessThan,
                    Relation::AtMost => SizeRelation::AtMost,
                },
                bytes: self.size_bytes,
            }),
        }
    }

    fn kind_titles(&self) -> KindTitles {
        KindTitles(self.kind_titles.clone())
    }

    fn sort_order(&self) -> Vec<FileNodeTableComparator> {
        self.sort
            .iter()
            .map(|sort| {
                let field = match sort.field {
                    Field::Name => SortField::Name,
                    Field::AllocatedSize => SortField::AllocatedSize,
                    Field::ItemKind => SortField::ItemKind,
                    Field::DescendantFileCount => SortField::DescendantFileCount,
                    Field::LastModified => SortField::LastModified,
                };
                let order = if sort.is_reversed {
                    SortOrder::Reverse
                } else {
                    SortOrder::Forward
                };
                FileNodeTableComparator::with_order(field, order)
            })
            .collect()
    }
}

fn parse<T: DeserializeOwned>(request: &[u8]) -> Result<T, Error> {
    serde_json::from_slice(request).map_err(|error| Error::new(format!("unreadable request: {error}")))
}

fn new_tree(store: FileTreeStore) -> Vec<u8> {
    Tree::into_address(store).to_le_bytes().to_vec()
}

pub(crate) fn raw(index: Option<NodeIndex>) -> u32 {
    index.map_or(NO_NODE, NodeIndex::raw)
}

/// # Safety
/// `bytes` is null or points at `length` bytes readable for `'a`.
pub(crate) unsafe fn bytes<'a>(bytes: *const u8, length: usize) -> &'a [u8] {
    if bytes.is_null() {
        &[]
    } else {
        // SAFETY: readable, as the caller promises.
        unsafe { std::slice::from_raw_parts(bytes, length) }
    }
}

const HAS_NODE: u32 = 1;
const IS_AGGREGATE: u32 = 1 << 1;
const SHOWS_HEADER: u32 = 1 << 2;

/// A count, then for each segment: ID, node ID, container ID and label;
/// flags; four coordinates (x, y, width and height, or start and end angle
/// and inner and outer radius); depth, size and grouped item count (−1 for
/// none); colour branch and local ID, branch index, sibling index and count.
struct SegmentParts<'a> {
    id: &'a str,
    node_id: Option<&'a str>,
    container_node_id: &'a str,
    label: &'a str,
    is_aggregate: bool,
    shows_header: bool,
    coordinates: [f64; 4],
    depth: usize,
    total_size: i64,
    grouped_item_count: Option<usize>,
    color: &'a ColorToken,
}

impl SegmentParts<'_> {
    fn write(&self, block: &mut Block) {
        for text in [
            self.id,
            self.node_id.unwrap_or_default(),
            self.container_node_id,
            self.label,
        ] {
            block.bytes(text.as_bytes());
        }
        let mut flags = 0;
        for (is_set, flag) in [
            (self.node_id.is_some(), HAS_NODE),
            (self.is_aggregate, IS_AGGREGATE),
            (self.shows_header, SHOWS_HEADER),
        ] {
            if is_set {
                flags |= flag;
            }
        }
        block.u32(flags);
        for coordinate in self.coordinates {
            block.u64(coordinate.to_bits());
        }
        block.u64(self.depth as u64);
        block.i64(self.total_size);
        block.i64(
            self.grouped_item_count
                .and_then(|count| i64::try_from(count).ok())
                .unwrap_or(-1),
        );
        block.bytes(self.color.branch_id.as_bytes());
        block.bytes(self.color.local_id.as_bytes());
        block.u64(self.color.branch_index as u64);
        block.u64(self.color.sibling_index as u64);
        block.u64(self.color.sibling_count as u64);
    }
}

fn encode_treemap(segments: &[treemap::TreemapSegment]) -> Vec<u8> {
    let mut block = Block::default();
    block.u64(segments.len() as u64);
    for segment in segments {
        SegmentParts {
            id: &segment.id,
            node_id: segment.node_id.as_deref(),
            container_node_id: &segment.container_node_id,
            label: &segment.label,
            is_aggregate: segment.is_aggregate,
            shows_header: segment.shows_container_header,
            coordinates: [
                segment.rect.x,
                segment.rect.y,
                segment.rect.width,
                segment.rect.height,
            ],
            depth: segment.depth,
            total_size: segment.total_size,
            grouped_item_count: segment.grouped_item_count,
            color: &segment.color_token,
        }
        .write(&mut block);
    }
    block.0
}

fn encode_sunburst(segments: &[sunburst::SunburstSegment]) -> Vec<u8> {
    let mut block = Block::default();
    block.u64(segments.len() as u64);
    for segment in segments {
        SegmentParts {
            id: &segment.id,
            node_id: segment.node_id.as_deref(),
            container_node_id: &segment.container_node_id,
            label: &segment.label,
            is_aggregate: segment.is_aggregate,
            shows_header: false,
            coordinates: [
                segment.start_angle,
                segment.end_angle,
                segment.inner_radius,
                segment.outer_radius,
            ],
            depth: segment.depth,
            total_size: segment.total_size,
            grouped_item_count: segment.grouped_item_count,
            color: &segment.color_token,
        }
        .write(&mut block);
    }
    block.0
}
