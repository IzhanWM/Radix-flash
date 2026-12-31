//! Value types of a scan comparison (the type part of Swift
//! `ScanComparisonService.swift`).

use std::collections::{HashMap, HashSet};

use crate::labels::ItemKind;
use crate::math::saturating_add;
use crate::record::{FileNodeRecord, Timestamp};
use crate::snapshot::{ScanSnapshot, ScanSnapshotSource, SnapshotId};

use super::paths::last_path_component;
use super::projection::ScanComparisonChangeTree;

/// Converts a Swift `Int` count to `Int64` (exact on 64-bit platforms).
pub(crate) fn count_i64(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// What one side of a comparison was (Swift `ComparedSnapshotSummary`).
#[derive(Clone, Debug, PartialEq)]
pub struct ComparedSnapshotSummary {
    pub id: SnapshotId,
    pub display_name: String,
    pub root_path: String,
    pub started_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    /// The archive an imported snapshot was read from (Swift `sourceURL`).
    pub source_path: Option<String>,
}

impl ComparedSnapshotSummary {
    /// Summarizes `snapshot`.
    #[must_use]
    pub fn new(snapshot: &ScanSnapshot) -> Self {
        Self {
            id: snapshot.id,
            display_name: snapshot.target.display_name.clone(),
            root_path: snapshot.target.path.clone(),
            started_at: snapshot.started_at,
            finished_at: snapshot.finished_at,
            source_path: match &snapshot.source {
                ScanSnapshotSource::Imported(context) => Some(context.source_path.clone()),
                ScanSnapshotSource::Live => None,
            },
        }
    }

    /// The date the snapshot represents: when it finished, else when it started.
    #[must_use]
    pub fn comparison_date(&self) -> Timestamp {
        self.finished_at.unwrap_or(self.started_at)
    }
}

/// How one path changed between two scans.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ScanComparisonChangeKind {
    Added,
    Removed,
    Grew,
    Shrank,
    Moved,
}

impl ScanComparisonChangeKind {
    /// Every kind, in declaration order (Swift `allCases`).
    pub const ALL_CASES: [Self; 5] = [Self::Added, Self::Removed, Self::Grew, Self::Shrank, Self::Moved];

    /// Every kind as a set.
    #[must_use]
    pub fn all() -> HashSet<Self> {
        Self::ALL_CASES.into_iter().collect()
    }

    /// The Swift raw value.
    #[must_use]
    pub const fn raw_value(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Removed => "removed",
            Self::Grew => "grew",
            Self::Shrank => "shrank",
            Self::Moved => "moved",
        }
    }

    /// The identifier (the raw value).
    #[must_use]
    pub const fn id(self) -> &'static str {
        self.raw_value()
    }

    /// The English title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Added => "Added",
            Self::Removed => "Removed",
            Self::Grew => "Grew",
            Self::Shrank => "Shrank",
            Self::Moved => "Moved",
        }
    }

    /// Order of the kind column.
    #[must_use]
    pub const fn sort_rank(self) -> i64 {
        match self {
            Self::Added => 0,
            Self::Removed => 1,
            Self::Grew => 2,
            Self::Shrank => 3,
            Self::Moved => 4,
        }
    }
}

/// Snapshot totals and final row counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanComparisonSummary {
    pub before_allocated_size: i64,
    pub after_allocated_size: i64,
    pub before_logical_size: i64,
    pub after_logical_size: i64,
    pub before_file_count: i64,
    pub after_file_count: i64,
    pub before_directory_count: i64,
    pub after_directory_count: i64,
    pub before_warning_count: usize,
    pub after_warning_count: usize,
    pub added_count: usize,
    pub removed_count: usize,
    pub grew_count: usize,
    pub shrank_count: usize,
    pub moved_count: usize,
    /// Sum of positive allocated deltas represented by the final, non-overlapping rows.
    pub gross_increased_allocated_size: i64,
    /// Sum of reclaimed allocated bytes represented by the final, non-overlapping rows.
    pub gross_reclaimed_allocated_size: i64,
}

/// Row counts and gross sizes for [`ScanComparisonSummary::new`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanComparisonRowTotals {
    pub added_count: usize,
    pub removed_count: usize,
    pub grew_count: usize,
    pub shrank_count: usize,
    pub moved_count: usize,
    pub gross_increased_allocated_size: i64,
    pub gross_reclaimed_allocated_size: i64,
}

impl ScanComparisonSummary {
    /// Combines both snapshots' totals with the final row totals.
    #[must_use]
    pub fn new(before: &ScanSnapshot, after: &ScanSnapshot, totals: ScanComparisonRowTotals) -> Self {
        let (before_stats, after_stats) = (before.aggregate_stats(), after.aggregate_stats());
        Self {
            before_allocated_size: before_stats.total_allocated_size,
            after_allocated_size: after_stats.total_allocated_size,
            before_logical_size: before_stats.total_logical_size,
            after_logical_size: after_stats.total_logical_size,
            before_file_count: before_stats.file_count,
            after_file_count: after_stats.file_count,
            before_directory_count: before_stats.directory_count,
            after_directory_count: after_stats.directory_count,
            before_warning_count: before.scan_warnings.len(),
            after_warning_count: after.scan_warnings.len(),
            added_count: totals.added_count,
            removed_count: totals.removed_count,
            grew_count: totals.grew_count,
            shrank_count: totals.shrank_count,
            moved_count: totals.moved_count,
            gross_increased_allocated_size: totals.gross_increased_allocated_size,
            gross_reclaimed_allocated_size: totals.gross_reclaimed_allocated_size,
        }
    }

    #[must_use]
    pub const fn allocated_delta(&self) -> i64 {
        self.after_allocated_size - self.before_allocated_size
    }

    #[must_use]
    pub const fn logical_delta(&self) -> i64 {
        self.after_logical_size - self.before_logical_size
    }

    #[must_use]
    pub const fn file_count_delta(&self) -> i64 {
        self.after_file_count - self.before_file_count
    }

    #[must_use]
    pub const fn directory_count_delta(&self) -> i64 {
        self.after_directory_count - self.before_directory_count
    }

    #[must_use]
    pub fn warning_count_delta(&self) -> i64 {
        count_i64(self.after_warning_count) - count_i64(self.before_warning_count)
    }

    /// Items at the same relative path in both scans whose tracked size changed.
    #[must_use]
    pub const fn changed_count(&self) -> usize {
        self.grew_count + self.shrank_count
    }
}

/// One piece of comparison evidence.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanComparisonRow {
    pub id: String,
    pub relative_path: String,
    pub name: String,
    pub kind: ScanComparisonChangeKind,
    pub before_node: Option<FileNodeRecord>,
    pub after_node: Option<FileNodeRecord>,
    pub before_allocated_size: Option<i64>,
    pub after_allocated_size: Option<i64>,
    pub before_logical_size: Option<i64>,
    pub after_logical_size: Option<i64>,
    pub is_directory: bool,
    pub item_kind: String,
    pub before_descendant_file_count: Option<i64>,
    pub after_descendant_file_count: Option<i64>,
    pub last_modified: Option<Timestamp>,
    /// The former relative path for an unambiguous file move or rename.
    ///
    /// Only produced when the same `FileIdentity` appears exactly once among
    /// the visible removed paths and exactly once among the visible added paths.
    pub moved_from_relative_path: Option<String>,
}

impl ScanComparisonRow {
    /// A row whose sizes are the nodes' own allocated sizes.
    #[must_use]
    pub fn new(
        relative_path: impl Into<String>,
        kind: ScanComparisonChangeKind,
        before_node: Option<FileNodeRecord>,
        after_node: Option<FileNodeRecord>,
    ) -> Self {
        Self::with_details(relative_path, kind, before_node, after_node, None, None, None)
    }

    /// A row with normalized sizes and an optional move source. A size is
    /// only kept when its node is present; a missing size defaults to the
    /// node's allocated size.
    #[must_use]
    pub fn with_details(
        relative_path: impl Into<String>,
        kind: ScanComparisonChangeKind,
        before_node: Option<FileNodeRecord>,
        after_node: Option<FileNodeRecord>,
        before_allocated_size: Option<i64>,
        after_allocated_size: Option<i64>,
        moved_from_relative_path: Option<String>,
    ) -> Self {
        let relative_path = relative_path.into();
        let display_node = after_node.as_ref().or(before_node.as_ref());
        // Unique per kind: a destination path has at most one row of each
        // kind (Swift dropped the `from->to` form, which names with `->`
        // could make ambiguous).
        let id = format!("{}:{relative_path}", kind.raw_value());
        let name = display_node.map_or_else(|| last_path_component(&relative_path), |node| node.name.clone());
        let is_directory = display_node.is_some_and(|node| node.is_directory);
        let item_kind = display_node
            .map_or("Item", |node| ItemKind::of(node).english_title())
            .to_owned();
        Self {
            id,
            name,
            kind,
            before_allocated_size: before_node
                .as_ref()
                .map(|node| before_allocated_size.unwrap_or(node.allocated_size)),
            after_allocated_size: after_node
                .as_ref()
                .map(|node| after_allocated_size.unwrap_or(node.allocated_size)),
            before_logical_size: before_node.as_ref().map(|node| node.logical_size),
            after_logical_size: after_node.as_ref().map(|node| node.logical_size),
            is_directory,
            item_kind,
            before_descendant_file_count: before_node.as_ref().map(|node| node.descendant_file_count),
            after_descendant_file_count: after_node.as_ref().map(|node| node.descendant_file_count),
            last_modified: after_node
                .as_ref()
                .and_then(|node| node.last_modified)
                .or_else(|| before_node.as_ref().and_then(|node| node.last_modified)),
            moved_from_relative_path,
            relative_path,
            before_node,
            after_node,
        }
    }

    #[must_use]
    pub fn allocated_delta(&self) -> i64 {
        self.after_allocated_size.unwrap_or(0) - self.before_allocated_size.unwrap_or(0)
    }

    #[must_use]
    pub fn logical_delta(&self) -> i64 {
        self.after_logical_size.unwrap_or(0) - self.before_logical_size.unwrap_or(0)
    }

    #[must_use]
    pub fn absolute_allocated_delta(&self) -> i64 {
        self.allocated_delta().abs()
    }

    /// The location this row points at: the after node when present (added,
    /// grew, shrank, moved), otherwise the before node (removed). Swift `fileURL`.
    #[must_use]
    pub fn file_path(&self) -> Option<&str> {
        self.after_node
            .as_ref()
            .or(self.before_node.as_ref())
            .map(|node| node.path.as_str())
    }
}

/// Inclusive change totals for one path in the comparison hierarchy.
///
/// Every final, non-overlapping evidence row contributes to each of its path
/// ancestors. Growth and reclamation remain separate so a high-churn,
/// zero-net folder cannot disappear.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanComparisonAggregateChange {
    pub id: String,
    pub relative_path: String,
    pub name: String,
    pub parent_path: Option<String>,
    pub child_paths: Vec<String>,
    pub direct_change_kind: Option<ScanComparisonChangeKind>,
    pub before_node: Option<FileNodeRecord>,
    pub after_node: Option<FileNodeRecord>,
    pub increased_allocated_size: i64,
    pub reclaimed_allocated_size: i64,
    pub added_count: usize,
    pub removed_count: usize,
    pub grew_count: usize,
    pub shrank_count: usize,
    pub moved_count: usize,
    pub increased_allocated_size_by_kind: HashMap<ScanComparisonChangeKind, i64>,
    pub reclaimed_allocated_size_by_kind: HashMap<ScanComparisonChangeKind, i64>,
}

impl ScanComparisonAggregateChange {
    #[must_use]
    pub const fn allocated_delta(&self) -> i64 {
        self.increased_allocated_size - self.reclaimed_allocated_size
    }

    #[must_use]
    pub fn gross_changed_allocated_size(&self) -> i64 {
        saturating_add(self.increased_allocated_size, self.reclaimed_allocated_size)
    }

    #[must_use]
    pub const fn affected_count(&self) -> usize {
        self.added_count + self.removed_count + self.grew_count + self.shrank_count + self.moved_count
    }

    #[must_use]
    pub fn is_directory(&self) -> bool {
        self.after_node
            .as_ref()
            .or(self.before_node.as_ref())
            .map_or(!self.child_paths.is_empty(), |node| node.is_directory)
    }

    /// Swift `fileURL`.
    #[must_use]
    pub fn file_path(&self) -> Option<&str> {
        self.after_node
            .as_ref()
            .or(self.before_node.as_ref())
            .map(|node| node.path.as_str())
    }

    #[must_use]
    pub const fn change_count(&self, kind: ScanComparisonChangeKind) -> usize {
        match kind {
            ScanComparisonChangeKind::Added => self.added_count,
            ScanComparisonChangeKind::Removed => self.removed_count,
            ScanComparisonChangeKind::Grew => self.grew_count,
            ScanComparisonChangeKind::Shrank => self.shrank_count,
            ScanComparisonChangeKind::Moved => self.moved_count,
        }
    }

    /// Whether any of `change_kinds` has a nonzero count here.
    #[must_use]
    pub fn includes_any(&self, change_kinds: &HashSet<ScanComparisonChangeKind>) -> bool {
        change_kinds.iter().any(|kind| self.change_count(*kind) > 0)
    }

    /// Growth from `change_kinds` (Swift `increasedAllocatedSize(for:)`).
    #[must_use]
    pub fn increased_allocated_size_for(&self, change_kinds: &HashSet<ScanComparisonChangeKind>) -> i64 {
        change_kinds.iter().fold(0, |total, kind| {
            saturating_add(
                total,
                self.increased_allocated_size_by_kind
                    .get(kind)
                    .copied()
                    .unwrap_or(0),
            )
        })
    }

    /// Reclamation from `change_kinds` (Swift `reclaimedAllocatedSize(for:)`).
    #[must_use]
    pub fn reclaimed_allocated_size_for(&self, change_kinds: &HashSet<ScanComparisonChangeKind>) -> i64 {
        change_kinds.iter().fold(0, |total, kind| {
            saturating_add(
                total,
                self.reclaimed_allocated_size_by_kind
                    .get(kind)
                    .copied()
                    .unwrap_or(0),
            )
        })
    }

    /// Storage moved by `kind`, or the move count for [`ScanComparisonChangeKind::Moved`].
    #[must_use]
    pub fn impact(&self, kind: ScanComparisonChangeKind) -> i64 {
        if kind == ScanComparisonChangeKind::Moved {
            return count_i64(self.moved_count);
        }
        saturating_add(
            self.increased_allocated_size_by_kind
                .get(&kind)
                .copied()
                .unwrap_or(0),
            self.reclaimed_allocated_size_by_kind
                .get(&kind)
                .copied()
                .unwrap_or(0),
        )
    }

    /// Storage impact of the storage kinds in `change_kinds`; the move count
    /// when only moves are selected (Swift `impact(for:)` over a set).
    #[must_use]
    pub fn impact_for_kinds(&self, change_kinds: &HashSet<ScanComparisonChangeKind>) -> i64 {
        let mut storage_impact = 0i64;
        let mut has_storage_kind = false;
        for kind in change_kinds {
            if *kind == ScanComparisonChangeKind::Moved {
                continue;
            }
            has_storage_kind = true;
            storage_impact = saturating_add(storage_impact, self.impact(*kind));
        }
        if has_storage_kind {
            return storage_impact;
        }
        if change_kinds.contains(&ScanComparisonChangeKind::Moved) {
            count_i64(self.moved_count)
        } else {
            0
        }
    }
}

/// How far a comparison can be trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScanComparisonConfidence {
    /// Both scans are complete, target the same root, use matching known
    /// options, and report no scan warnings.
    High,
    /// The comparison is usable, but warning coverage or unknown scan options
    /// limit certainty.
    Limited,
    /// A fundamental mismatch means the result should be treated as forensic,
    /// not a baseline.
    Low,
}

impl ScanComparisonConfidence {
    /// The Swift raw value.
    #[must_use]
    pub const fn raw_value(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Limited => "limited",
            Self::Low => "low",
        }
    }
}

/// One reason two snapshots may not cover comparable state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScanComparisonCoverageIssue {
    DifferentTargets,
    DifferentScanOptions,
    UnknownScanOptions,
    BeforeIncomplete,
    AfterIncomplete,
    BeforeWarnings(usize),
    AfterWarnings(usize),
}

/// Facts about whether two snapshots cover comparable filesystem state.
///
/// Deliberately descriptive rather than blocking: callers can reserve
/// low-confidence comparisons for an advanced workflow while still explaining
/// why the result is uncertain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanComparisonCoverage {
    pub confidence: ScanComparisonConfidence,
    pub issues: Vec<ScanComparisonCoverageIssue>,
    pub before_warning_count: usize,
    pub after_warning_count: usize,
    pub targets_match: bool,
    pub scan_options_match: Option<bool>,
    pub before_is_complete: bool,
    pub after_is_complete: bool,
}

impl ScanComparisonCoverage {
    /// Describes the coverage of `before` against `after`.
    #[must_use]
    pub fn new(before: &ScanSnapshot, after: &ScanSnapshot) -> Self {
        let before_warning_count = before.scan_warnings.len();
        let after_warning_count = after.scan_warnings.len();
        let targets_match = before.target.id == after.target.id;
        let before_is_complete = before.is_complete;
        let after_is_complete = after.is_complete;
        let scan_options_match = match (&before.scan_options, &after.scan_options) {
            (Some(before_options), Some(after_options)) => Some(before_options == after_options),
            _ => None,
        };

        let mut issues = Vec::new();
        if !targets_match {
            issues.push(ScanComparisonCoverageIssue::DifferentTargets);
        }
        match scan_options_match {
            Some(false) => issues.push(ScanComparisonCoverageIssue::DifferentScanOptions),
            None => issues.push(ScanComparisonCoverageIssue::UnknownScanOptions),
            Some(true) => {}
        }
        if !before_is_complete {
            issues.push(ScanComparisonCoverageIssue::BeforeIncomplete);
        }
        if !after_is_complete {
            issues.push(ScanComparisonCoverageIssue::AfterIncomplete);
        }
        if before_warning_count > 0 {
            issues.push(ScanComparisonCoverageIssue::BeforeWarnings(before_warning_count));
        }
        if after_warning_count > 0 {
            issues.push(ScanComparisonCoverageIssue::AfterWarnings(after_warning_count));
        }

        let confidence = if !targets_match
            || scan_options_match == Some(false)
            || !before_is_complete
            || !after_is_complete
        {
            ScanComparisonConfidence::Low
        } else if !issues.is_empty() {
            ScanComparisonConfidence::Limited
        } else {
            ScanComparisonConfidence::High
        };
        Self {
            confidence,
            issues,
            before_warning_count,
            after_warning_count,
            targets_match,
            scan_options_match,
            before_is_complete,
            after_is_complete,
        }
    }
}

/// The result of comparing two snapshots.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanComparison {
    /// A fresh identifier per comparison (Swift `UUID()`).
    pub id: u128,
    pub before: ComparedSnapshotSummary,
    pub after: ComparedSnapshotSummary,
    pub summary: ScanComparisonSummary,
    pub coverage: ScanComparisonCoverage,
    pub rows: Vec<ScanComparisonRow>,
    /// Inclusive path rollups built from the final, non-overlapping evidence rows.
    pub change_tree: ScanComparisonChangeTree,
}

impl ScanComparison {
    /// Assembles a comparison with a new identifier.
    #[must_use]
    pub fn new(
        before_snapshot: &ScanSnapshot,
        after_snapshot: &ScanSnapshot,
        rows: Vec<ScanComparisonRow>,
        summary: ScanComparisonSummary,
        change_tree: ScanComparisonChangeTree,
    ) -> Self {
        Self {
            id: crate::snapshot::new_snapshot_id(),
            before: ComparedSnapshotSummary::new(before_snapshot),
            after: ComparedSnapshotSummary::new(after_snapshot),
            summary,
            coverage: ScanComparisonCoverage::new(before_snapshot, after_snapshot),
            rows,
            change_tree,
        }
    }
}

/// A timed phase of [`super::ScanComparisonService::compare`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScanComparisonProfilePhase {
    PrepareInputs,
    InspectSharedNodes,
    HydrateAncestors,
    ClassifyPaths,
    BuildRows,
    SortRows,
    BuildChangeTree,
    Finalize,
}

impl ScanComparisonProfilePhase {
    /// Every phase, in declaration order.
    pub const ALL_CASES: [Self; 8] = [
        Self::PrepareInputs,
        Self::InspectSharedNodes,
        Self::HydrateAncestors,
        Self::ClassifyPaths,
        Self::BuildRows,
        Self::SortRows,
        Self::BuildChangeTree,
        Self::Finalize,
    ];

    /// The Swift raw value.
    #[must_use]
    pub const fn raw_value(self) -> &'static str {
        match self {
            Self::PrepareInputs => "prepare_inputs",
            Self::InspectSharedNodes => "inspect_shared_nodes",
            Self::HydrateAncestors => "hydrate_ancestors",
            Self::ClassifyPaths => "classify_paths",
            Self::BuildRows => "build_rows",
            Self::SortRows => "sort_rows",
            Self::BuildChangeTree => "build_change_tree",
            Self::Finalize => "finalize",
        }
    }
}
