//! Summary models (Swift `AtomicDirectorySummaryModels.swift`, except
//! `DirectoryEntry` and `AtomicDirectoryProbeListing`, which live in
//! [`crate::entry`]).

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::Arc;

use radix_core::math::adding_clamped;
use radix_core::record::{FileIdentity, ScanWarning};
use radix_core::shared_allocation::SharedAllocationOwnerAccumulator;
use radix_fs::FileSystem;

use crate::entry::{AtomicDirectoryProbeListing, DirectoryEntry};
use crate::metadata::NodeMetadata;
use crate::policy::ScanVolumeBoundaryPolicy;
use crate::summary::listing::SummaryCursor;
use crate::warnings::{make_errno_warning, make_warning};

/// The totals of a summarized subtree.
#[derive(Clone, Debug)]
pub struct AtomicDirectorySummary {
    pub allocated_size: i64,
    pub logical_size: i64,
    pub descendant_file_count: i64,
    /// Entries inspected while producing the summary, including directories
    /// and entries later excluded from the represented result.
    pub visited_item_count: i64,
    pub is_accessible: bool,
    pub warnings: Vec<ScanWarning>,
    pub shared_allocation_accumulator: SharedAllocationOwnerAccumulator,
}

/// Totals accumulated by one work item, or seeded by a probe.
#[derive(Clone, Debug)]
pub struct AtomicDirectorySummaryPartial {
    pub allocated_size: i64,
    pub logical_size: i64,
    pub descendant_file_count: i64,
    pub visited_item_count: i64,
    pub is_accessible: bool,
    pub warnings: Vec<ScanWarning>,
    pub shared_allocation_accumulator: SharedAllocationOwnerAccumulator,
}

impl Default for AtomicDirectorySummaryPartial {
    fn default() -> Self {
        Self {
            allocated_size: 0,
            logical_size: 0,
            descendant_file_count: 0,
            visited_item_count: 0,
            is_accessible: true,
            warnings: Vec::new(),
            shared_allocation_accumulator: SharedAllocationOwnerAccumulator::new(),
        }
    }
}

impl AtomicDirectorySummaryPartial {
    pub fn update_accessibility(&mut self, readable: bool) {
        self.is_accessible = self.is_accessible && readable;
    }

    /// Records a warning for `path`; the summary is no longer fully accessible.
    pub fn record_warning(&mut self, path: &str, error: &io::Error) {
        self.is_accessible = false;
        self.warnings.push(make_warning(path, error));
    }

    /// [`Self::record_warning`] for a bare POSIX code.
    pub fn record_errno_warning(&mut self, path: &str, code: i32) {
        self.is_accessible = false;
        self.warnings.push(make_errno_warning(path, code));
    }

    /// Adds a file (or symlink) to the totals. Sizes and the file count clamp
    /// at `i64::MAX`; symlinks are not counted as files. A hard link or clone
    /// records a summarized-member claim for `owner_node_id`.
    pub fn accumulate_file(&mut self, metadata: &NodeMetadata, path: &str, owner_node_id: &str) {
        self.allocated_size = adding_clamped(self.allocated_size, metadata.allocated_size);
        self.logical_size = adding_clamped(self.logical_size, metadata.logical_size);
        if !metadata.is_symbolic_link {
            self.descendant_file_count = adding_clamped(self.descendant_file_count, 1);
        }
        if let Some(claim) = metadata.shared_allocation_claim(owner_node_id, || path.to_owned()) {
            self.shared_allocation_accumulator.record_summarized_member(claim);
        }
    }
}

/// What processing one work item produced: its totals and the child
/// directories still to visit.
pub struct AtomicSummaryWorkResult<F: FileSystem> {
    pub partial: AtomicDirectorySummaryPartial,
    pub pending_items: Vec<AtomicSummaryWorkItem<F>>,
}

impl<F: FileSystem> fmt::Debug for AtomicSummaryWorkResult<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicSummaryWorkResult")
            .field("partial", &self.partial)
            .field("pending_items", &self.pending_items)
            .finish()
    }
}

/// One directory of a summary job.
///
/// A fresh item lists its directory through a new cursor. Items handed over
/// by a probe carry the entries the probe has not visited yet
/// (`buffered_entries[next_entry_index..]`) and possibly the probe's open
/// cursor.
pub struct AtomicSummaryWorkItem<F: FileSystem> {
    pub path: String,
    pub treat_packages_as_directories: bool,
    pub owner_node_id: String,
    pub expected_identity: Option<FileIdentity>,
    pub volume_boundary_policy: Arc<ScanVolumeBoundaryPolicy>,
    pub buffered_entries: Vec<DirectoryEntry>,
    pub next_entry_index: usize,
    pub cursor: Option<SummaryCursor<F>>,
    pub needs_cursor: bool,
    /// The item belongs to a probe's resume state: if its native listing
    /// becomes unavailable, the probe's seeded totals cannot be trusted and
    /// the whole job restarts through the fallback path.
    pub requires_root_restart_on_fallback: bool,
    /// The scan's immediate-child listing may contain an entry whose
    /// prefetched metadata failed transiently. The legacy reused-entry path
    /// retried those entries once before recording a warning; pooled reused
    /// work preserves that behavior without changing cursor-enumeration
    /// failure handling.
    pub reloads_missing_buffered_metadata: bool,
}

impl<F: FileSystem> AtomicSummaryWorkItem<F> {
    /// An item that lists `path` through a new cursor (Swift's defaults:
    /// no expected identity, unrestricted boundaries, no buffered entries).
    #[must_use]
    pub fn new(
        path: impl Into<String>,
        treat_packages_as_directories: bool,
        owner_node_id: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            treat_packages_as_directories,
            owner_node_id: owner_node_id.into(),
            expected_identity: None,
            volume_boundary_policy: Arc::new(ScanVolumeBoundaryPolicy::unrestricted()),
            buffered_entries: Vec::new(),
            next_entry_index: 0,
            cursor: None,
            needs_cursor: true,
            requires_root_restart_on_fallback: false,
            reloads_missing_buffered_metadata: false,
        }
    }

    #[must_use]
    pub fn with_expected_identity(mut self, identity: Option<FileIdentity>) -> Self {
        self.expected_identity = identity;
        self
    }

    #[must_use]
    pub fn with_volume_boundary_policy(mut self, policy: Arc<ScanVolumeBoundaryPolicy>) -> Self {
        self.volume_boundary_policy = policy;
        self
    }

    /// Buffers `entries` and stops the item from opening its own cursor.
    #[must_use]
    pub fn with_buffered_entries(mut self, entries: Vec<DirectoryEntry>) -> Self {
        self.buffered_entries = entries;
        self.needs_cursor = false;
        self
    }

    /// Continues reading through `cursor` instead of opening one.
    #[must_use]
    pub fn with_cursor(mut self, cursor: SummaryCursor<F>) -> Self {
        self.cursor = Some(cursor);
        self.needs_cursor = false;
        self
    }

    #[must_use]
    pub fn requiring_root_restart_on_fallback(mut self) -> Self {
        self.requires_root_restart_on_fallback = true;
        self
    }

    #[must_use]
    pub fn reloading_missing_buffered_metadata(mut self) -> Self {
        self.reloads_missing_buffered_metadata = true;
        self
    }
}

impl<F: FileSystem> fmt::Debug for AtomicSummaryWorkItem<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicSummaryWorkItem")
            .field("path", &self.path)
            .field(
                "treat_packages_as_directories",
                &self.treat_packages_as_directories,
            )
            .field("owner_node_id", &self.owner_node_id)
            .field("expected_identity", &self.expected_identity)
            .field("buffered_entries", &self.buffered_entries.len())
            .field("next_entry_index", &self.next_entry_index)
            .field("has_cursor", &self.cursor.is_some())
            .field("needs_cursor", &self.needs_cursor)
            .field(
                "requires_root_restart_on_fallback",
                &self.requires_root_restart_on_fallback,
            )
            .field(
                "reloads_missing_buffered_metadata",
                &self.reloads_missing_buffered_metadata,
            )
            .finish_non_exhaustive()
    }
}

/// An accepted probe's totals and open frames, handed to the pool so the
/// summary continues where the probe stopped.
pub struct AtomicDirectoryProbeResumeState<F: FileSystem> {
    pub partial: AtomicDirectorySummaryPartial,
    pub work_items: Vec<AtomicSummaryWorkItem<F>>,
    pub visited_item_count: i64,
}

impl<F: FileSystem> AtomicDirectoryProbeResumeState<F> {
    /// The partial's visit count is raised to at least `visited_item_count`,
    /// which is itself at least zero.
    #[must_use]
    pub fn new(
        mut partial: AtomicDirectorySummaryPartial,
        work_items: Vec<AtomicSummaryWorkItem<F>>,
        visited_item_count: i64,
    ) -> Self {
        partial.visited_item_count = partial.visited_item_count.max(visited_item_count);
        Self {
            partial,
            work_items,
            visited_item_count: visited_item_count.max(0),
        }
    }

    /// Closes every open cursor (Swift `invalidateCursors()`).
    pub fn invalidate_cursors(&mut self) {
        for item in &mut self.work_items {
            if let Some(cursor) = &mut item.cursor {
                cursor.invalidate();
            }
        }
    }
}

impl<F: FileSystem> fmt::Debug for AtomicDirectoryProbeResumeState<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicDirectoryProbeResumeState")
            .field("partial", &self.partial)
            .field("work_items", &self.work_items)
            .field("visited_item_count", &self.visited_item_count)
            .finish()
    }
}

/// What a descendant probe saw.
pub struct AtomicDirectoryProbeOutcome<F: FileSystem> {
    pub profile: AtomicDirectoryProbeProfile,
    /// Present when the probe accepted the directory.
    pub resume_state: Option<AtomicDirectoryProbeResumeState<F>>,
    pub visited_item_count: i64,
    /// Complete listings of directories the probe finished (or drained after
    /// rejecting), keyed by path, for ordinary traversal to reuse.
    pub reusable_directory_listings: HashMap<String, AtomicDirectoryProbeListing>,
    /// The probe walked the whole subtree without a listing failure.
    pub fully_exhausted: bool,
}

impl<F: FileSystem> AtomicDirectoryProbeOutcome<F> {
    /// An outcome without listings that is not fully exhausted.
    #[must_use]
    pub fn new(
        profile: AtomicDirectoryProbeProfile,
        resume_state: Option<AtomicDirectoryProbeResumeState<F>>,
        visited_item_count: i64,
    ) -> Self {
        Self {
            profile,
            resume_state,
            visited_item_count,
            reusable_directory_listings: HashMap::new(),
            fully_exhausted: false,
        }
    }
}

impl<F: FileSystem> fmt::Debug for AtomicDirectoryProbeOutcome<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicDirectoryProbeOutcome")
            .field("profile", &self.profile)
            .field("resume_state", &self.resume_state)
            .field("visited_item_count", &self.visited_item_count)
            .field(
                "reusable_directory_listings",
                &self.reusable_directory_listings.len(),
            )
            .field("fully_exhausted", &self.fully_exhausted)
            .finish()
    }
}

/// The result of [`crate::summary::AtomicDirectorySummarizer::summary_decision_if_needed`].
#[derive(Debug)]
pub struct AtomicDirectorySummaryDecision {
    /// The summary, when the directory was summarized.
    pub summary: Option<AtomicDirectorySummary>,
    /// Listings a rejected probe completed.
    pub reusable_directory_listings: HashMap<String, AtomicDirectoryProbeListing>,
    pub descendant_probe_fully_exhausted: bool,
}

impl AtomicDirectorySummaryDecision {
    pub(crate) fn not_summarized() -> Self {
        Self {
            summary: None,
            reusable_directory_listings: HashMap::new(),
            descendant_probe_fully_exhausted: false,
        }
    }
}

/// Auto-summary profiling events (Swift `ScanAutoSummaryProfileEvent`,
/// debug builds only there).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanAutoSummaryProfileEvent {
    ProbeCompleted {
        visited_item_count: i64,
        was_accepted: bool,
    },
    DirectorySummarized {
        descendant_file_count: i64,
    },
    ReusedDirectoryListing {
        entry_count: usize,
    },
}

/// What a probe sampled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AtomicDirectoryProbeProfile {
    pub observed_file_count: i64,
    pub observed_directory_count: i64,
    pub total_sampled_logical_size: i64,
    pub observed_node_dependency_layout: bool,
}

impl AtomicDirectoryProbeProfile {
    /// At least `min_file_count` (and at least one) files whose average
    /// logical size is at most `max_average_file_size`.
    #[must_use]
    pub fn suggests_atomic_directory(&self, min_file_count: i64, max_average_file_size: i64) -> bool {
        if self.observed_file_count <= 0 || self.observed_file_count < min_file_count {
            return false;
        }
        self.total_sampled_logical_size / self.observed_file_count <= max_average_file_size
    }
}
