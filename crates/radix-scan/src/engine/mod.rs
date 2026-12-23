//! The scan engine (Swift `ScanEngine.swift`): walks a folder or volume
//! through a [`FileSystem`] and returns a [`ScanSnapshot`].
//!
//! # Design
//!
//! A scan has three phases, as in Swift:
//!
//! 1. **Traversal.** A single scheduler thread owns all scan state (work
//!    stack, completion slots indexed by *scan key*, children lists, the
//!    [`crate::path_index::ScanPathIndex`] that rejects duplicate paths,
//!    metrics, warnings and the shared-allocation accumulator). Directory
//!    listings, package summaries, auto-summary decisions and leaf
//!    preparation run on worker threads in three capped lanes (see
//!    [`scheduler`]); each worker gets one task at a time over its own
//!    bounded channel and reports back over the scheduler's channel. Files
//!    and symlinks a listing already classified are turned into records in
//!    batches of up to 2,048 on the leaf lane; directories go on the work
//!    stack. Packages and auto-summary candidates are summarized by the
//!    scan-scoped [`crate::summary::AtomicDirectorySummaryPool`].
//! 2. **Assembly.** Scan keys are visited in reverse, so every child is
//!    built before its parent: children are sorted into display order
//!    (larger first, then Finder name order), directory totals are summed
//!    with saturating arithmetic, hard-link and clone duplicates are
//!    removed from their losing owners, and the records go straight into
//!    the compact arrays of [`FileTreeStore::from_verified_spans`].
//! 3. **Snapshot.** Non-APFS volume scans are reconciled with the volume's
//!    used capacity ("System & Unattributed"), and an allocation-overlap
//!    warning is added when the tree is larger than the used capacity.
//!
//! # Determinism
//!
//! Workers finish in any order, so scan keys (and the order of warnings)
//! depend on timing. Nothing in the tree does: sibling order is a total
//! order on (allocated size, name), hard-link and clone owners are chosen
//! by path, totals are sums, and the store's traversal order comes from the
//! sorted child spans. Results are therefore the same for every worker
//! count, which the integration tests check. The one exception Swift
//! shares: two *different* names that are canonically equivalent Unicode
//! (possible on Linux, not on APFS) are one path to the scan, and the
//! first to arrive wins.
//!
//! # Events
//!
//! Swift returns an `AsyncThrowingStream`. [`ScanEngine::scan`] is the
//! blocking form: it runs the scheduler on the calling thread, calls
//! `events` there with every `Progress` and `Warning` (including the
//! summary pool's publications, which are forwarded in order), and returns
//! the snapshot (Swift's `.finished`) or the error the stream would throw.
//! [`ScanEngine::spawn_scan`] is the stream form: a background thread and
//! an iterator of events that ends with `Finished` and cancels the scan
//! when dropped (Swift's `onTermination`).

mod events;
mod leaf;
mod listing;
mod scheduler;
pub mod volume;

use std::collections::HashSet;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use radix_core::Cancelled;
use radix_core::exclusion::ScanExclusionMatcher;
use radix_core::progress::ScanMetrics;
use radix_core::record::FileNodeRecord;
use radix_core::snapshot::{ScanOptions, ScanSnapshot, ScanTarget, ScanTargetKind, SnapshotSpec};
use radix_core::store::FileTreeStore;
use radix_core::volume::{overlapping_allocated_bytes, reconciled_store};
use radix_fs::FileSystem;

pub use events::{ScanDirectoryMaterialization, ScanProgressEvent};
pub use volume::{default_mounted_file_systems, default_volume_file_system_type};

use crate::ScanError;
use crate::descriptor_pool::{DEFAULT_MAX_OPEN_DESCRIPTOR_COUNT, ScanDirectoryDescriptorPool};
use crate::entry::DirectoryEntry;
use crate::metadata::{NodeMetadata, ScanMetadataLoader};
use crate::policy::{
    ScanBehavior, ScanConcurrencyPolicy, ScanMountedFileSystem, ScanVolumeBoundaryPolicy, SystemConditions,
    atomic_directory_thresholds, estimated_total_bytes, should_traverse_directory,
};
use crate::summary::summarizer::ProfileReporter;
use crate::summary::{
    AtomicDirectorySummarizer, AtomicDirectorySummaryPool, AtomicSummaryPoolOptions,
    AtomicSummaryWorkerObserver, SharedCancellationCheck,
};
use crate::warnings::make_allocation_overlap_warning;
use listing::{ListingContext, OpenRequest, directory_entries};
use scheduler::{AutoSummaryThresholds, ScanContext, Scheduler, message_channel, progress_sink};

/// Swift `VolumeFileSystemTypeProvider`: the file-system type of the volume
/// holding a path.
pub type VolumeFileSystemTypeProvider = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The mounted file systems, for volume-boundary decisions.
pub type MountedFileSystemsProvider = Arc<dyn Fn() -> Vec<ScanMountedFileSystem> + Send + Sync>;

/// Swift `ScanEngine.ShallowDirectoryListing`.
#[derive(Clone, Debug)]
pub struct ShallowDirectoryListing {
    pub directory_metadata: NodeMetadata,
    pub entries: Vec<DirectoryEntry>,
}

/// Why [`ScanEngine::shallow_directory_listing`] failed.
#[derive(Debug)]
pub enum ShallowListingError {
    /// Swift `ShallowDirectoryListingError.incomplete`: the listing failed
    /// after some entries were read.
    Incomplete,
    Scan(ScanError),
}

impl From<ScanError> for ShallowListingError {
    fn from(error: ScanError) -> Self {
        Self::Scan(error)
    }
}

impl From<std::io::Error> for ShallowListingError {
    fn from(error: std::io::Error) -> Self {
        Self::Scan(ScanError::Io(error))
    }
}

impl fmt::Display for ShallowListingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Incomplete => f.write_str("The directory listing is incomplete."),
            Self::Scan(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ShallowListingError {}

/// Swift `ScanEngine`: scans folders and volumes through `F`.
///
/// Cheap to clone; every scan builds its own descriptor pool, summary pool
/// and workers. The builder methods replace Swift's initializer parameters
/// and test seams.
pub struct ScanEngine<F: FileSystem + 'static> {
    fs: Arc<F>,
    metadata_loader: ScanMetadataLoader,
    conditions: SystemConditions,
    volume_file_system_type: VolumeFileSystemTypeProvider,
    mounted_file_systems: MountedFileSystemsProvider,
    max_open_descriptor_count: usize,
    leaf_batch_limit: usize,
    summary_worker_observer: Option<AtomicSummaryWorkerObserver>,
    summary_progress_emission_interval: Duration,
    profile_reporter: Option<ProfileReporter>,
}

impl<F: FileSystem + 'static> Clone for ScanEngine<F> {
    fn clone(&self) -> Self {
        Self {
            fs: Arc::clone(&self.fs),
            metadata_loader: self.metadata_loader.clone(),
            conditions: self.conditions,
            volume_file_system_type: Arc::clone(&self.volume_file_system_type),
            mounted_file_systems: Arc::clone(&self.mounted_file_systems),
            max_open_descriptor_count: self.max_open_descriptor_count,
            leaf_batch_limit: self.leaf_batch_limit,
            summary_worker_observer: self.summary_worker_observer.clone(),
            summary_progress_emission_interval: self.summary_progress_emission_interval,
            profile_reporter: self.profile_reporter.clone(),
        }
    }
}

impl<F: FileSystem + 'static> fmt::Debug for ScanEngine<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScanEngine")
            .field("metadata_loader", &self.metadata_loader)
            .field("conditions", &self.conditions)
            .field("max_open_descriptor_count", &self.max_open_descriptor_count)
            .field("leaf_batch_limit", &self.leaf_batch_limit)
            .field(
                "summary_progress_emission_interval",
                &self.summary_progress_emission_interval,
            )
            .finish_non_exhaustive()
    }
}

impl<F: FileSystem + 'static> ScanEngine<F> {
    /// An engine with Swift's defaults: the system's mount table and volume
    /// types, the current [`SystemConditions`], a 128-descriptor budget,
    /// 2,048-entry leaf batches and 150 ms summary progress throttling.
    #[must_use]
    pub fn new(fs: Arc<F>) -> Self {
        Self {
            fs,
            metadata_loader: ScanMetadataLoader::new(),
            conditions: SystemConditions::current(),
            volume_file_system_type: Arc::new(default_volume_file_system_type),
            mounted_file_systems: Arc::new(default_mounted_file_systems),
            max_open_descriptor_count: DEFAULT_MAX_OPEN_DESCRIPTOR_COUNT,
            leaf_batch_limit: ScanConcurrencyPolicy::ORDINARY_LEAF_PREPARATION_BATCH_LIMIT,
            summary_worker_observer: None,
            summary_progress_emission_interval: Duration::from_millis(150),
            profile_reporter: None,
        }
    }

    /// The file system the engine reads.
    #[must_use]
    pub fn file_system(&self) -> &Arc<F> {
        &self.fs
    }

    /// The metadata loader the engine reads with.
    #[must_use]
    pub const fn metadata_loader(&self) -> &ScanMetadataLoader {
        &self.metadata_loader
    }

    /// The processor, power and thermal inputs of the worker limits.
    #[must_use]
    pub const fn conditions(&self) -> SystemConditions {
        self.conditions
    }

    /// Replaces the metadata loader (package classifier, Foundation
    /// providers, firmlinks, diagnostics).
    #[must_use]
    pub fn with_metadata_loader(mut self, loader: ScanMetadataLoader) -> Self {
        self.metadata_loader = loader;
        self
    }

    /// Replaces the processor, power, thermal and worker-variable inputs of
    /// the worker limits.
    #[must_use]
    pub fn with_conditions(mut self, conditions: SystemConditions) -> Self {
        self.conditions = conditions;
        self
    }

    #[must_use]
    pub fn with_volume_file_system_type_provider(mut self, provider: VolumeFileSystemTypeProvider) -> Self {
        self.volume_file_system_type = provider;
        self
    }

    #[must_use]
    pub fn with_mounted_file_systems_provider(mut self, provider: MountedFileSystemsProvider) -> Self {
        self.mounted_file_systems = provider;
        self
    }

    /// The descriptor pool budget (Swift's `directoryDescriptorPoolFactory`).
    #[must_use]
    pub fn with_max_open_descriptor_count(mut self, count: usize) -> Self {
        self.max_open_descriptor_count = count.max(1);
        self
    }

    /// Swift `workerSideLeafPreparationBatchLimit`, clamped to `1...2048`.
    #[must_use]
    pub fn with_leaf_batch_limit(mut self, limit: usize) -> Self {
        self.leaf_batch_limit = limit.clamp(1, ScanConcurrencyPolicy::ORDINARY_LEAF_PREPARATION_BATCH_LIMIT);
        self
    }

    #[must_use]
    pub fn with_summary_worker_observer(mut self, observer: Option<AtomicSummaryWorkerObserver>) -> Self {
        self.summary_worker_observer = observer;
        self
    }

    /// Swift `atomicSummaryProgressEmissionInterval`.
    #[must_use]
    pub fn with_summary_progress_emission_interval(mut self, interval: Duration) -> Self {
        self.summary_progress_emission_interval = interval;
        self
    }

    /// Swift's DEBUG `autoSummaryProfileReporter`.
    #[must_use]
    pub fn with_profile_reporter(mut self, reporter: Option<ProfileReporter>) -> Self {
        self.profile_reporter = reporter;
        self
    }

    /// The mounted file systems, as scans of this engine see them.
    #[must_use]
    pub fn mounted_file_systems(&self) -> Vec<ScanMountedFileSystem> {
        (self.mounted_file_systems)()
    }

    /// The exclusion matcher of a scan: the options' patterns, rooted at the
    /// options' exclusion root or else the target, with the case policy of
    /// that folder's volume.
    pub(crate) fn exclusion_matcher(
        &self,
        options: &ScanOptions,
        target_path: &str,
    ) -> Arc<ScanExclusionMatcher> {
        let root = options.exclusion_root_path.as_deref().unwrap_or(target_path);
        let is_case_sensitive = self
            .fs
            .is_case_sensitive(&ScanExclusionMatcher::normalized_root_path(root));
        Arc::new(ScanExclusionMatcher::new(
            &options.exclusion_patterns,
            root,
            is_case_sensitive,
        ))
    }

    /// Swift `makeFileNode(url:metadata:)`.
    #[must_use]
    pub fn make_file_node(path: &str, metadata: &NodeMetadata) -> FileNodeRecord {
        metadata.file_node(path)
    }

    /// Swift `scan(target:options:)`: scans `target`, calling `events` with
    /// each progress and warning event on this thread, and returns the
    /// snapshot. `check` is polled by the scheduler and every worker;
    /// returning [`Cancelled`] stops the scan with [`ScanError::Cancelled`].
    ///
    /// # Errors
    /// [`ScanError::Cancelled`], [`ScanError::CloudOnlyRoot`], the root's
    /// metadata error, or (rarely) a summary pool failure.
    pub fn scan(
        &self,
        target: &ScanTarget,
        options: &ScanOptions,
        events: impl FnMut(ScanProgressEvent),
        check: impl Fn() -> Result<(), Cancelled> + Send + Sync + 'static,
    ) -> Result<ScanSnapshot, ScanError> {
        self.scan_preserving(
            target,
            options,
            target,
            ScanDirectoryMaterialization::Automatic,
            events,
            check,
        )
    }

    /// Swift `scan(target:options:preservingBehaviorOf:materialization:)`:
    /// a scan of `target` (often a subtree) that keeps the namespace
    /// behavior of `behavior_target` (the original scan's target).
    ///
    /// # Errors
    /// As [`Self::scan`].
    pub fn scan_preserving(
        &self,
        target: &ScanTarget,
        options: &ScanOptions,
        behavior_target: &ScanTarget,
        materialization: ScanDirectoryMaterialization,
        mut events: impl FnMut(ScanProgressEvent),
        check: impl Fn() -> Result<(), Cancelled> + Send + Sync + 'static,
    ) -> Result<ScanSnapshot, ScanError> {
        self.perform_scan(
            target,
            options,
            behavior_target,
            materialization,
            &mut events,
            Arc::new(check),
        )
    }

    /// The stream form of [`Self::scan_preserving`]: runs the scan on a
    /// background thread and yields its events, ending with `Finished` or
    /// one error. Dropping the stream cancels the scan.
    #[must_use]
    pub fn spawn_scan(
        &self,
        target: ScanTarget,
        options: ScanOptions,
        behavior_target: ScanTarget,
        materialization: ScanDirectoryMaterialization,
    ) -> ScanStream {
        let engine = self.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel();
        let flag = Arc::clone(&cancelled);
        let thread = std::thread::Builder::new()
            .name("radix-scan".to_owned())
            .spawn(move || {
                let events = sender.clone();
                let result = engine.scan_preserving(
                    &target,
                    &options,
                    &behavior_target,
                    materialization,
                    move |event| {
                        let _ = events.send(Ok(event));
                    },
                    move || {
                        if flag.load(Ordering::Acquire) {
                            Err(Cancelled)
                        } else {
                            Ok(())
                        }
                    },
                );
                let _ = sender.send(result.map(|snapshot| ScanProgressEvent::Finished(Box::new(snapshot))));
            })
            .ok();
        ScanStream {
            receiver,
            cancelled,
            thread,
            is_done: false,
        }
    }

    /// Swift `shallowDirectoryListing(at:scanTarget:options:classificationWorkerLimit:)`:
    /// the classified immediate children of one directory, read as a scan
    /// of `scan_target` would read them.
    ///
    /// # Errors
    /// [`ShallowListingError::Incomplete`] when the listing failed part-way;
    /// [`ScanError::MissingRootNode`] when the directory is not traversed;
    /// otherwise the metadata, open or listing error.
    pub fn shallow_directory_listing(
        &self,
        directory_path: &str,
        scan_target: &ScanTarget,
        options: &ScanOptions,
        classification_worker_limit: Option<usize>,
        check: impl Fn() -> Result<(), Cancelled> + Send + Sync + 'static,
    ) -> Result<ShallowDirectoryListing, ShallowListingError> {
        let check: SharedCancellationCheck = Arc::new(check);
        let directory_metadata = self
            .metadata_loader
            .metadata(self.fs.as_ref(), directory_path, false)?;
        if !should_traverse_directory(&directory_metadata, options) {
            return Err(ScanError::MissingRootNode.into());
        }
        let exclusion_matcher = self.exclusion_matcher(options, &scan_target.path);
        let descriptor_pool = ScanDirectoryDescriptorPool::new(self.max_open_descriptor_count);
        let ctx = ListingContext {
            fs: &self.fs,
            loader: &self.metadata_loader,
            descriptor_pool: &descriptor_pool,
            behavior: ScanBehavior::scanning(scan_target),
            exclusion_matcher: &exclusion_matcher,
            include_hidden_files: options.include_hidden_files,
            classification_worker_limit: classification_worker_limit.unwrap_or_else(|| {
                ScanConcurrencyPolicy::directory_classification_worker_limit(options, &self.conditions)
            }),
            check: &check,
        };
        let contents = directory_entries(
            &ctx,
            &OpenRequest {
                path: directory_path,
                parent: None,
                expected_identity: directory_metadata.file_identity.as_ref(),
            },
            None,
        )?;
        if let Some(lease) = &contents.directory_lease {
            lease.close();
        }
        if contents.incomplete_listing_error.is_some() {
            return Err(ShallowListingError::Incomplete);
        }
        Ok(ShallowDirectoryListing {
            directory_metadata,
            entries: contents.entries,
        })
    }

    /// Swift `performScan`.
    fn perform_scan(
        &self,
        target: &ScanTarget,
        options: &ScanOptions,
        behavior_target: &ScanTarget,
        materialization: ScanDirectoryMaterialization,
        events: &mut dyn FnMut(ScanProgressEvent),
        user_check: SharedCancellationCheck,
    ) -> Result<ScanSnapshot, ScanError> {
        let started_at = radix_core::snapshot::now();
        let behavior = ScanBehavior::scanning(behavior_target);
        let exclusion_matcher = self.exclusion_matcher(options, &target.path);
        let (baseline, mut expanded_identities) = match materialization {
            ScanDirectoryMaterialization::Automatic => (None, None),
            ScanDirectoryMaterialization::ExpandFully => (None, Some(HashSet::new())),
            ScanDirectoryMaterialization::Preserving(snapshot) => (Some(snapshot), None),
        };

        let outcome = self.scan_directory(
            target,
            options,
            baseline.as_deref(),
            &mut expanded_identities,
            behavior,
            &exclusion_matcher,
            events,
            user_check,
        )?;
        let ScanDirectoryOutcome {
            store,
            mut metrics,
            mut warnings,
        } = outcome;

        metrics.completed_items = metrics.completed_items.max(metrics.discovered_items);
        scheduler::SUMMARIZING_RESULTS.clone_into(&mut metrics.current_path);
        metrics.is_finalizing = true;
        events(ScanProgressEvent::Progress(metrics.clone()));

        if let Some(overlapping_bytes) = overlapping_allocated_bytes(&store, metrics.volume_capacity.as_ref())
        {
            let warning = make_allocation_overlap_warning(&target.path, overlapping_bytes);
            events(ScanProgressEvent::Warning(warning.clone()));
            warnings.push(warning);
        }

        let reconciles_volume_capacity = metrics.estimated_total_bytes > 0;
        let reconciled = reconciled_store(
            &store,
            target,
            if reconciles_volume_capacity {
                metrics.volume_capacity.as_ref()
            } else {
                None
            },
            !exclusion_matcher.is_empty(),
        );
        drop(store);
        let mut snapshot = ScanSnapshot::new(SnapshotSpec {
            scan_options: Some(options.clone()),
            volume_capacity: metrics.volume_capacity,
            preserving_expansions_from: baseline.as_deref(),
            ..SnapshotSpec::new(
                target.clone(),
                reconciled,
                started_at,
                Some(radix_core::snapshot::now()),
                warnings,
                true,
            )
        });
        if let Some(identities) = expanded_identities {
            snapshot
                .expanded_directories
                .insert(target.id.clone(), identities);
        }

        metrics.is_finalizing = false;
        target.path.clone_into(&mut metrics.current_path);
        metrics.recalculate_progress(true);
        events(ScanProgressEvent::Progress(metrics));
        Ok(snapshot)
    }

    /// Swift `scanDirectory`: the root, the pools, and the scheduler.
    #[allow(clippy::too_many_arguments)]
    fn scan_directory(
        &self,
        target: &ScanTarget,
        options: &ScanOptions,
        baseline: Option<&ScanSnapshot>,
        expanded_identities: &mut Option<HashSet<radix_core::record::FileIdentity>>,
        behavior: ScanBehavior,
        exclusion_matcher: &Arc<ScanExclusionMatcher>,
        events: &mut dyn FnMut(ScanProgressEvent),
        user_check: SharedCancellationCheck,
    ) -> Result<ScanDirectoryOutcome, ScanError> {
        user_check()?;
        let aborted = Arc::new(AtomicBool::new(false));
        let check: SharedCancellationCheck = {
            let aborted = Arc::clone(&aborted);
            Arc::new(move || {
                if aborted.load(Ordering::Acquire) {
                    Err(Cancelled)
                } else {
                    user_check()
                }
            })
        };
        let loader = &self.metadata_loader;
        let preserves_expansion = baseline.and_then(ScanSnapshot::expanded_directory_matcher);
        let root_metadata = loader.metadata(
            self.fs.as_ref(),
            &target.path,
            target.kind == ScanTargetKind::Volume,
        )?;
        if root_metadata.is_dataless {
            return Err(ScanError::CloudOnlyRoot);
        }
        let volume_boundary_policy = ScanVolumeBoundaryPolicy::resolve(
            &target.path,
            root_metadata
                .file_identity
                .as_ref()
                .and_then(radix_core::record::FileIdentity::file_system_device_id),
            &(self.mounted_file_systems)(),
        );
        let mut metrics = ScanMetrics {
            discovered_items: 1,
            volume_capacity: root_metadata.volume_capacity,
            estimated_total_bytes: estimated_total_bytes(
                target,
                &root_metadata,
                (self.volume_file_system_type)(&target.path).as_deref(),
            ),
            current_path: target.path.clone(),
            ..ScanMetrics::default()
        };
        metrics.recalculate_progress(false);

        let conditions = &self.conditions;
        let atomic_summary_worker_limit =
            ScanConcurrencyPolicy::atomic_summary_worker_limit(options, conditions);
        let summary_pool = Arc::new(AtomicDirectorySummaryPool::with_options(
            Arc::clone(&self.fs),
            atomic_summary_worker_limit,
            AtomicSummaryPoolOptions {
                worker_observer: self.summary_worker_observer.clone(),
                progress_emission_interval: self.summary_progress_emission_interval,
                ..AtomicSummaryPoolOptions::default()
            },
        ));
        summary_pool.start();
        let volume_boundary_policy = Arc::new(volume_boundary_policy);
        let summarizer = AtomicDirectorySummarizer::new(loader.clone(), Arc::clone(&summary_pool))
            .with_diagnostics(loader.diagnostics_handle())
            .with_volume_boundary_policy(Arc::clone(&volume_boundary_policy))
            .with_profile_reporter(self.profile_reporter.clone());
        let traversal_worker_limit =
            ScanConcurrencyPolicy::directory_traversal_worker_limit(options, conditions);
        let classification_worker_limit =
            ScanConcurrencyPolicy::effective_directory_classification_worker_limit(
                traversal_worker_limit,
                ScanConcurrencyPolicy::directory_classification_worker_limit(options, conditions),
                conditions,
            );
        let descriptor_pool = ScanDirectoryDescriptorPool::new(self.max_open_descriptor_count);
        let channel = message_channel();
        let sink = progress_sink(&channel.0);
        let ctx = ScanContext {
            fs: &self.fs,
            loader,
            options,
            behavior,
            exclusion_matcher,
            descriptor_pool: &descriptor_pool,
            summarizer: &summarizer,
            volume_boundary_policy: &volume_boundary_policy,
            check: &check,
            aborted: &aborted,
            sink: &sink,
            preserves_expansion: preserves_expansion.as_ref(),
            thresholds: AutoSummaryThresholds {
                min_file_count: options
                    .auto_summarize_min_file_count
                    .unwrap_or(atomic_directory_thresholds::MIN_FILE_COUNT),
                max_average_file_size: options
                    .auto_summarize_max_average_file_size
                    .unwrap_or(atomic_directory_thresholds::MAX_AVERAGE_FILE_SIZE),
                min_depth: options
                    .auto_summarize_min_depth_for_summarization
                    .unwrap_or(atomic_directory_thresholds::MIN_DEPTH_FOR_SUMMARIZATION),
            },
            traversal_worker_limit,
            classification_worker_limit,
            package_summary_request_limit: (atomic_summary_worker_limit * 2).max(1),
            leaf_batch_limit: self.leaf_batch_limit,
        };

        let mut scheduler = Scheduler::new(&ctx, events, channel, metrics);
        let result = std::thread::scope(|scope| {
            let result = if should_traverse_directory(&root_metadata, options) {
                scheduler.scan_tree(scope, &target.path, root_metadata, expanded_identities)
            } else {
                scheduler.scan_root_leaf(&target.path, &root_metadata)
            };
            match &result {
                Ok(_) => {
                    scheduler.release_workers();
                    summary_pool.finish();
                    descriptor_pool.invalidate();
                    scheduler.pump();
                }
                Err(error) => scheduler.abort(error),
            }
            result
        });
        let store = result?;
        Ok(ScanDirectoryOutcome {
            store,
            metrics: std::mem::take(&mut scheduler.metrics),
            warnings: std::mem::take(&mut scheduler.warnings),
        })
    }
}

/// What `scan_directory` hands back to `perform_scan`.
struct ScanDirectoryOutcome {
    store: FileTreeStore,
    metrics: ScanMetrics,
    warnings: Vec<radix_core::record::ScanWarning>,
}

/// The events of a scan running on a background thread (Swift's
/// `AsyncThrowingStream<ScanProgressEvent, Error>`). Iterating yields every
/// event, then `Finished`, or one `Err` when the scan fails. Dropping the
/// stream cancels the scan and waits for its thread.
#[derive(Debug)]
pub struct ScanStream {
    receiver: mpsc::Receiver<Result<ScanProgressEvent, ScanError>>,
    cancelled: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    is_done: bool,
}

impl ScanStream {
    /// Requests cancellation; the stream then ends with
    /// `Err(ScanError::Cancelled)`.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

impl Iterator for ScanStream {
    type Item = Result<ScanProgressEvent, ScanError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.is_done {
            return None;
        }
        let item = self.receiver.recv().ok();
        match &item {
            Some(Ok(ScanProgressEvent::Finished(_)) | Err(_)) | None => self.is_done = true,
            Some(Ok(_)) => {}
        }
        item
    }
}

impl Drop for ScanStream {
    fn drop(&mut self) {
        self.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use radix_fs::posix::PosixFileSystem;

    #[test]
    fn engine_types_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ScanEngine<PosixFileSystem>>();
        fn assert_send<T: Send>() {}
        assert_send::<ScanStream>();
    }
}
