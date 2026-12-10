//! The auto-summary gate and descendant probe (Swift
//! `AtomicDirectorySummaryProbe.swift`).
//!
//! The probe walks a candidate directory depth-first, exactly as
//! `FileManager.DirectoryEnumerator` would, until it has sampled enough
//! files to accept or reject it, or hits its visit budget. The native walk
//! keeps one frame per open directory: an accepted probe hands its frames
//! to the summary pool, a rejected one drains and returns the listings it
//! can keep within the replay budget. When the native listing is
//! unavailable the probe restarts through a path-based walk.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use radix_core::Cancelled;
use radix_core::exclusion::ScanExclusionMatcher;
use radix_core::math::adding_clamped;
use radix_fs::FileSystem;

use crate::CancellationCheck;
use crate::entry::{AtomicDirectoryProbeListing, DirectoryEntry};
use crate::metadata::NodeMetadata;
use crate::policy::{is_node_dependency_layout_directory, verifies_directory_identity};
use crate::summary::listing::{
    CursorOptions, FoundationChild, ListingError, SummaryCursor, directory_entries,
    foundation_directory_contents,
};
use crate::summary::models::{
    AtomicDirectoryProbeOutcome, AtomicDirectoryProbeProfile, AtomicDirectoryProbeResumeState,
    AtomicDirectorySummaryPartial, AtomicSummaryWorkItem,
};
use crate::summary::summarizer::AtomicDirectorySummarizer;
use crate::summary::{PROGRESS_HEARTBEAT_INTERVAL, SummaryProgressContext};

/// Open cursors one probe may hold; deeper directories are read eagerly.
pub const MAX_ACTIVE_PROBE_CURSORS: usize = 64;

/// Swift `directoryOnlyProbeLimit(minFileCount:)`: how many directories a
/// probe without files visits before giving up.
#[must_use]
pub fn directory_only_probe_limit(min_file_count: i64) -> i64 {
    (min_file_count / 4).clamp(64, 512)
}

/// The probe's visit budget: `max(5_000, 8 × min)` in dependency layouts,
/// `max(1_000, min)` elsewhere.
#[must_use]
pub fn max_probe_visited_items(min_file_count: i64, is_node_dependency_layout: bool) -> i64 {
    if is_node_dependency_layout {
        min_file_count.saturating_mul(8).max(5_000)
    } else {
        min_file_count.max(1_000)
    }
}

/// Swift `shouldRunDescendantAtomicProbe`: always in dependency layouts;
/// otherwise when some child is a directory and there are at least
/// `max(1, min / 10)` children.
#[must_use]
pub fn should_run_descendant_atomic_probe(
    child_entries: &[DirectoryEntry],
    min_file_count: i64,
    is_node_dependency_layout: bool,
) -> bool {
    if is_node_dependency_layout {
        return true;
    }
    if !child_entries.iter().any(DirectoryEntry::is_directory) {
        return false;
    }
    let minimum_immediate_entries = (min_file_count / 10).max(1);
    i64::try_from(child_entries.len()).unwrap_or(i64::MAX) >= minimum_immediate_entries
}

/// Swift `immediateChildrenSuggestAtomicDirectory`: every child has
/// metadata, at least one is a file, and the files' average logical size is
/// at most `max_average_file_size`. A size sum that overflows rejects.
///
/// # Errors
/// [`Cancelled`] when `check` cancels (before the loop and per child).
pub fn immediate_children_suggest_atomic_directory(
    child_entries: &[DirectoryEntry],
    max_average_file_size: i64,
    check: &mut CancellationCheck<'_>,
) -> Result<bool, Cancelled> {
    check()?;
    let mut total_size: i64 = 0;
    let mut file_count: i64 = 0;
    for child in child_entries {
        check()?;
        let Some(metadata) = &child.metadata else {
            return Ok(false);
        };
        if !metadata.is_directory {
            let Some(sum) = total_size.checked_add(metadata.logical_size) else {
                return Ok(false);
            };
            total_size = sum;
            file_count += 1;
        }
    }
    if file_count <= 0 {
        return Ok(false);
    }
    Ok(total_size / file_count <= max_average_file_size)
}

/// The inputs of a descendant probe.
#[derive(Clone, Debug)]
pub struct AtomicProbeRequest<'a> {
    pub path: &'a str,
    /// The root's children, already listed and classified by the caller.
    pub root_entries: &'a [DirectoryEntry],
    pub root_metadata: &'a NodeMetadata,
    pub include_hidden_files: bool,
    pub treat_packages_as_directories: bool,
    pub is_node_dependency_layout: bool,
    pub min_file_count: i64,
    pub max_average_file_size: i64,
    pub exclusion_matcher: &'a Arc<ScanExclusionMatcher>,
    /// Entries a rejected probe may keep for reuse (Swift `replayEntryLimit`).
    pub replay_entry_limit: usize,
}

impl<'a> AtomicProbeRequest<'a> {
    /// A request with the default replay budget.
    #[must_use]
    pub fn new(
        path: &'a str,
        root_entries: &'a [DirectoryEntry],
        root_metadata: &'a NodeMetadata,
        exclusion_matcher: &'a Arc<ScanExclusionMatcher>,
    ) -> Self {
        Self {
            path,
            root_entries,
            root_metadata,
            include_hidden_files: true,
            treat_packages_as_directories: false,
            is_node_dependency_layout: false,
            min_file_count: crate::policy::atomic_directory_thresholds::MIN_FILE_COUNT,
            max_average_file_size: crate::policy::atomic_directory_thresholds::MAX_AVERAGE_FILE_SIZE,
            exclusion_matcher,
            replay_entry_limit: AtomicDirectoryProbeListing::RETAINED_ENTRY_LIMIT,
        }
    }
}

/// One open directory of the native probe (Swift `BulkAtomicProbeFrame`).
struct ProbeFrame<F: FileSystem> {
    work_item: AtomicSummaryWorkItem<F>,
    reusable_entries: Vec<DirectoryEntry>,
    enumerated_item_count: usize,
    retains_reusable_listing: bool,
}

impl<F: FileSystem> fmt::Debug for ProbeFrame<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProbeFrame")
            .field("work_item", &self.work_item)
            .field("reusable_entries", &self.reusable_entries.len())
            .field("retains_reusable_listing", &self.retains_reusable_listing)
            .finish_non_exhaustive()
    }
}

impl<F: FileSystem> ProbeFrame<F> {
    fn new(work_item: AtomicSummaryWorkItem<F>, retains_reusable_listing: bool) -> Self {
        Self {
            work_item,
            reusable_entries: Vec::new(),
            enumerated_item_count: 0,
            retains_reusable_listing,
        }
    }

    /// A listing costs `max(1, entries)` of the shared budget; exceeding it
    /// drops this frame's listing for good.
    fn append_reusable_entries(
        &mut self,
        entries: &[DirectoryEntry],
        enumerated_item_count: usize,
        retained_entry_cost: &mut i64,
        entry_limit: i64,
    ) {
        if !self.retains_reusable_listing {
            return;
        }
        let previous_cost = count(self.reusable_entries.len()).max(1);
        let next_cost = count(self.reusable_entries.len() + entries.len()).max(1);
        if *retained_entry_cost + next_cost - previous_cost > entry_limit {
            *retained_entry_cost -= previous_cost;
            self.reusable_entries = Vec::new();
            self.retains_reusable_listing = false;
            return;
        }
        *retained_entry_cost += next_cost - previous_cost;
        self.reusable_entries.extend_from_slice(entries);
        self.enumerated_item_count += enumerated_item_count;
    }

    fn drop_reusable_listing(&mut self, retained_entry_cost: &mut i64) {
        *retained_entry_cost -= count(self.reusable_entries.len()).max(1);
        self.reusable_entries = Vec::new();
        self.retains_reusable_listing = false;
    }

    fn into_listing(self) -> (String, AtomicDirectoryProbeListing) {
        (
            self.work_item.path,
            AtomicDirectoryProbeListing {
                entries: self.reusable_entries,
                enumerated_item_count: self.enumerated_item_count,
            },
        )
    }
}

fn count(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// Mutable state of the native probe walk.
struct BulkProbe<F: FileSystem> {
    profile: AtomicDirectoryProbeProfile,
    visited_items: i64,
    partial: AtomicDirectorySummaryPartial,
    reusable_directory_listings: HashMap<String, AtomicDirectoryProbeListing>,
    retained_entry_cost: i64,
    fully_enumerated: bool,
    frames: Vec<ProbeFrame<F>>,
    active_cursor_count: usize,
}

impl<F: FileSystem> BulkProbe<F> {
    fn abandon_top_frame(&mut self, error: &std::io::Error) {
        let Some(frame) = self.frames.pop() else {
            return;
        };
        self.partial.record_warning(&frame.work_item.path, error);
        self.fully_enumerated = false;
        if frame.retains_reusable_listing {
            self.retained_entry_cost -= count(frame.reusable_entries.len()).max(1);
        }
        if frame.work_item.cursor.is_some() {
            self.active_cursor_count -= 1;
        }
    }
}

impl<F: FileSystem + 'static> AtomicDirectorySummarizer<F> {
    /// Swift `descendantAtomicProbeProfile`: samples the subtree under
    /// `request.path`, through the native listing or, when that is
    /// unavailable, through a path-based depth-first walk.
    ///
    /// # Errors
    /// [`Cancelled`] when `check` cancels.
    pub fn descendant_atomic_probe_profile(
        &self,
        request: &AtomicProbeRequest<'_>,
        check: &mut CancellationCheck<'_>,
        progress: &mut SummaryProgressContext<'_>,
    ) -> Result<AtomicDirectoryProbeOutcome<F>, Cancelled> {
        check()?;
        let start = self.diagnostics().map(crate::diagnostics::ScanDiagnostics::start);
        let max_visited_items =
            max_probe_visited_items(request.min_file_count, request.is_node_dependency_layout);
        let outcome =
            match self.bulk_descendant_atomic_probe_profile(request, max_visited_items, check, progress)? {
                Some(outcome) => outcome,
                None => self.foundation_descendant_atomic_probe_profile(
                    request,
                    max_visited_items,
                    check,
                    progress,
                )?,
            };
        if let (Some(diagnostics), Some(start)) = (self.diagnostics(), start) {
            let profile = outcome.profile;
            diagnostics.record(
                "atomic.probe",
                request.path,
                start,
                usize::try_from(outcome.visited_item_count).ok(),
                Some(format!(
                    "files={} dirs={} nodeDeps={}",
                    profile.observed_file_count,
                    profile.observed_directory_count,
                    profile.observed_node_dependency_layout
                )),
            );
        }
        Ok(outcome)
    }

    /// The `FileManager.enumerator` compatibility probe.
    #[allow(clippy::too_many_lines)]
    fn foundation_descendant_atomic_probe_profile(
        &self,
        request: &AtomicProbeRequest<'_>,
        max_visited_items: i64,
        check: &mut CancellationCheck<'_>,
        progress: &mut SummaryProgressContext<'_>,
    ) -> Result<AtomicDirectoryProbeOutcome<F>, Cancelled> {
        let fs = self.file_system();
        let loader = self.metadata_loader();
        let policy = self.volume_boundary_policy();
        let is_node_dependency_layout = request.is_node_dependency_layout;
        let mut visited_items: i64 = 0;
        let mut profile = AtomicDirectoryProbeProfile {
            observed_node_dependency_layout: is_node_dependency_layout,
            ..AtomicDirectoryProbeProfile::default()
        };
        let has_active_exclusions = !request.exclusion_matcher.is_empty();
        let outcome = |profile, visited| AtomicDirectoryProbeOutcome::new(profile, None, visited);

        // The enumerator's error handler returns `true`: unreadable
        // directories are skipped silently.
        let list =
            |path: &str, check: &mut CancellationCheck<'_>| -> Result<Vec<FoundationChild>, Cancelled> {
                match foundation_directory_contents(fs.as_ref(), path, request.include_hidden_files, check) {
                    Ok(listing) => Ok(listing.children),
                    Err(crate::ScanError::Cancelled) => Err(Cancelled),
                    Err(crate::ScanError::Io(_)) => Ok(Vec::new()),
                }
            };
        let mut stack: Vec<std::vec::IntoIter<FoundationChild>> =
            vec![list(request.path, check)?.into_iter()];
        let mut pending_descent: Option<String> = None;

        loop {
            if let Some(directory) = pending_descent.take() {
                let children = list(&directory, check)?;
                stack.push(children.into_iter());
            }
            let Some(top) = stack.last_mut() else {
                break;
            };
            let Some(child) = top.next() else {
                stack.pop();
                continue;
            };
            check()?;
            visited_items += 1;
            if visited_items == 1 || visited_items % 64 == 0 {
                self.emit_progress_heartbeat(&child.path, progress);
            }
            if visited_items > max_visited_items {
                return Ok(outcome(profile, visited_items));
            }

            let hinted_is_directory = child.is_directory_hint;
            if child.is_dataless_hint {
                // Swift `datalessStatus(at:)`: skipped, without descending.
                continue;
            }
            if has_active_exclusions
                && request
                    .exclusion_matcher
                    .excludes_known_normalized_path(&child.path, hinted_is_directory)
            {
                continue;
            }

            let entry = match child.metadata {
                Some(Ok(entry)) => entry,
                Some(Err(_)) => return Ok(outcome(profile, visited_items)),
                None => match fs.metadata(&child.path) {
                    Ok(entry) => entry,
                    Err(_) => return Ok(outcome(profile, visited_items)),
                },
            };
            let is_directory = entry.is_directory;
            let is_symbolic_link = entry.is_symbolic_link;

            if is_directory != hinted_is_directory
                && has_active_exclusions
                && request
                    .exclusion_matcher
                    .excludes_known_normalized_path(&child.path, is_directory)
            {
                continue;
            }

            if is_directory && policy.requires_child_device_identity() {
                let Ok(child_identity) = loader.file_system_identity(fs.as_ref(), &child.path) else {
                    return Ok(outcome(profile, visited_items));
                };
                if policy.should_stop_descent(child_identity.file_system_device_id(), false) {
                    continue;
                }
            }

            if is_node_dependency_layout_directory(&child.path) {
                profile.observed_node_dependency_layout = true;
            }

            if is_directory {
                profile.observed_directory_count += 1;
                // Dense file caches reveal files quickly; directory-only trees should traverse normally.
                if !is_node_dependency_layout
                    && profile.observed_file_count == 0
                    && profile.observed_directory_count >= directory_only_probe_limit(request.min_file_count)
                {
                    return Ok(outcome(profile, visited_items));
                }
                pending_descent = Some(child.path);
                continue;
            }
            if is_symbolic_link {
                continue;
            }

            profile.total_sampled_logical_size =
                adding_clamped(profile.total_sampled_logical_size, entry.logical_size);
            profile.observed_file_count += 1;

            if profile.suggests_atomic_directory(request.min_file_count, request.max_average_file_size) {
                return Ok(outcome(profile, visited_items));
            }
            // Once minimum sample is large-file-biased, skip summary and keep full detail.
            if profile.observed_file_count >= request.min_file_count {
                return Ok(outcome(profile, visited_items));
            }
        }
        Ok(outcome(profile, visited_items))
    }

    /// Mirrors `FileManager.DirectoryEnumerator`'s depth-first probe using
    /// immediate-child batches. `Ok(None)` selects the path-based probe.
    #[allow(clippy::too_many_lines)]
    fn bulk_descendant_atomic_probe_profile(
        &self,
        request: &AtomicProbeRequest<'_>,
        max_visited_items: i64,
        check: &mut CancellationCheck<'_>,
        progress: &mut SummaryProgressContext<'_>,
    ) -> Result<Option<AtomicDirectoryProbeOutcome<F>>, Cancelled> {
        let fs = self.file_system();
        let loader = self.metadata_loader();
        let replay_entry_limit = count(request.replay_entry_limit);
        let is_node_dependency_layout = request.is_node_dependency_layout;
        let has_active_exclusions = !request.exclusion_matcher.is_empty();
        let mut partial = AtomicDirectorySummaryPartial::default();
        partial.update_accessibility(request.root_metadata.is_readable);
        // The caller already enumerated and classified the root directory.
        // A successful probe hands these frames directly to the summary queue.
        let root_item =
            AtomicSummaryWorkItem::new(request.path, request.treat_packages_as_directories, request.path)
                .with_volume_boundary_policy(Arc::clone(self.volume_boundary_policy()))
                .with_buffered_entries(request.root_entries.to_vec());
        let mut probe = BulkProbe {
            profile: AtomicDirectoryProbeProfile {
                observed_node_dependency_layout: is_node_dependency_layout,
                ..AtomicDirectoryProbeProfile::default()
            },
            visited_items: 0,
            partial,
            reusable_directory_listings: HashMap::new(),
            retained_entry_cost: 0,
            fully_enumerated: true,
            frames: vec![ProbeFrame::new(root_item, false)],
            active_cursor_count: 0,
        };

        while let Some(frame) = probe.frames.last_mut() {
            check()?;
            if frame.work_item.next_entry_index >= frame.work_item.buffered_entries.len() {
                if frame.work_item.cursor.is_none() && frame.work_item.needs_cursor {
                    let options = CursorOptions {
                        expected_identity: frame.work_item.expected_identity.as_ref(),
                        include_hidden_files: request.include_hidden_files,
                        loads_package_metadata: !frame.work_item.treat_packages_as_directories,
                        entry_inclusion: None,
                    };
                    if probe.active_cursor_count >= MAX_ACTIVE_PROBE_CURSORS {
                        match directory_entries(fs, loader, &frame.work_item.path, options, check) {
                            Ok(Some(listing)) => {
                                frame.work_item.next_entry_index = 0;
                                frame.work_item.needs_cursor = false;
                                frame.append_reusable_entries(
                                    &listing.entries,
                                    listing.enumerated_item_count,
                                    &mut probe.retained_entry_cost,
                                    replay_entry_limit,
                                );
                                frame.work_item.buffered_entries = listing.entries;
                                continue;
                            }
                            Ok(None) => return Ok(None),
                            Err(ListingError::Cancelled) => return Err(Cancelled),
                            Err(error) => {
                                probe.abandon_top_frame(&error.into_io_error());
                                continue;
                            }
                        }
                    }
                    match SummaryCursor::open(fs, loader, &frame.work_item.path, options, check) {
                        Ok(cursor) => {
                            frame.work_item.cursor = Some(cursor);
                            frame.work_item.needs_cursor = false;
                            probe.active_cursor_count += 1;
                        }
                        Err(ListingError::Cancelled) => return Err(Cancelled),
                        Err(error) => {
                            probe.abandon_top_frame(&error.into_io_error());
                            continue;
                        }
                    }
                }

                let frame = probe.frames.last_mut().expect("the frame is still on the stack");
                if let Some(cursor) = &mut frame.work_item.cursor {
                    match cursor.next_batch(check) {
                        Ok(Some(batch)) => {
                            frame.work_item.next_entry_index = 0;
                            frame.append_reusable_entries(
                                &batch.entries,
                                batch.enumerated_item_count,
                                &mut probe.retained_entry_cost,
                                replay_entry_limit,
                            );
                            frame.work_item.buffered_entries = batch.entries;
                            continue;
                        }
                        Ok(None) => {}
                        Err(ListingError::Cancelled) => return Err(Cancelled),
                        Err(ListingError::Unavailable) => return Ok(None),
                        Err(ListingError::Failed(error)) => {
                            probe.abandon_top_frame(&error);
                            continue;
                        }
                    }
                }
                let completed = probe.frames.pop().expect("the frame is still on the stack");
                if completed.work_item.cursor.is_some() {
                    debug_assert!(probe.active_cursor_count > 0);
                    probe.active_cursor_count -= 1;
                }
                if completed.retains_reusable_listing {
                    let (path, listing) = completed.into_listing();
                    probe.reusable_directory_listings.insert(path, listing);
                }
                continue;
            }

            let entry_index = frame.work_item.next_entry_index;
            frame.work_item.next_entry_index += 1;
            let entry = &frame.work_item.buffered_entries[entry_index];
            probe.visited_items += 1;
            if probe.visited_items == 1 || probe.visited_items % 64 == 0 {
                self.emit_progress_heartbeat(entry.path(), progress);
            }
            if probe.visited_items > max_visited_items {
                return rejected_probe_outcome(probe, replay_entry_limit, check).map(Some);
            }
            let Some(metadata) = entry.metadata.clone() else {
                return rejected_probe_outcome(probe, replay_entry_limit, check).map(Some);
            };
            if metadata.is_dataless {
                continue;
            }
            let entry_path = entry.path().to_owned();
            if has_active_exclusions
                && request
                    .exclusion_matcher
                    .excludes_known_normalized_path(&entry_path, metadata.is_directory)
            {
                continue;
            }

            if metadata.is_directory
                && let Some(boundary_error) = frame.work_item.volume_boundary_policy.descent_boundary_error(
                    metadata
                        .file_identity
                        .as_ref()
                        .and_then(|identity| identity.file_system_device_id()),
                    metadata.is_mount_point,
                )
            {
                probe.partial.record_warning(&entry_path, &boundary_error);
                continue;
            }

            if is_node_dependency_layout_directory(&entry_path) {
                probe.profile.observed_node_dependency_layout = true;
            }
            probe.partial.update_accessibility(metadata.is_readable);

            if metadata.is_directory {
                probe.profile.observed_directory_count += 1;
                if !is_node_dependency_layout
                    && probe.profile.observed_file_count == 0
                    && probe.profile.observed_directory_count
                        >= directory_only_probe_limit(request.min_file_count)
                {
                    return rejected_probe_outcome(probe, replay_entry_limit, check).map(Some);
                }

                let treats_packages_as_directories =
                    metadata.is_package || frame.work_item.treat_packages_as_directories;
                let retains_reusable_listing =
                    !treats_packages_as_directories && probe.retained_entry_cost < replay_entry_limit;
                if retains_reusable_listing {
                    probe.retained_entry_cost += 1;
                }
                let expected_identity = if verifies_directory_identity(&entry_path, loader.firmlinks()) {
                    metadata.file_identity.clone()
                } else {
                    None
                };
                let child = AtomicSummaryWorkItem::new(
                    entry_path,
                    treats_packages_as_directories,
                    frame.work_item.owner_node_id.clone(),
                )
                .with_expected_identity(expected_identity)
                .with_volume_boundary_policy(Arc::clone(&frame.work_item.volume_boundary_policy));
                probe
                    .frames
                    .push(ProbeFrame::new(child, retains_reusable_listing));
                continue;
            }
            probe
                .partial
                .accumulate_file(&metadata, &entry_path, &frame.work_item.owner_node_id);
            if metadata.is_symbolic_link {
                continue;
            }

            probe.profile.total_sampled_logical_size =
                adding_clamped(probe.profile.total_sampled_logical_size, metadata.logical_size);
            probe.profile.observed_file_count += 1;
            if probe
                .profile
                .suggests_atomic_directory(request.min_file_count, request.max_average_file_size)
            {
                let mut work_items = Vec::with_capacity(probe.frames.len());
                for mut frame in probe.frames {
                    frame.work_item.requires_root_restart_on_fallback = true;
                    work_items.push(frame.work_item);
                }
                let resume_state =
                    AtomicDirectoryProbeResumeState::new(probe.partial, work_items, probe.visited_items);
                return Ok(Some(AtomicDirectoryProbeOutcome::new(
                    probe.profile,
                    Some(resume_state),
                    probe.visited_items,
                )));
            }
            if probe.profile.observed_file_count >= request.min_file_count {
                return rejected_probe_outcome(probe, replay_entry_limit, check).map(Some);
            }
        }

        let mut outcome = AtomicDirectoryProbeOutcome::new(probe.profile, None, probe.visited_items);
        outcome.reusable_directory_listings = probe.reusable_directory_listings;
        outcome.fully_exhausted = probe.fully_enumerated;
        Ok(Some(outcome))
    }

    /// Swift `emitProgressHeartbeat`: records the current path and reports
    /// it through the pool at most every
    /// [`PROGRESS_HEARTBEAT_INTERVAL`].
    pub fn emit_progress_heartbeat(&self, current_path: &str, progress: &mut SummaryProgressContext<'_>) {
        current_path.clone_into(&mut progress.metrics.current_path);
        let now = Instant::now();
        if !progress.emission_state.is_due(now, PROGRESS_HEARTBEAT_INTERVAL) {
            return;
        }
        progress.emission_state.last_progress_emission = Some(now);
        self.summary_pool()
            .report_current_path(current_path, progress.sink);
    }
}

/// Swift `rejectedProbeOutcome`: drains the open frames that still keep
/// their listings (innermost first), within the replay budget, and closes
/// every cursor.
fn rejected_probe_outcome<F: FileSystem>(
    probe: BulkProbe<F>,
    entry_limit: i64,
    check: &mut CancellationCheck<'_>,
) -> Result<AtomicDirectoryProbeOutcome<F>, Cancelled> {
    let BulkProbe {
        profile,
        visited_items,
        mut reusable_directory_listings,
        mut retained_entry_cost,
        mut frames,
        ..
    } = probe;
    // Dropping `frames` on any return closes every cursor (Swift's `defer`).
    for index in (0..frames.len()).rev() {
        check()?;
        let frame = &mut frames[index];
        if !frame.retains_reusable_listing || frame.work_item.needs_cursor {
            continue;
        }
        if let Some(mut cursor) = frame.work_item.cursor.take() {
            loop {
                match cursor.next_batch(check) {
                    Ok(Some(batch)) => {
                        frame.append_reusable_entries(
                            &batch.entries,
                            batch.enumerated_item_count,
                            &mut retained_entry_cost,
                            entry_limit,
                        );
                        if !frame.retains_reusable_listing {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(ListingError::Cancelled) => return Err(Cancelled),
                    Err(_) => {
                        frame.drop_reusable_listing(&mut retained_entry_cost);
                        break;
                    }
                }
            }
        }
        if !frame.retains_reusable_listing {
            continue;
        }
        let path = frame.work_item.path.clone();
        reusable_directory_listings.insert(
            path,
            AtomicDirectoryProbeListing {
                entries: std::mem::take(&mut frame.reusable_entries),
                enumerated_item_count: frame.enumerated_item_count,
            },
        );
    }
    let mut outcome = AtomicDirectoryProbeOutcome::new(profile, None, visited_items);
    outcome.reusable_directory_listings = reusable_directory_listings;
    Ok(outcome)
}
