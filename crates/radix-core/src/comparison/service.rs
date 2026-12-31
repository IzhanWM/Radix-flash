//! Port of `ScanComparisonService` (the algorithm part of Swift
//! `ScanComparisonService.swift`).
//!
//! [`ScanComparisonMatch`] pairs the nodes; everything here works on what it
//! found to differ. Node maps borrow keys (suffixes of node IDs) and records from the snapshots, so
//! only the final rows and change tree own copies.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::time::{Duration, Instant};

use crate::NodeIndex;
use unicode_normalization::UnicodeNormalization;

use crate::cancel::Cancelled;
use crate::collation::localized_standard_compare;
use crate::math::saturating_add;
use crate::record::{DarwinIdentity, FileIdentity, FileNodeRecord};
use crate::snapshot::ScanSnapshot;
use crate::sort::sort_by;
use crate::store::FileTreeStore;

use super::matching::ScanComparisonMatch;
use super::model::ScanComparisonAggregateChange;
use super::model::{
    ScanComparison, ScanComparisonChangeKind, ScanComparisonProfilePhase, ScanComparisonRow,
    ScanComparisonRowTotals, ScanComparisonSummary,
};
use super::paths::{components, last_path_component, node_id, relative_path, slash_offsets};
use super::projection::ScanComparisonChangeTree;
use super::query::ScanComparisonRowComparator;

/// A shareable cancellation check (`Task.checkCancellation()`).
type Check<'c> = &'c dyn Fn() -> Result<(), Cancelled>;
type NodeMap<'a> = HashMap<&'a str, &'a FileNodeRecord>;
type SizeMap<'a> = HashMap<&'a str, i64>;

/// Receives the duration of each comparison phase.
pub type ScanComparisonProfileReporter = Box<dyn Fn(ScanComparisonProfilePhase, Duration) + Send + Sync>;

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

#[derive(Default)]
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

#[derive(Default)]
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

    /// Compares `before` with `after` by path below their roots.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn compare(
        &self,
        before: &ScanSnapshot,
        after: &ScanSnapshot,
        check: impl Fn() -> Result<(), Cancelled>,
    ) -> Result<ScanComparison, Cancelled> {
        let check: Check<'_> = &check;
        let (before_store, after_store) = (&before.tree_store, &after.tree_store);
        let matching_started_at = self.profile_start();
        let matched = ScanComparisonMatch::new(before_store, after_store, &mut || check())?;
        self.finish_profile(ScanComparisonProfilePhase::PrepareInputs, matching_started_at);

        let shared_inspection_started_at = self.profile_start();
        let mut inputs = ComparisonInputs::default();
        for (position, removed) in matched.removed.iter().enumerate() {
            poll_every_256(position, check)?;
            if let Some((path, node)) = below_root(before_store, removed.index) {
                inputs.path_partition.removed.insert(path);
                inputs.before_nodes.insert(path, node);
                inputs.allocated_sizes.before.insert(path, removed.allocated_size);
            }
        }
        for (position, added) in matched.added.iter().enumerate() {
            poll_every_256(position, check)?;
            if let Some((path, node)) = below_root(after_store, added.index) {
                inputs.path_partition.added.insert(path);
                inputs.after_nodes.insert(path, node);
                inputs.allocated_sizes.after.insert(path, added.allocated_size);
            }
        }
        for (position, (before_node, after_node)) in matched.resized.iter().enumerate() {
            poll_every_256(position, check)?;
            if let Some((path, node)) = below_root(before_store, before_node.index)
                && let Some(counterpart) = after_store.node(after_node.index)
            {
                inputs.path_partition.shared.push(path);
                inputs.before_nodes.insert(path, node);
                inputs.after_nodes.insert(path, counterpart);
                inputs
                    .allocated_sizes
                    .before
                    .insert(path, before_node.allocated_size);
                inputs
                    .allocated_sizes
                    .after
                    .insert(path, after_node.allocated_size);
            }
        }
        self.finish_profile(
            ScanComparisonProfilePhase::InspectSharedNodes,
            shared_inspection_started_at,
        );

        let ancestor_hydration_started_at = self.profile_start();
        let PathPartition {
            added,
            removed,
            shared,
        } = &inputs.path_partition;
        let ancestor_paths = changed_path_ancestors(added.iter().chain(removed).chain(shared).copied());
        add_nodes(
            &ancestor_paths,
            before_store,
            before_store.root_id(),
            &mut inputs.before_nodes,
        );
        add_nodes(
            &ancestor_paths,
            after_store,
            after_store.root_id(),
            &mut inputs.after_nodes,
        );
        self.finish_profile(
            ScanComparisonProfilePhase::HydrateAncestors,
            ancestor_hydration_started_at,
        );

        self.make_comparison(before, after, inputs, check)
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
        let (change_tree, totals) = change_tree(
            &sorted_rows,
            (&before_nodes, &before.tree_store),
            (&after_nodes, &after.tree_store),
            check,
        )?;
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

/// The node at `index` with its path below the root.
fn below_root(store: &FileTreeStore, index: NodeIndex) -> Option<(&str, &FileNodeRecord)> {
    let node = store.node(index)?;
    Some((relative_path(&node.id, store.root_id())?, node))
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

fn darwin_identity(identity: &FileIdentity) -> Option<DarwinIdentity> {
    identity.darwin_identity()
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
    // Rows are sorted later, so the pairs need no order (Swift dropped this sort).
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
    children: HashMap<Cow<'r, str>, usize>,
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
        if let Some(&index) = self.nodes[parent_index].children.get(&canonical(component)) {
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
        self.nodes[parent_index]
            .children
            .insert(canonical(component), index);
        index
    }
}

/// Builds inclusive path rollups from the final evidence partition. Using the
/// finalized rows is essential: raw directory sizes would double-count
/// materialized descendants and bypass warning-boundary and hard-link
/// normalization.
fn change_tree(
    rows: &[ScanComparisonRow],
    (before_nodes, before_store): (&NodeMap<'_>, &FileTreeStore),
    (after_nodes, after_store): (&NodeMap<'_>, &FileTreeStore),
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
        // Rows can spell a folder's name differently, and the path has the
        // spelling of the first one.
        let node = |nodes: &NodeMap<'_>, store: &FileTreeStore| {
            nodes
                .get(path)
                .copied()
                .or_else(|| {
                    (!path.is_ascii())
                        .then(|| file_node(&node_id(path, store.root_id()), store))
                        .flatten()
                })
                .cloned()
        };
        let before_node = node(before_nodes, before_store);
        let after_node = node(after_nodes, after_store);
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

/// The same for all spellings of a path component, whose accents the scans
/// can have found in different ones.
fn canonical(component: &str) -> Cow<'_, str> {
    if component.is_ascii() {
        Cow::Borrowed(component)
    } else {
        Cow::Owned(component.nfc().collect())
    }
}

#[derive(Default)]
struct PrefixNode<'a> {
    is_terminal: bool,
    children: HashMap<Cow<'a, str>, usize>,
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
            let Some(&child_index) = self.nodes[node_index].children.get(&canonical(component)) else {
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
            if let Some(&child_index) = self.nodes[node_index].children.get(&canonical(component)) {
                node_index = child_index;
                continue;
            }
            let child_index = self.nodes.len();
            self.nodes.push(PrefixNode::default());
            self.nodes[node_index]
                .children
                .insert(canonical(component), child_index);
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
