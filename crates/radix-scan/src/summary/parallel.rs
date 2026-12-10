//! Processing of one pooled summary work item (Swift
//! `AtomicDirectoryParallelSummary.swift`).
//!
//! A work item is one directory: its entries are accounted into an
//! [`AtomicDirectorySummaryPartial`] and its child directories become new
//! work items. The native path reads through a [`SummaryCursor`]; the
//! "Foundation" path ([`process_foundation_work_item`]) reads by path with
//! identity checks before and after the listing and reads each child
//! directory's identity separately.

use std::fmt;
use std::io;
use std::sync::Arc;

use radix_core::exclusion::ScanExclusionMatcher;
use radix_core::math::adding_clamped;
use radix_core::record::FileIdentity;
use radix_fs::FileSystem;

use crate::CancellationCheck;
use crate::ScanError;
use crate::entry::DirectoryEntry;
use crate::metadata::{NodeMetadata, ScanMetadataLoader};
use crate::policy::verifies_directory_identity;
use crate::summary::listing::{
    CursorOptions, DirectoryContentsProvider, ListingError, SummaryCursor, foundation_directory_contents,
};
use crate::summary::models::{
    AtomicDirectorySummary, AtomicDirectorySummaryPartial, AtomicSummaryWorkItem, AtomicSummaryWorkResult,
};

/// Why processing a work item stopped without a result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicSummaryWorkError {
    /// The cancellation check stopped the work (including a pool generation
    /// invalidation, which the pool tells apart through its own token).
    Cancelled,
    /// A probe-seeded item lost its native listing; the job must restart
    /// from its root through the fallback path (Swift
    /// `AtomicSummaryRootFallbackRequired`).
    RootFallbackRequired,
}

impl From<radix_core::Cancelled> for AtomicSummaryWorkError {
    fn from(_: radix_core::Cancelled) -> Self {
        Self::Cancelled
    }
}

/// The per-job totals (Swift `AtomicSummaryAccumulator`). Swift guards it
/// with its own lock; here the pool only touches it under the pool lock, so
/// it is a plain value.
#[derive(Clone, Debug)]
pub struct AtomicSummaryAccumulator {
    partial: AtomicDirectorySummaryPartial,
}

impl Default for AtomicSummaryAccumulator {
    fn default() -> Self {
        Self::new(None)
    }
}

impl AtomicSummaryAccumulator {
    /// An accumulator starting from `seed` (a probe's partial), or empty.
    #[must_use]
    pub fn new(seed: Option<AtomicDirectorySummaryPartial>) -> Self {
        Self {
            partial: seed.unwrap_or_default(),
        }
    }

    pub fn update_accessibility(&mut self, readable: bool) {
        self.partial.update_accessibility(readable);
    }

    pub fn record_warning(&mut self, path: &str, error: &io::Error) {
        self.partial.record_warning(path, error);
    }

    /// Adds a work item's totals, clamping at `i64::MAX`.
    pub fn merge(&mut self, partial: AtomicDirectorySummaryPartial) {
        let own = &mut self.partial;
        own.allocated_size = adding_clamped(own.allocated_size, partial.allocated_size);
        own.logical_size = adding_clamped(own.logical_size, partial.logical_size);
        own.descendant_file_count = adding_clamped(own.descendant_file_count, partial.descendant_file_count);
        own.visited_item_count = adding_clamped(own.visited_item_count, partial.visited_item_count);
        own.is_accessible = own.is_accessible && partial.is_accessible;
        own.warnings.extend(partial.warnings);
        own.shared_allocation_accumulator
            .merge_summary_partial(&partial.shared_allocation_accumulator);
    }

    /// The summary so far.
    #[must_use]
    pub fn make_summary(&self) -> AtomicDirectorySummary {
        self.clone().into_summary()
    }

    /// The final summary.
    #[must_use]
    pub fn into_summary(self) -> AtomicDirectorySummary {
        let partial = self.partial;
        AtomicDirectorySummary {
            allocated_size: partial.allocated_size,
            logical_size: partial.logical_size,
            descendant_file_count: partial.descendant_file_count,
            visited_item_count: partial.visited_item_count,
            is_accessible: partial.is_accessible,
            warnings: partial.warnings,
            shared_allocation_accumulator: partial.shared_allocation_accumulator,
        }
    }
}

/// `(delta, current_path)`.
type VisitHandler<'a> = Box<dyn FnMut(i64, &str) + 'a>;

/// Reports visit deltas for one work item. A retry may revisit entries, so
/// only counts above the largest one reported produce a delta.
pub struct AtomicSummaryProgressReporter<'a> {
    visit_handler: VisitHandler<'a>,
    maximum_reported_visited_item_count: i64,
}

impl fmt::Debug for AtomicSummaryProgressReporter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicSummaryProgressReporter")
            .field(
                "maximum_reported_visited_item_count",
                &self.maximum_reported_visited_item_count,
            )
            .finish_non_exhaustive()
    }
}

impl<'a> AtomicSummaryProgressReporter<'a> {
    /// `visit_handler(delta, current_path)` receives each positive delta.
    pub fn new(visit_handler: impl FnMut(i64, &str) + 'a) -> Self {
        Self {
            visit_handler: Box::new(visit_handler),
            maximum_reported_visited_item_count: 0,
        }
    }

    /// A reporter that ignores visits.
    #[must_use]
    pub fn discarding() -> Self {
        Self::new(|_, _| {})
    }

    pub fn emit(&mut self, current_path: &str, visited_item_count: i64) {
        let delta = visited_item_count - self.maximum_reported_visited_item_count;
        if delta <= 0 {
            return;
        }
        self.maximum_reported_visited_item_count = visited_item_count;
        (self.visit_handler)(delta, current_path);
    }
}

/// What every work item of a job shares.
pub struct SummaryTraversal<'a, F: FileSystem> {
    pub fs: &'a Arc<F>,
    pub include_hidden_files: bool,
    pub exclusion_matcher: &'a Arc<ScanExclusionMatcher>,
    pub metadata_loader: &'a ScanMetadataLoader,
}

impl<F: FileSystem> fmt::Debug for SummaryTraversal<'_, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SummaryTraversal")
            .field("include_hidden_files", &self.include_hidden_files)
            .field("exclusion_matcher", &self.exclusion_matcher)
            .finish_non_exhaustive()
    }
}

/// Swift `processPooledWorkItem`: accounts the item's buffered entries, then
/// the rest of its listing through its cursor (opening one if needed).
///
/// Listing failures become warnings on the item and keep what was read. If
/// the native listing becomes unavailable, the item is redone through
/// [`process_foundation_work_item`], or the job must restart when the item
/// came from a probe.
///
/// # Errors
/// [`AtomicSummaryWorkError::Cancelled`] when `check` cancels, and
/// [`AtomicSummaryWorkError::RootFallbackRequired`] as described above.
pub fn process_pooled_work_item<F: FileSystem>(
    traversal: &SummaryTraversal<'_, F>,
    mut item: AtomicSummaryWorkItem<F>,
    check: &mut CancellationCheck<'_>,
    progress_reporter: &mut AtomicSummaryProgressReporter<'_>,
    forces_foundation_traversal: bool,
) -> Result<AtomicSummaryWorkResult<F>, AtomicSummaryWorkError> {
    check()?;
    if forces_foundation_traversal {
        return process_foundation_work_item(traversal, &item, check, progress_reporter, None);
    }

    let mut partial = AtomicDirectorySummaryPartial::default();
    let mut pending_items = Vec::new();
    if item.next_entry_index < item.buffered_entries.len() {
        let entries = std::mem::take(&mut item.buffered_entries);
        stage_entries(
            traversal,
            &entries[item.next_entry_index..],
            &item,
            &mut partial,
            &mut pending_items,
            check,
            progress_reporter,
            None,
        )?;
        item.next_entry_index = entries.len();
        item.buffered_entries = entries;
    }

    let mut cursor = item.cursor.take();
    if cursor.is_none() && item.needs_cursor {
        let options = CursorOptions {
            expected_identity: item.expected_identity.as_ref(),
            include_hidden_files: traversal.include_hidden_files,
            loads_package_metadata: !item.treat_packages_as_directories,
            entry_inclusion: native_entry_inclusion(traversal.exclusion_matcher),
        };
        match SummaryCursor::open(
            traversal.fs,
            traversal.metadata_loader,
            &item.path,
            options,
            check,
        ) {
            Ok(opened) => cursor = Some(opened),
            Err(ListingError::Cancelled) => return Err(AtomicSummaryWorkError::Cancelled),
            Err(error) => {
                check()?;
                partial.record_warning(&item.path, &error.into_io_error());
                progress_reporter.emit(&item.path, partial.visited_item_count);
                return Ok(AtomicSummaryWorkResult {
                    partial,
                    pending_items,
                });
            }
        }
    }

    if let Some(cursor) = &mut cursor {
        loop {
            match cursor.next_batch(check) {
                Ok(Some(batch)) => stage_entries(
                    traversal,
                    &batch.entries,
                    &item,
                    &mut partial,
                    &mut pending_items,
                    check,
                    progress_reporter,
                    batch.entry_inclusion_excluded_item_count,
                )?,
                Ok(None) => break,
                Err(ListingError::Unavailable) => {
                    progress_reporter.emit(&item.path, partial.visited_item_count);
                    if item.requires_root_restart_on_fallback {
                        return Err(AtomicSummaryWorkError::RootFallbackRequired);
                    }
                    return process_foundation_work_item(traversal, &item, check, progress_reporter, None);
                }
                Err(ListingError::Cancelled) => return Err(AtomicSummaryWorkError::Cancelled),
                Err(ListingError::Failed(error)) => {
                    check()?;
                    progress_reporter.emit(&item.path, partial.visited_item_count);
                    partial.record_warning(&item.path, &error);
                    return Ok(AtomicSummaryWorkResult {
                        partial,
                        pending_items,
                    });
                }
            }
        }
    }

    progress_reporter.emit(&item.path, partial.visited_item_count);
    Ok(AtomicSummaryWorkResult {
        partial,
        pending_items,
    })
}

/// Swift `processFoundationWorkItem`: lists `item` by path (through
/// `directory_contents`, or [`foundation_directory_contents`] when `None`),
/// validating the item's identity before and after the listing, and reads
/// each child directory's identity by path.
///
/// # Errors
/// [`AtomicSummaryWorkError::Cancelled`] when `check` cancels; partial work
/// is never returned after a cancellation.
pub fn process_foundation_work_item<F: FileSystem>(
    traversal: &SummaryTraversal<'_, F>,
    item: &AtomicSummaryWorkItem<F>,
    check: &mut CancellationCheck<'_>,
    progress_reporter: &mut AtomicSummaryProgressReporter<'_>,
    directory_contents: Option<&DirectoryContentsProvider<'_>>,
) -> Result<AtomicSummaryWorkResult<F>, AtomicSummaryWorkError> {
    check()?;
    let warning_result = |path: &str, error: &io::Error, visited_item_count: i64| {
        let mut partial = AtomicDirectorySummaryPartial {
            visited_item_count,
            ..AtomicDirectorySummaryPartial::default()
        };
        partial.record_warning(path, error);
        AtomicSummaryWorkResult {
            partial,
            pending_items: Vec::new(),
        }
    };
    let fs = traversal.fs.as_ref();
    let loader = traversal.metadata_loader;

    if let Err(error) = loader.validate_file_system_identity(fs, item.expected_identity.as_ref(), &item.path)
    {
        return Ok(warning_result(&item.path, &error, 0));
    }

    let listing = match directory_contents {
        Some(provider) => provider(&item.path, traversal.include_hidden_files, check),
        None => foundation_directory_contents(fs, &item.path, traversal.include_hidden_files, check),
    };
    let listing = match listing {
        Ok(listing) => listing,
        Err(ScanError::Cancelled) => return Err(AtomicSummaryWorkError::Cancelled),
        Err(error) => {
            check()?;
            return Ok(warning_result(&item.path, &error.into_io_error(), 0));
        }
    };

    if let Err(error) = loader.validate_file_system_identity(fs, item.expected_identity.as_ref(), &item.path)
    {
        let visited_item_count = i64::try_from(listing.children.len()).unwrap_or(i64::MAX);
        if let Some(last) = listing.children.last() {
            progress_reporter.emit(&last.path, visited_item_count);
        }
        return Ok(warning_result(&item.path, &error, visited_item_count));
    }

    let mut partial = AtomicDirectorySummaryPartial::default();
    let mut pending_items = Vec::new();
    let has_active_exclusions = !traversal.exclusion_matcher.is_empty();
    for child in listing.children {
        check()?;
        partial.visited_item_count = adding_clamped(partial.visited_item_count, 1);
        if partial.visited_item_count == 1 || partial.visited_item_count % 64 == 0 {
            progress_reporter.emit(&child.path, partial.visited_item_count);
        }

        let hinted_is_directory = child.is_directory_hint;
        if has_active_exclusions
            && traversal
                .exclusion_matcher
                .excludes_known_normalized_path(&child.path, hinted_is_directory)
        {
            continue;
        }

        let entry = match child.metadata {
            Some(Ok(entry)) => entry,
            Some(Err(code)) => {
                partial.record_errno_warning(&child.path, code);
                continue;
            }
            None => match fs.metadata(&child.path) {
                Ok(entry) => entry,
                Err(error) => {
                    partial.record_warning(&child.path, &error);
                    continue;
                }
            },
        };
        let child_metadata = loader.atomic_summary_metadata(fs, &child.path, &entry);

        if !needs_descent_after_accounting(
            &child.path,
            &child_metadata,
            hinted_is_directory,
            has_active_exclusions,
            item,
            traversal.exclusion_matcher,
            &mut partial,
        ) {
            continue;
        }

        let child_identity = match loader.file_system_identity(fs, &child.path) {
            Ok(identity) => identity,
            Err(error) => {
                partial.record_warning(&child.path, &error);
                continue;
            }
        };
        append_directory_work_item(
            child.path,
            &child_metadata,
            child_identity.file_system_device_id(),
            Some(child_identity),
            item,
            &mut partial,
            &mut pending_items,
        );
    }

    for failure in &listing.localized_failures {
        partial.record_errno_warning(&failure.path, failure.error);
    }
    progress_reporter.emit(&item.path, partial.visited_item_count);
    Ok(AtomicSummaryWorkResult {
        partial,
        pending_items,
    })
}

/// Swift `nativeEntryInclusion(under:exclusionMatcher:)`: no callback
/// without exclusions.
fn native_entry_inclusion(
    exclusion_matcher: &Arc<ScanExclusionMatcher>,
) -> Option<Arc<ScanExclusionMatcher>> {
    (!exclusion_matcher.is_empty()).then(|| Arc::clone(exclusion_matcher))
}

#[allow(clippy::too_many_arguments)]
fn stage_entries<F: FileSystem>(
    traversal: &SummaryTraversal<'_, F>,
    entries: &[DirectoryEntry],
    item: &AtomicSummaryWorkItem<F>,
    partial: &mut AtomicDirectorySummaryPartial,
    pending_items: &mut Vec<AtomicSummaryWorkItem<F>>,
    check: &mut CancellationCheck<'_>,
    progress_reporter: &mut AtomicSummaryProgressReporter<'_>,
    entry_inclusion_excluded_item_count: Option<usize>,
) -> Result<(), AtomicSummaryWorkError> {
    if let Some(excluded) = entry_inclusion_excluded_item_count
        && excluded > 0
    {
        let previous = partial.visited_item_count;
        partial.visited_item_count = adding_clamped(previous, i64::try_from(excluded).unwrap_or(i64::MAX));
        if previous == 0 || previous / 64 != partial.visited_item_count / 64 {
            progress_reporter.emit(&item.path, partial.visited_item_count);
        }
    }
    let has_active_exclusions =
        entry_inclusion_excluded_item_count.is_none() && !traversal.exclusion_matcher.is_empty();
    let fs = traversal.fs.as_ref();
    for child in entries {
        check()?;
        let child_path = child.path();
        partial.visited_item_count = adding_clamped(partial.visited_item_count, 1);
        if partial.visited_item_count == 1 || partial.visited_item_count % 64 == 0 {
            progress_reporter.emit(child_path, partial.visited_item_count);
        }

        // Swift: `isDirectoryHint ?? url.hasDirectoryPath`; a listed URL has
        // a directory path exactly when its metadata is a directory.
        let hinted_is_directory = child.is_directory_hint.unwrap_or_else(|| {
            child
                .metadata
                .as_ref()
                .is_some_and(|metadata| metadata.is_directory)
        });
        if has_active_exclusions
            && traversal
                .exclusion_matcher
                .excludes_known_normalized_path(child_path, hinted_is_directory)
        {
            continue;
        }

        let reloaded;
        let child_metadata = if let Some(prefetched) = &child.metadata {
            prefetched
        } else if item.reloads_missing_buffered_metadata {
            match traversal.metadata_loader.metadata(fs, child_path, false) {
                Ok(metadata) => {
                    reloaded = metadata;
                    &reloaded
                }
                Err(error) => {
                    partial.record_warning(child_path, &error);
                    continue;
                }
            }
        } else {
            // Swift falls back to `NSFileReadUnknownError`; the closest POSIX code is `EIO`.
            partial.record_errno_warning(child_path, child.enumeration_error.unwrap_or(libc::EIO));
            continue;
        };

        if !needs_descent_after_accounting(
            child_path,
            child_metadata,
            hinted_is_directory,
            has_active_exclusions,
            item,
            traversal.exclusion_matcher,
            partial,
        ) {
            continue;
        }

        let child_identity = child_metadata.file_identity.as_ref();
        let expected_identity = child_identity
            .filter(|identity| {
                identity.is_file_system_identity()
                    && verifies_directory_identity(child_path, traversal.metadata_loader.firmlinks())
            })
            .cloned();
        append_directory_work_item(
            child_path.to_owned(),
            child_metadata,
            child_identity.and_then(FileIdentity::file_system_device_id),
            expected_identity,
            item,
            partial,
            pending_items,
        );
    }
    Ok(())
}

/// Accounts a file into `partial`; returns whether the child is a directory
/// to descend into. `knows_path` is Swift's non-nil `knownPath` (exclusions
/// are active).
fn needs_descent_after_accounting<F: FileSystem>(
    child_path: &str,
    metadata: &NodeMetadata,
    hinted_is_directory: bool,
    knows_path: bool,
    item: &AtomicSummaryWorkItem<F>,
    exclusion_matcher: &ScanExclusionMatcher,
    partial: &mut AtomicDirectorySummaryPartial,
) -> bool {
    if metadata.is_directory != hinted_is_directory
        && knows_path
        && exclusion_matcher.excludes_known_normalized_path(child_path, metadata.is_directory)
    {
        return false;
    }
    if metadata.is_dataless {
        return false;
    }
    partial.update_accessibility(metadata.is_readable);
    if !metadata.is_directory {
        partial.accumulate_file(metadata, child_path, &item.owner_node_id);
        return false;
    }
    true
}

fn append_directory_work_item<F: FileSystem>(
    child_path: String,
    metadata: &NodeMetadata,
    device_id: Option<u64>,
    expected_identity: Option<FileIdentity>,
    item: &AtomicSummaryWorkItem<F>,
    partial: &mut AtomicDirectorySummaryPartial,
    pending_items: &mut Vec<AtomicSummaryWorkItem<F>>,
) {
    if let Some(boundary_error) = item
        .volume_boundary_policy
        .descent_boundary_error(device_id, metadata.is_mount_point)
    {
        partial.record_warning(&child_path, &boundary_error);
        return;
    }
    pending_items.push(
        AtomicSummaryWorkItem::new(
            child_path,
            metadata.is_package || item.treat_packages_as_directories,
            item.owner_node_id.clone(),
        )
        .with_expected_identity(expected_identity)
        .with_volume_boundary_policy(Arc::clone(&item.volume_boundary_policy)),
    );
}

/// Seeds a job's accumulator from the root's readability, recording a
/// warning when it cannot be read (Swift `makeInitialAccumulator`).
pub(crate) fn initial_accumulator<F: FileSystem + ?Sized>(fs: &F, path: &str) -> AtomicSummaryAccumulator {
    let mut accumulator = AtomicSummaryAccumulator::default();
    match fs.metadata(path) {
        Ok(metadata) => accumulator.update_accessibility(metadata.is_readable),
        Err(error) => accumulator.record_warning(path, &error),
    }
    accumulator
}
