//! The traversal scheduler (Swift `ScanEngine.scanDirectory`).
//!
//! One thread, the scheduler, owns every piece of scan state: the work
//! stack, the per-key completion slots, the children lists, the path index,
//! the metrics, the warnings and the shared-allocation accumulator. Workers
//! never touch it. They receive one [`Task`] at a time over their own
//! bounded channel and answer with a [`Message::Done`] on the scheduler's
//! channel, so the enumeration loop takes no shared lock.
//!
//! Workers belong to three lanes, each capped like Swift's task counts:
//! directory listings (`directory_traversal_worker_limit`), package and
//! auto-summary requests (twice the summary worker limit; these mostly wait
//! on the scan's [`crate::summary::AtomicDirectorySummaryPool`]), and
//! ordinary-leaf preparation (`directory_traversal_worker_limit`). Workers
//! are spawned lazily, up to the cap, inside a [`std::thread::scope`], and
//! exit when the scheduler drops their channels.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::Scope;
use std::time::Instant;

use radix_core::collation::{compare_fast_ordered, compare_with_sort_keys, has_fast_order, name_sort_key};
use radix_core::exclusion::ScanExclusionMatcher;
use radix_core::math::adding_clamped;
use radix_core::progress::ScanMetrics;
use radix_core::record::{FileIdentity, FileNodeRecord, RecordSpec, ScanWarning, Timestamp};
use radix_core::shared_allocation::{AllocationSummary, SharedAllocationOwnerAccumulator, deduplicated_node};
use radix_core::snapshot::{ExpandedDirectoryMatcher, ScanOptions, ScanTarget};
use radix_core::stats::AggregateStatsAccumulator;
use radix_core::store::{ChildSpan, FileTreeStore};
use radix_core::tree::NodeIndex;
use radix_fs::{ChildName, FileSystem};

use super::ScanProgressEvent;
use super::leaf::{
    LeafContext, LeafNodeResult, PreparedLeaf, apply_leaf_metrics, auto_summarized_node,
    inaccessible_directory_node, make_leaf_node, prepare_ordinary_leaves, unavailable_node,
};
use super::listing::{DirectoryContents, ListingContext, OpenRequest, directory_entries};
use crate::ScanError;
use crate::descriptor_pool::{Lease, ScanDirectoryDescriptorPool};
use crate::entry::{AtomicDirectoryProbeListing, DirectoryEntry};
use crate::metadata::{NodeMetadata, ScanMetadataLoader};
use crate::path_index::ScanPathIndex;
use crate::policy::{
    ScanBehavior, ScanConcurrencyPolicy, ScanVolumeBoundaryPolicy, can_probe_for_auto_summary,
    is_likely_traversable_directory, is_likely_traversable_entry, is_node_dependency_layout_directory,
    should_traverse_directory, traversal_weight_units, verifies_directory_identity,
};
use crate::summary::{
    AtomicDirectorySummarizer, AtomicDirectorySummaryDecision, AtomicSummaryDecisionRequest, ProgressSink,
    ScanEmissionState, SharedCancellationCheck, SummaryProgressContext,
};
use crate::warnings::{make_duplicate_node_warning, make_errno_warning, make_warning};

/// Swift's finalization progress text.
pub(crate) const SUMMARIZING_RESULTS: &str = "Summarizing results…";

/// The auto-summary thresholds in effect for one scan.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AutoSummaryThresholds {
    pub min_file_count: i64,
    pub max_average_file_size: i64,
    pub min_depth: i64,
}

/// Everything shared by the scheduler and its workers for one scan.
pub(crate) struct ScanContext<'a, F: FileSystem + 'static> {
    pub fs: &'a Arc<F>,
    pub loader: &'a ScanMetadataLoader,
    pub options: &'a ScanOptions,
    pub behavior: ScanBehavior,
    pub exclusion_matcher: &'a Arc<ScanExclusionMatcher>,
    pub descriptor_pool: &'a ScanDirectoryDescriptorPool<F::Dir>,
    pub summarizer: &'a AtomicDirectorySummarizer<F>,
    pub volume_boundary_policy: &'a ScanVolumeBoundaryPolicy,
    /// The caller's check, combined with the scheduler's abort flag.
    pub check: &'a SharedCancellationCheck,
    /// Set by the scheduler when it stops early, so workers stop too.
    pub aborted: &'a AtomicBool,
    pub sink: &'a ProgressSink,
    pub preserves_expansion: Option<&'a ExpandedDirectoryMatcher>,
    pub thresholds: AutoSummaryThresholds,
    pub traversal_worker_limit: usize,
    pub classification_worker_limit: usize,
    pub package_summary_request_limit: usize,
    pub leaf_batch_limit: usize,
}

impl<F: FileSystem + 'static> ScanContext<'_, F> {
    fn listing(&self) -> ListingContext<'_, F> {
        ListingContext {
            fs: self.fs,
            loader: self.loader,
            descriptor_pool: self.descriptor_pool,
            behavior: self.behavior,
            exclusion_matcher: self.exclusion_matcher,
            include_hidden_files: self.options.include_hidden_files,
            classification_worker_limit: self.classification_worker_limit,
            check: self.check,
        }
    }

    fn leaf(&self) -> LeafContext<'_, F> {
        LeafContext {
            options: self.options,
            exclusion_matcher: self.exclusion_matcher,
            summarizer: self.summarizer,
            check: self.check,
            sink: self.sink,
        }
    }

    fn expected_identity<'m>(&self, path: &str, metadata: &'m NodeMetadata) -> Option<&'m FileIdentity> {
        if verifies_directory_identity(path, self.loader.firmlinks()) {
            metadata.file_identity.as_ref()
        } else {
            None
        }
    }
}

// MARK: - Work items and results

/// Swift `ScanWorkItem`. `weight` is this subtree's share of the scan's
/// progress (the root is 1); a directory's weight is split among its
/// children when it is enumerated.
pub(crate) struct WorkItem<D: radix_fs::Directory> {
    path: String,
    metadata: Option<NodeMetadata>,
    enumeration_error: Option<i32>,
    is_directory_hint: Option<bool>,
    parent_key: Option<usize>,
    depth: i64,
    weight: f64,
    parent_lease: Option<Lease<D>>,
    native_name: Option<ChildName>,
    skips_descendant_auto_summary_probe: bool,
    /// Set at pop time from the discovery-time classification.
    claims_pending_directory: bool,
}

/// The parts of a work item a directory keeps once it is listed.
#[derive(Debug)]
pub(crate) struct ItemInfo {
    path: String,
    depth: i64,
    weight: f64,
    skips_descendant_auto_summary_probe: bool,
    /// Discovery counted the item as a pending directory (classified from
    /// its listing metadata or hint, not from metadata read later).
    claims_pending_directory: bool,
}

/// Swift `AtomicDirectoryScanCandidate`: an enumerated directory, either
/// waiting for its pooled summary decision or about to be expanded.
pub(crate) struct Candidate<D: radix_fs::Directory> {
    item: ItemInfo,
    key: usize,
    metadata: NodeMetadata,
    contents: DirectoryContents<D>,
    child_directory_count: i64,
    total_weight_units: f64,
    is_node_dependency_layout: bool,
}

/// Swift `OrdinaryLeafPreparationRequest`, with only the leaves of its range.
pub(crate) struct LeafRequest {
    entries: Vec<DirectoryEntry>,
    parent_key: usize,
    weight: f64,
}

pub(crate) struct DirectoryTask<D: radix_fs::Directory> {
    item: WorkItem<D>,
    key: usize,
    metadata: NodeMetadata,
    preloaded_listing: Option<AtomicDirectoryProbeListing>,
}

/// One unit of worker work.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Task<D: radix_fs::Directory> {
    Directory(DirectoryTask<D>),
    Package {
        item: ItemInfo,
        key: usize,
        metadata: NodeMetadata,
        metrics: Box<ScanMetrics>,
    },
    Atomic {
        candidate: Box<Candidate<D>>,
        metrics: Box<ScanMetrics>,
        emission_state: ScanEmissionState,
    },
    Leaves(LeafRequest),
}

/// Swift `ScanTaskResult`.
pub(crate) enum Outcome<D: radix_fs::Directory> {
    DirectorySuccess {
        candidate: Box<Candidate<D>>,
        is_atomic_summary_candidate: bool,
    },
    DirectoryFailure {
        item: ItemInfo,
        key: usize,
        metadata: NodeMetadata,
        warning: ScanWarning,
    },
    Package {
        key: usize,
        weight: f64,
        leaf: LeafNodeResult,
    },
    Atomic {
        candidate: Box<Candidate<D>>,
        decision: AtomicDirectorySummaryDecision,
    },
    Leaves {
        parent_key: usize,
        weight: f64,
        items: Vec<PreparedLeaf>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
    Directory = 0,
    Summary = 1,
    Leaf = 2,
}

/// What arrives on the scheduler's channel.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Message<D: radix_fs::Directory> {
    /// A publication from the summary pool's progress emitter.
    Progress(Box<ScanMetrics>),
    Done {
        lane: Lane,
        worker: usize,
        result: TaskResult<D>,
    },
}

/// A worker's answer.
pub(crate) type TaskResult<D> = Result<Outcome<D>, ScanError>;

/// Tasks a directory or leaf worker may hold (see [`LaneWorkers`]).
const QUEUED_TASK_DEPTH: usize = 4;

/// Leaf batches up to this size are prepared on the scheduler thread.
const INLINE_LEAF_BATCH_LIMIT: usize = 256;

/// A directory to expand, and whether its descendant probe was exhausted.
type Expansion<D> = Option<(Box<Candidate<D>>, bool)>;

/// Both ends of the scheduler's channel.
pub(crate) type MessageChannel<D> = (mpsc::Sender<Message<D>>, mpsc::Receiver<Message<D>>);

/// Swift `CompletedDirScan`.
enum Completed {
    Leaf(FileNodeRecord),
    Directory(DirectorySeed),
}

/// What a traversable directory's record is built from.
struct DirectorySeed {
    path: String,
    last_modified: Option<Timestamp>,
    file_identity: Option<FileIdentity>,
    link_count: u64,
    is_package: bool,
    is_readable: bool,
    is_listing_complete: bool,
}

// MARK: - Workers

fn run_task<F: FileSystem + 'static>(ctx: &ScanContext<'_, F>, task: Task<F::Dir>) -> TaskResult<F::Dir> {
    match task {
        Task::Directory(task) => run_directory_task(ctx, task),
        Task::Package {
            item,
            key,
            metadata,
            metrics,
        } => {
            let leaf = make_leaf_node(&ctx.leaf(), &item.path, &metadata, true, item.weight, &metrics)?;
            Ok(Outcome::Package {
                key,
                weight: item.weight,
                leaf,
            })
        }
        Task::Atomic {
            candidate,
            mut metrics,
            mut emission_state,
        } => {
            let request = AtomicSummaryDecisionRequest {
                path: &candidate.item.path,
                child_entries: &candidate.contents.entries,
                metadata: &candidate.metadata,
                expected_root_identity: ctx
                    .expected_identity(&candidate.item.path, &candidate.metadata)
                    .cloned(),
                include_hidden_files: ctx.options.include_hidden_files,
                treat_packages_as_directories: ctx.options.treat_packages_as_directories,
                is_node_dependency_layout: candidate.is_node_dependency_layout,
                min_file_count: ctx.thresholds.min_file_count,
                max_average_file_size: ctx.thresholds.max_average_file_size,
                progress_weight: candidate.item.weight,
                exclusion_matcher: ctx.exclusion_matcher,
                cancellation_check: ctx.check,
            };
            let mut progress = SummaryProgressContext {
                metrics: &mut metrics,
                emission_state: &mut emission_state,
                sink: ctx.sink,
            };
            let decision = ctx
                .summarizer
                .summary_decision_if_needed(&request, &mut progress)?;
            Ok(Outcome::Atomic { candidate, decision })
        }
        Task::Leaves(request) => {
            let shared = ctx.check;
            let mut check = || shared();
            let items = prepare_ordinary_leaves(request.entries, &mut check)?;
            Ok(Outcome::Leaves {
                parent_key: request.parent_key,
                weight: request.weight,
                items,
            })
        }
    }
}

fn run_directory_task<F: FileSystem + 'static>(
    ctx: &ScanContext<'_, F>,
    task: DirectoryTask<F::Dir>,
) -> TaskResult<F::Dir> {
    let DirectoryTask {
        item,
        key,
        metadata,
        preloaded_listing,
    } = task;
    let request = OpenRequest {
        path: &item.path,
        parent: item.parent_lease.as_ref().zip(item.native_name.as_ref()),
        expected_identity: ctx.expected_identity(&item.path, &metadata),
    };
    let listed = directory_entries(&ctx.listing(), &request, preloaded_listing);
    let info = ItemInfo {
        path: item.path,
        depth: item.depth,
        weight: item.weight,
        skips_descendant_auto_summary_probe: item.skips_descendant_auto_summary_probe,
        claims_pending_directory: item.claims_pending_directory,
    };
    let contents = match listed {
        Ok(contents) => contents,
        Err(ScanError::Cancelled) => return Err(ScanError::Cancelled),
        Err(error) => {
            let warning = make_warning(&info.path, &error.into_io_error());
            return Ok(Outcome::DirectoryFailure {
                item: info,
                key,
                metadata,
                warning,
            });
        }
    };
    if contents.reused_probe_listing
        && let Some(reporter) = ctx.summarizer.profile_reporter()
    {
        reporter(
            crate::summary::ScanAutoSummaryProfileEvent::ReusedDirectoryListing {
                entry_count: contents.entries.len(),
            },
        );
    }

    let mut child_directory_count = 0i64;
    let mut total_weight_units = 0.0;
    for (offset, entry) in contents.entries.iter().enumerate() {
        if offset.is_multiple_of(256) {
            (ctx.check)()?;
        }
        if is_likely_traversable_entry(entry) {
            child_directory_count += 1;
        }
        total_weight_units += traversal_weight_units(entry);
    }
    let is_node_dependency_layout = is_node_dependency_layout_directory(&info.path);
    let can_probe =
        can_probe_for_auto_summary(info.depth, ctx.thresholds.min_depth, is_node_dependency_layout);
    let preserves_expansion = ctx
        .preserves_expansion
        .is_some_and(|matcher| matcher.matches(&info.path, metadata.file_identity.as_ref()));
    let is_atomic_summary_candidate = if ctx.options.auto_summarize_directories
        && can_probe
        && !preserves_expansion
        && contents.incomplete_listing_error.is_none()
    {
        let shared = ctx.check;
        let mut check = || shared();
        ctx.summarizer.is_atomic_summary_candidate(
            &contents.entries,
            is_node_dependency_layout,
            ctx.thresholds.min_file_count,
            ctx.thresholds.max_average_file_size,
            !info.skips_descendant_auto_summary_probe,
            &mut check,
        )?
    } else {
        false
    };
    Ok(Outcome::DirectorySuccess {
        candidate: Box::new(Candidate {
            item: info,
            key,
            metadata,
            contents,
            child_directory_count,
            total_weight_units,
            is_node_dependency_layout,
        }),
        is_atomic_summary_candidate,
    })
}

/// One lane's workers: their task channels and how many tasks each holds.
///
/// A worker runs one task at a time, so at most `limit` tasks of a lane run
/// at once, as in Swift. Directory and leaf workers may also hold one queued
/// task, so that a worker starts its next task without waiting for the
/// scheduler to handle the last result: per-task hand-offs between threads
/// otherwise cost more than listing a small directory.
struct LaneWorkers<D: radix_fs::Directory> {
    lane: Lane,
    limit: usize,
    /// Tasks a worker may hold: the running one plus queued ones.
    depth: usize,
    active: usize,
    senders: Vec<mpsc::SyncSender<Task<D>>>,
    /// Tasks held by each worker, by worker index.
    held: Vec<usize>,
}

impl<D: radix_fs::Directory> LaneWorkers<D> {
    fn new(lane: Lane, limit: usize, depth: usize) -> Self {
        Self {
            lane,
            limit: limit.max(1),
            depth: depth.max(1),
            active: 0,
            senders: Vec::new(),
            held: Vec::new(),
        }
    }

    const fn has_capacity(&self) -> bool {
        self.active < self.limit * self.depth
    }

    /// The worker to give the next task: an idle one, else a new one while
    /// under the limit, else the one holding the fewest tasks.
    fn next_worker(&self) -> Option<usize> {
        if let Some(idle) = self.held.iter().position(|&held| held == 0) {
            return Some(idle);
        }
        if self.senders.len() < self.limit {
            return None;
        }
        let (worker, _) = self.held.iter().enumerate().min_by_key(|&(_, held)| *held)?;
        Some(worker)
    }
}

// MARK: - Scheduler

/// The scheduler's state for one scan; see the module documentation.
pub(crate) struct Scheduler<'a, 'e, F: FileSystem + 'static> {
    ctx: &'a ScanContext<'a, F>,
    events: &'e mut dyn FnMut(ScanProgressEvent),
    sender: mpsc::Sender<Message<F::Dir>>,
    receiver: mpsc::Receiver<Message<F::Dir>>,
    buffered_results: VecDeque<(Lane, usize, TaskResult<F::Dir>)>,
    pub metrics: ScanMetrics,
    pub warnings: Vec<ScanWarning>,
    emission_state: ScanEmissionState,
    shared_allocation_accumulator: SharedAllocationOwnerAccumulator,
    summarized_allocations: HashMap<String, AllocationSummary>,
    work_stack: Vec<WorkItem<F::Dir>>,
    completed_by_key: Vec<Option<Completed>>,
    children_keys_by_key: Vec<Vec<usize>>,
    path_index: ScanPathIndex,
    next_key: usize,
    pending_package_scans: Vec<(ItemInfo, usize, NodeMetadata)>,
    pending_atomic_scans: Vec<Candidate<F::Dir>>,
    pending_leaf_requests: Vec<LeafRequest>,
    reusable_probe_listings: HashMap<String, AtomicDirectoryProbeListing>,
    reusable_probe_listing_cost: usize,
    lanes: [LaneWorkers<F::Dir>; 3],
}

/// The channel the summary pool's sink feeds; build it before the pool.
pub(crate) fn message_channel<D: radix_fs::Directory>() -> MessageChannel<D> {
    // Unbounded on purpose: the pool's emitter thread sends progress here
    // while the scheduler may be waiting for that emitter to flush, so a
    // bounded channel could deadlock. Task results are bounded anyway by
    // the lane caps (at most one in flight per worker).
    mpsc::channel()
}

/// A progress sink that forwards pool publications to the scheduler.
pub(crate) fn progress_sink<D: radix_fs::Directory + 'static>(
    sender: &mpsc::Sender<Message<D>>,
) -> ProgressSink {
    let sender = sender.clone();
    Arc::new(move |metrics: &ScanMetrics| {
        let _ = sender.send(Message::Progress(Box::new(metrics.clone())));
    })
}

/// The scan's error, copied for the pool's failed jobs.
fn duplicate_error(error: &ScanError) -> ScanError {
    match error {
        ScanError::Cancelled => ScanError::Cancelled,
        ScanError::Io(error) => error.raw_os_error().map_or_else(
            || ScanError::Io(io::Error::new(error.kind(), error.to_string())),
            ScanError::from_errno,
        ),
        ScanError::CloudOnlyRoot => ScanError::CloudOnlyRoot,
        ScanError::MissingRootNode => ScanError::MissingRootNode,
    }
}

impl<'a, 'e, F: FileSystem + 'static> Scheduler<'a, 'e, F> {
    pub(crate) fn new(
        ctx: &'a ScanContext<'a, F>,
        events: &'e mut dyn FnMut(ScanProgressEvent),
        channel: MessageChannel<F::Dir>,
        metrics: ScanMetrics,
    ) -> Self {
        Self {
            ctx,
            events,
            sender: channel.0,
            receiver: channel.1,
            buffered_results: VecDeque::new(),
            metrics,
            warnings: Vec::new(),
            emission_state: ScanEmissionState::default(),
            shared_allocation_accumulator: SharedAllocationOwnerAccumulator::new(),
            summarized_allocations: HashMap::new(),
            work_stack: Vec::new(),
            completed_by_key: Vec::new(),
            children_keys_by_key: Vec::new(),
            path_index: ScanPathIndex::new(),
            next_key: 0,
            pending_package_scans: Vec::new(),
            pending_atomic_scans: Vec::new(),
            pending_leaf_requests: Vec::new(),
            reusable_probe_listings: HashMap::new(),
            reusable_probe_listing_cost: 0,
            lanes: [
                LaneWorkers::new(Lane::Directory, ctx.traversal_worker_limit, QUEUED_TASK_DEPTH),
                LaneWorkers::new(Lane::Summary, ctx.package_summary_request_limit, 1),
                LaneWorkers::new(Lane::Leaf, ctx.traversal_worker_limit, QUEUED_TASK_DEPTH),
            ],
        }
    }

    fn check(&self) -> Result<(), ScanError> {
        (self.ctx.check)().map_err(ScanError::from)
    }

    // MARK: Events

    /// Delivers every pool publication already queued, keeping task results
    /// for later, so events reach the caller in the order Swift yields them.
    pub(crate) fn pump(&mut self) {
        while let Ok(message) = self.receiver.try_recv() {
            match message {
                Message::Progress(metrics) => (self.events)(ScanProgressEvent::Progress(*metrics)),
                Message::Done { lane, worker, result } => {
                    self.buffered_results.push_back((lane, worker, result))
                }
            }
        }
    }

    pub(crate) fn emit_warning(&mut self, warning: ScanWarning) {
        self.pump();
        (self.events)(ScanProgressEvent::Warning(warning.clone()));
        self.warnings.push(warning);
    }

    fn emit_warnings(&mut self, warnings: Vec<ScanWarning>) {
        for warning in warnings {
            self.emit_warning(warning);
        }
    }

    /// Swift `atomicSummaryPool.updateProgress(metrics, continuation:, force:)`.
    pub(crate) fn update_progress(&mut self, force: bool) {
        self.ctx
            .summarizer
            .summary_pool()
            .update_progress(&self.metrics, self.ctx.sink, None, force);
        self.pump();
    }

    /// Swift `publishProgress(metrics:continuation:summaryPool:)`.
    fn publish_progress(&mut self) {
        self.metrics.recalculate_progress(false);
        self.update_progress(false);
    }

    /// Swift `publishProgressIfDue`: at fixed item counts, else at most every
    /// 150 ms on every 64th processed item.
    fn publish_progress_if_due(&mut self) {
        let processed_items = self.metrics.completed_items + self.metrics.enumerated_directory_count;
        let is_fixed_emission_point = processed_items <= 2 || processed_items % 1_000 == 0;
        if !is_fixed_emission_point && processed_items % 64 != 0 {
            return;
        }
        let now = Instant::now();
        if !is_fixed_emission_point
            && !self
                .emission_state
                .is_due(now, crate::summary::PROGRESS_HEARTBEAT_INTERVAL)
        {
            return;
        }
        self.emission_state.last_progress_emission = Some(now);
        self.publish_progress();
    }

    // MARK: Root leaf

    /// The scan of a root that is not traversed (a file, symlink or package).
    pub(crate) fn scan_root_leaf(
        &mut self,
        root_path: &str,
        root_metadata: &NodeMetadata,
    ) -> Result<FileTreeStore, ScanError> {
        let summarizes_root_package = root_metadata.is_package
            && root_metadata.is_directory
            && !self.ctx.options.treat_packages_as_directories;
        if summarizes_root_package {
            self.metrics.pending_package_summary_count += 1;
            self.metrics.recalculate_progress(false);
            self.update_progress(false);
        }
        let leaf = make_leaf_node(
            &self.ctx.leaf(),
            root_path,
            root_metadata,
            true,
            1.0,
            &self.metrics,
        )?;
        if summarizes_root_package {
            self.metrics.pending_package_summary_count =
                (self.metrics.pending_package_summary_count - 1).max(0);
        }
        apply_leaf_metrics(
            &mut self.metrics,
            &leaf.node,
            1.0,
            leaf.summary_visited_item_count,
            0,
        );
        let LeafNodeResult {
            node,
            warnings,
            shared_allocation_accumulator,
            minimum_allocated_size,
            ..
        } = leaf;
        self.emit_warnings(warnings);
        self.metrics.recalculate_progress(false);
        self.update_progress(true);
        let shared = self.ctx.check;
        let corrections = shared_allocation_accumulator.duplicate_allocated_size_by_owner(|| shared())?;
        let mut root = node;
        if let Some(duplicate) = corrections.get(&root.id) {
            root = deduplicated_node(root, *duplicate, minimum_allocated_size.unwrap_or(0));
        }
        let summary = AllocationSummary::new(shared_allocation_accumulator, minimum_allocated_size);
        self.ctx.summarizer.summary_pool().finish();
        self.pump();
        let root_id = root.id.clone();
        let mut store = FileTreeStore::with_root(root);
        if let Some(summary) = summary {
            store.set_summarized_allocations(HashMap::from([(root_id, Arc::new(summary))]));
        }
        Ok(store)
    }

    // MARK: Traversal

    /// Swift `scanDirectory`'s traversal and assembly for a traversable root.
    pub(crate) fn scan_tree<'scope>(
        &mut self,
        scope: &'scope Scope<'scope, '_>,
        root_path: &str,
        root_metadata: NodeMetadata,
        expanded_identities: &mut Option<HashSet<FileIdentity>>,
    ) -> Result<FileTreeStore, ScanError>
    where
        'a: 'scope,
    {
        self.metrics.discovered_directory_count = 1;
        self.metrics.pending_directory_count = 1;
        self.work_stack.push(WorkItem {
            path: root_path.to_owned(),
            metadata: Some(root_metadata),
            enumeration_error: None,
            is_directory_hint: None,
            parent_key: None,
            depth: 0,
            weight: 1.0,
            parent_lease: None,
            native_name: None,
            skips_descendant_auto_summary_probe: false,
            claims_pending_directory: false,
        });
        self.traverse(scope)?;
        self.assemble(expanded_identities)
    }

    fn traverse<'scope>(&mut self, scope: &'scope Scope<'scope, '_>) -> Result<(), ScanError>
    where
        'a: 'scope,
    {
        loop {
            while self.lanes[Lane::Directory as usize].has_capacity() {
                let Some(item) = self.work_stack.pop() else {
                    break;
                };
                self.check()?;
                self.start_item(scope, item)?;
            }
            while self.lanes[Lane::Summary as usize].has_capacity() {
                let Some((item, key, metadata)) = self.pending_package_scans.pop() else {
                    break;
                };
                let metrics = Box::new(self.metrics.clone());
                self.dispatch(
                    scope,
                    Lane::Summary,
                    Task::Package {
                        item,
                        key,
                        metadata,
                        metrics,
                    },
                );
            }
            while self.lanes[Lane::Summary as usize].has_capacity() {
                let Some(candidate) = self.pending_atomic_scans.pop() else {
                    break;
                };
                let metrics = Box::new(self.metrics.clone());
                let emission_state = self.emission_state;
                self.dispatch(
                    scope,
                    Lane::Summary,
                    Task::Atomic {
                        candidate: Box::new(candidate),
                        metrics,
                        emission_state,
                    },
                );
            }
            self.prepare_small_leaf_batches_inline()?;
            while self.lanes[Lane::Leaf as usize].has_capacity() {
                let Some(request) = self.pending_leaf_requests.pop() else {
                    break;
                };
                self.dispatch(scope, Lane::Leaf, Task::Leaves(request));
            }

            if self.lanes.iter().all(|lane| lane.active == 0) {
                break;
            }
            let (lane, worker, result) = self.next_result();
            let lane_workers = &mut self.lanes[lane as usize];
            lane_workers.active -= 1;
            lane_workers.held[worker] -= 1;
            let outcome = result?;
            let expansion = self.handle_outcome(outcome)?;
            if let Some((candidate, probe_fully_exhausted)) = expansion {
                self.expand(*candidate, probe_fully_exhausted)?;
            }
        }
        Ok(())
    }

    /// Hands `task` to an idle worker of `lane`, spawning one when none is idle.
    fn dispatch<'scope>(&mut self, scope: &'scope Scope<'scope, '_>, lane: Lane, task: Task<F::Dir>)
    where
        'a: 'scope,
    {
        let workers = &mut self.lanes[lane as usize];
        workers.active += 1;
        let worker = match workers.next_worker() {
            Some(worker) => worker,
            None => {
                let worker = workers.senders.len();
                let (task_sender, task_receiver) = mpsc::sync_channel::<Task<F::Dir>>(workers.depth);
                workers.senders.push(task_sender);
                workers.held.push(0);
                let ctx = self.ctx;
                let results = self.sender.clone();
                let lane = workers.lane;
                std::thread::Builder::new()
                    .name(format!("radix-scan-{lane:?}-{worker}").to_lowercase())
                    .spawn_scoped(scope, move || {
                        for task in task_receiver {
                            let result = run_task(ctx, task);
                            if results.send(Message::Done { lane, worker, result }).is_err() {
                                break;
                            }
                        }
                    })
                    .expect("spawning a scan worker thread");
                worker
            }
        };
        // The worker holds fewer than `depth` tasks, so its channel has room.
        workers.held[worker] += 1;
        let _ = workers.senders[worker].send(task);
    }

    fn next_result(&mut self) -> (Lane, usize, TaskResult<F::Dir>) {
        if let Some(result) = self.buffered_results.pop_front() {
            return result;
        }
        loop {
            match self.receiver.recv() {
                Ok(Message::Progress(metrics)) => (self.events)(ScanProgressEvent::Progress(*metrics)),
                Ok(Message::Done { lane, worker, result }) => return (lane, worker, result),
                // The scheduler holds a sender, so the channel never closes.
                Err(mpsc::RecvError) => unreachable!("the scheduler keeps its result channel open"),
            }
        }
    }

    /// Stops every worker: closes their channels so they exit once their
    /// current task returns.
    pub(crate) fn release_workers(&mut self) {
        for lane in &mut self.lanes {
            lane.senders.clear();
            lane.held.clear();
        }
    }

    fn allocate_key(&mut self, parent_key: Option<usize>) -> usize {
        let key = self.next_key;
        self.next_key += 1;
        self.completed_by_key.push(None);
        self.children_keys_by_key.push(Vec::new());
        if let Some(parent_key) = parent_key {
            self.children_keys_by_key[parent_key].push(key);
        }
        key
    }

    /// Swift `releasePendingDirectoryIfNeeded(for:)`: removes an item's
    /// frontier claim once its fate is known (enumerated, leaf, duplicate or
    /// unavailable), using the discovery-time classification.
    fn release_pending_directory(&mut self, claims_pending_directory: bool) {
        if claims_pending_directory {
            self.metrics.pending_directory_count = (self.metrics.pending_directory_count - 1).max(0);
        }
    }

    /// Swift `recordDuplicateNode(at:weight:...)`.
    fn record_duplicate_node(&mut self, path: &str, weight: f64) {
        self.emit_warning(make_duplicate_node_warning(path));
        self.metrics.completed_items += 1;
        self.metrics.completed_traversal_weight += weight;
        self.publish_progress_if_due();
    }

    /// Swift `recordUnavailableItem(_:itemKey:error:...)`.
    fn record_unavailable_item(&mut self, item: &WorkItem<F::Dir>, key: usize, warning: ScanWarning) {
        let is_directory = is_likely_traversable_directory(item.metadata.as_ref(), item.is_directory_hint);
        self.emit_warning(warning);
        self.metrics.completed_items += 1;
        self.metrics.completed_traversal_weight += item.weight;
        self.publish_progress_if_due();
        self.completed_by_key[key] = Some(Completed::Leaf(unavailable_node(&item.path, is_directory)));
    }

    /// Swift's pop-time handling of one work item.
    fn start_item<'scope>(
        &mut self,
        scope: &'scope Scope<'scope, '_>,
        mut item: WorkItem<F::Dir>,
    ) -> Result<(), ScanError>
    where
        'a: 'scope,
    {
        item.claims_pending_directory =
            is_likely_traversable_directory(item.metadata.as_ref(), item.is_directory_hint);
        let shared = self.ctx.check;
        if !self
            .path_index
            .insert(&item.path, item.parent_key, self.next_key, true, &mut || shared())?
        {
            self.release_pending_directory(item.claims_pending_directory);
            self.record_duplicate_node(&item.path, item.weight);
            return Ok(());
        }

        let preloaded_listing = self.reusable_probe_listings.remove(&item.path);
        if let Some(listing) = &preloaded_listing {
            self.reusable_probe_listing_cost = self
                .reusable_probe_listing_cost
                .saturating_sub(listing.entries.len().max(1));
        }
        let key = self.allocate_key(item.parent_key);

        let metadata = if let Some(code) = item.enumeration_error {
            self.release_pending_directory(item.claims_pending_directory);
            let warning = make_errno_warning(&item.path, code);
            self.record_unavailable_item(&item, key, warning);
            return Ok(());
        } else if let Some(metadata) = item.metadata.take() {
            metadata
        } else {
            match self.ctx.loader.metadata(self.ctx.fs.as_ref(), &item.path, false) {
                Ok(metadata) => metadata,
                Err(error) => {
                    self.release_pending_directory(item.claims_pending_directory);
                    let warning = make_warning(&item.path, &error);
                    self.record_unavailable_item(&item, key, warning);
                    return Ok(());
                }
            }
        };
        self.metrics.current_path.clone_from(&item.path);

        let traverses_directory = should_traverse_directory(&metadata, self.ctx.options);
        let summarizes_package =
            metadata.is_package && metadata.is_directory && !self.ctx.options.treat_packages_as_directories;
        let boundary_error = if traverses_directory || summarizes_package {
            self.ctx.volume_boundary_policy.descent_boundary_error(
                metadata
                    .file_identity
                    .as_ref()
                    .and_then(FileIdentity::file_system_device_id),
                metadata.is_mount_point,
            )
        } else {
            None
        };

        if traverses_directory && boundary_error.is_none() {
            self.metrics.directories_visited += 1;
            self.publish_progress_if_due();
            self.dispatch(
                scope,
                Lane::Directory,
                Task::Directory(DirectoryTask {
                    item,
                    key,
                    metadata,
                    preloaded_listing,
                }),
            );
            return Ok(());
        }

        // A leaf (file, symlink, package or boundary). Discovery may have
        // counted it as a pending directory; release that claim.
        self.release_pending_directory(item.claims_pending_directory);
        if let Some(error) = &boundary_error {
            self.emit_warning(make_warning(&item.path, error));
        } else if summarizes_package {
            self.metrics.pending_package_summary_count += 1;
            self.metrics.recalculate_progress(false);
            self.update_progress(false);
            self.pending_package_scans.push((
                ItemInfo {
                    path: item.path,
                    depth: item.depth,
                    weight: item.weight,
                    skips_descendant_auto_summary_probe: item.skips_descendant_auto_summary_probe,
                    claims_pending_directory: item.claims_pending_directory,
                },
                key,
                metadata,
            ));
            return Ok(());
        }
        let leaf = make_leaf_node(
            &self.ctx.leaf(),
            &item.path,
            &metadata,
            boundary_error.is_none(),
            item.weight,
            &self.metrics,
        )?;
        self.commit_leaf(key, item.weight, leaf);
        self.publish_progress_if_due();
        Ok(())
    }

    /// Merges a leaf's claims, summary and metrics, and stores its record.
    fn commit_leaf(&mut self, key: usize, weight: f64, leaf: LeafNodeResult) {
        self.shared_allocation_accumulator
            .merge(&leaf.shared_allocation_accumulator);
        if let Some(summary) = leaf.allocation_summary() {
            self.summarized_allocations.insert(leaf.node.id.clone(), summary);
        }
        apply_leaf_metrics(
            &mut self.metrics,
            &leaf.node,
            weight,
            leaf.summary_visited_item_count,
            0,
        );
        self.emit_warnings(leaf.warnings);
        self.completed_by_key[key] = Some(Completed::Leaf(leaf.node));
    }

    /// Applies one task result; returns the directory to expand, if any,
    /// and whether its descendant probe was fully exhausted.
    fn handle_outcome(&mut self, outcome: Outcome<F::Dir>) -> Result<Expansion<F::Dir>, ScanError> {
        match outcome {
            Outcome::DirectorySuccess {
                candidate,
                is_atomic_summary_candidate,
            } => {
                let entry_count = candidate.contents.entries.len() as i64;
                self.metrics.current_path.clone_from(&candidate.item.path);
                self.metrics.discovered_items += entry_count;
                self.metrics.enumerated_directory_count += 1;
                self.release_pending_directory(candidate.item.claims_pending_directory);
                self.metrics.discovered_directory_count += candidate.child_directory_count;
                self.metrics.pending_directory_count += candidate.child_directory_count;
                let expansion = if is_atomic_summary_candidate {
                    self.metrics.pending_auto_summary_represented_item_count = adding_clamped(
                        self.metrics.pending_auto_summary_represented_item_count,
                        entry_count,
                    );
                    self.metrics.pending_auto_summary_represented_directory_count = adding_clamped(
                        self.metrics.pending_auto_summary_represented_directory_count,
                        candidate.child_directory_count,
                    );
                    self.pending_atomic_scans.push(*candidate);
                    None
                } else {
                    Some((candidate, false))
                };
                self.publish_progress();
                Ok(expansion)
            }
            Outcome::DirectoryFailure {
                item,
                key,
                metadata,
                warning,
            } => {
                self.emit_warning(warning);
                self.metrics.completed_items += 1;
                self.metrics.completed_traversal_weight += item.weight;
                self.metrics.enumerated_directory_count += 1;
                self.release_pending_directory(item.claims_pending_directory);
                self.metrics.recalculate_progress(false);
                self.update_progress(false);
                self.completed_by_key[key] = Some(Completed::Leaf(inaccessible_directory_node(
                    &item.path, &metadata,
                )));
                Ok(None)
            }
            Outcome::Package { key, weight, leaf } => {
                self.metrics.pending_package_summary_count =
                    (self.metrics.pending_package_summary_count - 1).max(0);
                self.commit_leaf(key, weight, leaf);
                self.publish_progress();
                Ok(None)
            }
            Outcome::Atomic { candidate, decision } => self.handle_atomic_decision(candidate, decision),
            Outcome::Leaves {
                parent_key,
                weight,
                items,
            } => {
                for item in items {
                    self.record_prepared_leaf(item, parent_key, weight)?;
                }
                Ok(None)
            }
        }
    }

    fn handle_atomic_decision(
        &mut self,
        candidate: Box<Candidate<F::Dir>>,
        decision: AtomicDirectorySummaryDecision,
    ) -> Result<Expansion<F::Dir>, ScanError> {
        let entry_count = candidate.contents.entries.len() as i64;
        self.metrics.pending_auto_summary_represented_item_count =
            (self.metrics.pending_auto_summary_represented_item_count - entry_count).max(0);
        self.metrics.pending_auto_summary_represented_directory_count =
            (self.metrics.pending_auto_summary_represented_directory_count - candidate.child_directory_count)
                .max(0);
        let AtomicDirectorySummaryDecision {
            summary,
            reusable_directory_listings,
            descendant_probe_fully_exhausted,
        } = decision;
        let Some(summary) = summary else {
            // Path order, so which listings fit the budget never depends on
            // hash order.
            let mut listings: Vec<(String, AtomicDirectoryProbeListing)> =
                reusable_directory_listings.into_iter().collect();
            listings.sort_unstable_by(|lhs, rhs| lhs.0.cmp(&rhs.0));
            for (path, listing) in listings {
                let listing_cost = listing.entries.len().max(1);
                if self.reusable_probe_listing_cost + listing_cost
                    > ScanConcurrencyPolicy::AUTO_SUMMARY_PROBE_REUSE_ENTRY_LIMIT
                {
                    continue;
                }
                if let Entry::Vacant(slot) = self.reusable_probe_listings.entry(path) {
                    slot.insert(listing);
                    self.reusable_probe_listing_cost += listing_cost;
                }
            }
            self.metrics.recalculate_progress(false);
            self.update_progress(false);
            return Ok(Some((candidate, descendant_probe_fully_exhausted)));
        };

        let node = auto_summarized_node(&candidate.item.path, &candidate.metadata, &summary);
        self.shared_allocation_accumulator
            .merge(&summary.shared_allocation_accumulator);
        if let Some(allocation) = AllocationSummary::new(
            summary.shared_allocation_accumulator.clone(),
            Some(candidate.metadata.allocated_size),
        ) {
            self.summarized_allocations.insert(node.id.clone(), allocation);
        }
        // The summarized children are never enqueued: count them as
        // completed and release their frontier claims.
        self.metrics.completed_items += entry_count;
        self.metrics.discovered_directory_count =
            (self.metrics.discovered_directory_count - candidate.child_directory_count).max(0);
        self.metrics.pending_directory_count =
            (self.metrics.pending_directory_count - candidate.child_directory_count).max(0);
        apply_leaf_metrics(
            &mut self.metrics,
            &node,
            candidate.item.weight,
            summary.visited_item_count,
            entry_count,
        );
        self.emit_warnings(summary.warnings);
        self.publish_progress();
        self.completed_by_key[candidate.key] = Some(Completed::Leaf(node));
        Ok(None)
    }

    /// Swift `recordPreparedOrdinaryLeaf(_:parentKey:...)`.
    fn record_prepared_leaf(
        &mut self,
        item: PreparedLeaf,
        parent_key: usize,
        weight: f64,
    ) -> Result<(), ScanError> {
        let shared = self.ctx.check;
        if !self
            .path_index
            .insert(&item.node.id, Some(parent_key), self.next_key, false, &mut || {
                shared()
            })?
        {
            self.record_duplicate_node(&item.node.path, weight);
            return Ok(());
        }
        let key = self.allocate_key(Some(parent_key));
        if let Some(claim) = item.shared_allocation_claim {
            self.shared_allocation_accumulator.record(claim);
        }
        self.metrics.current_path.clone_from(&item.node.id);
        apply_leaf_metrics(&mut self.metrics, &item.node, weight, 0, 0);
        self.publish_progress_if_due();
        self.completed_by_key[key] = Some(Completed::Leaf(item.node));
        Ok(())
    }

    /// Queues an enumerated directory's children: files and symlinks in
    /// leaf-preparation batches, everything else on the work stack.
    fn expand(&mut self, candidate: Candidate<F::Dir>, probe_fully_exhausted: bool) -> Result<(), ScanError> {
        let Candidate {
            item,
            key,
            metadata,
            contents,
            total_weight_units,
            ..
        } = candidate;
        let DirectoryContents {
            entries,
            directory_lease,
            incomplete_listing_error,
            ..
        } = contents;
        if entries.is_empty() {
            self.metrics.completed_traversal_weight += item.weight;
        }

        let batch_limit = self.ctx.leaf_batch_limit;
        let leaf_weight = item.weight / total_weight_units;
        let skips_descendant_probe = item.skips_descendant_auto_summary_probe || probe_fully_exhausted;
        let mut current_chunk: Option<(usize, Vec<DirectoryEntry>)> = None;
        let entry_count = entries.len();
        for (offset, entry) in entries.into_iter().enumerate() {
            if offset.is_multiple_of(256) {
                self.check()?;
            }
            // Listing already classified ordinary files and symlinks; prepare
            // them in bounded worker batches instead of work-stack items.
            if entry
                .metadata
                .as_ref()
                .is_some_and(|metadata| !metadata.is_directory || metadata.is_symbolic_link)
            {
                let chunk_start = (offset / batch_limit) * batch_limit;
                match &mut current_chunk {
                    Some((start, chunk)) if *start == chunk_start => chunk.push(entry),
                    _ => {
                        if let Some((_, chunk)) = current_chunk.take() {
                            self.queue_leaf_request(chunk, key, leaf_weight);
                        }
                        // At most the entries left in this chunk's range;
                        // most directories hold only a few files.
                        let capacity = ((chunk_start + batch_limit).min(entry_count) - offset).min(256);
                        let mut chunk = Vec::with_capacity(capacity);
                        chunk.push(entry);
                        current_chunk = Some((chunk_start, chunk));
                    }
                }
                continue;
            }

            let weight = item.weight * traversal_weight_units(&entry) / total_weight_units;
            let native_name = entry.child_name();
            let is_directory_hint = entry.is_directory_hint;
            let enumeration_error = entry.enumeration_error;
            let child_metadata = entry.metadata.clone();
            self.work_stack.push(WorkItem {
                path: entry.into_path(),
                metadata: child_metadata,
                enumeration_error,
                is_directory_hint,
                parent_key: Some(key),
                depth: item.depth + 1,
                weight,
                parent_lease: directory_lease.clone(),
                native_name,
                skips_descendant_auto_summary_probe: skips_descendant_probe,
                claims_pending_directory: false,
            });
        }
        if let Some((_, chunk)) = current_chunk {
            self.queue_leaf_request(chunk, key, leaf_weight);
        }

        if let Some(error) = &incomplete_listing_error {
            self.emit_warning(make_warning(&item.path, error));
        }
        self.completed_by_key[key] = Some(Completed::Directory(DirectorySeed {
            path: item.path,
            last_modified: metadata.last_modified,
            file_identity: metadata.file_identity,
            link_count: metadata.link_count,
            is_package: metadata.is_package,
            is_readable: metadata.is_readable,
            is_listing_complete: incomplete_listing_error.is_none(),
        }));
        Ok(())
    }

    /// Prepares leaf batches of at most [`INLINE_LEAF_BATCH_LIMIT`] entries on
    /// the scheduler thread. A worker hop (two thread wake-ups) costs more
    /// than turning a few listed entries into records, and most directories
    /// hold few files. Larger batches still go to the leaf lane. The result
    /// does not depend on where a batch is prepared.
    fn prepare_small_leaf_batches_inline(&mut self) -> Result<(), ScanError> {
        let mut index = 0;
        while index < self.pending_leaf_requests.len() {
            if self.pending_leaf_requests[index].entries.len() > INLINE_LEAF_BATCH_LIMIT {
                index += 1;
                continue;
            }
            let request = self.pending_leaf_requests.swap_remove(index);
            let shared = self.ctx.check;
            let items = prepare_ordinary_leaves(request.entries, &mut || shared())?;
            let expansion = self.handle_outcome(Outcome::Leaves {
                parent_key: request.parent_key,
                weight: request.weight,
                items,
            })?;
            debug_assert!(expansion.is_none(), "leaf batches never expand");
        }
        Ok(())
    }

    fn queue_leaf_request(&mut self, entries: Vec<DirectoryEntry>, parent_key: usize, weight: f64) {
        self.pending_leaf_requests.push(LeafRequest {
            entries,
            parent_key,
            weight,
        });
    }

    // MARK: Assembly

    /// Swift's finalization: bottom-up assembly in reverse key order, the
    /// node index, and the verified store construction.
    #[allow(clippy::cast_precision_loss)]
    fn assemble(
        &mut self,
        expanded_identities: &mut Option<HashSet<FileIdentity>>,
    ) -> Result<FileTreeStore, ScanError> {
        self.path_index.release_discovery_state();
        self.metrics.current_path = SUMMARIZING_RESULTS.to_owned();
        self.metrics.is_finalizing = true;
        self.metrics.finalization_fraction = 0.0;
        self.metrics.recalculate_progress(false);
        self.update_progress(true);

        let shared = self.ctx.check;
        let next_key = self.next_key;
        let finalization_total = (next_key * 2).max(1);
        let finalization_progress_interval = (finalization_total / 100).max(512);
        let mut finalized_items = 0usize;
        let duplicate_allocated_size_by_owner = self
            .shared_allocation_accumulator
            .duplicate_allocated_size_by_owner(|| shared())?;

        let mut nodes: Vec<FileNodeRecord> = Vec::with_capacity(next_key);
        let mut parent_raw_indices: Vec<u32> = Vec::with_capacity(next_key);
        let mut child_spans: Vec<ChildSpan> = Vec::with_capacity(next_key);
        let mut child_indices: Vec<NodeIndex> = Vec::with_capacity(next_key.saturating_sub(1));
        let mut aggregate_stats = AggregateStatsAccumulator::default();
        let mut name_keys: Vec<Box<[u8]>> = Vec::new();

        for key in (0..next_key).rev() {
            if finalized_items.is_multiple_of(256) {
                self.check()?;
            }
            let Some(completed) = self.completed_by_key[key].take() else {
                debug_assert!(false, "Missing completed scan result for key {key}.");
                return Err(ScanError::MissingRootNode);
            };
            finalized_items += 1;
            let node_offset = nodes.len();
            debug_assert_eq!(node_offset, next_key - key - 1);
            let node_raw = u32::try_from(node_offset).expect("scan tree exceeds u32::MAX nodes");

            match completed {
                Completed::Directory(seed) => {
                    if let (Some(identities), Some(identity)) =
                        (expanded_identities.as_mut(), &seed.file_identity)
                    {
                        identities.insert(identity.clone());
                    }
                    // Duplicate paths were rejected before keys were
                    // assigned, so the children are unique.
                    let mut child_keys = std::mem::take(&mut self.children_keys_by_key[key]);
                    sort_in_display_order(&mut child_keys, &nodes, next_key, &mut name_keys, || shared())?;
                    self.check()?;
                    let mut allocated_size = 0i64;
                    let mut logical_size = 0i64;
                    let mut descendant_file_count = 0i64;
                    let mut children_are_accessible = true;
                    let child_span_start = child_indices.len();
                    for (offset, child_key) in child_keys.iter().enumerate() {
                        if offset.is_multiple_of(256) {
                            self.check()?;
                        }
                        let child_offset = next_key - child_key - 1;
                        let child = &nodes[child_offset];
                        allocated_size = adding_clamped(allocated_size, child.allocated_size);
                        logical_size = adding_clamped(logical_size, child.logical_size);
                        children_are_accessible = children_are_accessible && child.is_accessible;
                        if child.is_directory {
                            descendant_file_count =
                                adding_clamped(descendant_file_count, child.descendant_file_count);
                        } else if !child.is_symbolic_link && !child.is_synthetic {
                            descendant_file_count = adding_clamped(descendant_file_count, 1);
                        }
                        let child_raw =
                            u32::try_from(child_offset).expect("scan tree exceeds u32::MAX nodes");
                        child_indices.push(NodeIndex::from_raw(child_raw));
                        parent_raw_indices[child_offset] = node_raw;
                    }
                    let name = ScanTarget::display_name_for(&seed.path);
                    let assembled = FileNodeRecord::new(RecordSpec {
                        id: seed.path.clone(),
                        path: seed.path,
                        name,
                        is_directory: true,
                        is_symbolic_link: false,
                        allocated_size,
                        logical_size,
                        descendant_file_count,
                        last_modified: seed.last_modified,
                        file_identity: seed.file_identity,
                        link_count: seed.link_count,
                        is_package: seed.is_package,
                        is_accessible: seed.is_readable
                            && seed.is_listing_complete
                            && children_are_accessible,
                        is_self_accessible: seed.is_readable && seed.is_listing_complete,
                        ..RecordSpec::default()
                    });
                    let child_count = child_indices.len() - child_span_start;
                    aggregate_stats.include(&assembled, child_count > 0);
                    nodes.push(assembled);
                    parent_raw_indices.push(u32::MAX);
                    child_spans.push(ChildSpan {
                        start: u32::try_from(child_span_start).expect("scan tree exceeds u32::MAX nodes"),
                        count: u32::try_from(child_count).expect("scan tree exceeds u32::MAX nodes"),
                    });
                    self.metrics.completed_items = self
                        .metrics
                        .discovered_items
                        .min(self.metrics.completed_items + 1);
                }
                Completed::Leaf(node) => {
                    let duplicate = duplicate_allocated_size_by_owner
                        .get(&node.id)
                        .copied()
                        .unwrap_or(0);
                    let minimum = self
                        .summarized_allocations
                        .get(&node.id)
                        .map_or(0, AllocationSummary::minimum_allocated_size);
                    let corrected = deduplicated_node(node, duplicate, minimum);
                    aggregate_stats.include(&corrected, false);
                    nodes.push(corrected);
                    parent_raw_indices.push(u32::MAX);
                    child_spans.push(ChildSpan::default());
                }
            }

            if finalized_items.is_multiple_of(finalization_progress_interval) || finalized_items == next_key {
                self.check()?;
                self.metrics.finalization_fraction = finalized_items as f64 / finalization_total as f64;
                self.metrics.recalculate_progress(false);
                self.update_progress(true);
            }
        }
        self.completed_by_key = Vec::new();
        self.children_keys_by_key = Vec::new();
        let Some(root_node) = nodes.last() else {
            return Err(ScanError::MissingRootNode);
        };
        let stats = aggregate_stats.stats(root_node);

        let path_index = std::mem::take(&mut self.path_index);
        let index_by_node_id = path_index.node_index(
            &nodes,
            finalization_progress_interval,
            &mut || shared(),
            &mut |indexed_items| {
                self.metrics.finalization_fraction =
                    (next_key + indexed_items) as f64 / finalization_total as f64;
                self.metrics.recalculate_progress(false);
                self.update_progress(true);
            },
        )?;
        drop(path_index);

        let root_index =
            NodeIndex::from_raw(u32::try_from(nodes.len() - 1).expect("scan tree exceeds u32::MAX nodes"));
        self.metrics.completed_items = self.metrics.completed_items.max(self.metrics.discovered_items);
        self.metrics.finalization_fraction = 1.0;
        self.metrics.recalculate_progress(false);
        self.publish_progress_if_due();

        let mut store = FileTreeStore::from_verified_spans(
            root_index,
            nodes,
            Some(index_by_node_id),
            parent_raw_indices,
            child_spans,
            child_indices,
            None,
            stats,
            || shared(),
        )?;
        store.set_summarized_allocations(
            std::mem::take(&mut self.summarized_allocations)
                .into_iter()
                .map(|(id, summary)| (id, Arc::new(summary)))
                .collect(),
        );
        Ok(store)
    }

    /// Stops the scan's helpers after a failure (Swift's `catch` in
    /// `scanDirectory`): workers see the abort flag, the descriptor pool
    /// closes every lease, and the summary pool fails its jobs.
    pub(crate) fn abort(&mut self, error: &ScanError) {
        self.ctx.aborted.store(true, Ordering::Release);
        self.release_workers();
        self.ctx.descriptor_pool.invalidate();
        self.ctx
            .summarizer
            .summary_pool()
            .cancel_and_finish(duplicate_error(error));
    }
}

/// Sorts sibling scan keys into display order (larger allocation first, then
/// Finder name order) without collating names on every comparison: a stable
/// sort by size, then, only within runs of equal size, a sort by precomputed
/// name keys. Equivalent to sorting by `display_order`, which is a total order
/// on siblings (names are unique), so stability does not affect the result.
fn sort_in_display_order(
    child_keys: &mut Vec<usize>,
    nodes: &[FileNodeRecord],
    next_key: usize,
    name_keys: &mut Vec<Box<[u8]>>,
    mut check: impl FnMut() -> Result<(), radix_core::Cancelled>,
) -> Result<(), ScanError> {
    let node = |key: usize| &nodes[next_key - key - 1];
    radix_core::sort::sort_by(child_keys, &mut check, |lhs, rhs| {
        node(*rhs).allocated_size.cmp(&node(*lhs).allocated_size)
    })?;
    let mut start = 0;
    while start < child_keys.len() {
        let size = node(child_keys[start]).allocated_size;
        let mut end = start + 1;
        while end < child_keys.len() && node(child_keys[end]).allocated_size == size {
            end += 1;
        }
        if end - start > 1 {
            if child_keys[start..end]
                .iter()
                .all(|&key| has_fast_order(&node(key).name))
            {
                let mut run = child_keys[start..end].to_vec();
                radix_core::sort::sort_by(&mut run, &mut check, |&lhs, &rhs| {
                    compare_fast_ordered(&node(lhs).name, &node(rhs).name)
                })?;
                child_keys[start..end].copy_from_slice(&run);
                start = end;
                continue;
            }
            let run = &child_keys[start..end];
            name_keys.clear();
            name_keys.extend(run.iter().map(|&key| name_sort_key(&node(key).name)));
            let mut order: Vec<usize> = (0..run.len()).collect();
            radix_core::sort::sort_by(&mut order, &mut check, |&lhs, &rhs| {
                compare_with_sort_keys(
                    &node(run[lhs]).name,
                    &name_keys[lhs],
                    &node(run[rhs]).name,
                    &name_keys[rhs],
                )
            })?;
            let sorted: Vec<usize> = order.iter().map(|&position| run[position]).collect();
            child_keys[start..end].copy_from_slice(&sorted);
        }
        start = end;
    }
    Ok(())
}
