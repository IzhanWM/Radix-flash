//! Incremental rescans (Swift `IncrementalScanService.swift`,
//! `IncrementalRescanPlanner.swift` and the event-history models).
//!
//! A rescan of a complete live snapshot reads the file-system events since
//! the snapshot's checkpoint, plans the smallest safe update
//! ([`planner::IncrementalRescanPlanner`]) and applies it:
//!
//! - a **relist** reads one directory's immediate children again and keeps
//!   every child folder whose identity, package and readability are
//!   unchanged from the baseline tree (Swift's "shallow replacement"); new
//!   or changed child folders are scanned, files are rebuilt from the
//!   listing;
//! - a **subtree rescan** scans one folder again with the original scan's
//!   namespace behavior and summary depth.
//!
//! The replacements are spliced into the baseline in one transaction. Any
//! doubt (dropped events, clones or hard links whose accounting spans
//! folders, a changed target, too much work) falls back to a full scan and
//! reports why through [`ScanExecutionMode::FullFallback`].
//!
//! Swift returns `AsyncThrowingStream`s; as with [`ScanEngine::scan`], the
//! Rust forms block, call `events` on the calling thread with every
//! execution-mode, progress and warning event, and return the snapshot
//! (Swift's `.finished`) or the error. Relists run on scoped worker threads
//! capped by Swift's `shallowRelistWorkerLimit`.

pub mod history;
pub mod planner;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

use radix_core::Cancelled;
use radix_core::collation::display_order;
use radix_core::exclusion::ScanExclusionMatcher;
use radix_core::path::standardized_path;
use radix_core::progress::ScanMetrics;
use radix_core::record::{DirectorySpec, FileNodeRecord, ScanWarning};
use radix_core::snapshot::{
    ScanIncrementalCheckpoint, ScanOptions, ScanSnapshot, ScanSnapshotSource, ScanTarget, ScanTargetKind,
    SnapshotSpec, now,
};
use radix_core::store::{FileTreeStore, StoreError, SubtreeSource};
use radix_fs::FileSystem;

pub use history::{
    EventHistoryCollector, EventPathProjection, FileSystemEventFlags, FileSystemEventHistory,
    FileSystemEventHistoryError, FileSystemEventHistoryProvider, FileSystemEventRecord, NoEventHistory,
};
pub use planner::{IncrementalRescanPlan, IncrementalRescanPlanner};

use crate::ScanError;
use crate::engine::{
    IncrementalRescanFallbackReason, ScanDirectoryMaterialization, ScanEngine, ScanExecutionMode,
    ScanProgressEvent, ShallowListingError,
};
use crate::metadata::NodeMetadata;
use crate::policy::{
    requires_deep_scan_for_auto_summary, shallow_relist_classification_worker_limit,
    shallow_relist_worker_limit, subtree_scan_options,
};
use crate::summary::SharedCancellationCheck;

/// Swift `IncrementalScanService`: full scans that capture an event
/// checkpoint, subtree scans, and incremental rescans.
pub struct IncrementalScanService<F: FileSystem + 'static> {
    engine: ScanEngine<F>,
    event_history: Arc<dyn FileSystemEventHistoryProvider>,
    planner: IncrementalRescanPlanner,
}

impl<F: FileSystem + 'static> Clone for IncrementalScanService<F> {
    fn clone(&self) -> Self {
        Self {
            engine: self.engine.clone(),
            event_history: Arc::clone(&self.event_history),
            planner: self.planner,
        }
    }
}

impl<F: FileSystem + 'static> fmt::Debug for IncrementalScanService<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IncrementalScanService")
            .field("engine", &self.engine)
            .finish_non_exhaustive()
    }
}

/// Swift `ShallowReplacement`.
struct ShallowReplacement {
    directory_id: String,
    tree_store: FileTreeStore,
    warnings: Vec<ScanWarning>,
    preserved_subtree_ids: HashSet<String>,
}

/// Why a relist failed (Swift `ShallowRelistError` and the errors it
/// rethrows). Anything but cancellation makes the rescan fall back; Swift
/// only logs the detail, so it is not kept.
#[derive(Debug)]
enum RelistError {
    Cancelled,
    Failed,
}

impl From<Cancelled> for RelistError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl From<ScanError> for RelistError {
    fn from(error: ScanError) -> Self {
        match error {
            ScanError::Cancelled => Self::Cancelled,
            _ => Self::Failed,
        }
    }
}

impl From<StoreError> for RelistError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Cancelled => Self::Cancelled,
            _ => Self::Failed,
        }
    }
}

/// The engine's form of a shared cancellation check.
fn engine_check(
    check: &SharedCancellationCheck,
) -> impl Fn() -> Result<(), Cancelled> + Send + Sync + 'static {
    let check = Arc::clone(check);
    move || check()
}

fn count(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

#[allow(clippy::cast_precision_loss)]
fn fraction(numerator: f64, denominator: usize) -> f64 {
    (numerator / denominator.max(1) as f64 * 0.95).min(0.95)
}

/// Swift's private `path(_:isContainedIn:)`.
fn path_is_contained_in(path: &str, root_path: &str) -> bool {
    path == root_path
        || (path.len() > root_path.len()
            && path.starts_with(root_path)
            && path[root_path.len()..].starts_with('/'))
}

/// A folder target for a node path inside a scan.
fn folder_target(path: &str) -> ScanTarget {
    ScanTarget::from_path(path, Some(ScanTargetKind::Folder), None)
}

/// Swift `canPreserveDirectory(baselineNode:metadata:)`.
fn can_preserve_directory(baseline_node: Option<&FileNodeRecord>, metadata: &NodeMetadata) -> bool {
    let Some(baseline_node) = baseline_node else {
        return false;
    };
    let Some(file_identity) = &metadata.file_identity else {
        return false;
    };
    baseline_node.is_directory
        && !baseline_node.is_symbolic_link
        && metadata.is_directory
        && !metadata.is_symbolic_link
        && baseline_node.is_package == metadata.is_package
        && baseline_node.is_self_accessible == metadata.is_readable
        && baseline_node.file_identity.as_ref() == Some(file_identity)
}

/// Swift `refreshedSnapshot(_:checkpoint:startedAt:)`: the baseline's tree
/// as a new live snapshot with a new checkpoint.
fn refreshed_snapshot(
    snapshot: &ScanSnapshot,
    checkpoint: ScanIncrementalCheckpoint,
    started_at: radix_core::record::Timestamp,
) -> ScanSnapshot {
    ScanSnapshot::new(SnapshotSpec {
        id: None,
        target: snapshot.target.clone(),
        tree_store: snapshot.tree_store.clone(),
        started_at,
        tree_read_started_at: Some(snapshot.tree_read_started_at),
        finished_at: Some(now()),
        scan_warnings: snapshot.scan_warnings.clone(),
        is_complete: true,
        scan_options: snapshot.scan_options.clone(),
        volume_capacity: snapshot.volume_capacity,
        source: ScanSnapshotSource::Live,
        incremental_checkpoint: Some(checkpoint),
        preserving_expansions_from: Some(snapshot),
    })
}

impl<F: FileSystem + 'static> IncrementalScanService<F> {
    /// A service over `engine` that reads events from `event_history`.
    #[must_use]
    pub fn new(engine: ScanEngine<F>, event_history: Arc<dyn FileSystemEventHistoryProvider>) -> Self {
        Self {
            engine,
            event_history,
            planner: IncrementalRescanPlanner,
        }
    }

    /// The engine the service scans with.
    #[must_use]
    pub const fn engine(&self) -> &ScanEngine<F> {
        &self.engine
    }

    /// Swift `scan(target:options:materialization:)`: a full scan whose
    /// snapshot carries the event checkpoint taken before it started.
    ///
    /// # Errors
    /// As [`ScanEngine::scan`].
    pub fn scan(
        &self,
        target: &ScanTarget,
        options: &ScanOptions,
        materialization: ScanDirectoryMaterialization,
        events: &mut dyn FnMut(ScanProgressEvent),
        check: &SharedCancellationCheck,
    ) -> Result<ScanSnapshot, ScanError> {
        self.full_scan(
            target,
            options,
            ScanExecutionMode::Full,
            materialization,
            events,
            check,
        )
    }

    /// Swift `scanSubtree(target:preservingBehaviorOf:options:preservingExpansionsFrom:)`:
    /// a scan of a folder inside the scan of `behavior_target`.
    ///
    /// # Errors
    /// As [`ScanEngine::scan`].
    pub fn scan_subtree(
        &self,
        target: &ScanTarget,
        behavior_target: &ScanTarget,
        options: &ScanOptions,
        baseline: Option<&ScanSnapshot>,
        events: &mut dyn FnMut(ScanProgressEvent),
        check: &SharedCancellationCheck,
    ) -> Result<ScanSnapshot, ScanError> {
        self.engine.scan_preserving(
            target,
            options,
            behavior_target,
            ScanDirectoryMaterialization::preserving(baseline),
            &mut *events,
            engine_check(check),
        )
    }

    /// Swift `fullScan(target:options:executionMode:materialization:)`.
    fn full_scan(
        &self,
        target: &ScanTarget,
        options: &ScanOptions,
        execution_mode: ScanExecutionMode,
        materialization: ScanDirectoryMaterialization,
        events: &mut dyn FnMut(ScanProgressEvent),
        check: &SharedCancellationCheck,
    ) -> Result<ScanSnapshot, ScanError> {
        events(ScanProgressEvent::ExecutionMode(execution_mode));
        // Swift logs and continues without a checkpoint.
        let checkpoint = self.event_history.current_checkpoint(&target.path).ok();
        check()?;
        let snapshot = self.engine.scan_preserving(
            target,
            options,
            target,
            materialization,
            &mut *events,
            engine_check(check),
        )?;
        Ok(snapshot.with_id(snapshot.id, checkpoint))
    }

    /// Swift `forwardFullScan`: the full scan an incremental rescan falls
    /// back to, reporting `reason`.
    fn forward_full_scan(
        &self,
        target: &ScanTarget,
        options: &ScanOptions,
        baseline: Option<&ScanSnapshot>,
        reason: IncrementalRescanFallbackReason,
        events: &mut dyn FnMut(ScanProgressEvent),
        check: &SharedCancellationCheck,
    ) -> Result<ScanSnapshot, ScanError> {
        self.full_scan(
            target,
            options,
            ScanExecutionMode::FullFallback(reason),
            ScanDirectoryMaterialization::preserving(baseline),
            events,
            check,
        )
    }

    /// Swift `rescan(target:options:from:relistingDirectoryPaths:)`: scans
    /// `target` again, reusing what `baseline` has where the event history
    /// shows it unchanged. `relisting_directory_paths` are directories to
    /// relist even without events (source parents of a move).
    ///
    /// Emits one [`ScanProgressEvent::ExecutionMode`] for the path taken
    /// (two when an incremental update falls back part-way).
    ///
    /// # Errors
    /// [`ScanError::Cancelled`] when `check` cancels (Swift ends the stream
    /// without a result), or the error of the full scan it fell back to.
    pub fn rescan<S: AsRef<str>>(
        &self,
        target: &ScanTarget,
        options: &ScanOptions,
        baseline: &ScanSnapshot,
        relisting_directory_paths: &[S],
        events: &mut dyn FnMut(ScanProgressEvent),
        check: &SharedCancellationCheck,
    ) -> Result<ScanSnapshot, ScanError> {
        let previous_checkpoint = match self.incremental_rescan_eligibility(baseline, target, options) {
            Ok(checkpoint) => checkpoint,
            Err(reason) => {
                let can_preserve_expansions = *target == baseline.target
                    && baseline.scan_options.as_ref() == Some(options)
                    && reason != IncrementalRescanFallbackReason::TargetIdentityChanged;
                return self.forward_full_scan(
                    target,
                    options,
                    can_preserve_expansions.then_some(baseline),
                    reason,
                    events,
                    check,
                );
            }
        };

        let history_check: &(dyn Fn() -> Result<(), Cancelled> + Send + Sync) = &**check;
        let read = self
            .event_history
            .current_checkpoint(&target.path)
            .and_then(|cutoff| {
                let history =
                    self.event_history
                        .history(&target.path, &previous_checkpoint, &cutoff, history_check)?;
                Ok((cutoff, history))
            });
        let (cutoff, history) = match read {
            Ok(read) => read,
            Err(FileSystemEventHistoryError::Cancelled) => return Err(ScanError::Cancelled),
            Err(_) => {
                return self.forward_full_scan(
                    target,
                    options,
                    Some(baseline),
                    IncrementalRescanFallbackReason::EventHistoryUnavailable,
                    events,
                    check,
                );
            }
        };

        let matcher = ScanExclusionMatcher::new(
            &options.exclusion_patterns,
            options.exclusion_root_path.as_deref().unwrap_or(&target.path),
            None,
        );
        let plan = self.planner.plan(
            &history,
            target,
            &baseline.tree_store,
            Some(&matcher),
            options.include_hidden_files,
            relisting_directory_paths,
        );
        match plan {
            IncrementalRescanPlan::FullScan(reason) => {
                self.forward_full_scan(target, options, Some(baseline), reason, events, check)
            }
            IncrementalRescanPlan::NoChanges => {
                events(ScanProgressEvent::ExecutionMode(
                    ScanExecutionMode::IncrementalNoChanges,
                ));
                Ok(refreshed_snapshot(baseline, cutoff, now()))
            }
            IncrementalRescanPlan::Update {
                relist_directory_ids,
                rescan_subtree_ids,
            } => {
                // A source-parent relist has no per-file event flags to
                // certify clone and hard-link changes. Preserve the
                // conservative whole-scan accounting fallback.
                let validates_shared_allocation = !relisting_directory_paths.is_empty();
                if validates_shared_allocation {
                    let none = HashSet::new();
                    for node_id in relist_directory_ids.iter().chain(&rescan_subtree_ids) {
                        if baseline.tree_store.subtree_contains_shared_allocation_metadata(
                            node_id,
                            None,
                            &none,
                            || check(),
                        )? {
                            return self.forward_full_scan(
                                target,
                                options,
                                Some(baseline),
                                IncrementalRescanFallbackReason::SharedAllocationTopologyChanged,
                                events,
                                check,
                            );
                        }
                    }
                }
                events(ScanProgressEvent::ExecutionMode(ScanExecutionMode::Incremental));
                self.perform_incremental_scan(
                    target,
                    options,
                    baseline,
                    cutoff,
                    &relist_directory_ids,
                    &rescan_subtree_ids,
                    validates_shared_allocation,
                    events,
                    check,
                )
            }
        }
    }

    /// Swift `performIncrementalScan`.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn perform_incremental_scan(
        &self,
        target: &ScanTarget,
        options: &ScanOptions,
        baseline: &ScanSnapshot,
        cutoff: ScanIncrementalCheckpoint,
        relist_directory_ids: &[String],
        rescan_subtree_ids: &[String],
        validates_shared_allocation: bool,
        events: &mut dyn FnMut(ScanProgressEvent),
        check: &SharedCancellationCheck,
    ) -> Result<ScanSnapshot, ScanError> {
        let started_at = now();
        let mut replacements: HashMap<String, FileTreeStore> = HashMap::new();
        let mut preserved_subtree_ids: HashSet<String> = HashSet::new();
        let mut replacement_warnings: Vec<ScanWarning> = Vec::new();
        let update_count = relist_directory_ids.len() + rescan_subtree_ids.len();
        let mut subtree_options = options.clone();
        if subtree_options.exclusion_root_path.is_none() {
            subtree_options.exclusion_root_path = Some(target.path.clone());
        }

        let mut completed_relists = 0usize;
        let relisted = self.shallow_replacements(
            relist_directory_ids,
            target,
            &subtree_options,
            baseline,
            |replacement| {
                completed_relists += 1;
                events(ScanProgressEvent::Progress(ScanMetrics {
                    current_path: replacement.directory_id.clone(),
                    discovered_items: count(update_count),
                    completed_items: count(completed_relists),
                    directories_visited: count(completed_relists),
                    progress_fraction: fraction(completed_relists as f64, update_count),
                    ..ScanMetrics::default()
                }));
                preserved_subtree_ids.extend(replacement.preserved_subtree_ids);
                replacement_warnings.extend(replacement.warnings);
                replacements.insert(replacement.directory_id, replacement.tree_store);
            },
            check,
        );
        match relisted {
            Ok(()) => {
                for warning in &replacement_warnings {
                    events(ScanProgressEvent::Warning(warning.clone()));
                }
            }
            Err(RelistError::Cancelled) => return Err(ScanError::Cancelled),
            Err(RelistError::Failed) => {
                return self.forward_full_scan(
                    target,
                    options,
                    Some(baseline),
                    IncrementalRescanFallbackReason::DirectoryRelistFailed,
                    events,
                    check,
                );
            }
        }

        let relist_count = relist_directory_ids.len();
        let mut completed_subtree_files = 0i64;
        let mut completed_subtree_directories = 0i64;
        for (subtree_index, node_id) in rescan_subtree_ids.iter().enumerate() {
            check()?;
            let Some(node) = baseline.tree_store.node_by_id(node_id) else {
                return self.forward_full_scan(
                    target,
                    options,
                    Some(baseline),
                    IncrementalRescanFallbackReason::ChangedSubtreeUnavailable,
                    events,
                    check,
                );
            };
            let mut subtree_files_visited = 0i64;
            let mut subtree_directories_visited = 0i64;
            let adjusted_subtree_options = subtree_scan_options(&subtree_options, &node.path, target);
            let scanned = self.engine.scan_preserving(
                &folder_target(&node.path),
                &adjusted_subtree_options,
                target,
                ScanDirectoryMaterialization::preserving(Some(baseline)),
                |event| match event {
                    ScanProgressEvent::ExecutionMode(_) | ScanProgressEvent::Finished(_) => {}
                    ScanProgressEvent::Progress(mut metrics) => {
                        subtree_files_visited = subtree_files_visited.max(metrics.files_visited);
                        subtree_directories_visited =
                            subtree_directories_visited.max(metrics.directories_visited);
                        metrics.files_visited = metrics.files_visited.saturating_add(completed_subtree_files);
                        metrics.directories_visited = metrics
                            .directories_visited
                            .saturating_add(count(relist_count))
                            .saturating_add(completed_subtree_directories);
                        let local_fraction = metrics.progress_fraction.clamp(0.0, 1.0);
                        #[allow(clippy::cast_precision_loss)]
                        let done = (relist_count + subtree_index) as f64;
                        metrics.progress_fraction = fraction(done + local_fraction, update_count);
                        events(ScanProgressEvent::Progress(metrics));
                    }
                    ScanProgressEvent::Warning(warning) => events(ScanProgressEvent::Warning(warning)),
                },
                engine_check(check),
            );
            let replacement = match scanned {
                Ok(replacement) => replacement,
                Err(ScanError::Cancelled) => return Err(ScanError::Cancelled),
                Err(_) => {
                    return self.forward_full_scan(
                        target,
                        options,
                        Some(baseline),
                        IncrementalRescanFallbackReason::SubtreeRescanFailed,
                        events,
                        check,
                    );
                }
            };
            replacement_warnings.extend(replacement.scan_warnings);
            replacements.insert(node_id.clone(), replacement.tree_store);
            completed_subtree_files = completed_subtree_files.saturating_add(subtree_files_visited);
            completed_subtree_directories =
                completed_subtree_directories.saturating_add(subtree_directories_visited);
        }

        check()?;
        let no_skipped_subtrees = HashSet::new();
        let (changed_from, skipping) = if validates_shared_allocation {
            (None, &no_skipped_subtrees)
        } else {
            (Some(&baseline.tree_store), &preserved_subtree_ids)
        };
        for replacement in replacements.values() {
            if replacement.subtree_contains_shared_allocation_metadata(
                replacement.root_id(),
                changed_from,
                skipping,
                || check(),
            )? {
                return self.forward_full_scan(
                    target,
                    options,
                    Some(baseline),
                    IncrementalRescanFallbackReason::SharedAllocationTopologyChanged,
                    events,
                    check,
                );
            }
        }
        let spliced = match baseline.replacing_subtrees(&replacements, &replacement_warnings, || check()) {
            Ok(Some(spliced)) => spliced,
            Err(StoreError::Cancelled) => return Err(ScanError::Cancelled),
            Ok(None) | Err(_) => {
                return self.forward_full_scan(
                    target,
                    options,
                    Some(baseline),
                    IncrementalRescanFallbackReason::TreeUpdateFailed,
                    events,
                    check,
                );
            }
        };
        Ok(ScanSnapshot::new(SnapshotSpec {
            id: None,
            target: target.clone(),
            tree_store: spliced.tree_store.clone(),
            started_at,
            tree_read_started_at: Some(baseline.tree_read_started_at),
            finished_at: Some(now()),
            scan_warnings: spliced.scan_warnings.clone(),
            is_complete: true,
            scan_options: Some(options.clone()),
            volume_capacity: baseline.volume_capacity,
            source: ScanSnapshotSource::Live,
            incremental_checkpoint: Some(cutoff),
            preserving_expansions_from: Some(&spliced),
        }))
    }

    /// Swift's relist task group: relists `directory_ids` on up to
    /// `shallowRelistWorkerLimit` threads, handing each finished
    /// replacement to `on_replacement` on this thread. The first failure
    /// stops the others and is returned.
    fn shallow_replacements(
        &self,
        directory_ids: &[String],
        target: &ScanTarget,
        options: &ScanOptions,
        baseline: &ScanSnapshot,
        mut on_replacement: impl FnMut(ShallowReplacement),
        check: &SharedCancellationCheck,
    ) -> Result<(), RelistError> {
        if directory_ids.is_empty() {
            return Ok(());
        }
        let conditions = self.engine.conditions();
        let worker_limit = shallow_relist_worker_limit(options, &conditions)
            .min(directory_ids.len())
            .max(1);
        let classification_worker_limit =
            shallow_relist_classification_worker_limit(options, worker_limit, &conditions);
        let aborted = Arc::new(AtomicBool::new(false));
        let group_check: SharedCancellationCheck = {
            let user_check = Arc::clone(check);
            let aborted = Arc::clone(&aborted);
            Arc::new(move || {
                if aborted.load(Ordering::Acquire) {
                    return Err(Cancelled);
                }
                user_check()
            })
        };
        let next_index = AtomicUsize::new(0);
        let (sender, receiver) = mpsc::channel::<Result<ShallowReplacement, RelistError>>();
        std::thread::scope(|scope| {
            for _ in 0..worker_limit {
                let sender = sender.clone();
                let next_index = &next_index;
                let group_check = &group_check;
                scope.spawn(move || {
                    loop {
                        let index = next_index.fetch_add(1, Ordering::Relaxed);
                        let Some(directory_id) = directory_ids.get(index) else {
                            break;
                        };
                        let result = self.shallow_replacement(
                            directory_id,
                            target,
                            options,
                            baseline,
                            classification_worker_limit,
                            group_check,
                        );
                        let failed = result.is_err();
                        if sender.send(result).is_err() || failed {
                            break;
                        }
                    }
                });
            }
            drop(sender);
            let mut first_error = None;
            for result in receiver {
                match result {
                    Ok(replacement) => {
                        if first_error.is_none() {
                            on_replacement(replacement);
                        }
                    }
                    Err(error) => {
                        if first_error.is_none() {
                            aborted.store(true, Ordering::Release);
                            first_error = Some(error);
                        }
                    }
                }
            }
            first_error.map_or(Ok(()), Err)
        })
    }

    /// Swift `shallowReplacement(directoryID:target:options:baseline:classificationWorkerLimit:)`.
    fn shallow_replacement(
        &self,
        directory_id: &str,
        target: &ScanTarget,
        options: &ScanOptions,
        baseline: &ScanSnapshot,
        classification_worker_limit: usize,
        check: &SharedCancellationCheck,
    ) -> Result<ShallowReplacement, RelistError> {
        let Some(original_root) = baseline.tree_store.node_by_id(directory_id) else {
            return Err(RelistError::Failed);
        };
        if !original_root.is_directory || original_root.is_symbolic_link {
            return Err(RelistError::Failed);
        }
        if requires_deep_scan_for_auto_summary(&original_root.path, target, options) {
            return self.scanned_shallow_replacement(original_root, target, options, Some(baseline), check);
        }
        let listing = match self.engine.shallow_directory_listing(
            &original_root.path,
            target,
            options,
            Some(classification_worker_limit),
            engine_check(check),
        ) {
            Ok(listing) => listing,
            Err(ShallowListingError::Incomplete) => {
                return self.scanned_shallow_replacement(
                    original_root,
                    target,
                    options,
                    Some(baseline),
                    check,
                );
            }
            Err(ShallowListingError::Scan(error)) => return Err(error.into()),
        };
        let directory_metadata = &listing.directory_metadata;
        if directory_metadata.file_identity.is_none()
            || directory_metadata.file_identity != original_root.file_identity
        {
            return Err(RelistError::Failed);
        }

        let mut current_child_ids: HashSet<String> = HashSet::with_capacity(listing.entries.len());
        let mut preserved_subtree_ids: HashSet<String> = HashSet::new();
        let mut child_subtrees: Vec<SubtreeSource> = Vec::with_capacity(listing.entries.len());
        let mut replacement_warnings: Vec<ScanWarning> = Vec::new();

        for entry in &listing.entries {
            check()?;
            let (None, Some(metadata)) = (entry.enumeration_error, entry.metadata.as_ref()) else {
                return self.scanned_shallow_replacement(
                    original_root,
                    target,
                    options,
                    Some(baseline),
                    check,
                );
            };
            let child_id = entry.path();
            if !current_child_ids.insert(child_id.to_owned()) {
                return Err(RelistError::Failed);
            }

            if can_preserve_directory(baseline.tree_store.node_by_id(child_id), metadata) {
                let Some(subtree) = SubtreeSource::from_store(&baseline.tree_store, child_id) else {
                    return Err(RelistError::Failed);
                };
                child_subtrees.push(subtree);
                preserved_subtree_ids.insert(child_id.to_owned());
                continue;
            }

            if metadata.is_directory && !metadata.is_symbolic_link {
                let child_snapshot =
                    self.scanned_replacement(child_id, target, options, Some(baseline), check)?;
                if child_snapshot.tree_store.root_id() != child_id {
                    return Err(RelistError::Failed);
                }
                let Some(subtree) = SubtreeSource::from_store(&child_snapshot.tree_store, child_id) else {
                    return Err(RelistError::Failed);
                };
                child_subtrees.push(subtree);
                replacement_warnings.extend(child_snapshot.scan_warnings);
            } else {
                child_subtrees.push(SubtreeSource::node(ScanEngine::<F>::make_file_node(
                    child_id, metadata,
                )));
            }
        }

        child_subtrees.sort_by(|lhs, rhs| display_order(lhs.root(), rhs.root()));
        if child_subtrees.len() != current_child_ids.len() {
            return Err(RelistError::Failed);
        }
        let replacement_root = FileNodeRecord::directory(
            DirectorySpec {
                id: directory_id.to_owned(),
                path: original_root.path.clone(),
                name: original_root.name.clone(),
                last_modified: directory_metadata.last_modified,
                file_identity: directory_metadata.file_identity.clone(),
                link_count: directory_metadata.link_count,
                is_package: directory_metadata.is_package,
                is_accessible: directory_metadata.is_readable,
            },
            child_subtrees.iter().map(SubtreeSource::root),
        );
        replacement_warnings.extend(
            baseline
                .scan_warnings
                .iter()
                .filter(|warning| {
                    preserved_subtree_ids
                        .iter()
                        .any(|subtree_id| path_is_contained_in(&warning.path, subtree_id))
                })
                .cloned(),
        );
        let tree_store = FileTreeStore::combining(replacement_root, &child_subtrees, || check())?;
        Ok(ShallowReplacement {
            directory_id: directory_id.to_owned(),
            tree_store,
            warnings: replacement_warnings,
            preserved_subtree_ids,
        })
    }

    /// Swift `scannedShallowReplacement`: relists a directory by scanning
    /// it, when its listing cannot be trusted or it may be auto-summarized.
    fn scanned_shallow_replacement(
        &self,
        original_root: &FileNodeRecord,
        target: &ScanTarget,
        options: &ScanOptions,
        baseline: Option<&ScanSnapshot>,
        check: &SharedCancellationCheck,
    ) -> Result<ShallowReplacement, RelistError> {
        let replacement = self.scanned_replacement(&original_root.path, target, options, baseline, check)?;
        let root = replacement.root();
        if replacement.tree_store.root_id() != original_root.id
            || root.path != original_root.path
            || !root.is_directory
            || root.is_symbolic_link
        {
            return Err(RelistError::Failed);
        }
        if root.file_identity.is_none() || root.file_identity != original_root.file_identity {
            return Err(RelistError::Failed);
        }
        Ok(ShallowReplacement {
            directory_id: original_root.id.clone(),
            tree_store: replacement.tree_store,
            warnings: replacement.scan_warnings,
            preserved_subtree_ids: HashSet::new(),
        })
    }

    /// Swift `scannedReplacement(at:scanTarget:options:preservingExpansionsFrom:)`:
    /// a scan of the folder at `path` inside the scan of `scan_target`.
    fn scanned_replacement(
        &self,
        path: &str,
        scan_target: &ScanTarget,
        options: &ScanOptions,
        baseline: Option<&ScanSnapshot>,
        check: &SharedCancellationCheck,
    ) -> Result<ScanSnapshot, ScanError> {
        let adjusted_options = subtree_scan_options(options, path, scan_target);
        let snapshot = self.engine.scan_preserving(
            &folder_target(path),
            &adjusted_options,
            scan_target,
            ScanDirectoryMaterialization::preserving(baseline),
            |_| {},
            engine_check(check),
        )?;
        check()?;
        Ok(snapshot)
    }

    /// Swift `incrementalRescanEligibility`: the baseline's checkpoint, or
    /// why the rescan must be a full scan.
    fn incremental_rescan_eligibility(
        &self,
        baseline: &ScanSnapshot,
        target: &ScanTarget,
        options: &ScanOptions,
    ) -> Result<ScanIncrementalCheckpoint, IncrementalRescanFallbackReason> {
        // Whole-volume accounting must capture capacity and rebuild its synthetic
        // unattributed remainder as one consistent scan-time snapshot.
        if !baseline.is_complete {
            return Err(IncrementalRescanFallbackReason::IncompleteBaseline);
        }
        if !baseline.source.allows_file_mutation() {
            return Err(IncrementalRescanFallbackReason::ReadOnlyBaseline);
        }
        if target.kind == ScanTargetKind::Volume {
            return Err(IncrementalRescanFallbackReason::VolumeTarget);
        }
        if baseline.target.kind != target.kind
            || standardized_path(&baseline.target.path) != standardized_path(&target.path)
        {
            return Err(IncrementalRescanFallbackReason::ChangedTarget);
        }
        if baseline.scan_options.as_ref() != Some(options) {
            return Err(IncrementalRescanFallbackReason::ChangedScanOptions);
        }
        let Some(checkpoint) = baseline.incremental_checkpoint.clone() else {
            return Err(IncrementalRescanFallbackReason::CheckpointUnavailable);
        };
        let Some(baseline_identity) = &baseline.root().file_identity else {
            return Ok(checkpoint);
        };
        let live_identity = self
            .engine
            .metadata_loader()
            .metadata(&**self.engine.file_system(), &target.path, false)
            .ok()
            .and_then(|metadata| metadata.file_identity);
        match live_identity {
            None => Err(IncrementalRescanFallbackReason::TargetIdentityUnavailable),
            Some(identity) if identity == *baseline_identity => Ok(checkpoint),
            Some(_) => Err(IncrementalRescanFallbackReason::TargetIdentityChanged),
        }
    }
}
