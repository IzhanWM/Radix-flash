//! Port of Swift `ScanComparisonMatch`.
//!
//! Pairs the nodes of two snapshots by their path below the scan root, and
//! moves blocks shared by hard links and clones to the same owner in both, so
//! that a scan that merely credited another link first does not look like a
//! change. Everything is keyed by node index; paths are only built when the
//! two roots differ.

use std::borrow::Cow;
use std::cmp::Ordering as Order;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::NodeIndex;
use crate::cancel::Cancelled;
use crate::math::saturating_add;
use crate::parallel::map_chunks;
use crate::record::{CloneIdentity, FileIdentity, FileNodeRecord};
use crate::store::FileTreeStore;
use crate::text::swift_string_cmp;

use super::paths::{last_slash_offset, node_id, relative_path};

type Check<'c> = &'c mut dyn FnMut() -> Result<(), Cancelled>;

const NO_NODE: u32 = u32::MAX;
const NODES_PER_CHUNK: usize = 16_384;

/// A node and its allocated size once shared blocks have the same owner in
/// both snapshots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettledNode {
    pub index: NodeIndex,
    pub allocated_size: i64,
}

/// How the nodes of two snapshots pair up.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanComparisonMatch {
    /// Paths found only in the earlier snapshot.
    pub removed: Vec<SettledNode>,
    /// Paths found only in the later snapshot.
    pub added: Vec<SettledNode>,
    /// Pairs whose allocated size differs.
    pub resized: Vec<(SettledNode, SettledNode)>,
}

impl ScanComparisonMatch {
    /// Matches `before` with `after`. `check` only runs on this thread.
    ///
    /// # Errors
    /// [`Cancelled`] when `check` does.
    pub fn new(before: &FileTreeStore, after: &FileTreeStore, check: Check<'_>) -> Result<Self, Cancelled> {
        let (mut before, mut after) = Side::matched(before, after, check)?;
        // Clones build on the owners and sizes that hard links leave behind.
        let owners = settle_hard_links(&mut before, &mut after, check)?;
        settle_clones(&mut before, &mut after, &owners, check)?;

        let mut resized = Vec::new();
        for (position, &index) in before.order.iter().enumerate() {
            if position.is_multiple_of(65_536) {
                check()?;
            }
            if let Some(counterpart) = before.counterpart(index)
                && before.size(index) != after.size(counterpart)
            {
                resized.push((before.settled(index), after.settled(counterpart)));
            }
        }
        let unmatched = |side: &Side<'_>| side.unmatched.iter().map(|&index| side.settled(index)).collect();
        Ok(Self {
            removed: unmatched(&before),
            added: unmatched(&after),
            resized,
        })
    }
}

// MARK: - Matching

fn is_real_file(node: &FileNodeRecord) -> bool {
    !node.is_directory && !node.is_symbolic_link && !node.is_synthetic
}

struct CloneMember {
    index: NodeIndex,
    identity: CloneIdentity,
}

/// What one chunk of a tree adds to its side.
#[derive(Default)]
struct Chunk<'a> {
    sizes: Vec<i64>,
    unmatched: Vec<NodeIndex>,
    hard_link_identities: HashSet<&'a FileIdentity>,
    clone_members: Vec<CloneMember>,
}

impl<'a> Chunk<'a> {
    fn include(&mut self, node: &'a FileNodeRecord, index: NodeIndex) {
        if !is_real_file(node) {
            return;
        }
        if node.link_count > 1
            && let Some(identity) = &node.file_identity
        {
            self.hard_link_identities.insert(identity);
        }
        if let Some(identity) = node.clone_identity {
            self.clone_members.push(CloneMember { index, identity });
        }
    }
}

struct Side<'a> {
    store: &'a FileTreeStore,
    order: &'a [NodeIndex],
    /// Indices in the other tree, by index in this one.
    counterparts: Vec<AtomicU32>,
    sizes: Vec<i64>,
    /// Comparable nodes the other tree lacks, in traversal order.
    unmatched: Vec<NodeIndex>,
    hard_link_identities: HashSet<&'a FileIdentity>,
    clone_members: Vec<CloneMember>,
    /// Resolved path parents; few nodes ever need one.
    path_parents: HashMap<NodeIndex, Option<NodeIndex>>,
}

impl<'a> Side<'a> {
    fn new(store: &'a FileTreeStore) -> Self {
        let capacity = store.backing_node_capacity();
        Self {
            store,
            order: store.indexed_node_indices(),
            counterparts: (0..capacity).map(|_| AtomicU32::new(NO_NODE)).collect(),
            sizes: vec![0; capacity],
            unmatched: Vec::new(),
            hard_link_identities: HashSet::new(),
            clone_members: Vec::new(),
            path_parents: HashMap::new(),
        }
    }

    fn matched(
        before: &'a FileTreeStore,
        after: &'a FileTreeStore,
        check: Check<'_>,
    ) -> Result<(Self, Self), Cancelled> {
        let mut before_side = Self::new(before);
        let mut after_side = Self::new(after);
        let shares_root = before.root_id() == after.root_id();
        let mut after_positions = vec![0_u32; after.backing_node_capacity()];
        for (position, index) in (0..).zip(after_side.order) {
            after_positions[index.as_usize()] = position;
        }

        let chunks = before_side.map_chunks(check, |indices| {
            let mut chunk = Chunk::default();
            let mut expected: Option<NodeIndex> = None;
            for &index in indices {
                let node = before_side.node(index);
                chunk.sizes.push(node.allocated_size);
                if !is_comparable(node, before.root_id()) {
                    continue;
                }
                chunk.include(node, index);
                let id = if shares_root {
                    Some(Cow::Borrowed(node.id.as_str()))
                } else {
                    relative_path(&node.id, before.root_id())
                        .map(|path| Cow::Owned(node_id(path, after.root_id())))
                };
                // Unchanged stretches of two trees usually sit in the same
                // order, and comparing one ID is much cheaper than hashing it.
                let counterpart = id
                    .and_then(|id| {
                        expected
                            .filter(|&expected| after.node(expected).is_some_and(|node| node.id == *id))
                            .or_else(|| after.node_index(&id))
                    })
                    .filter(|&found| after.node(found).is_some_and(|node| !node.is_synthetic));
                let Some(counterpart) = counterpart else {
                    chunk.unmatched.push(index);
                    continue;
                };
                // An ID occurs once per tree, so no two threads write one slot.
                before_side.counterparts[index.as_usize()].store(counterpart.raw(), Ordering::Relaxed);
                after_side.counterparts[counterpart.as_usize()].store(index.raw(), Ordering::Relaxed);
                let position = after_positions[counterpart.as_usize()] as usize;
                expected = after_side.order.get(position + 1).copied();
            }
            chunk
        })?;
        before_side.merge(chunks);

        let chunks = after_side.map_chunks(check, |indices| {
            let mut chunk = Chunk::default();
            for &index in indices {
                let node = after_side.node(index);
                chunk.sizes.push(node.allocated_size);
                if !is_comparable(node, after.root_id()) {
                    continue;
                }
                chunk.include(node, index);
                if after_side.counterpart(index).is_none() {
                    chunk.unmatched.push(index);
                }
            }
            chunk
        })?;
        after_side.merge(chunks);
        Ok((before_side, after_side))
    }

    fn map_chunks<T: Send>(
        &self,
        check: Check<'_>,
        body: impl Fn(&[NodeIndex]) -> T + Sync,
    ) -> Result<Vec<T>, Cancelled> {
        let order = self.order;
        map_chunks(order.len().div_ceil(NODES_PER_CHUNK), check, |chunk| {
            let start = chunk * NODES_PER_CHUNK;
            body(&order[start..(start + NODES_PER_CHUNK).min(order.len())])
        })
    }

    fn merge(&mut self, chunks: Vec<Chunk<'a>>) {
        let mut order = self.order.iter();
        for chunk in chunks {
            // The order comes last, so that running out of sizes takes nothing from it.
            for (size, index) in chunk.sizes.into_iter().zip(&mut order) {
                self.sizes[index.as_usize()] = size;
            }
            self.unmatched.extend(chunk.unmatched);
            self.hard_link_identities.extend(chunk.hard_link_identities);
            self.clone_members.extend(chunk.clone_members);
        }
    }

    // MARK: Lookups

    fn node(&self, index: NodeIndex) -> &'a FileNodeRecord {
        // Every index held by a side comes from its own tree.
        self.store.node(index).unwrap_or_else(|| self.store.root())
    }

    fn identity(&self, index: NodeIndex) -> Option<&'a FileIdentity> {
        self.node(index).file_identity.as_ref()
    }

    fn counterpart(&self, index: NodeIndex) -> Option<NodeIndex> {
        let raw = self.counterparts[index.as_usize()].load(Ordering::Relaxed);
        (raw != NO_NODE).then(|| NodeIndex::from_raw(raw))
    }

    fn size(&self, index: NodeIndex) -> i64 {
        self.sizes[index.as_usize()]
    }

    fn settled(&self, index: NodeIndex) -> SettledNode {
        SettledNode {
            index,
            allocated_size: self.size(index),
        }
    }

    /// The first path in sort order. Every candidate shares the root prefix,
    /// so comparing IDs orders relative paths.
    fn first_by_path(&self, indices: &[NodeIndex]) -> Option<NodeIndex> {
        indices.iter().copied().reduce(|first, index| {
            if swift_string_cmp(&self.node(index).id, &self.node(first).id) == Order::Less {
                index
            } else {
                first
            }
        })
    }

    /// Every comparable real file whose identity is in `identities`.
    fn real_files<'i>(
        &self,
        identities: &HashSet<&'i FileIdentity>,
        check: Check<'_>,
    ) -> Result<HashMap<&'i FileIdentity, Vec<NodeIndex>>, Cancelled> {
        let mut files: HashMap<&FileIdentity, Vec<NodeIndex>> = HashMap::new();
        if identities.is_empty() {
            return Ok(files);
        }
        let filter = IdentityFilter::new(identities.iter().copied());
        let root_id = self.store.root_id();
        let chunks = self.map_chunks(check, |indices| {
            let mut found = Vec::new();
            for &index in indices {
                let node = self.node(index);
                if is_real_file(node)
                    && let Some(identity) = &node.file_identity
                    && filter.may_contain(identity)
                    && let Some(&identity) = identities.get(identity)
                    && is_comparable(node, root_id)
                {
                    found.push((identity, index));
                }
            }
            found
        })?;
        for (identity, index) in chunks.into_iter().flatten() {
            files.entry(identity).or_default().push(index);
        }
        Ok(files)
    }

    // MARK: Moving shared blocks

    /// Replaces the sizes of one ownership group, unless that would change
    /// its total. Then an opaque or out-of-scope owner holds the difference,
    /// and comparison metadata cannot tell which.
    fn settle(&mut self, claims: &[(NodeIndex, i64)]) {
        let mut net_adjustment = 0_i64;
        for &(index, size) in claims {
            let Some(next) = size
                .checked_sub(self.size(index))
                .and_then(|adjustment| net_adjustment.checked_add(adjustment))
            else {
                return;
            };
            net_adjustment = next;
        }
        if net_adjustment != 0 {
            return;
        }
        for &(index, size) in claims {
            let adjustment = size - self.size(index);
            if adjustment == 0 {
                continue;
            }
            self.sizes[index.as_usize()] = size;
            let mut cursor = index;
            while let Some(parent) = self.path_parent(cursor) {
                let total = &mut self.sizes[parent.as_usize()];
                *total = saturating_add(*total, adjustment);
                cursor = parent;
            }
        }
    }

    /// The nearest comparable node whose path contains `index`, excluding the
    /// root. This is the tree parent except around explicitly located nodes.
    fn path_parent(&mut self, index: NodeIndex) -> Option<NodeIndex> {
        if let Some(parent) = self.path_parents.get(&index) {
            return *parent;
        }
        let parent = self.resolve_path_parent(index);
        self.path_parents.insert(index, parent);
        parent
    }

    fn resolve_path_parent(&self, index: NodeIndex) -> Option<NodeIndex> {
        let mut path = self.node(index).id.as_str();
        while let Some(slash) = last_slash_offset(path) {
            path = &path[..slash];
            relative_path(path, self.store.root_id())?;
            let is_parent = |candidate: NodeIndex| {
                let node = self.node(candidate);
                !node.is_synthetic && swift_string_cmp(&node.id, path).is_eq()
            };
            let found = self
                .store
                .parent_index(index)
                .filter(|&parent| is_parent(parent))
                .or_else(|| self.store.node_index(path).filter(|&found| is_parent(found)));
            if found.is_some() {
                return found;
            }
        }
        None
    }
}

fn is_comparable(node: &FileNodeRecord, root_id: &str) -> bool {
    !node.is_synthetic && relative_path(&node.id, root_id).is_some()
}

// MARK: - Shared allocations

type LinkOwners<'a> = HashMap<&'a FileIdentity, NodeIndex>;

struct Owners<'a> {
    before: LinkOwners<'a>,
    after: LinkOwners<'a>,
}

fn settle_hard_links<'a>(
    before: &mut Side<'a>,
    after: &mut Side<'a>,
    check: Check<'_>,
) -> Result<Owners<'a>, Cancelled> {
    // One snapshot may have only a single link left, which then still counts
    // as a member because the other snapshot names its identity.
    let identities: HashSet<&FileIdentity> = before
        .hard_link_identities
        .union(&after.hard_link_identities)
        .copied()
        .collect();
    let before_groups = before.real_files(&identities, check)?;
    let after_groups = after.real_files(&identities, check)?;
    let mut owners = Owners {
        before: HashMap::new(),
        after: HashMap::new(),
    };
    let group_of = |groups: &HashMap<&FileIdentity, Vec<NodeIndex>>, identity: &FileIdentity| {
        groups.get(identity).cloned().unwrap_or_default()
    };
    for identity in identities {
        check()?;
        let before_group = group_of(&before_groups, identity);
        let after_group = group_of(&after_groups, identity);
        let shared_owner = shared_owner(before, &before_group, &after_group);
        if let Some(owner) = shared_owner.or_else(|| before.first_by_path(&before_group)) {
            owners.before.insert(identity, owner);
            settle_hard_link_group(&before_group, owner, before);
        }
        if let Some(owner) = shared_owner
            .and_then(|owner| before.counterpart(owner))
            .or_else(|| after.first_by_path(&after_group))
        {
            owners.after.insert(identity, owner);
            settle_hard_link_group(&after_group, owner, after);
        }
    }
    Ok(owners)
}

/// The first member of `before_group` whose counterpart is in `after_group`.
fn shared_owner(
    before: &Side<'_>,
    before_group: &[NodeIndex],
    after_group: &[NodeIndex],
) -> Option<NodeIndex> {
    let after_members = NodeGroup::new(after_group);
    let shared: Vec<NodeIndex> = before_group
        .iter()
        .copied()
        .filter(|&index| {
            before
                .counterpart(index)
                .is_some_and(|counterpart| after_members.contains(counterpart))
        })
        .collect();
    before.first_by_path(&shared)
}

fn settle_hard_link_group(group: &[NodeIndex], owner: NodeIndex, side: &mut Side<'_>) {
    let group_size = group
        .iter()
        .map(|&index| side.node(index).unduplicated_allocated_size)
        .max()
        .unwrap_or(0);
    let claims: Vec<_> = group
        .iter()
        .map(|&index| (index, if index == owner { group_size } else { 0 }))
        .collect();
    side.settle(&claims);
}

fn settle_clones<'a>(
    before: &mut Side<'a>,
    after: &mut Side<'a>,
    owners: &Owners<'a>,
    check: Check<'_>,
) -> Result<(), Cancelled> {
    if before.clone_members.is_empty() && after.clone_members.is_empty() {
        return Ok(());
    }
    let groups = CloneGroups::new(before, after, owners);

    // Clone metadata disappears when only one full-clone member remains, so a
    // group known to one snapshot may still have its last file in the other.
    let before_files = before.real_files(
        &groups.identities_missing(&groups.after, &groups.before, after),
        check,
    )?;
    let after_files = after.real_files(
        &groups.identities_missing(&groups.before, &groups.after, before),
        check,
    )?;

    for group in 0..groups.count {
        if group.is_multiple_of(1_024) {
            check()?;
        }
        // Links of one file share their owner, which must count only once.
        let mut before_paths = without_repeats(groups.before.group(group));
        let mut after_paths = without_repeats(groups.after.group(group));
        if before_paths.is_empty() {
            before_paths = remaining_member(&after_paths, before, after, &before_files, &owners.before);
        }
        if after_paths.is_empty() {
            after_paths = remaining_member(&before_paths, after, before, &after_files, &owners.after);
        }
        let owner = stable_clone_owner(&before_paths, &after_paths, before, after);
        if let Some(before_owner) = owner
            .map(|(before, _)| before)
            .or_else(|| before.first_by_path(&before_paths))
        {
            settle_clone_group(&before_paths, before_owner, before);
        }
        if let Some(after_owner) = owner
            .map(|(_, after)| after)
            .or_else(|| after.first_by_path(&after_paths))
        {
            settle_clone_group(&after_paths, after_owner, after);
        }
    }
    Ok(())
}

fn without_repeats(group: &[NodeIndex]) -> Vec<NodeIndex> {
    let mut seen = HashSet::new();
    if group.len() < 2 {
        return group.to_vec();
    }
    group
        .iter()
        .copied()
        .filter(|&index| seen.insert(index))
        .collect()
}

fn settle_clone_group(group: &[NodeIndex], owner: NodeIndex, side: &mut Side<'_>) {
    let claims: Vec<_> = group
        .iter()
        .map(|&index| {
            let node = side.node(index);
            let size = node.unduplicated_allocated_size;
            let settled = if index == owner {
                size
            } else {
                size.saturating_sub(node.data_allocated_size).max(0)
            };
            (index, settled)
        })
        .collect();
    side.settle(&claims);
}

/// Finds the one stable file that outlived a clone group. Several remaining
/// members may have diverged, so those are not carried forward.
fn remaining_member(
    other_paths: &[NodeIndex],
    side: &Side<'_>,
    other: &Side<'_>,
    files: &HashMap<&FileIdentity, Vec<NodeIndex>>,
    owners: &LinkOwners<'_>,
) -> Vec<NodeIndex> {
    let mut candidate = None;
    for &other_path in other_paths {
        let found = if let Some(identity) = other.identity(other_path) {
            files.get(identity).and_then(|files| {
                owners
                    .get(identity)
                    .copied()
                    .or_else(|| side.first_by_path(files))
            })
        } else {
            other
                .counterpart(other_path)
                .filter(|&index| is_real_file(side.node(index)))
        };
        if found.is_none() || found == candidate {
            continue;
        }
        if candidate.is_some() {
            return Vec::new();
        }
        candidate = found;
    }
    candidate.into_iter().collect()
}

/// Chooses an owner present in both snapshots: the first shared path, or else
/// the first pair of paths that name the same file.
fn stable_clone_owner(
    before_paths: &[NodeIndex],
    after_paths: &[NodeIndex],
    before: &Side<'_>,
    after: &Side<'_>,
) -> Option<(NodeIndex, NodeIndex)> {
    if before_paths.is_empty() || after_paths.is_empty() {
        return None;
    }
    if let Some(owner) = shared_owner(before, before_paths, after_paths) {
        return Some((owner, before.counterpart(owner)?));
    }
    let mut after_by_identity: HashMap<&FileIdentity, Vec<NodeIndex>> = HashMap::new();
    for &path in after_paths {
        if let Some(identity) = after.identity(path) {
            after_by_identity.entry(identity).or_default().push(path);
        }
    }
    let renamed: Vec<NodeIndex> = before_paths
        .iter()
        .copied()
        .filter(|&path| {
            before
                .identity(path)
                .is_some_and(|identity| after_by_identity.contains_key(identity))
        })
        .collect();
    let owner = before.first_by_path(&renamed)?;
    let counterpart = after.first_by_path(after_by_identity.get(before.identity(owner)?)?)?;
    Some((owner, counterpart))
}

/// Group members back to back, so that many small groups need no lists of
/// their own.
struct Members {
    starts: Vec<usize>,
    indices: Vec<NodeIndex>,
}

impl Members {
    fn new(indices: &[NodeIndex], groups: &[usize], group_count: usize) -> Self {
        let mut starts = vec![0; group_count + 1];
        for &group in groups {
            starts[group + 1] += 1;
        }
        for group in 0..group_count {
            starts[group + 1] += starts[group];
        }
        let mut ends = starts.clone();
        let mut grouped = vec![NodeIndex::from_raw(0); indices.len()];
        for (&index, &group) in indices.iter().zip(groups) {
            grouped[ends[group]] = index;
            ends[group] += 1;
        }
        Self {
            starts,
            indices: grouped,
        }
    }

    fn group(&self, group: usize) -> &[NodeIndex] {
        &self.indices[self.starts[group]..self.starts[group + 1]]
    }
}

/// Clone members of both snapshots by group. A hard-linked member stands for
/// all of its links through their owner.
struct CloneGroups {
    count: usize,
    before: Members,
    after: Members,
}

impl CloneGroups {
    fn new(before: &Side<'_>, after: &Side<'_>, owners: &Owners<'_>) -> Self {
        let mut group_by_identity: HashMap<CloneIdentity, usize> = HashMap::new();
        let mut groups_of = |side: &Side<'_>| -> Vec<usize> {
            side.clone_members
                .iter()
                .map(|member| {
                    let next = group_by_identity.len();
                    match group_by_identity.entry(member.identity) {
                        Entry::Occupied(entry) => *entry.get(),
                        Entry::Vacant(entry) => *entry.insert(next),
                    }
                })
                .collect()
        };
        let before_groups = groups_of(before);
        let after_groups = groups_of(after);
        let count = group_by_identity.len();
        Self {
            count,
            before: Members::new(&representatives(before, &owners.before), &before_groups, count),
            after: Members::new(&representatives(after, &owners.after), &after_groups, count),
        }
    }

    /// Identities to look for in the snapshot that no longer lists a group.
    fn identities_missing<'a>(
        &self,
        groups: &Members,
        others: &Members,
        side: &Side<'a>,
    ) -> HashSet<&'a FileIdentity> {
        (0..self.count)
            .filter(|&group| others.group(group).is_empty())
            .flat_map(|group| groups.group(group))
            .filter_map(|&index| side.identity(index))
            .collect()
    }
}

fn representatives(side: &Side<'_>, owners: &LinkOwners<'_>) -> Vec<NodeIndex> {
    let filter = IdentityFilter::new(owners.keys().copied());
    side.clone_members
        .iter()
        .map(|member| {
            side.identity(member.index)
                .filter(|identity| filter.may_contain(identity))
                .and_then(|identity| owners.get(identity).copied())
                .unwrap_or(member.index)
        })
        .collect()
}

/// Rules out most identities without hashing them, since few files are linked.
struct IdentityFilter([u64; 1_024]);

impl IdentityFilter {
    fn new<'a>(identities: impl Iterator<Item = &'a FileIdentity>) -> Self {
        let mut words = [0; 1_024];
        for identity in identities {
            if let FileIdentity::FileSystem { inode, .. } = identity {
                words[Self::word(*inode)] |= 1 << (inode & 63);
            }
        }
        Self(words)
    }

    #[allow(clippy::cast_possible_truncation)]
    const fn word(inode: u64) -> usize {
        (inode >> 6 & 1_023) as usize
    }

    fn may_contain(&self, identity: &FileIdentity) -> bool {
        match identity {
            FileIdentity::FileSystem { inode, .. } => self.0[Self::word(*inode)] & 1 << (inode & 63) != 0,
            FileIdentity::ResourceIdentifier { .. } => true,
        }
    }
}

/// Membership tests for groups that are nearly always tiny.
enum NodeGroup<'a> {
    Few(&'a [NodeIndex]),
    Many(HashSet<NodeIndex>),
}

impl<'a> NodeGroup<'a> {
    fn new(indices: &'a [NodeIndex]) -> Self {
        if indices.len() > 16 {
            Self::Many(indices.iter().copied().collect())
        } else {
            Self::Few(indices)
        }
    }

    fn contains(&self, index: NodeIndex) -> bool {
        match self {
            Self::Few(indices) => indices.contains(&index),
            Self::Many(indices) => indices.contains(&index),
        }
    }
}
