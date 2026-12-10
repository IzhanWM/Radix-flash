//! Port of `ScanComparisonService` (the algorithm part of Swift
//! `ScanComparisonService.swift`).
//!
//! Paths are matched by their path relative to each snapshot's root. Node
//! maps borrow keys (suffixes of node IDs) and records from the snapshots, so
//! only the final rows and change tree own copies.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::thread;
use std::time::{Duration, Instant};

use crate::cancel::Cancelled;
use crate::collation::localized_standard_compare;
use crate::math::saturating_add;
use crate::record::{CloneIdentity, FileIdentity, FileNodeRecord, ResourceEvidence};
use crate::snapshot::ScanSnapshot;
use crate::sort::sort_by;
use crate::store::FileTreeStore;
use crate::text::swift_string_cmp;

use super::model::ScanComparisonAggregateChange;
use super::model::{
    ScanComparison, ScanComparisonChangeKind, ScanComparisonProfilePhase, ScanComparisonRow,
    ScanComparisonRowTotals, ScanComparisonSummary,
};
use super::paths::{
    components, last_path_component, last_slash_offset, node_id, relative_path, slash_offsets,
};
use super::projection::ScanComparisonChangeTree;
use super::query::ScanComparisonRowComparator;

/// A shareable cancellation check (`Task.checkCancellation()`).
type Check<'c> = &'c (dyn Fn() -> Result<(), Cancelled> + Sync);
type NodeMap<'a> = HashMap<&'a str, &'a FileNodeRecord>;
type SizeMap<'a> = HashMap<&'a str, i64>;

/// Receives the duration of each comparison phase.
pub type ScanComparisonProfileReporter = Box<dyn Fn(ScanComparisonProfilePhase, Duration) + Send + Sync>;

/// Snapshots with at least this many nodes prepare their two sides on two
/// threads (Swift `async let` pairs); smaller ones run sequentially.
const PARALLEL_NODE_THRESHOLD: usize = 16_384;

/// Runs `a` and `b`, on two threads when `parallel` is set.
fn join<A: Send, B: Send>(
    parallel: bool,
    a: impl FnOnce() -> A + Send,
    b: impl FnOnce() -> B + Send,
) -> (A, B) {
    if !parallel {
        let first = a();
        return (first, b());
    }
    thread::scope(|scope| {
        let handle = scope.spawn(b);
        let first = a();
        let second = handle
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload));
        (first, second)
    })
}

#[inline]
fn poll_every_256(position: usize, check: Check<'_>) -> Result<(), Cancelled> {
    if position.is_multiple_of(256) {
        check()
    } else {
        Ok(())
    }
}

/// Swift `FileNodeRecord.isRealFile`.
const fn is_real_file(node: &FileNodeRecord) -> bool {
    !node.is_directory && !node.is_symbolic_link && !node.is_synthetic
}

fn min_path<'a>(paths: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    paths.into_iter().min_by(|lhs, rhs| swift_string_cmp(lhs, rhs))
}

/// Compares two snapshots (Swift `ScanComparisonService`).
#[derive(Default)]
pub struct ScanComparisonService {
    profile_reporter: Option<ScanComparisonProfileReporter>,
}

impl fmt::Debug for ScanComparisonService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScanComparisonService")
            .field("profile_reporter", &self.profile_reporter.is_some())
            .finish()
    }
}

struct PathPartition<'a> {
    added: HashSet<&'a str>,
    removed: HashSet<&'a str>,
    shared: Vec<&'a str>,
}

#[derive(Default)]
struct AllocatedSizes<'a> {
    before: SizeMap<'a>,
    after: SizeMap<'a>,
}

struct ResizedNode<'a> {
    relative_path: &'a str,
    before: &'a FileNodeRecord,
    after: &'a FileNodeRecord,
}

#[derive(Default)]
struct SameRootTreeScan<'a> {
    missing_paths: HashSet<&'a str>,
    missing_nodes: NodeMap<'a>,
    resized_nodes: Vec<ResizedNode<'a>>,
}

struct ComparisonInputs<'a> {
    before_nodes: NodeMap<'a>,
    after_nodes: NodeMap<'a>,
    path_partition: PathPartition<'a>,
    allocated_sizes: AllocatedSizes<'a>,
}

impl ScanComparisonService {
    /// A service without profiling.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A service that reports each phase's duration to `reporter`.
    #[must_use]
    pub fn with_profile_reporter(
        reporter: impl Fn(ScanComparisonProfilePhase, Duration) + Send + Sync + 'static,
    ) -> Self {
        Self {
            profile_reporter: Some(Box::new(reporter)),
        }
    }

    fn profile_start(&self) -> Option<Instant> {
        self.profile_reporter.as_ref().map(|_| Instant::now())
    }

    fn finish_profile(&self, phase: ScanComparisonProfilePhase, started_at: Option<Instant>) {
        if let (Some(reporter), Some(started_at)) = (&self.profile_reporter, started_at) {
            reporter(phase, started_at.elapsed());
        }
    }

    /// Compares `before` with `after`. Snapshots with the same root ID are
    /// compared by walking both trees; others by relative path.
    ///
    /// `check` may be called from two threads at once for large snapshots.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn compare(
        &self,
        before: &ScanSnapshot,
        after: &ScanSnapshot,
        check: impl Fn() -> Result<(), Cancelled> + Sync,
    ) -> Result<ScanComparison, Cancelled> {
        let check: Check<'_> = &check;
        if before.tree_store.root_id() == after.tree_store.root_id() {
            self.compare_same_root(before, after, check)
        } else {
            self.compare_by_relative_path(before, after, check)
        }
    }

    fn compare_by_relative_path(
        &self,
        before: &ScanSnapshot,
        after: &ScanSnapshot,
        check: Check<'_>,
    ) -> Result<ScanComparison, Cancelled> {
        let preparation_started_at = self.profile_start();
        check()?;
        let parallel = is_parallel(before, after);
        let (before_nodes, after_nodes) = join(
            parallel,
            || indexed_nodes(before, check),
            || indexed_nodes(after, check),
        );
        let (before_nodes, after_nodes) = (before_nodes?, after_nodes?);
        check()?;
        let (allocated_sizes, path_partition) = join(
            parallel,
            || normalized_allocated_sizes_of_nodes(&before_nodes, &after_nodes, parallel),
            || partition_paths(&before_nodes, &after_nodes),
        );
        self.finish_profile(ScanComparisonProfilePhase::PrepareInputs, preparation_started_at);
        self.make_comparison(
            before,
            after,
            ComparisonInputs {
                before_nodes,
                after_nodes,
                path_partition,
                allocated_sizes,
            },
            check,
        )
    }

    fn compare_same_root(
        &self,
        before: &ScanSnapshot,
        after: &ScanSnapshot,
        check: Check<'_>,
    ) -> Result<ScanComparison, Cancelled> {
        let preparation_started_at = self.profile_start();
        check()?;
        let root_id = before.tree_store.root_id();
        let parallel = is_parallel(before, after);
        let (allocated_sizes, (before_scan, after_scan)) = join(
            parallel,
            || normalized_allocated_sizes(before, after, parallel, check),
            || {
                join(
                    parallel,
                    || scan_same_root_tree(&before.tree_store, &after.tree_store, root_id, true, check),
                    || scan_same_root_tree(&after.tree_store, &before.tree_store, root_id, false, check),
                )
            },
        );
        let (before_scan, after_scan) = (before_scan?, after_scan?);
        let allocated_sizes = allocated_sizes?;
        self.finish_profile(ScanComparisonProfilePhase::PrepareInputs, preparation_started_at);
        let mut before_nodes = before_scan.missing_nodes;
        let mut after_nodes = after_scan.missing_nodes;
        let mut shared_paths: Vec<&str> = Vec::new();

        let shared_inspection_started_at = self.profile_start();
        let normalized_paths: HashSet<&str> = allocated_sizes
            .before
            .keys()
            .chain(allocated_sizes.after.keys())
            .copied()
            .collect();
        for (position, resized_node) in before_scan.resized_nodes.iter().enumerate() {
            poll_every_256(position, check)?;
            if normalized_paths.contains(resized_node.relative_path) {
                continue;
            }
            shared_paths.push(resized_node.relative_path);
            before_nodes.insert(resized_node.relative_path, resized_node.before);
            after_nodes.insert(resized_node.relative_path, resized_node.after);
        }
        for (position, &relative) in normalized_paths.iter().enumerate() {
            poll_every_256(position, check)?;
            let id = node_id(relative, root_id);
            let (Some(before_node), Some(after_node)) = (
                file_node(&id, &before.tree_store),
                file_node(&id, &after.tree_store),
            ) else {
                continue;
            };
            let before_size = allocated_sizes
                .before
                .get(relative)
                .copied()
                .unwrap_or(before_node.allocated_size);
            let after_size = allocated_sizes
                .after
                .get(relative)
                .copied()
                .unwrap_or(after_node.allocated_size);
            if before_size == after_size {
                continue;
            }
            shared_paths.push(relative);
            before_nodes.insert(relative, before_node);
            after_nodes.insert(relative, after_node);
        }
        self.finish_profile(
            ScanComparisonProfilePhase::InspectSharedNodes,
            shared_inspection_started_at,
        );

        let ancestor_hydration_started_at = self.profile_start();
        let ancestor_paths = changed_path_ancestors(
            after_scan
                .missing_paths
                .iter()
                .chain(&before_scan.missing_paths)
                .chain(&shared_paths)
                .copied(),
        );
        let path_partition = PathPartition {
            added: after_scan.missing_paths,
            removed: before_scan.missing_paths,
            shared: shared_paths,
        };
        add_nodes(&ancestor_paths, &before.tree_store, root_id, &mut before_nodes);
        add_nodes(&ancestor_paths, &after.tree_store, root_id, &mut after_nodes);
        self.finish_profile(
            ScanComparisonProfilePhase::HydrateAncestors,
            ancestor_hydration_started_at,
        );

        self.make_comparison(
            before,
            after,
            ComparisonInputs {
                before_nodes,
                after_nodes,
                path_partition,
                allocated_sizes,
            },
            check,
        )
    }

    #[allow(clippy::too_many_lines)]
    fn make_comparison<'a>(
        &self,
        before: &'a ScanSnapshot,
        after: &'a ScanSnapshot,
        inputs: ComparisonInputs<'a>,
        check: Check<'_>,
    ) -> Result<ScanComparison, Cancelled> {
        let ComparisonInputs {
            before_nodes,
            after_nodes,
            path_partition,
            allocated_sizes,
        } = inputs;
        let path_classification_started_at = self.profile_start();
        let added_paths = &path_partition.added;
        let removed_paths = &path_partition.removed;
        let materialization_boundary_paths = materialization_boundary_paths(
            added_paths,
            removed_paths,
            &before_nodes,
            &after_nodes,
            &before.tree_store,
            &after.tree_store,
        );
        let visible_added_paths = visible_top_level_paths(
            added_paths,
            &materialization_boundary_paths,
            &after_nodes,
            &after.tree_store,
        );
        let visible_removed_paths = visible_top_level_paths(
            removed_paths,
            &materialization_boundary_paths,
            &before_nodes,
            &before.tree_store,
        );
        let mut warning_boundaries = warning_boundary_paths(before);
        warning_boundaries.extend(warning_boundary_paths(after));
        let warning_boundary_index = RelativePathPrefixTree::new(&warning_boundaries);
        // A warning represents unknown coverage, never proof that a path was created or
        // deleted. Suppress a collapsed ancestor row too when it contains a warning boundary.
        let covered_added_paths: HashSet<&str> = visible_added_paths
            .into_iter()
            .filter(|relative| !warning_boundary_index.overlaps(relative))
            .collect();
        let covered_removed_paths: HashSet<&str> = visible_removed_paths
            .into_iter()
            .filter(|relative| !warning_boundary_index.overlaps(relative))
            .collect();
        let moved_path_pairs = moved_path_pairs(
            &before_nodes,
            &after_nodes,
            &covered_removed_paths,
            &covered_added_paths,
            before.root().file_identity.as_ref(),
            after.root().file_identity.as_ref(),
            check,
        )?;
        let moved_removed_paths: HashSet<&str> = moved_path_pairs.iter().map(|pair| pair.before).collect();
        let moved_added_paths: HashSet<&str> = moved_path_pairs.iter().map(|pair| pair.after).collect();
        self.finish_profile(
            ScanComparisonProfilePhase::ClassifyPaths,
            path_classification_started_at,
        );

        let row_building_started_at = self.profile_start();
        let cloned = |nodes: &NodeMap<'a>, relative: &str| nodes.get(relative).map(|node| (*node).clone());
        let mut rows: Vec<ScanComparisonRow> =
            Vec::with_capacity(covered_added_paths.len() + covered_removed_paths.len());

        for pair in &moved_path_pairs {
            check()?;
            rows.push(ScanComparisonRow::with_details(
                pair.after,
                ScanComparisonChangeKind::Moved,
                cloned(&before_nodes, pair.before),
                cloned(&after_nodes, pair.after),
                allocated_sizes.before.get(pair.before).copied(),
                allocated_sizes.after.get(pair.after).copied(),
                Some(pair.before.to_owned()),
            ));
        }

        for &relative in covered_added_paths.difference(&moved_added_paths) {
            check()?;
            rows.push(ScanComparisonRow::with_details(
                relative,
                ScanComparisonChangeKind::Added,
                None,
                cloned(&after_nodes, relative),
                None,
                allocated_sizes.after.get(relative).copied(),
                None,
            ));
        }

        for &relative in covered_removed_paths.difference(&moved_removed_paths) {
            check()?;
            rows.push(ScanComparisonRow::with_details(
                relative,
                ScanComparisonChangeKind::Removed,
                cloned(&before_nodes, relative),
                None,
                allocated_sizes.before.get(relative).copied(),
                None,
                None,
            ));
        }

        for &relative in &path_partition.shared {
            check()?;
            let (Some(&before_node), Some(&after_node)) =
                (before_nodes.get(relative), after_nodes.get(relative))
            else {
                continue;
            };
            let before_allocated_size = allocated_sizes
                .before
                .get(relative)
                .copied()
                .unwrap_or(before_node.allocated_size);
            let after_allocated_size = allocated_sizes
                .after
                .get(relative)
                .copied()
                .unwrap_or(after_node.allocated_size);
            let delta = after_allocated_size - before_allocated_size;
            if delta == 0 || warning_boundary_index.overlaps(relative) {
                continue;
            }
            // A normal materialized directory's aggregate is already represented by descendant
            // additions, removals, and size changes. This includes a directory that was empty
            // in one snapshot and gained or lost indexed children in the other; emitting its
            // aggregate too would double-count those child rows. Opaque leaf directories remain
            // direct evidence because their descendants were not indexed.
            let before_has_indexed_children = before.tree_store.contains_children(Some(&before_node.id));
            let after_has_indexed_children = after.tree_store.contains_children(Some(&after_node.id));
            let before_is_opaque = is_opaque_directory(before_node, before_has_indexed_children);
            let after_is_opaque = is_opaque_directory(after_node, after_has_indexed_children);
            let is_redundant_directory = before_node.is_directory
                && after_node.is_directory
                && !before_is_opaque
                && !after_is_opaque
                && (before_has_indexed_children || after_has_indexed_children);
            if is_redundant_directory {
                continue;
            }
            rows.push(ScanComparisonRow::with_details(
                relative,
                if delta > 0 {
                    ScanComparisonChangeKind::Grew
                } else {
                    ScanComparisonChangeKind::Shrank
                },
                Some(before_node.clone()),
                Some(after_node.clone()),
                Some(before_allocated_size),
                Some(after_allocated_size),
                None,
            ));
        }
        self.finish_profile(ScanComparisonProfilePhase::BuildRows, row_building_started_at);

        check()?;
        let row_sorting_started_at = self.profile_start();
        let sorted_rows = ScanComparisonRowComparator::sorted(
            rows,
            &ScanComparisonRowComparator::DEFAULT_SORT_ORDER,
            check,
        )?;
        self.finish_profile(ScanComparisonProfilePhase::SortRows, row_sorting_started_at);

        let change_tree_started_at = self.profile_start();
        let (change_tree, totals) = change_tree(&sorted_rows, &before_nodes, &after_nodes, check)?;
        self.finish_profile(
            ScanComparisonProfilePhase::BuildChangeTree,
            change_tree_started_at,
        );

        let finalization_started_at = self.profile_start();
        let summary = ScanComparisonSummary::new(before, after, totals);
        let comparison = ScanComparison::new(before, after, sorted_rows, summary, change_tree);
        self.finish_profile(ScanComparisonProfilePhase::Finalize, finalization_started_at);
        Ok(comparison)
    }
}

fn is_parallel(before: &ScanSnapshot, after: &ScanSnapshot) -> bool {
    before.tree_store.node_count().max(after.tree_store.node_count()) >= PARALLEL_NODE_THRESHOLD
}

/// Partitions paths without first materializing complete key sets for both
/// snapshots. The after-path set becomes the final added set as matches are
/// removed, while only removed paths need a second set.
fn partition_paths<'a>(before_nodes: &NodeMap<'a>, after_nodes: &NodeMap<'a>) -> PathPartition<'a> {
    let mut added: HashSet<&'a str> = after_nodes.keys().copied().collect();
    let mut removed = HashSet::with_capacity(before_nodes.len().saturating_sub(after_nodes.len()));
    let mut shared = Vec::with_capacity(before_nodes.len().min(after_nodes.len()));
    for &relative in before_nodes.keys() {
        if added.remove(relative) {
            shared.push(relative);
        } else {
            removed.insert(relative);
        }
    }
    PathPartition {
        added,
        removed,
        shared,
    }
}

fn scan_same_root_tree<'a>(
    tree_store: &'a FileTreeStore,
    other_store: &'a FileTreeStore,
    root_id: &str,
    collects_resized_nodes: bool,
    check: Check<'_>,
) -> Result<SameRootTreeScan<'a>, Cancelled> {
    let mut scan = SameRootTreeScan::default();
    for (position, &node_index) in tree_store.indexed_node_indices().iter().enumerate() {
        poll_every_256(position, check)?;
        let Some(node) = tree_store.node(node_index) else {
            continue;
        };
        if node.id == root_id || node.is_synthetic {
            continue;
        }
        let other_node = file_node(&node.id, other_store);
        if let Some(other_node) = other_node
            && (!collects_resized_nodes || other_node.allocated_size == node.allocated_size)
        {
            continue;
        }
        let Some(relative) = relative_path(&node.id, root_id) else {
            continue;
        };
        if let Some(other_node) = other_node {
            scan.resized_nodes.push(ResizedNode {
                relative_path: relative,
                before: node,
                after: other_node,
            });
        } else {
            scan.missing_paths.insert(relative);
            scan.missing_nodes.insert(relative, node);
        }
    }
    Ok(scan)
}

fn add_nodes<'a>(
    relative_paths: &HashSet<&'a str>,
    tree_store: &'a FileTreeStore,
    root_id: &str,
    nodes: &mut NodeMap<'a>,
) {
    for &relative in relative_paths {
        if nodes.contains_key(relative) {
            continue;
        }
        if let Some(node) = file_node(&node_id(relative, root_id), tree_store) {
            nodes.insert(relative, node);
        }
    }
}

fn file_node<'a>(id: &str, tree_store: &'a FileTreeStore) -> Option<&'a FileNodeRecord> {
    tree_store.node_by_id(id).filter(|node| !node.is_synthetic)
}

fn indexed_nodes<'a>(snapshot: &'a ScanSnapshot, check: Check<'_>) -> Result<NodeMap<'a>, Cancelled> {
    let store = &snapshot.tree_store;
    let root_id = store.root_id();
    let mut nodes_by_relative_path = HashMap::with_capacity(store.node_count().saturating_sub(1));
    for &node_index in store.indexed_node_indices() {
        check()?;
        let Some(node) = store.node(node_index) else {
            continue;
        };
        if node.id == root_id || node.is_synthetic {
            continue;
        }
        let Some(relative) = relative_path(&node.id, root_id) else {
            continue;
        };
        nodes_by_relative_path.insert(relative, node);
    }
    Ok(nodes_by_relative_path)
}

fn visible_top_level_paths<'a>(
    paths: &HashSet<&'a str>,
    boundary_paths: &HashSet<&'a str>,
    nodes: &NodeMap<'a>,
    tree_store: &FileTreeStore,
) -> HashSet<&'a str> {
    let ancestors = tree_store.prepared_node_set(
        paths
            .iter()
            .chain(boundary_paths)
            .filter_map(|relative| nodes.get(relative))
            .map(|node| node.id.as_str()),
    );
    paths
        .iter()
        .copied()
        .filter(|relative| {
            let Some(node) = nodes.get(relative) else {
                return false;
            };
            tree_store.node_index(&node.id).is_some() && !tree_store.has_ancestor(&ancestors, &node.id)
        })
        .collect()
}

// MARK: - Moves

#[derive(Clone, Copy, Debug)]
struct MovedPathPair<'a> {
    before: &'a str,
    after: &'a str,
}

/// Swift `FileIdentity.DarwinIdentity`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DarwinIdentity {
    file_id: u64,
    volume_token: u64,
}

fn decode_darwin_identity(data: &[u8]) -> Option<DarwinIdentity> {
    let (file_id, volume_token) = data.split_at_checked(8)?;
    Some(DarwinIdentity {
        file_id: u64::from_le_bytes(file_id.try_into().ok()?),
        volume_token: u64::from_le_bytes(volume_token.try_into().ok()?),
    })
}

/// Swift `FileIdentity.darwinIdentity`: the archived 16-byte resource
/// identifier (file ID and volume token), or a native identity's preserved token.
fn darwin_identity(identity: &FileIdentity) -> Option<DarwinIdentity> {
    match identity {
        FileIdentity::FileSystem {
            inode,
            resource_evidence: Some(ResourceEvidence::VolumeToken(token)),
            ..
        } => Some(DarwinIdentity {
            file_id: *inode,
            volume_token: *token,
        }),
        FileIdentity::FileSystem {
            inode,
            resource_evidence: Some(ResourceEvidence::Identifier(data)),
            ..
        } => decode_darwin_identity(data).filter(|identity| identity.file_id == *inode),
        FileIdentity::FileSystem { .. } => None,
        FileIdentity::ResourceIdentifier { data, .. } => decode_darwin_identity(data),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ComparableMoveIdentity<'a> {
    Exact(&'a FileIdentity),
    Darwin(DarwinIdentity),
}

struct MoveCandidateOccurrence<'a> {
    first_relative_path: &'a str,
    count: usize,
}

#[derive(Default)]
struct MoveIdentityContext<'a> {
    volume_tokens: HashMap<u64, u64>,
    ambiguous_devices: HashSet<u64>,
    native_identities: HashSet<&'a FileIdentity>,
}

impl MoveIdentityContext<'_> {
    fn include_volume_identity(&mut self, identity: Option<&FileIdentity>) {
        let Some(identity) = identity else { return };
        let (Some(device), Some(token)) = (
            identity.file_system_device_id(),
            darwin_identity(identity).map(|darwin| darwin.volume_token),
        ) else {
            return;
        };
        if self.ambiguous_devices.contains(&device) {
            return;
        }
        match self.volume_tokens.get(&device) {
            Some(&previous) if previous != token => {
                self.volume_tokens.remove(&device);
                self.ambiguous_devices.insert(device);
            }
            _ => {
                self.volume_tokens.insert(device, token);
            }
        }
    }
}

/// Matches only a one-to-one regular-file identity that is visible as both a
/// removal and an addition. Hard links, directories, aliases, and synthetic
/// nodes are intentionally excluded because a path-level move inference
/// would be ambiguous for them.
fn moved_path_pairs<'a>(
    before_nodes: &NodeMap<'a>,
    after_nodes: &NodeMap<'a>,
    removed_paths: &HashSet<&'a str>,
    added_paths: &HashSet<&'a str>,
    before_root_identity: Option<&FileIdentity>,
    after_root_identity: Option<&FileIdentity>,
    check: Check<'_>,
) -> Result<Vec<MovedPathPair<'a>>, Cancelled> {
    if removed_paths.is_empty() || added_paths.is_empty() {
        return Ok(Vec::new());
    }
    // Device numbers are local to a scan. Inspect the same candidate paths and
    // ancestors in both comparison strategies, without traversing unrelated nodes.
    let mut identity_paths: HashSet<&'a str> = removed_paths.union(added_paths).copied().collect();
    identity_paths.extend(changed_path_ancestors(
        added_paths.iter().chain(removed_paths).copied(),
    ));
    let before_context = move_identity_context(
        before_nodes,
        &identity_paths,
        removed_paths,
        before_root_identity,
        check,
    )?;
    let after_context = move_identity_context(
        after_nodes,
        &identity_paths,
        added_paths,
        after_root_identity,
        check,
    )?;
    let removed_candidates = move_candidate_occurrences(
        before_nodes,
        removed_paths,
        &before_context,
        &after_context,
        check,
    )?;
    let added_candidates =
        move_candidate_occurrences(after_nodes, added_paths, &after_context, &before_context, check)?;

    let mut pairs = Vec::new();
    for (identity, removed_occurrence) in &removed_candidates {
        check()?;
        if removed_occurrence.count != 1 {
            continue;
        }
        let Some(added_occurrence) = added_candidates.get(identity) else {
            continue;
        };
        if added_occurrence.count != 1 {
            continue;
        }
        pairs.push(MovedPathPair {
            before: removed_occurrence.first_relative_path,
            after: added_occurrence.first_relative_path,
        });
    }
    sort_by(&mut pairs, check, |lhs, rhs| {
        if localized_standard_compare(lhs.after, rhs.after) == Ordering::Less {
            Ordering::Less
        } else {
            Ordering::Greater
        }
    })?;
    Ok(pairs)
}

fn move_identity_context<'a>(
    nodes: &NodeMap<'a>,
    paths: &HashSet<&'a str>,
    candidate_paths: &HashSet<&'a str>,
    root_identity: Option<&FileIdentity>,
    check: Check<'_>,
) -> Result<MoveIdentityContext<'a>, Cancelled> {
    let mut context = MoveIdentityContext::default();
    context.include_volume_identity(root_identity);
    for path in paths {
        check()?;
        let Some(&node) = nodes.get(path) else {
            continue;
        };
        let Some(identity) = node.file_identity.as_ref() else {
            continue;
        };
        context.include_volume_identity(Some(identity));
        if candidate_paths.contains(path)
            && identity.is_file_system_identity()
            && movable_file_identity(node).is_some()
        {
            context.native_identities.insert(identity);
        }
    }
    Ok(context)
}

fn move_candidate_occurrences<'a>(
    nodes: &NodeMap<'a>,
    paths: &HashSet<&'a str>,
    context: &MoveIdentityContext<'a>,
    other_context: &MoveIdentityContext<'a>,
    check: Check<'_>,
) -> Result<HashMap<ComparableMoveIdentity<'a>, MoveCandidateOccurrence<'a>>, Cancelled> {
    let mut occurrences: HashMap<ComparableMoveIdentity<'a>, MoveCandidateOccurrence<'a>> =
        HashMap::with_capacity(paths.len());
    for &relative in paths {
        check()?;
        let Some(&node) = nodes.get(relative) else {
            continue;
        };
        let Some(identity) = move_identity(node, context, other_context) else {
            continue;
        };
        occurrences
            .entry(identity)
            .and_modify(|occurrence| occurrence.count += 1)
            .or_insert(MoveCandidateOccurrence {
                first_relative_path: relative,
                count: 1,
            });
    }
    Ok(occurrences)
}

fn move_identity<'a>(
    node: &'a FileNodeRecord,
    context: &MoveIdentityContext<'a>,
    other_context: &MoveIdentityContext<'a>,
) -> Option<ComparableMoveIdentity<'a>> {
    let identity = movable_file_identity(node)?;
    if let Some(darwin) = darwin_identity(identity) {
        return Some(ComparableMoveIdentity::Darwin(darwin));
    }
    // Bulk records borrow a preserved token only for their own device;
    // an APFS startup scan may span multiple volumes.
    if let FileIdentity::FileSystem { device, inode, .. } = identity {
        if context.ambiguous_devices.contains(device) {
            return None;
        }
        if let Some(&volume_token) = context.volume_tokens.get(device) {
            return Some(ComparableMoveIdentity::Darwin(DarwinIdentity {
                file_id: *inode,
                volume_token,
            }));
        }
        // Older native archives have no volume token. Preserve their existing
        // device/inode match only when the other scan has that native identity;
        // a device number alone cannot bridge them to a legacy resource ID.
        if other_context.native_identities.contains(identity)
            && !other_context.ambiguous_devices.contains(device)
            && let Some(&volume_token) = other_context.volume_tokens.get(device)
        {
            return Some(ComparableMoveIdentity::Darwin(DarwinIdentity {
                file_id: *inode,
                volume_token,
            }));
        }
    }
    Some(ComparableMoveIdentity::Exact(identity))
}

fn movable_file_identity(node: &FileNodeRecord) -> Option<&FileIdentity> {
    if !is_real_file(node) || node.link_count != 1 {
        return None;
    }
    node.file_identity.as_ref()
}

// MARK: - Change tree

struct AggregateAccumulator {
    parent_index: usize,
    direct_change_kind: Option<ScanComparisonChangeKind>,
    increased_allocated_size: i64,
    reclaimed_allocated_size: i64,
    added_count: usize,
    removed_count: usize,
    grew_count: usize,
    shrank_count: usize,
    moved_count: usize,
    increased_allocated_size_by_kind: HashMap<ScanComparisonChangeKind, i64>,
    reclaimed_allocated_size_by_kind: HashMap<ScanComparisonChangeKind, i64>,
}

impl AggregateAccumulator {
    fn new(parent_index: usize) -> Self {
        Self {
            parent_index,
            direct_change_kind: None,
            increased_allocated_size: 0,
            reclaimed_allocated_size: 0,
            added_count: 0,
            removed_count: 0,
            grew_count: 0,
            shrank_count: 0,
            moved_count: 0,
            increased_allocated_size_by_kind: HashMap::new(),
            reclaimed_allocated_size_by_kind: HashMap::new(),
        }
    }

    fn include(&mut self, row: &ScanComparisonRow, is_direct: bool) {
        if is_direct {
            self.direct_change_kind = Some(row.kind);
        }
        let delta = row.allocated_delta();
        if delta > 0 {
            self.increased_allocated_size = saturating_add(self.increased_allocated_size, delta);
            let by_kind = self.increased_allocated_size_by_kind.entry(row.kind).or_insert(0);
            *by_kind = saturating_add(*by_kind, delta);
        } else if delta < 0 {
            self.reclaimed_allocated_size = saturating_add(self.reclaimed_allocated_size, -delta);
            let by_kind = self.reclaimed_allocated_size_by_kind.entry(row.kind).or_insert(0);
            *by_kind = saturating_add(*by_kind, -delta);
        }
        match row.kind {
            ScanComparisonChangeKind::Added => self.added_count += 1,
            ScanComparisonChangeKind::Removed => self.removed_count += 1,
            ScanComparisonChangeKind::Grew => self.grew_count += 1,
            ScanComparisonChangeKind::Shrank => self.shrank_count += 1,
            ScanComparisonChangeKind::Moved => self.moved_count += 1,
        }
    }

    fn gross(&self) -> i64 {
        saturating_add(self.increased_allocated_size, self.reclaimed_allocated_size)
    }

    const fn totals(&self) -> ScanComparisonRowTotals {
        ScanComparisonRowTotals {
            added_count: self.added_count,
            removed_count: self.removed_count,
            grew_count: self.grew_count,
            shrank_count: self.shrank_count,
            moved_count: self.moved_count,
            gross_increased_allocated_size: self.increased_allocated_size,
            gross_reclaimed_allocated_size: self.reclaimed_allocated_size,
        }
    }
}

struct InternedPath<'r> {
    path: String,
    children: HashMap<&'r str, usize>,
}

/// Interns path components into a trie; index 0 is the (empty) root.
struct RelativePathInterner<'r> {
    nodes: Vec<InternedPath<'r>>,
}

impl<'r> RelativePathInterner<'r> {
    fn new() -> Self {
        Self {
            nodes: vec![InternedPath {
                path: String::new(),
                children: HashMap::new(),
            }],
        }
    }

    fn path(&self, index: usize) -> &str {
        &self.nodes[index].path
    }

    fn child_indices(&self, index: usize) -> Vec<usize> {
        self.nodes[index].children.values().copied().collect()
    }

    fn intern(&mut self, component: &'r str, parent_index: usize) -> usize {
        if let Some(&index) = self.nodes[parent_index].children.get(component) {
            return index;
        }
        let parent_path = &self.nodes[parent_index].path;
        let path = if parent_path.is_empty() {
            component.to_owned()
        } else {
            format!("{parent_path}/{component}")
        };
        let index = self.nodes.len();
        self.nodes.push(InternedPath {
            path,
            children: HashMap::new(),
        });
        self.nodes[parent_index].children.insert(component, index);
        index
    }
}

/// Builds inclusive path rollups from the final evidence partition. Using the
/// finalized rows is essential: raw directory sizes would double-count
/// materialized descendants and bypass warning-boundary and hard-link
/// normalization.
fn change_tree(
    rows: &[ScanComparisonRow],
    before_nodes: &NodeMap<'_>,
    after_nodes: &NodeMap<'_>,
    check: Check<'_>,
) -> Result<(ScanComparisonChangeTree, ScanComparisonRowTotals), Cancelled> {
    if rows.is_empty() {
        return Ok((
            ScanComparisonChangeTree::empty(),
            AggregateAccumulator::new(0).totals(),
        ));
    }
    let mut interner = RelativePathInterner::new();
    let mut accumulators = vec![AggregateAccumulator::new(0)];
    accumulators.reserve(rows.len());

    for row in rows {
        check()?;
        accumulators[0].include(row, false);
        let parts: Vec<&str> = components(&row.relative_path).collect();
        let mut parent_index = 0;
        for (index, component) in parts.iter().enumerate() {
            let path_index = interner.intern(component, parent_index);
            if path_index == accumulators.len() {
                accumulators.push(AggregateAccumulator::new(parent_index));
            }
            accumulators[path_index].include(row, index == parts.len() - 1);
            parent_index = path_index;
        }
    }

    let node_order = |lhs: &usize, rhs: &usize| -> Ordering {
        let (lhs_gross, rhs_gross) = (accumulators[*lhs].gross(), accumulators[*rhs].gross());
        let ranks_before = if lhs_gross == rhs_gross {
            localized_standard_compare(interner.path(*lhs), interner.path(*rhs)) == Ordering::Less
        } else {
            lhs_gross > rhs_gross
        };
        if ranks_before {
            Ordering::Less
        } else {
            Ordering::Greater
        }
    };
    let sorted_paths = |indices: Vec<usize>| -> Result<Vec<String>, Cancelled> {
        let mut indices = indices;
        sort_by(&mut indices, check, node_order)?;
        let mut paths = Vec::with_capacity(indices.len());
        for index in indices {
            check()?;
            paths.push(interner.path(index).to_owned());
        }
        Ok(paths)
    };

    let mut nodes_by_path: HashMap<String, ScanComparisonAggregateChange> =
        HashMap::with_capacity(accumulators.len() - 1);
    // Every interned path has the accumulator at its own index.
    for (node_index, accumulator) in accumulators.iter().enumerate().skip(1) {
        check()?;
        let path = interner.path(node_index);
        let before_node = before_nodes.get(path).map(|node| (*node).clone());
        let after_node = after_nodes.get(path).map(|node| (*node).clone());
        let name = after_node
            .as_ref()
            .or(before_node.as_ref())
            .map_or_else(|| last_path_component(path), |node| node.name.clone());
        let child_paths = sorted_paths(interner.child_indices(node_index))?;
        let parent_path =
            (accumulator.parent_index != 0).then(|| interner.path(accumulator.parent_index).to_owned());
        nodes_by_path.insert(
            path.to_owned(),
            ScanComparisonAggregateChange {
                id: path.to_owned(),
                relative_path: path.to_owned(),
                name,
                parent_path,
                child_paths,
                direct_change_kind: accumulator.direct_change_kind,
                before_node,
                after_node,
                increased_allocated_size: accumulator.increased_allocated_size,
                reclaimed_allocated_size: accumulator.reclaimed_allocated_size,
                added_count: accumulator.added_count,
                removed_count: accumulator.removed_count,
                grew_count: accumulator.grew_count,
                shrank_count: accumulator.shrank_count,
                moved_count: accumulator.moved_count,
                increased_allocated_size_by_kind: accumulator.increased_allocated_size_by_kind.clone(),
                reclaimed_allocated_size_by_kind: accumulator.reclaimed_allocated_size_by_kind.clone(),
            },
        );
    }

    let root_paths = sorted_paths(interner.child_indices(0))?;
    Ok((
        ScanComparisonChangeTree {
            root_paths,
            nodes_by_path,
        },
        accumulators[0].totals(),
    ))
}

// MARK: - Warning and materialization boundaries

fn warning_boundary_paths(snapshot: &ScanSnapshot) -> HashSet<&str> {
    let root_id = snapshot.tree_store.root_id();
    snapshot
        .scan_warnings
        .iter()
        .filter(|warning| warning.affects_coverage)
        .filter_map(|warning| relative_warning_path(&warning.path, root_id))
        .collect()
}

fn relative_warning_path<'a>(warning_path: &'a str, root_id: &str) -> Option<&'a str> {
    if warning_path == root_id {
        // An empty relative path represents a warning at the scan root and therefore affects
        // every addition/removal in the snapshot.
        return Some("");
    }
    relative_path(warning_path, root_id)
}

#[derive(Default)]
struct PrefixNode<'a> {
    is_terminal: bool,
    children: HashMap<&'a str, usize>,
}

struct RelativePathPrefixTree<'a> {
    nodes: Vec<PrefixNode<'a>>,
}

impl<'a> RelativePathPrefixTree<'a> {
    fn new(paths: &HashSet<&'a str>) -> Self {
        let mut tree = Self {
            nodes: vec![PrefixNode::default()],
        };
        for path in paths {
            tree.insert(path);
        }
        tree
    }

    fn overlaps(&self, path: &str) -> bool {
        if self.nodes[0].is_terminal {
            return true;
        }
        let mut node_index = 0;
        for component in components(path) {
            let Some(&child_index) = self.nodes[node_index].children.get(component) else {
                return false;
            };
            node_index = child_index;
            if self.nodes[node_index].is_terminal {
                return true;
            }
        }
        // A child means `path` is a collapsed ancestor of at least one
        // warning boundary, which is equally uncertain.
        !self.nodes[node_index].children.is_empty()
    }

    fn insert(&mut self, path: &'a str) {
        let mut node_index = 0;
        let mut has_components = false;
        for component in components(path) {
            has_components = true;
            if let Some(&child_index) = self.nodes[node_index].children.get(component) {
                node_index = child_index;
                continue;
            }
            let child_index = self.nodes.len();
            self.nodes.push(PrefixNode::default());
            self.nodes[node_index].children.insert(component, child_index);
            node_index = child_index;
        }
        if !has_components {
            self.nodes[0].is_terminal = true;
            return;
        }
        self.nodes[node_index].is_terminal = true;
    }
}

fn materialization_boundary_paths<'a>(
    added_paths: &HashSet<&'a str>,
    removed_paths: &HashSet<&'a str>,
    before_nodes: &NodeMap<'a>,
    after_nodes: &NodeMap<'a>,
    before_store: &FileTreeStore,
    after_store: &FileTreeStore,
) -> HashSet<&'a str> {
    let candidate_paths = changed_path_ancestors(added_paths.iter().chain(removed_paths).copied());
    candidate_paths
        .into_iter()
        .filter(|relative| {
            let (Some(&before_node), Some(&after_node)) =
                (before_nodes.get(relative), after_nodes.get(relative))
            else {
                return false;
            };
            // A file/directory replacement is represented by the shared path's delta.
            // Its indexed descendants must not also contribute additions or removals.
            if before_node.is_directory != after_node.is_directory {
                return true;
            }
            if !before_node.is_directory {
                return false;
            }
            let before_has_children = before_store.contains_children(Some(&before_node.id));
            let after_has_children = after_store.contains_children(Some(&after_node.id));
            if before_has_children == after_has_children {
                return false;
            }
            is_opaque_directory(before_node, before_has_children)
                || is_opaque_directory(after_node, after_has_children)
        })
        .collect()
}

/// Every non-empty proper ancestor path of `paths`.
fn changed_path_ancestors<'a>(paths: impl IntoIterator<Item = &'a str>) -> HashSet<&'a str> {
    let mut candidate_paths = HashSet::new();
    for relative in paths {
        for offset in slash_offsets(relative) {
            let ancestor = &relative[..offset];
            if !ancestor.is_empty() {
                candidate_paths.insert(ancestor);
            }
        }
    }
    candidate_paths
}

const fn is_opaque_directory(node: &FileNodeRecord, has_indexed_children: bool) -> bool {
    if !node.is_directory || has_indexed_children {
        return false;
    }
    node.is_auto_summarized || node.is_package || !node.is_accessible
}

// MARK: - Shared allocation normalization

#[derive(Default)]
struct SharedAllocationReferences<'a> {
    hard_link_identities: HashSet<&'a FileIdentity>,
    clone_identities: HashSet<CloneIdentity>,
    clone_member_file_identities: HashSet<&'a FileIdentity>,
    clone_member_paths: HashSet<&'a str>,
}

impl<'a> SharedAllocationReferences<'a> {
    fn is_empty(&self) -> bool {
        self.hard_link_identities.is_empty() && self.clone_identities.is_empty()
    }

    fn form_union(&mut self, other: Self) {
        self.hard_link_identities.extend(other.hard_link_identities);
        self.clone_identities.extend(other.clone_identities);
        self.clone_member_file_identities
            .extend(other.clone_member_file_identities);
        self.clone_member_paths.extend(other.clone_member_paths);
    }

    fn include(&mut self, node: &'a FileNodeRecord, relative_path: impl FnOnce() -> Option<&'a str>) {
        if !is_real_file(node) {
            return;
        }
        if node.link_count > 1
            && let Some(identity) = &node.file_identity
        {
            self.hard_link_identities.insert(identity);
        }
        if let Some(clone_identity) = node.clone_identity
            && let Some(relative) = relative_path()
        {
            self.clone_identities.insert(clone_identity);
            self.clone_member_paths.insert(relative);
            if let Some(file_identity) = &node.file_identity {
                self.clone_member_file_identities.insert(file_identity);
            }
        }
    }
}

fn normalized_allocated_sizes<'a>(
    before: &'a ScanSnapshot,
    after: &'a ScanSnapshot,
    parallel: bool,
    check: Check<'_>,
) -> Result<AllocatedSizes<'a>, Cancelled> {
    let (before_references, after_references) = join(
        parallel,
        || snapshot_shared_allocation_references(before, check),
        || snapshot_shared_allocation_references(after, check),
    );
    let mut references = before_references?;
    references.form_union(after_references?);
    if references.is_empty() {
        return Ok(AllocatedSizes::default());
    }

    let (before_nodes, after_nodes) = join(
        parallel,
        || shared_allocation_nodes(before, &references, check),
        || shared_allocation_nodes(after, &references, check),
    );
    let (before_nodes, after_nodes) = (before_nodes?, after_nodes?);
    Ok(normalized_allocated_sizes_of_nodes(
        &before_nodes,
        &after_nodes,
        parallel,
    ))
}

fn snapshot_shared_allocation_references<'a>(
    snapshot: &'a ScanSnapshot,
    check: Check<'_>,
) -> Result<SharedAllocationReferences<'a>, Cancelled> {
    let store = &snapshot.tree_store;
    let root_id = store.root_id();
    let mut references = SharedAllocationReferences::default();
    for (position, &node_index) in store.indexed_node_indices().iter().enumerate() {
        poll_every_256(position, check)?;
        let Some(node) = store.node(node_index) else {
            continue;
        };
        references.include(node, || relative_path(&node.id, root_id));
    }
    Ok(references)
}

fn shared_allocation_nodes<'a>(
    snapshot: &'a ScanSnapshot,
    references: &SharedAllocationReferences<'_>,
    check: Check<'_>,
) -> Result<NodeMap<'a>, Cancelled> {
    let store = &snapshot.tree_store;
    let root_id = store.root_id();
    let mut nodes: NodeMap<'a> = HashMap::new();
    for (position, &node_index) in store.indexed_node_indices().iter().enumerate() {
        poll_every_256(position, check)?;
        let Some(node) = store.node(node_index) else {
            continue;
        };
        if !is_real_file(node) {
            continue;
        }
        let Some(relative) = relative_path(&node.id, root_id) else {
            continue;
        };
        let has_hard_link_identity = node
            .file_identity
            .as_ref()
            .is_some_and(|identity| references.hard_link_identities.contains(identity));
        let has_clone_identity = node
            .clone_identity
            .is_some_and(|identity| references.clone_identities.contains(&identity));
        let has_clone_member_identity = node
            .file_identity
            .as_ref()
            .is_some_and(|identity| references.clone_member_file_identities.contains(identity));
        if !(has_hard_link_identity
            || has_clone_identity
            || has_clone_member_identity
            || references.clone_member_paths.contains(relative))
        {
            continue;
        }
        nodes.insert(relative, node);
    }
    let ancestor_paths = changed_path_ancestors(nodes.keys().copied());
    add_nodes(&ancestor_paths, store, root_id, &mut nodes);
    Ok(nodes)
}

/// A total order on identities, used only to make iteration over identity
/// sets deterministic (Swift iterates its `Set` in an unspecified order).
fn identity_sort_key(identity: &FileIdentity) -> (u8, u64, u64, &[u8]) {
    match identity {
        FileIdentity::ResourceIdentifier { data, .. } => (0, 0, 0, data),
        FileIdentity::FileSystem { device, inode, .. } => (1, *device, *inode, &[]),
    }
}

fn sorted_paths(mut paths: Vec<&str>) -> Vec<&str> {
    paths.sort_by(|lhs, rhs| swift_string_cmp(lhs, rhs));
    paths
}

fn normalized_allocated_sizes_of_nodes<'a>(
    before_nodes: &NodeMap<'a>,
    after_nodes: &NodeMap<'a>,
    parallel: bool,
) -> AllocatedSizes<'a> {
    let (before_references, after_references) = join(
        parallel,
        || node_shared_allocation_references(before_nodes),
        || node_shared_allocation_references(after_nodes),
    );
    let mut references = before_references;
    references.form_union(after_references);
    if references.is_empty() {
        return AllocatedSizes::default();
    }

    let (before_groups, after_groups) = join(
        parallel,
        || hard_link_paths_by_identity(before_nodes, &references.hard_link_identities),
        || hard_link_paths_by_identity(after_nodes, &references.hard_link_identities),
    );
    // Most scans contain few hard links compared with their total node count.
    // Keep only sizes changed by normalization instead of duplicating every
    // path and allocated-size value from both snapshots.
    let mut before_sizes: SizeMap<'a> = HashMap::new();
    let mut after_sizes: SizeMap<'a> = HashMap::new();
    let mut before_hard_link_owners: HashMap<&'a FileIdentity, &'a str> = HashMap::new();
    let mut after_hard_link_owners: HashMap<&'a FileIdentity, &'a str> = HashMap::new();

    let mut hard_link_identities: Vec<&'a FileIdentity> =
        references.hard_link_identities.iter().copied().collect();
    hard_link_identities.sort_by(|lhs, rhs| identity_sort_key(lhs).cmp(&identity_sort_key(rhs)));
    for identity in hard_link_identities {
        let before_paths = before_groups.get(identity).map_or(&[][..], Vec::as_slice);
        let after_paths = after_groups.get(identity).map_or(&[][..], Vec::as_slice);
        let after_path_set: HashSet<&str> = after_paths.iter().copied().collect();
        let shared_owner = min_path(
            before_paths
                .iter()
                .copied()
                .filter(|path| after_path_set.contains(path)),
        );

        if let Some(owner_path) = shared_owner {
            before_hard_link_owners.insert(identity, owner_path);
            after_hard_link_owners.insert(identity, owner_path);
            normalize_hard_link_group(before_paths, owner_path, before_nodes, &mut before_sizes);
            normalize_hard_link_group(after_paths, owner_path, after_nodes, &mut after_sizes);
        } else {
            if let Some(owner_path) = min_path(before_paths.iter().copied()) {
                before_hard_link_owners.insert(identity, owner_path);
                normalize_hard_link_group(before_paths, owner_path, before_nodes, &mut before_sizes);
            }
            if let Some(owner_path) = min_path(after_paths.iter().copied()) {
                after_hard_link_owners.insert(identity, owner_path);
                normalize_hard_link_group(after_paths, owner_path, after_nodes, &mut after_sizes);
            }
        }
    }

    let before_clone_groups = clone_paths_by_identity(before_nodes, &before_hard_link_owners);
    let after_clone_groups = clone_paths_by_identity(after_nodes, &after_hard_link_owners);
    let before_representative_paths =
        representative_paths_by_file_identity(before_nodes, &before_hard_link_owners);
    let after_representative_paths =
        representative_paths_by_file_identity(after_nodes, &after_hard_link_owners);
    let mut clone_identities: Vec<CloneIdentity> = references.clone_identities.iter().copied().collect();
    clone_identities.sort_by_key(|identity| (identity.device, identity.clone_id));
    for identity in clone_identities {
        let mut before_paths = before_clone_groups.get(&identity).cloned().unwrap_or_default();
        let mut after_paths = after_clone_groups.get(&identity).cloned().unwrap_or_default();
        add_singleton_clone_counterpart(
            &mut before_paths,
            &after_paths,
            before_nodes,
            after_nodes,
            &before_representative_paths,
        );
        add_singleton_clone_counterpart(
            &mut after_paths,
            &before_paths,
            after_nodes,
            before_nodes,
            &after_representative_paths,
        );
        normalize_clone_groups(
            &before_paths,
            &after_paths,
            (before_nodes, after_nodes),
            &mut before_sizes,
            &mut after_sizes,
        );
    }

    AllocatedSizes {
        before: before_sizes,
        after: after_sizes,
    }
}

fn node_shared_allocation_references<'a>(nodes: &NodeMap<'a>) -> SharedAllocationReferences<'a> {
    let mut references = SharedAllocationReferences::default();
    for (&path, &node) in nodes {
        references.include(node, || Some(path));
    }
    references
}

fn hard_link_paths_by_identity<'a>(
    nodes: &NodeMap<'a>,
    identities: &HashSet<&'a FileIdentity>,
) -> HashMap<&'a FileIdentity, Vec<&'a str>> {
    let mut paths_by_identity: HashMap<&'a FileIdentity, Vec<&'a str>> = HashMap::new();
    for (&relative, &node) in nodes {
        if !is_real_file(node) {
            continue;
        }
        let Some(identity) = &node.file_identity else {
            continue;
        };
        if !identities.contains(identity) {
            continue;
        }
        paths_by_identity.entry(identity).or_default().push(relative);
    }
    paths_by_identity
        .into_iter()
        .map(|(identity, paths)| (identity, sorted_paths(paths)))
        .collect()
}

fn clone_paths_by_identity<'a>(
    nodes: &NodeMap<'a>,
    hard_link_owners: &HashMap<&'a FileIdentity, &'a str>,
) -> HashMap<CloneIdentity, Vec<&'a str>> {
    let mut paths_by_identity: HashMap<CloneIdentity, HashSet<&'a str>> = HashMap::new();
    for (&path, &node) in nodes {
        if !is_real_file(node) {
            continue;
        }
        let Some(clone_identity) = node.clone_identity else {
            continue;
        };
        let representative_path = node
            .file_identity
            .as_ref()
            .and_then(|identity| hard_link_owners.get(identity).copied())
            .unwrap_or(path);
        paths_by_identity
            .entry(clone_identity)
            .or_default()
            .insert(representative_path);
    }
    paths_by_identity
        .into_iter()
        .map(|(identity, paths)| (identity, sorted_paths(paths.into_iter().collect())))
        .collect()
}

fn representative_paths_by_file_identity<'a>(
    nodes: &NodeMap<'a>,
    hard_link_owners: &HashMap<&'a FileIdentity, &'a str>,
) -> HashMap<&'a FileIdentity, &'a str> {
    let mut paths_by_identity: HashMap<&'a FileIdentity, &'a str> = HashMap::new();
    for (&path, &node) in nodes {
        if !is_real_file(node) {
            continue;
        }
        let Some(file_identity) = &node.file_identity else {
            continue;
        };
        let representative_path = hard_link_owners.get(file_identity).copied().unwrap_or(path);
        paths_by_identity
            .entry(file_identity)
            .and_modify(|current| {
                if swift_string_cmp(representative_path, current) == Ordering::Less {
                    *current = representative_path;
                }
            })
            .or_insert(representative_path);
    }
    paths_by_identity
}

/// Clone metadata disappears when only one full-clone member remains. Keep
/// that one stable file as the comparison owner, but do not carry a group
/// forward when multiple former members remain and may have diverged.
fn add_singleton_clone_counterpart<'a>(
    paths: &mut Vec<&'a str>,
    other_paths: &[&'a str],
    current_nodes: &NodeMap<'a>,
    other_nodes: &NodeMap<'a>,
    representative_paths: &HashMap<&'a FileIdentity, &'a str>,
) {
    if !paths.is_empty() {
        return;
    }
    let mut candidates: HashSet<&'a str> = HashSet::new();
    for &other_path in other_paths {
        let Some(&other_node) = other_nodes.get(other_path) else {
            continue;
        };
        if let Some(file_identity) = &other_node.file_identity {
            if let Some(&path) = representative_paths.get(file_identity) {
                candidates.insert(path);
            }
        } else if let Some(&node) = current_nodes.get(other_path)
            && is_real_file(node)
        {
            candidates.insert(other_path);
        }
    }
    if candidates.len() == 1
        && let Some(&candidate) = candidates.iter().next()
    {
        *paths = vec![candidate];
    }
}

fn normalize_clone_groups<'a>(
    before_paths: &[&'a str],
    after_paths: &[&'a str],
    (before_nodes, after_nodes): (&NodeMap<'a>, &NodeMap<'a>),
    before_sizes: &mut SizeMap<'a>,
    after_sizes: &mut SizeMap<'a>,
) {
    if let Some((before_owner, after_owner)) =
        stable_clone_owner_paths(before_paths, after_paths, before_nodes, after_nodes)
    {
        normalize_clone_group(before_paths, before_owner, before_nodes, before_sizes);
        normalize_clone_group(after_paths, after_owner, after_nodes, after_sizes);
    } else {
        if let Some(owner_path) = min_path(before_paths.iter().copied()) {
            normalize_clone_group(before_paths, owner_path, before_nodes, before_sizes);
        }
        if let Some(owner_path) = min_path(after_paths.iter().copied()) {
            normalize_clone_group(after_paths, owner_path, after_nodes, after_sizes);
        }
    }
}

fn stable_clone_owner_paths<'a>(
    before_paths: &[&'a str],
    after_paths: &[&'a str],
    before_nodes: &NodeMap<'a>,
    after_nodes: &NodeMap<'a>,
) -> Option<(&'a str, &'a str)> {
    let after_path_set: HashSet<&str> = after_paths.iter().copied().collect();
    if let Some(shared_path) = min_path(
        before_paths
            .iter()
            .copied()
            .filter(|path| after_path_set.contains(path)),
    ) {
        return Some((shared_path, shared_path));
    }
    let mut after_path_by_identity: HashMap<&FileIdentity, &'a str> = HashMap::new();
    for &path in after_paths {
        let Some(identity) = after_nodes.get(path).and_then(|node| node.file_identity.as_ref()) else {
            continue;
        };
        after_path_by_identity
            .entry(identity)
            .and_modify(|current| {
                if swift_string_cmp(path, current) == Ordering::Less {
                    *current = path;
                }
            })
            .or_insert(path);
    }
    before_paths
        .iter()
        .filter_map(|&before_path| {
            let identity = before_nodes.get(before_path)?.file_identity.as_ref()?;
            let after_path = *after_path_by_identity.get(identity)?;
            Some((before_path, after_path))
        })
        .min_by(|lhs, rhs| swift_string_cmp(lhs.0, rhs.0).then_with(|| swift_string_cmp(lhs.1, rhs.1)))
}

fn normalize_clone_group<'a>(
    paths: &[&'a str],
    owner_path: &str,
    nodes: &NodeMap<'a>,
    sizes: &mut SizeMap<'a>,
) {
    let normalized_sizes: Vec<(&'a str, i64)> = paths
        .iter()
        .filter_map(|&path| {
            let node = nodes.get(path)?;
            let size = if path == owner_path {
                node.unduplicated_allocated_size
            } else {
                (node.unduplicated_allocated_size - node.data_allocated_size).max(0)
            };
            Some((path, size))
        })
        .collect();
    if !normalization_is_balanced(&normalized_sizes, nodes, sizes) {
        return;
    }
    for (path, normalized_size) in normalized_sizes {
        set_normalized_allocated_size(normalized_size, path, nodes, sizes);
    }
}

fn normalize_hard_link_group<'a>(
    paths: &[&'a str],
    owner_path: &str,
    nodes: &NodeMap<'a>,
    sizes: &mut SizeMap<'a>,
) {
    let group_allocated_size = paths
        .iter()
        .filter_map(|path| nodes.get(path).map(|node| node.unduplicated_allocated_size))
        .max()
        .unwrap_or(0);
    let normalized_sizes: Vec<(&'a str, i64)> = paths
        .iter()
        .filter(|path| nodes.contains_key(*path))
        .map(|&path| {
            (
                path,
                if path == owner_path {
                    group_allocated_size
                } else {
                    0
                },
            )
        })
        .collect();
    if !normalization_is_balanced(&normalized_sizes, nodes, sizes) {
        return;
    }
    for (path, normalized_size) in normalized_sizes {
        set_normalized_allocated_size(normalized_size, path, nodes, sizes);
    }
}

/// Ownership can be moved only when every byte removed from one visible
/// claim is added to another. A nonzero result means the group has an
/// opaque or out-of-scope owner that comparison metadata cannot identify.
fn normalization_is_balanced(
    normalized_sizes: &[(&str, i64)],
    nodes: &NodeMap<'_>,
    sizes: &SizeMap<'_>,
) -> bool {
    let mut net_adjustment = 0i64;
    for &(path, normalized_size) in normalized_sizes {
        let Some(node) = nodes.get(path) else {
            return false;
        };
        let adjustment = normalized_size - sizes.get(path).copied().unwrap_or(node.allocated_size);
        let Some(next_adjustment) = net_adjustment.checked_add(adjustment) else {
            return false;
        };
        net_adjustment = next_adjustment;
    }
    net_adjustment == 0
}

fn set_normalized_allocated_size<'a>(
    normalized_size: i64,
    path: &'a str,
    nodes: &NodeMap<'a>,
    sizes: &mut SizeMap<'a>,
) {
    let Some(node) = nodes.get(path) else {
        return;
    };
    let current_size = sizes.get(path).copied().unwrap_or(node.allocated_size);
    let adjustment = normalized_size - current_size;
    if adjustment == 0 {
        return;
    }

    sizes.insert(path, normalized_size);
    let mut cursor = path;
    while let Some(slash_offset) = last_slash_offset(cursor) {
        cursor = &cursor[..slash_offset];
        let Some(ancestor_node) = nodes.get(cursor) else {
            continue;
        };
        let current = sizes.get(cursor).copied().unwrap_or(ancestor_node.allocated_size);
        sizes.insert(cursor, saturating_add(current, adjustment));
    }
}
