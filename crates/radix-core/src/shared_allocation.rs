//! Port of `SharedAllocationOwnerAccumulator` and `SharedAllocationDeduplicator`
//! (Swift reference `ab8568d`).
//!
//! Hard links share every fork, so all links of one inode are charged to a
//! single path: the lexicographically smallest one, with the owner node ID as
//! the tie-breaker. The other links lose their whole allocation. Then each
//! APFS clone group's shared data-fork allocation is charged to one distinct
//! inode, and the others lose their data-fork allocation, which keeps any
//! allocation that belongs only to a clone's resource fork.
//!
//! The winner and the corrections depend only on the set of claims, never on
//! the order they arrive in, so parallel and serial scans agree.
//!
//! Standalone clone claims are reduced without keeping per-file identities:
//! callers record each standalone entry once, and merge only accumulators
//! whose standalone entries are disjoint.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::cancel::{Cancelled, check_every_256};
use crate::math::adding_clamped;
use crate::record::{CloneIdentity, FileIdentity, FileNodeRecord};
use crate::text::swift_string_cmp;
use crate::tree::NodeIndex;

/// One entry's claim on storage it may share with other entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedAllocationClaim {
    pub hard_link_identity: Option<FileIdentity>,
    pub clone_identity: Option<CloneIdentity>,
    pub owner_node_id: String,
    pub path: String,
    pub allocated_size: i64,
    /// The data-fork allocation, clamped to `0..=max(allocated_size, 0)`.
    pub clone_allocated_size: i64,
    /// How many paths the file has; 1 unless [`Self::with_link_count`] says.
    pub link_count: u64,
}

impl SharedAllocationClaim {
    /// Builds a claim, clamping the clone (data-fork) size as Swift does.
    #[must_use]
    pub fn new(
        hard_link_identity: Option<FileIdentity>,
        clone_identity: Option<CloneIdentity>,
        owner_node_id: impl Into<String>,
        path: impl Into<String>,
        allocated_size: i64,
        clone_allocated_size: i64,
    ) -> Self {
        Self {
            hard_link_identity,
            clone_identity,
            owner_node_id: owner_node_id.into(),
            path: path.into(),
            allocated_size,
            clone_allocated_size: clone_allocated_size.max(0).min(allocated_size.max(0)),
            link_count: 1,
        }
    }

    /// The claim of a file with `link_count` paths.
    #[must_use]
    pub const fn with_link_count(mut self, link_count: u64) -> Self {
        self.link_count = link_count;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CloneWinner {
    owner_node_id: String,
    path: String,
    clone_allocated_size: i64,
}

impl CloneWinner {
    fn from_claim(claim: &SharedAllocationClaim) -> Self {
        Self {
            owner_node_id: claim.owner_node_id.clone(),
            path: claim.path.clone(),
            clone_allocated_size: claim.clone_allocated_size,
        }
    }
}

/// Smallest path wins; equal paths fall back to the owner node ID (Swift `String` order).
fn precedes(lhs_path: &str, lhs_owner: &str, rhs_path: &str, rhs_owner: &str) -> bool {
    match swift_string_cmp(lhs_path, rhs_path) {
        Ordering::Equal => swift_string_cmp(lhs_owner, rhs_owner) == Ordering::Less,
        ordering => ordering == Ordering::Less,
    }
}

fn add_correction(corrections: &mut HashMap<String, i64>, owner: &str, size: i64) {
    match corrections.get_mut(owner) {
        Some(total) => *total = adding_clamped(*total, size),
        None => {
            corrections.insert(owner.to_owned(), adding_clamped(0, size));
        }
    }
}

fn record_clone_correction(
    identity: CloneIdentity,
    winner: CloneWinner,
    winner_by_identity: &mut HashMap<CloneIdentity, CloneWinner>,
    corrections: &mut HashMap<String, i64>,
) {
    let Some(current) = winner_by_identity.get_mut(&identity) else {
        winner_by_identity.insert(identity, winner);
        return;
    };
    if precedes(
        &winner.path,
        &winner.owner_node_id,
        &current.path,
        &current.owner_node_id,
    ) {
        add_correction(corrections, &current.owner_node_id, current.clone_allocated_size);
        *current = winner;
    } else {
        add_correction(corrections, &winner.owner_node_id, winner.clone_allocated_size);
    }
}

/// How many paths of a hard-linked file are known.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HardLinkPaths {
    link_count: u64,
    known_path_count: i64,
}

impl HardLinkPaths {
    /// One known path of a file that has `link_count`.
    #[must_use]
    pub const fn one_of(link_count: u64) -> Self {
        Self {
            link_count,
            known_path_count: 1,
        }
    }

    /// Adds other known paths of the same file.
    pub fn add(&mut self, other: Self) {
        self.link_count = self.link_count.max(other.link_count);
        self.known_path_count = self.known_path_count.saturating_add(other.known_path_count);
    }

    /// How many more paths the file has.
    #[must_use]
    pub fn missing_path_count(self) -> i64 {
        i64::try_from(self.link_count)
            .unwrap_or(i64::MAX)
            .saturating_sub(self.known_path_count)
    }
}

/// Reduces shared-allocation claims to per-owner allocation corrections.
#[derive(Debug, Clone, Default)]
pub struct SharedAllocationOwnerAccumulator {
    /// Claims of members hidden inside a package or auto-summary. Kept only
    /// in those partials (never scan-wide): even a zero-byte hard link can
    /// grow through a hidden alias after the scan. The Swift app also rebuilds
    /// this state from them, through `radix-ffi`.
    summarized_members: Vec<SharedAllocationClaim>,
    hard_link_winner_by_identity: HashMap<FileIdentity, SharedAllocationClaim>,
    standalone_clone_winner_by_identity: HashMap<CloneIdentity, CloneWinner>,
    hard_link_duplicate_by_owner: HashMap<String, i64>,
    standalone_clone_duplicate_by_owner: HashMap<String, i64>,
}

impl SharedAllocationOwnerAccumulator {
    /// An empty accumulator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records each claim in turn.
    #[must_use]
    pub fn from_claims(claims: impl IntoIterator<Item = SharedAllocationClaim>) -> Self {
        let mut accumulator = Self::new();
        for claim in claims {
            accumulator.record(claim);
        }
        accumulator
    }

    /// Whether no hard-link or clone state was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.hard_link_winner_by_identity.is_empty() && self.standalone_clone_winner_by_identity.is_empty()
    }

    /// Claims of summarized members, in no particular order.
    #[must_use]
    pub fn summarized_members(&self) -> &[SharedAllocationClaim] {
        &self.summarized_members
    }

    /// The known paths of each hard-linked file among the summarized members.
    #[must_use]
    pub fn summarized_hard_links(&self) -> HashMap<&FileIdentity, HardLinkPaths> {
        let mut files: HashMap<&FileIdentity, HardLinkPaths> = HashMap::new();
        for claim in &self.summarized_members {
            if let Some(identity) = &claim.hard_link_identity {
                files
                    .entry(identity)
                    .or_default()
                    .add(HardLinkPaths::one_of(claim.link_count));
            }
        }
        files
    }

    /// The clone groups with a member here.
    #[must_use]
    pub fn clone_identities(&self) -> HashSet<CloneIdentity> {
        self.standalone_clone_winner_by_identity
            .keys()
            .copied()
            .chain(
                self.hard_link_winner_by_identity
                    .values()
                    .filter_map(|claim| claim.clone_identity),
            )
            .collect()
    }

    /// Records a claim of an entry hidden inside a summarized directory.
    pub fn record_summarized_member(&mut self, claim: SharedAllocationClaim) {
        self.summarized_members.push(claim.clone());
        self.record(claim);
    }

    /// Merges a summary partial, including its summarized members.
    pub fn merge_summary_partial(&mut self, other: &Self) {
        self.summarized_members
            .extend(other.summarized_members.iter().cloned());
        self.merge(other);
    }

    /// Records one claim. Claims with no positive allocation are ignored.
    pub fn record(&mut self, claim: SharedAllocationClaim) {
        if claim.allocated_size <= 0 {
            return;
        }
        if let Some(identity) = claim.hard_link_identity.clone() {
            self.record_hard_link(claim, identity);
        } else if let Some(identity) = claim.clone_identity
            && claim.clone_allocated_size > 0
        {
            record_clone_correction(
                identity,
                CloneWinner::from_claim(&claim),
                &mut self.standalone_clone_winner_by_identity,
                &mut self.standalone_clone_duplicate_by_owner,
            );
        }
    }

    /// Merges disjoint local state without reconstructing discarded claims.
    pub fn merge(&mut self, other: &Self) {
        for (owner, size) in &other.hard_link_duplicate_by_owner {
            add_correction(&mut self.hard_link_duplicate_by_owner, owner, *size);
        }
        for (owner, size) in &other.standalone_clone_duplicate_by_owner {
            add_correction(&mut self.standalone_clone_duplicate_by_owner, owner, *size);
        }
        for winner in other.hard_link_winner_by_identity.values() {
            self.record(winner.clone());
        }
        for (identity, winner) in &other.standalone_clone_winner_by_identity {
            record_clone_correction(
                *identity,
                winner.clone(),
                &mut self.standalone_clone_winner_by_identity,
                &mut self.standalone_clone_duplicate_by_owner,
            );
        }
    }

    fn record_hard_link(&mut self, claim: SharedAllocationClaim, identity: FileIdentity) {
        let Some(current) = self.hard_link_winner_by_identity.get_mut(&identity) else {
            self.hard_link_winner_by_identity.insert(identity, claim);
            return;
        };
        let loser = if precedes(
            &claim.path,
            &claim.owner_node_id,
            &current.path,
            &current.owner_node_id,
        ) {
            std::mem::replace(current, claim)
        } else {
            claim
        };
        add_correction(
            &mut self.hard_link_duplicate_by_owner,
            &loser.owner_node_id,
            loser.allocated_size,
        );
    }

    /// The allocation each owner must give up. `check` runs before every
    /// 256th item of each traversal.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn duplicate_allocated_size_by_owner(
        &self,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<HashMap<String, i64>, Cancelled> {
        let mut corrections = self.hard_link_duplicate_by_owner.clone();
        for (offset, (owner, size)) in self.standalone_clone_duplicate_by_owner.iter().enumerate() {
            check_every_256(offset, &mut check)?;
            add_correction(&mut corrections, owner, *size);
        }
        // Each hard-linked inode enters clone accounting once, through its winning path.
        let mut hard_link_clone_winner_by_identity: HashMap<CloneIdentity, CloneWinner> = HashMap::new();
        for (offset, claim) in self.hard_link_winner_by_identity.values().enumerate() {
            check_every_256(offset, &mut check)?;
            let Some(identity) = claim.clone_identity else {
                continue;
            };
            if claim.clone_allocated_size <= 0 {
                continue;
            }
            if !hard_link_clone_winner_by_identity.contains_key(&identity)
                && let Some(standalone) = self.standalone_clone_winner_by_identity.get(&identity)
            {
                hard_link_clone_winner_by_identity.insert(identity, standalone.clone());
            }
            record_clone_correction(
                identity,
                CloneWinner::from_claim(claim),
                &mut hard_link_clone_winner_by_identity,
                &mut corrections,
            );
        }
        Ok(corrections)
    }
}

/// Allocation facts about a scanned entry, enough to build its claim.
#[derive(Debug, Clone, Copy)]
pub struct EntryAllocation<'a> {
    pub is_directory: bool,
    pub is_symbolic_link: bool,
    pub link_count: u64,
    pub file_identity: Option<&'a FileIdentity>,
    pub clone_identity: Option<CloneIdentity>,
    pub allocated_size: i64,
    pub data_allocated_size: i64,
}

/// The claim of a scanned entry, if it can share storage. `path` is only
/// evaluated for hard links and clones.
pub fn claim_for_entry(
    entry: &EntryAllocation<'_>,
    owner_node_id: &str,
    path: impl FnOnce() -> String,
) -> Option<SharedAllocationClaim> {
    if entry.is_directory || entry.is_symbolic_link {
        return None;
    }
    let hard_link_identity = entry.file_identity.filter(|_| entry.link_count > 1).cloned();
    if hard_link_identity.is_none() && entry.clone_identity.is_none() {
        return None;
    }
    Some(
        SharedAllocationClaim::new(
            hard_link_identity,
            entry.clone_identity,
            owner_node_id,
            path(),
            entry.allocated_size,
            entry.data_allocated_size,
        )
        .with_link_count(entry.link_count),
    )
}

/// The claim of a tree node, if it can share storage. Uses the node's
/// unduplicated size, so claims can be recomputed after earlier corrections.
#[must_use]
pub fn claim_for_node(node: &FileNodeRecord) -> Option<SharedAllocationClaim> {
    if node.is_directory || node.is_symbolic_link || node.is_synthetic {
        return None;
    }
    let hard_link_identity = node
        .file_identity
        .as_ref()
        .filter(|_| node.link_count > 1)
        .cloned();
    if hard_link_identity.is_none() && node.clone_identity.is_none() {
        return None;
    }
    Some(
        SharedAllocationClaim::new(
            hard_link_identity,
            node.clone_identity,
            node.id.as_str(),
            node.path.as_str(),
            node.unduplicated_allocated_size,
            node.data_allocated_size,
        )
        .with_link_count(node.link_count),
    )
}

/// `node` with `duplicate_allocated_size` removed, never below `minimum_allocated_size`.
#[must_use]
pub fn deduplicated_node(
    mut node: FileNodeRecord,
    duplicate_allocated_size: i64,
    minimum_allocated_size: i64,
) -> FileNodeRecord {
    node.allocated_size =
        minimum_allocated_size.max(node.allocated_size.saturating_sub(duplicate_allocated_size));
    node
}

/// The claims hidden inside an opaque (package or auto-summarized) directory
/// and that directory's own allocation floor.
#[derive(Debug, Clone)]
pub struct AllocationSummary {
    claims: SharedAllocationOwnerAccumulator,
    minimum_allocated_size: i64,
}

impl AllocationSummary {
    /// `None` when there are no summarized members or no floor.
    #[must_use]
    pub fn new(
        claims: SharedAllocationOwnerAccumulator,
        minimum_allocated_size: Option<i64>,
    ) -> Option<Self> {
        if claims.summarized_members.is_empty() {
            return None;
        }
        Some(Self {
            claims,
            minimum_allocated_size: minimum_allocated_size?,
        })
    }

    #[must_use]
    pub const fn claims(&self) -> &SharedAllocationOwnerAccumulator {
        &self.claims
    }

    #[must_use]
    pub const fn minimum_allocated_size(&self) -> i64 {
        self.minimum_allocated_size
    }
}

/// Summaries by directory node ID, shared between store versions.
pub type AllocationSummaries = HashMap<String, Arc<AllocationSummary>>;

/// Recomputes allocated sizes for every claim in a tree.
#[derive(Debug, Clone, Default)]
pub struct Rebalancer {
    accumulator: SharedAllocationOwnerAccumulator,
    claim_node_indices: Vec<NodeIndex>,
    summaries: AllocationSummaries,
}

impl Rebalancer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a node: a file's own claim, or a summarized directory's hidden claims.
    pub fn include(
        &mut self,
        node: &FileNodeRecord,
        index: NodeIndex,
        source_summaries: &AllocationSummaries,
    ) {
        if node.is_directory {
            let Some(summary) = source_summaries.get(&node.id) else {
                return;
            };
            self.accumulator.merge(&summary.claims);
            self.summaries.insert(node.id.clone(), Arc::clone(summary));
        } else if let Some(claim) = claim_for_node(node) {
            self.accumulator.record(claim);
        } else {
            return;
        }
        self.claim_node_indices.push(index);
    }

    /// Summaries of the included directories.
    #[must_use]
    pub const fn summaries(&self) -> &AllocationSummaries {
        &self.summaries
    }

    /// Takes the summaries of the included directories.
    #[must_use]
    pub fn into_summaries(self) -> AllocationSummaries {
        self.summaries
    }

    /// New allocated sizes for the included nodes whose size changes.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn allocated_size_replacements<'n>(
        &self,
        node_at: impl Fn(NodeIndex) -> &'n FileNodeRecord,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Vec<(NodeIndex, i64)>, Cancelled> {
        if self.accumulator.is_empty() {
            return Ok(Vec::new());
        }
        let duplicates = self.accumulator.duplicate_allocated_size_by_owner(&mut check)?;
        let mut replacements = Vec::new();
        for (offset, &index) in self.claim_node_indices.iter().enumerate() {
            check_every_256(offset, &mut check)?;
            let node = node_at(index);
            let minimum = if node.is_directory {
                self.summaries
                    .get(&node.id)
                    .map_or(0, |summary| summary.minimum_allocated_size)
            } else {
                0
            };
            let duplicate = duplicates.get(&node.id).copied().unwrap_or(0);
            let allocated_size = minimum.max(node.unduplicated_allocated_size.saturating_sub(duplicate));
            if allocated_size != node.allocated_size {
                replacements.push((index, allocated_size));
            }
        }
        Ok(replacements)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cancel::never;
    use crate::record::RecordSpec;

    fn claim(identity: &FileIdentity, owner: &str, path: &str, size: i64) -> SharedAllocationClaim {
        SharedAllocationClaim::new(Some(identity.clone()), None, owner, path, size, 0)
    }

    fn clone_claim(
        hard_link: Option<&FileIdentity>,
        clone: CloneIdentity,
        owner: &str,
        path: Option<&str>,
        total: i64,
        data: i64,
    ) -> SharedAllocationClaim {
        SharedAllocationClaim::new(
            hard_link.cloned(),
            Some(clone),
            owner,
            path.unwrap_or(owner),
            total,
            data,
        )
    }

    fn clone_id(device: u64, clone_id: u64) -> CloneIdentity {
        CloneIdentity { device, clone_id }
    }

    fn duplicates(accumulator: &SharedAllocationOwnerAccumulator) -> HashMap<String, i64> {
        accumulator
            .duplicate_allocated_size_by_owner(never)
            .expect("never cancels")
    }

    fn map(entries: &[(&str, i64)]) -> HashMap<String, i64> {
        entries
            .iter()
            .map(|(owner, size)| ((*owner).to_owned(), *size))
            .collect()
    }

    fn counting_check(
        cancel_at: usize,
    ) -> (
        impl FnMut() -> Result<(), Cancelled>,
        std::rc::Rc<std::cell::Cell<usize>>,
    ) {
        let count = std::rc::Rc::new(std::cell::Cell::new(0));
        let counter = std::rc::Rc::clone(&count);
        let check = move || {
            counter.set(counter.get() + 1);
            if counter.get() == cancel_at {
                Err(Cancelled)
            } else {
                Ok(())
            }
        };
        (check, count)
    }

    #[test]
    fn winner_and_corrections_are_independent_of_arrival_order() {
        let identity = FileIdentity::file_system(1, 42);
        let winner = claim(&identity, "/owner-a", "/a", 100);
        let tied = claim(&identity, "/owner-b", "/a", 100);
        let later = claim(&identity, "/owner-z", "/z", 100);
        let orders = [
            [&winner, &tied, &later],
            [&winner, &later, &tied],
            [&tied, &winner, &later],
            [&tied, &later, &winner],
            [&later, &winner, &tied],
            [&later, &tied, &winner],
        ];
        for order in orders {
            let mut accumulator = SharedAllocationOwnerAccumulator::new();
            for (index, claim) in order.into_iter().enumerate() {
                accumulator.record(claim.clone());
                if index == 0 {
                    assert!(duplicates(&accumulator).is_empty());
                }
            }
            assert_eq!(
                duplicates(&accumulator),
                map(&[("/owner-b", 100), ("/owner-z", 100)])
            );
        }
    }

    #[test]
    fn merging_local_accumulators_assigns_corrections_in_either_order() {
        let first_identity = FileIdentity::file_system(3, 10);
        let second_identity = FileIdentity::file_system(3, 11);
        let first = SharedAllocationOwnerAccumulator::from_claims([
            claim(&first_identity, "/package-a/z", "/z", 64),
            claim(&first_identity, "/package-a/y", "/y", 64),
            claim(&second_identity, "/shared-owner", "/b", 32),
        ]);
        let second = SharedAllocationOwnerAccumulator::from_claims([
            claim(&first_identity, "/package-b/a", "/a", 64),
            claim(&second_identity, "/shared-owner", "/c", 32),
        ]);
        let mut forward = first.clone();
        forward.merge(&second);
        let mut reverse = second;
        reverse.merge(&first);
        let expected = map(&[("/package-a/y", 64), ("/package-a/z", 64), ("/shared-owner", 32)]);
        assert_eq!(duplicates(&forward), expected);
        assert_eq!(duplicates(&reverse), expected);
    }

    #[test]
    fn nonpositive_claims_do_not_create_owners_or_corrections() {
        let identity = FileIdentity::file_system(4, 9);
        let accumulator = SharedAllocationOwnerAccumulator::from_claims([
            claim(&identity, "/zero", "/zero", 0),
            claim(&identity, "/negative", "/negative", -1),
        ]);
        assert!(accumulator.is_empty());
        assert!(duplicates(&accumulator).is_empty());
    }

    #[test]
    fn repeated_hard_link_claims_count_each_duplicate() {
        let identity = FileIdentity::file_system(5, 20);
        let repeated = claim(&identity, "/owner", "/file", 128);
        let accumulator =
            SharedAllocationOwnerAccumulator::from_claims([repeated.clone(), repeated.clone(), repeated]);
        assert_eq!(duplicates(&accumulator), map(&[("/owner", 256)]));
    }

    #[test]
    fn hard_link_corrections_saturate_and_merge_clamped_totals() {
        let first_identity = FileIdentity::file_system(10, 1);
        let second_identity = FileIdentity::file_system(10, 2);
        let first = SharedAllocationOwnerAccumulator::from_claims(
            ["/a", "/b", "/e"].map(|path| claim(&first_identity, "/owner", path, i64::MAX)),
        );
        let second = SharedAllocationOwnerAccumulator::from_claims(
            ["/c", "/d"].map(|path| claim(&second_identity, "/owner", path, i64::MAX)),
        );
        assert_eq!(duplicates(&first), map(&[("/owner", i64::MAX)]));
        let mut merged = first;
        merged.merge(&second);
        assert_eq!(duplicates(&merged), map(&[("/owner", i64::MAX)]));
    }

    #[test]
    fn clone_corrections_and_materialized_map_combination_saturate() {
        let group = clone_id(11, 1);
        let clones = SharedAllocationOwnerAccumulator::from_claims([
            clone_claim(None, group, "/winner", Some("/a"), i64::MAX, i64::MAX),
            clone_claim(None, group, "/loser", Some("/b"), i64::MAX, i64::MAX),
            clone_claim(None, group, "/loser", Some("/c"), i64::MAX, i64::MAX),
        ]);
        assert_eq!(duplicates(&clones), map(&[("/loser", i64::MAX)]));

        let hard_link = FileIdentity::file_system(11, 2);
        let combined = SharedAllocationOwnerAccumulator::from_claims([
            claim(&hard_link, "/shared", "/a", i64::MAX),
            claim(&hard_link, "/shared", "/b", i64::MAX),
            clone_claim(None, clone_id(11, 3), "/winner", Some("/c"), 1, 1),
            clone_claim(None, clone_id(11, 3), "/shared", Some("/d"), i64::MAX, i64::MAX),
        ]);
        assert_eq!(duplicates(&combined), map(&[("/shared", i64::MAX)]));

        let first_group = SharedAllocationOwnerAccumulator::from_claims(["/a", "/b"].map(|path| {
            clone_claim(
                None,
                clone_id(12, 1),
                "/clone-owner",
                Some(path),
                i64::MAX,
                i64::MAX,
            )
        }));
        let second_group = SharedAllocationOwnerAccumulator::from_claims(["/c", "/d"].map(|path| {
            clone_claim(
                None,
                clone_id(12, 2),
                "/clone-owner",
                Some(path),
                i64::MAX,
                i64::MAX,
            )
        }));
        let mut merged = first_group.clone();
        merged.merge(&second_group);
        assert_eq!(duplicates(&first_group), map(&[("/clone-owner", i64::MAX)]));
        assert_eq!(duplicates(&merged), map(&[("/clone-owner", i64::MAX)]));
    }

    #[test]
    fn correction_materialization_checks_cancellation_during_traversal() {
        let accumulator = SharedAllocationOwnerAccumulator::from_claims((0..512u64).map(|index| {
            claim(
                &FileIdentity::file_system(6, index),
                &format!("/owner-{index}"),
                &format!("/file-{index}"),
                1,
            )
        }));
        let (check, count) = counting_check(2);
        assert_eq!(
            accumulator.duplicate_allocated_size_by_owner(check),
            Err(Cancelled)
        );
        assert_eq!(count.get(), 2);
    }

    #[test]
    fn standalone_clone_correction_materialization_checks_cancellation_during_traversal() {
        let accumulator = SharedAllocationOwnerAccumulator::from_claims((0..512u64).flat_map(|index| {
            let group = clone_id(7, index);
            [
                clone_claim(
                    None,
                    group,
                    &format!("/winner-{index}"),
                    Some(&format!("/a-{index}")),
                    1,
                    1,
                ),
                clone_claim(
                    None,
                    group,
                    &format!("/loser-{index}"),
                    Some(&format!("/z-{index}")),
                    1,
                    1,
                ),
            ]
        }));
        let (check, count) = counting_check(2);
        assert_eq!(
            accumulator.duplicate_allocated_size_by_owner(check),
            Err(Cancelled)
        );
        assert_eq!(count.get(), 2);
    }

    #[test]
    fn mixed_clone_correction_checks_cancellation_during_hard_link_reduction() {
        let accumulator = SharedAllocationOwnerAccumulator::from_claims((0..768u64).flat_map(|index| {
            let group = clone_id(8, index);
            let hard_link = FileIdentity::file_system(8, index * 2);
            [
                clone_claim(
                    None,
                    group,
                    &format!("/standalone-{index}"),
                    Some(&format!("/a-{index}")),
                    1,
                    1,
                ),
                clone_claim(
                    Some(&hard_link),
                    group,
                    &format!("/hard-link-{index}"),
                    Some(&format!("/z-{index}")),
                    1,
                    1,
                ),
            ]
        }));
        let (check, count) = counting_check(3);
        assert_eq!(
            accumulator.duplicate_allocated_size_by_owner(check),
            Err(Cancelled)
        );
        assert_eq!(count.get(), 3);
    }

    #[test]
    fn zero_data_clone_does_not_create_clone_accounting_state() {
        let group = clone_id(9, 1);
        let standalone = SharedAllocationOwnerAccumulator::from_claims([clone_claim(
            None,
            group,
            "/standalone",
            None,
            32,
            0,
        )]);
        let hard_link = FileIdentity::file_system(9, 2);
        let hard_linked = SharedAllocationOwnerAccumulator::from_claims([clone_claim(
            Some(&hard_link),
            group,
            "/hard-link",
            None,
            32,
            0,
        )]);
        assert!(standalone.is_empty());
        assert!(duplicates(&standalone).is_empty());
        assert!(!hard_linked.is_empty());
        assert!(duplicates(&hard_linked).is_empty());
    }

    #[test]
    fn hard_linked_clone_enters_clone_accounting_only_once() {
        let file = FileIdentity::file_system(1, 10);
        let group = clone_id(1, 99);
        let accumulator = SharedAllocationOwnerAccumulator::from_claims([
            clone_claim(Some(&file), group, "/a-source", None, 100, 80),
            clone_claim(Some(&file), group, "/b-hard-link", None, 100, 80),
            clone_claim(None, group, "/z-clone", None, 130, 80),
        ]);
        assert_eq!(
            duplicates(&accumulator),
            map(&[("/b-hard-link", 100), ("/z-clone", 80)])
        );
    }

    #[test]
    fn standalone_clone_wins_across_multiple_hard_linked_inodes() {
        let group = clone_id(1, 100);
        let first = FileIdentity::file_system(1, 20);
        let second = FileIdentity::file_system(1, 21);
        let accumulator = SharedAllocationOwnerAccumulator::from_claims([
            clone_claim(Some(&first), group, "/hard-link-b", Some("/b"), 100, 80),
            clone_claim(Some(&second), group, "/hard-link-c", Some("/c"), 130, 80),
            clone_claim(Some(&second), group, "/hard-link-d", Some("/d"), 130, 80),
            clone_claim(None, group, "/standalone-a", Some("/a"), 110, 80),
        ]);
        assert_eq!(
            duplicates(&accumulator),
            map(&[("/hard-link-b", 80), ("/hard-link-c", 80), ("/hard-link-d", 130)])
        );
    }

    #[test]
    fn standalone_clone_group_accumulates_losers() {
        let group = clone_id(1, 99);
        let claims: Vec<_> = (0..10_000)
            .map(|index| {
                clone_claim(
                    None,
                    group,
                    "/summary",
                    Some(&format!("/file-{index:05}")),
                    130,
                    80,
                )
            })
            .collect();
        let accumulator = SharedAllocationOwnerAccumulator::from_claims(claims.into_iter().rev());
        assert_eq!(duplicates(&accumulator), map(&[("/summary", 9_999 * 80)]));
    }

    #[test]
    fn standalone_clone_merge_assigns_corrections_in_either_order() {
        for data in [80, i64::MAX] {
            let group = clone_id(2, 7);
            let total = data.max(100);
            let first = SharedAllocationOwnerAccumulator::from_claims([
                clone_claim(None, group, "/summary-a", Some("/z"), total, data),
                clone_claim(None, group, "/summary-a", Some("/y"), total, data),
            ]);
            let second = SharedAllocationOwnerAccumulator::from_claims([clone_claim(
                None,
                group,
                "/summary-b",
                Some("/a"),
                total,
                data,
            )]);
            let mut forward = first.clone();
            forward.merge(&second);
            let mut reverse = second;
            reverse.merge(&first);
            let expected = map(&[("/summary-a", if data == i64::MAX { i64::MAX } else { 160 })]);
            assert_eq!(duplicates(&forward), expected);
            assert_eq!(duplicates(&reverse), expected);
        }
    }

    #[test]
    fn claim_evaluates_path_only_for_shared_allocation_candidates() {
        let identity = FileIdentity::file_system(1, 42);
        let mut evaluations = 0;
        let mut entry = EntryAllocation {
            is_directory: false,
            is_symbolic_link: false,
            link_count: 1,
            file_identity: Some(&identity),
            clone_identity: None,
            allocated_size: 100,
            data_allocated_size: 100,
        };
        let ordinary = claim_for_entry(&entry, "/root", || {
            evaluations += 1;
            "/root/file.bin".to_owned()
        });
        assert!(ordinary.is_none());
        assert_eq!(evaluations, 0);

        entry.link_count = 2;
        let hard_link = claim_for_entry(&entry, "/root", || {
            evaluations += 1;
            "/root/file.bin".to_owned()
        })
        .expect("hard link claims");
        assert_eq!(evaluations, 1);
        assert_eq!(hard_link.path, "/root/file.bin");
        assert_eq!(hard_link.hard_link_identity, Some(identity));
    }

    fn file(
        id: &str,
        allocated: i64,
        unduplicated: Option<i64>,
        identity: Option<FileIdentity>,
    ) -> FileNodeRecord {
        FileNodeRecord::new(RecordSpec {
            id: id.to_owned(),
            path: id.to_owned(),
            name: id.rsplit('/').next().unwrap_or(id).to_owned(),
            allocated_size: allocated,
            unduplicated_allocated_size: unduplicated,
            logical_size: allocated,
            descendant_file_count: 1,
            file_identity: identity,
            link_count: 2,
            ..RecordSpec::default()
        })
    }

    #[test]
    fn rebalancer_restores_promoted_owner_and_charges_losers() {
        let identity = FileIdentity::file_system(1, 43);
        // The winner was removed; the remaining former loser is promoted.
        let promoted = file("/root/B/z.bin", 0, Some(100), Some(identity.clone()));
        let mut rebalancer = Rebalancer::new();
        rebalancer.include(&promoted, NodeIndex::from_raw(0), &AllocationSummaries::new());
        let nodes = [promoted];
        let replacements = rebalancer
            .allocated_size_replacements(|index| &nodes[index.as_usize()], never)
            .expect("never cancels");
        assert_eq!(replacements, vec![(NodeIndex::from_raw(0), 100)]);

        // With both links present, only the larger path loses its allocation.
        let winner = file("/root/A/a.bin", 0, Some(100), Some(identity.clone()));
        let loser = file("/root/B/z.bin", 100, None, Some(identity));
        let nodes = [winner, loser];
        let mut rebalancer = Rebalancer::new();
        for (index, node) in nodes.iter().enumerate() {
            rebalancer.include(
                node,
                NodeIndex::from_raw(u32::try_from(index).unwrap()),
                &AllocationSummaries::new(),
            );
        }
        let replacements = rebalancer
            .allocated_size_replacements(|index| &nodes[index.as_usize()], never)
            .expect("never cancels");
        assert_eq!(
            replacements,
            vec![(NodeIndex::from_raw(0), 100), (NodeIndex::from_raw(1), 0)]
        );
    }

    #[test]
    fn rebalancer_keeps_summary_floor() {
        let identity = FileIdentity::file_system(1, 44);
        let mut hidden = SharedAllocationOwnerAccumulator::new();
        hidden.record_summarized_member(claim(&identity, "/root/pkg", "/root/pkg/z.bin", 100));
        let summary = AllocationSummary::new(hidden, Some(10)).expect("has members");
        let summaries: AllocationSummaries = [("/root/pkg".to_owned(), Arc::new(summary))].into();
        let package = FileNodeRecord::new(RecordSpec {
            id: "/root/pkg".to_owned(),
            path: "/root/pkg".to_owned(),
            is_directory: true,
            allocated_size: 100,
            ..RecordSpec::default()
        });
        let visible = file("/root/a.bin", 100, None, Some(identity));
        let nodes = [package, visible];
        let mut rebalancer = Rebalancer::new();
        for (index, node) in nodes.iter().enumerate() {
            rebalancer.include(
                node,
                NodeIndex::from_raw(u32::try_from(index).unwrap()),
                &summaries,
            );
        }
        assert!(rebalancer.summaries().contains_key("/root/pkg"));
        let replacements = rebalancer
            .allocated_size_replacements(|index| &nodes[index.as_usize()], never)
            .expect("never cancels");
        // "/root/a.bin" < "/root/pkg/z.bin": the package loses down to its floor.
        assert_eq!(replacements, vec![(NodeIndex::from_raw(0), 10)]);
        assert!(AllocationSummary::new(SharedAllocationOwnerAccumulator::new(), Some(0)).is_none());
    }

    #[test]
    fn deduplicated_node_respects_floor() {
        let node = file("/a", 100, None, None);
        assert_eq!(deduplicated_node(node.clone(), 30, 0).allocated_size, 70);
        assert_eq!(deduplicated_node(node, 300, 5).allocated_size, 5);
    }
}
