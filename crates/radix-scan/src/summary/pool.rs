//! The scan-scoped summary worker pool and its progress overlay (Swift
//! `AtomicDirectorySummaryPool.swift`).
//!
//! The pool owns exactly `worker_limit` worker threads. Jobs keep
//! independent work stacks and accumulators, while runnable jobs are
//! selected round-robin so a deep package cannot starve newly discovered
//! small bundles. A job whose probe-seeded work loses its native listing
//! restarts from its root with a new *generation*: work leased under an older
//! generation is discarded when it finishes.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use radix_core::Cancelled;
use radix_core::exclusion::ScanExclusionMatcher;
use radix_core::progress::{ScanMetrics, UNOBSERVED_SUMMARY_ESTIMATED_ITEM_COUNT};
use radix_core::record::FileIdentity;
use radix_fs::FileSystem;

use crate::ScanError;
use crate::metadata::ScanMetadataLoader;
use crate::policy::ScanVolumeBoundaryPolicy;
use crate::summary::models::{
    AtomicDirectoryProbeResumeState, AtomicDirectorySummary, AtomicSummaryWorkItem,
};
use crate::summary::parallel::{
    AtomicSummaryAccumulator, AtomicSummaryProgressReporter, AtomicSummaryWorkError, SummaryTraversal,
    initial_accumulator, process_pooled_work_item,
};
use crate::summary::{ProgressSink, SharedCancellationCheck};

/// How often a waiting caller polls its request's cancellation check (the
/// counterpart of Swift's task-cancellation handler).
const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(10);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A copy of a shutdown error for each job it fails.
fn duplicate_error(error: &ScanError) -> ScanError {
    match error {
        ScanError::Cancelled => ScanError::Cancelled,
        ScanError::Io(error) => match error.raw_os_error() {
            Some(code) => ScanError::from_errno(code),
            None => ScanError::Io(io::Error::new(error.kind(), error.to_string())),
        },
        ScanError::CloudOnlyRoot => ScanError::CloudOnlyRoot,
        ScanError::MissingRootNode => ScanError::MissingRootNode,
    }
}

/// What a summary job represents in the progress overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtomicSummaryProgressKind {
    Package,
    AutoSummary,
}

/// Swift `AtomicSummaryGenerationToken`: invalidated when its job restarts,
/// fails or is cancelled.
#[derive(Debug, Default)]
struct GenerationToken {
    is_invalidated: AtomicBool,
}

impl GenerationToken {
    fn check(&self) -> Result<(), Cancelled> {
        if self.is_invalidated() {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }

    fn is_invalidated(&self) -> bool {
        self.is_invalidated.load(Ordering::Acquire)
    }

    fn invalidate(&self) {
        self.is_invalidated.store(true, Ordering::Release);
    }
}

/// One summary job's inputs (Swift `AtomicSummaryPoolRequest`).
pub struct AtomicSummaryPoolRequest<F: FileSystem> {
    pub path: String,
    pub expected_root_identity: Option<FileIdentity>,
    pub include_hidden_files: bool,
    pub treat_packages_as_directories: bool,
    pub progress_weight: f64,
    pub progress_kind: AtomicSummaryProgressKind,
    /// Direct children already included in ordinary traversal's discovered count.
    pub represented_item_count: i64,
    pub owner_node_id: String,
    pub exclusion_matcher: Arc<ScanExclusionMatcher>,
    pub metadata_loader: ScanMetadataLoader,
    pub volume_boundary_policy: Arc<ScanVolumeBoundaryPolicy>,
    pub cancellation_check: SharedCancellationCheck,
    pub metrics: ScanMetrics,
    pub progress_sink: ProgressSink,
    pub resume_state: Option<AtomicDirectoryProbeResumeState<F>>,
}

impl<F: FileSystem> AtomicSummaryPoolRequest<F> {
    /// A request for `path` owned by `owner_node_id`: hidden files included,
    /// packages not traversed, weight 0, an auto-summary, unrestricted
    /// boundaries, no cancellation, default metrics, a discarding sink, no
    /// resume state.
    #[must_use]
    pub fn new(
        path: impl Into<String>,
        owner_node_id: impl Into<String>,
        exclusion_matcher: Arc<ScanExclusionMatcher>,
        metadata_loader: ScanMetadataLoader,
    ) -> Self {
        Self {
            path: path.into(),
            expected_root_identity: None,
            include_hidden_files: true,
            treat_packages_as_directories: false,
            progress_weight: 0.0,
            progress_kind: AtomicSummaryProgressKind::AutoSummary,
            represented_item_count: 0,
            owner_node_id: owner_node_id.into(),
            exclusion_matcher,
            metadata_loader,
            volume_boundary_policy: Arc::new(ScanVolumeBoundaryPolicy::unrestricted()),
            cancellation_check: crate::summary::never_cancelled(),
            metrics: ScanMetrics::default(),
            progress_sink: crate::summary::discarding_progress_sink(),
            resume_state: None,
        }
    }
}

impl<F: FileSystem> fmt::Debug for AtomicSummaryPoolRequest<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicSummaryPoolRequest")
            .field("path", &self.path)
            .field("expected_root_identity", &self.expected_root_identity)
            .field("include_hidden_files", &self.include_hidden_files)
            .field(
                "treat_packages_as_directories",
                &self.treat_packages_as_directories,
            )
            .field("progress_weight", &self.progress_weight)
            .field("progress_kind", &self.progress_kind)
            .field("represented_item_count", &self.represented_item_count)
            .field("owner_node_id", &self.owner_node_id)
            .field("resume_state", &self.resume_state)
            .finish_non_exhaustive()
    }
}

// MARK: - Progress coordinator

#[derive(Debug)]
struct JobProgress {
    weight: f64,
    kind: AtomicSummaryProgressKind,
    represented_item_count: i64,
    generation: u64,
    visited_items: i64,
    completed_visited_items: i64,
    completed_work_items: i64,
    pending_work_items: i64,
    visited_by_active_lease: BTreeMap<u64, i64>,
    latest_visited_path: Option<String>,
    fraction: f64,
}

/// `lhs + rhs`, `i64::MAX` on overflow and never negative (Swift's
/// coordinator `saturatingAdd`).
fn saturating_add(lhs: i64, rhs: i64) -> i64 {
    lhs.checked_add(rhs).map_or(i64::MAX, |sum| sum.max(0))
}

#[allow(clippy::cast_precision_loss)]
const fn real(value: i64) -> f64 {
    value as f64
}

impl JobProgress {
    /// The job's completion estimate (at most 0.95 until it finishes) and
    /// its estimated remaining items.
    fn estimate(&self) -> (f64, i64) {
        if self.fraction >= 1.0 {
            return (1.0, 0);
        }
        let observed_average = UNOBSERVED_SUMMARY_ESTIMATED_ITEM_COUNT
            .max(self.completed_visited_items / self.completed_work_items.max(1));
        let mut active_remaining = 0;
        for visited in self.visited_by_active_lease.values() {
            active_remaining = saturating_add(
                active_remaining,
                UNOBSERVED_SUMMARY_ESTIMATED_ITEM_COUNT
                    .max(*visited)
                    .max(observed_average),
            );
        }
        let pending_remaining = self
            .pending_work_items
            .checked_mul(observed_average)
            .map_or(i64::MAX, |product| product.max(0));
        let remaining = saturating_add(active_remaining, pending_remaining);
        let denominator = real(self.visited_items) + real(remaining);
        let raw_fraction = if denominator > 0.0 {
            real(self.visited_items) / denominator
        } else {
            0.0
        };
        (raw_fraction.clamp(0.0, 0.95), remaining.max(0))
    }
}

/// Publications awaiting the emitter thread.
enum Emission {
    Publish(ProgressSink, Box<ScanMetrics>),
    Flush(mpsc::SyncSender<()>),
}

struct CoordinatorState {
    base_metrics: ScanMetrics,
    has_base_metrics: bool,
    sink: Option<ProgressSink>,
    jobs: BTreeMap<u64, JobProgress>,
    last_emission: Option<Instant>,
    progress_floor: f64,
    emitter: Option<mpsc::Sender<Emission>>,
}

/// Swift `AtomicSummaryProgressCoordinator`: overlays in-flight summary
/// progress on the engine's base metrics.
///
/// Publications are computed under the coordinator lock and queued, in
/// order, to a serial emitter thread, so a sink never runs under a pool lock.
struct ProgressCoordinator {
    state: Mutex<CoordinatorState>,
    emission_interval: Duration,
    now: ProgressClock,
    emitter_thread: Mutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for ProgressCoordinator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProgressCoordinator")
            .field("emission_interval", &self.emission_interval)
            .finish_non_exhaustive()
    }
}

impl Drop for ProgressCoordinator {
    fn drop(&mut self) {
        lock(&self.state).emitter = None;
        if let Some(thread) = lock(&self.emitter_thread).take()
            && thread.thread().id() != std::thread::current().id()
        {
            // A sink that drops the last pool handle runs on the emitter
            // itself; it exits once the channel drains.
            let _ = thread.join();
        }
    }
}

impl ProgressCoordinator {
    fn new(emission_interval: Duration, now: ProgressClock) -> Self {
        let (sender, receiver) = mpsc::channel::<Emission>();
        let thread = std::thread::Builder::new()
            .name("radix-summary-progress".to_owned())
            .spawn(move || {
                for emission in receiver {
                    match emission {
                        Emission::Publish(sink, metrics) => sink(&metrics),
                        Emission::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })
            .ok();
        Self {
            state: Mutex::new(CoordinatorState {
                base_metrics: ScanMetrics::default(),
                has_base_metrics: false,
                sink: None,
                jobs: BTreeMap::new(),
                last_emission: None,
                progress_floor: 0.0,
                emitter: thread.is_some().then_some(sender),
            }),
            emission_interval,
            now,
            emitter_thread: Mutex::new(thread),
        }
    }

    fn update_base(
        &self,
        metrics: &ScanMetrics,
        sink: &ProgressSink,
        current_path: Option<&str>,
        force: bool,
    ) {
        let mut state = lock(&self.state);
        let mut canonical = metrics.clone();
        clear_atomic_summary_overlay(&mut canonical);
        canonical.progress_fraction = canonical.progress_fraction.max(state.progress_floor);
        if let Some(path) = current_path {
            path.clone_into(&mut canonical.current_path);
        }
        state.base_metrics = canonical;
        state.has_base_metrics = true;
        state.sink = Some(Arc::clone(sink));
        let event = self.progress_event_if_due(&mut state, current_path, force);
        let enqueued = Self::enqueue(&state, event, sink);
        drop(state);
        if enqueued {
            self.flush_emissions();
        }
    }

    fn report_current_path(&self, current_path: &str, sink: &ProgressSink) {
        let mut state = lock(&self.state);
        state.sink = Some(Arc::clone(sink));
        let enqueued = self.emit_if_due(&mut state, Some(current_path), false);
        drop(state);
        if enqueued {
            self.flush_emissions();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn register(
        &self,
        job_id: u64,
        generation: u64,
        progress_weight: f64,
        progress_kind: AtomicSummaryProgressKind,
        represented_item_count: i64,
        initial_visited_items: i64,
        initial_work_items: i64,
        request_metrics: &ScanMetrics,
        sink: &ProgressSink,
    ) {
        let mut state = lock(&self.state);
        if !state.has_base_metrics {
            let mut canonical = request_metrics.clone();
            clear_atomic_summary_overlay(&mut canonical);
            state.base_metrics = canonical;
            state.has_base_metrics = true;
        }
        state.sink = Some(Arc::clone(sink));
        state.jobs.insert(
            job_id,
            JobProgress {
                weight: progress_weight.max(0.0),
                kind: progress_kind,
                represented_item_count: represented_item_count.max(0),
                generation,
                visited_items: initial_visited_items.max(0),
                completed_visited_items: 0,
                completed_work_items: 0,
                pending_work_items: initial_work_items.max(0),
                visited_by_active_lease: BTreeMap::new(),
                latest_visited_path: None,
                fraction: 0.0,
            },
        );
    }

    fn work_started(&self, job_id: u64, generation: u64, lease_id: u64) {
        let mut state = lock(&self.state);
        let Some(job) = state
            .jobs
            .get_mut(&job_id)
            .filter(|job| job.generation == generation)
        else {
            return;
        };
        job.pending_work_items = (job.pending_work_items - 1).max(0);
        job.visited_by_active_lease.insert(lease_id, 0);
    }

    fn record_visited(&self, job_id: u64, generation: u64, lease_id: u64, delta: i64, current_path: &str) {
        if delta <= 0 {
            return;
        }
        let mut state = lock(&self.state);
        let Some(job) = state
            .jobs
            .get_mut(&job_id)
            .filter(|job| job.generation == generation)
        else {
            return;
        };
        job.visited_items = saturating_add(job.visited_items, delta);
        let visited = job.visited_by_active_lease.entry(lease_id).or_insert(0);
        *visited = saturating_add(*visited, delta);
        job.latest_visited_path = Some(current_path.to_owned());
        self.emit_if_due(&mut state, Some(current_path), false);
    }

    fn work_finished(
        &self,
        job_id: u64,
        generation: u64,
        lease_id: u64,
        discovered_work_items: i64,
        current_path: &str,
    ) {
        let mut state = lock(&self.state);
        let Some(job) = state
            .jobs
            .get_mut(&job_id)
            .filter(|job| job.generation == generation)
        else {
            return;
        };
        let visited = job.visited_by_active_lease.remove(&lease_id).unwrap_or(0);
        job.completed_visited_items = saturating_add(job.completed_visited_items, visited);
        job.completed_work_items = saturating_add(job.completed_work_items, 1);
        job.pending_work_items = saturating_add(job.pending_work_items, discovered_work_items.max(0));
        let path = job
            .latest_visited_path
            .clone()
            .unwrap_or_else(|| current_path.to_owned());
        self.emit_if_due(&mut state, Some(&path), false);
    }

    fn restart(&self, job_id: u64, generation: u64, pending_work_items: i64, current_path: &str) {
        let mut state = lock(&self.state);
        let Some(job) = state
            .jobs
            .get_mut(&job_id)
            .filter(|job| generation > job.generation)
        else {
            return;
        };
        job.generation = generation;
        job.visited_items = 0;
        job.completed_visited_items = 0;
        job.completed_work_items = 0;
        job.pending_work_items = pending_work_items.max(0);
        job.visited_by_active_lease.clear();
        job.latest_visited_path = None;
        self.emit_if_due(&mut state, Some(current_path), false);
    }

    fn finish(&self, job_id: u64, current_path: &str) {
        let mut state = lock(&self.state);
        let Some(job) = state.jobs.get_mut(&job_id) else {
            return;
        };
        job.pending_work_items = 0;
        job.visited_by_active_lease.clear();
        job.fraction = 1.0;
        self.emit_if_due(&mut state, Some(current_path), true);
        state.jobs.remove(&job_id);
    }

    fn cancel(&self, job_id: u64, current_path: Option<&str>) {
        let mut state = lock(&self.state);
        state.jobs.remove(&job_id);
        self.emit_if_due(&mut state, current_path, false);
    }

    /// Waits until every queued publication has been delivered.
    fn flush_emissions(&self) {
        let (done, wait) = mpsc::sync_channel(1);
        let sent = lock(&self.state)
            .emitter
            .as_ref()
            .is_some_and(|emitter| emitter.send(Emission::Flush(done)).is_ok());
        if sent {
            let _ = wait.recv();
        }
    }

    fn emit_if_due(&self, state: &mut CoordinatorState, current_path: Option<&str>, force: bool) -> bool {
        let Some(sink) = state.sink.clone() else {
            return false;
        };
        let event = self.progress_event_if_due(state, current_path, force);
        Self::enqueue(state, event, &sink)
    }

    fn enqueue(state: &CoordinatorState, event: Option<ScanMetrics>, sink: &ProgressSink) -> bool {
        let Some(event) = event else {
            return false;
        };
        if let Some(emitter) = &state.emitter {
            let _ = emitter.send(Emission::Publish(Arc::clone(sink), Box::new(event)));
        }
        true
    }

    fn progress_event_if_due(
        &self,
        state: &mut CoordinatorState,
        current_path: Option<&str>,
        force: bool,
    ) -> Option<ScanMetrics> {
        let timestamp = (self.now)();
        let is_due = state
            .last_emission
            .is_none_or(|last| timestamp.saturating_duration_since(last) >= self.emission_interval);
        if !force && !is_due {
            return None;
        }
        state.last_emission = Some(timestamp);
        Some(Self::make_snapshot(state, current_path))
    }

    fn make_snapshot(state: &mut CoordinatorState, current_path: Option<&str>) -> ScanMetrics {
        let mut snapshot = state.base_metrics.clone();
        if let Some(path) = current_path {
            path.clone_into(&mut snapshot.current_path);
        }

        let mut completed_weight = 0.0;
        let mut visited_items: i64 = 0;
        let mut estimated_remaining_items: i64 = 0;
        let mut active_package_count = 0;
        let mut active_package_visited_items = 0;
        let mut active_package_estimated_remaining_items = 0;
        let mut active_auto_summary_represented_items = 0;
        for job in state.jobs.values_mut() {
            let (fraction, remaining_items) = job.estimate();
            job.fraction = job.fraction.max(fraction);
            completed_weight += job.weight * job.fraction;
            visited_items = saturating_add(visited_items, job.visited_items);
            estimated_remaining_items = saturating_add(estimated_remaining_items, remaining_items);
            match job.kind {
                AtomicSummaryProgressKind::Package => {
                    active_package_count += 1;
                    active_package_visited_items =
                        saturating_add(active_package_visited_items, job.visited_items);
                    active_package_estimated_remaining_items =
                        saturating_add(active_package_estimated_remaining_items, remaining_items);
                }
                AtomicSummaryProgressKind::AutoSummary => {
                    active_auto_summary_represented_items =
                        saturating_add(active_auto_summary_represented_items, job.represented_item_count);
                }
            }
        }

        snapshot.atomic_summary_completed_traversal_weight = completed_weight.clamp(0.0, 1.0);
        snapshot.atomic_summary_visited_items = visited_items.max(0);
        snapshot.atomic_summary_estimated_remaining_items = estimated_remaining_items.max(0);
        snapshot.active_atomic_summary_count = i64::try_from(state.jobs.len()).unwrap_or(i64::MAX);
        snapshot.active_package_summary_count = active_package_count;
        snapshot.active_package_summary_visited_items = active_package_visited_items;
        snapshot.active_package_summary_estimated_remaining_items = active_package_estimated_remaining_items;
        snapshot.active_auto_summary_represented_item_count = active_auto_summary_represented_items;
        snapshot.recalculate_progress(false);
        snapshot.progress_fraction = snapshot.progress_fraction.max(state.progress_floor);
        state.progress_floor = snapshot.progress_fraction;
        snapshot
    }
}

fn clear_atomic_summary_overlay(metrics: &mut ScanMetrics) {
    metrics.atomic_summary_completed_traversal_weight = 0.0;
    metrics.atomic_summary_visited_items = 0;
    metrics.atomic_summary_estimated_remaining_items = 0;
    metrics.active_atomic_summary_count = 0;
    metrics.active_package_summary_count = 0;
    metrics.active_package_summary_visited_items = 0;
    metrics.active_package_summary_estimated_remaining_items = 0;
    metrics.active_auto_summary_represented_item_count = 0;
}

// MARK: - Worker observer

/// `(owner_node_id, item_path)`.
pub type WorkerItemHook = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Test hooks around each leased work item and pool shutdown (Swift
/// `AtomicSummaryWorkerObserver`). `did_start` runs on the worker before the
/// item is processed and may block it.
#[derive(Clone)]
pub struct AtomicSummaryWorkerObserver {
    pub did_start: WorkerItemHook,
    pub did_finish: WorkerItemHook,
    pub did_shutdown: Arc<dyn Fn() + Send + Sync>,
}

impl AtomicSummaryWorkerObserver {
    /// An observer whose shutdown hook does nothing.
    pub fn new(
        did_start: impl Fn(&str, &str) + Send + Sync + 'static,
        did_finish: impl Fn(&str, &str) + Send + Sync + 'static,
    ) -> Self {
        Self {
            did_start: Arc::new(did_start),
            did_finish: Arc::new(did_finish),
            did_shutdown: Arc::new(|| {}),
        }
    }

    #[must_use]
    pub fn with_shutdown(mut self, did_shutdown: impl Fn() + Send + Sync + 'static) -> Self {
        self.did_shutdown = Arc::new(did_shutdown);
        self
    }
}

impl fmt::Debug for AtomicSummaryWorkerObserver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicSummaryWorkerObserver")
            .finish_non_exhaustive()
    }
}

// MARK: - Pool

/// The progress clock (Swift `progressNow`).
pub type ProgressClock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Pool construction options, with Swift's defaults.
#[derive(Clone)]
pub struct AtomicSummaryPoolOptions {
    pub worker_observer: Option<AtomicSummaryWorkerObserver>,
    /// The minimum interval between overlay publications (default 150 ms).
    pub progress_emission_interval: Duration,
    pub progress_now: ProgressClock,
}

impl Default for AtomicSummaryPoolOptions {
    fn default() -> Self {
        Self {
            worker_observer: None,
            progress_emission_interval: Duration::from_millis(150),
            progress_now: Arc::new(Instant::now),
        }
    }
}

impl fmt::Debug for AtomicSummaryPoolOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicSummaryPoolOptions")
            .field("worker_observer", &self.worker_observer)
            .field("progress_emission_interval", &self.progress_emission_interval)
            .finish_non_exhaustive()
    }
}

/// A job's result slot, filled once (Swift's checked continuation).
#[derive(Debug, Default)]
struct JobCompletion {
    result: Mutex<Option<Result<AtomicDirectorySummary, ScanError>>>,
    ready: Condvar,
}

impl JobCompletion {
    fn resolve(&self, result: Result<AtomicDirectorySummary, ScanError>) {
        let mut slot = lock(&self.result);
        if slot.is_none() {
            *slot = Some(result);
            self.ready.notify_all();
        }
    }

    fn take_ready(&self, timeout: Duration) -> Option<Result<AtomicDirectorySummary, ScanError>> {
        let mut slot = lock(&self.result);
        if slot.is_none() {
            slot = self
                .ready
                .wait_timeout(slot, timeout)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        slot.take()
    }
}

/// The request fields workers need, shared by a job's leases.
struct JobRequest {
    path: String,
    expected_root_identity: Option<FileIdentity>,
    include_hidden_files: bool,
    treat_packages_as_directories: bool,
    owner_node_id: String,
    exclusion_matcher: Arc<ScanExclusionMatcher>,
    metadata_loader: ScanMetadataLoader,
    volume_boundary_policy: Arc<ScanVolumeBoundaryPolicy>,
    cancellation_check: SharedCancellationCheck,
}

impl JobRequest {
    fn root_work_item<F: FileSystem>(&self) -> AtomicSummaryWorkItem<F> {
        AtomicSummaryWorkItem::new(
            &self.path,
            self.treat_packages_as_directories,
            &self.owner_node_id,
        )
        .with_expected_identity(self.expected_root_identity.clone())
        .with_volume_boundary_policy(Arc::clone(&self.volume_boundary_policy))
    }
}

struct Job<F: FileSystem> {
    request: Arc<JobRequest>,
    completion: Arc<JobCompletion>,
    generation: u64,
    token: Arc<GenerationToken>,
    accumulator: AtomicSummaryAccumulator,
    pending_items: Vec<AtomicSummaryWorkItem<F>>,
    active_lease_count: i64,
    forces_foundation_traversal: bool,
    is_runnable: bool,
}

/// One leased work item.
struct Lease<F: FileSystem> {
    job_id: u64,
    generation: u64,
    lease_id: u64,
    token: Arc<GenerationToken>,
    item: AtomicSummaryWorkItem<F>,
    request: Arc<JobRequest>,
    forces_foundation_traversal: bool,
}

enum CompletionAction {
    Success(Arc<JobCompletion>, Box<AtomicSummaryAccumulator>),
    Failure(Arc<JobCompletion>, ScanError),
}

impl CompletionAction {
    fn resume(self) {
        match self {
            Self::Success(completion, accumulator) => completion.resolve(Ok((*accumulator).into_summary())),
            Self::Failure(completion, error) => completion.resolve(Err(error)),
        }
    }
}

struct PoolState<F: FileSystem> {
    next_job_id: u64,
    next_lease_id: u64,
    jobs: BTreeMap<u64, Job<F>>,
    runnable_job_ids: VecDeque<u64>,
    workers: Vec<JoinHandle<()>>,
    has_started: bool,
    accepts_jobs: bool,
    shutdown_error: Option<ScanError>,
    has_notified_shutdown: bool,
}

struct PoolShared<F: FileSystem> {
    fs: Arc<F>,
    state: Mutex<PoolState<F>>,
    work_available: Condvar,
    worker_limit: usize,
    worker_observer: Option<AtomicSummaryWorkerObserver>,
    progress: ProgressCoordinator,
}

/// A scan-scoped worker pool shared by every package and atomic-summary job.
pub struct AtomicDirectorySummaryPool<F: FileSystem + 'static> {
    shared: Arc<PoolShared<F>>,
}

impl<F: FileSystem + 'static> fmt::Debug for AtomicDirectorySummaryPool<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicDirectorySummaryPool")
            .field("worker_limit", &self.shared.worker_limit)
            .field("progress", &self.shared.progress)
            .finish_non_exhaustive()
    }
}

impl<F: FileSystem + 'static> Drop for AtomicDirectorySummaryPool<F> {
    /// Swift tasks outlive the pool object; threads must not, so an
    /// unfinished pool is cancelled and joined.
    fn drop(&mut self) {
        let has_workers = !lock(&self.shared.state).workers.is_empty();
        if has_workers {
            self.cancel_and_finish(ScanError::Cancelled);
        }
    }
}

/// A submitted summary job. Waiting blocks and polls the request's
/// cancellation check; dropping an unfinished ticket cancels the job.
pub struct AtomicSummaryTicket<F: FileSystem + 'static> {
    shared: Arc<PoolShared<F>>,
    job_id: Option<u64>,
    completion: Arc<JobCompletion>,
    cancellation_check: SharedCancellationCheck,
    is_resolved: bool,
}

impl<F: FileSystem + 'static> fmt::Debug for AtomicSummaryTicket<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicSummaryTicket")
            .field("job_id", &self.job_id)
            .field("is_resolved", &self.is_resolved)
            .finish_non_exhaustive()
    }
}

impl<F: FileSystem + 'static> AtomicSummaryTicket<F> {
    /// Blocks until the job finishes. A failing cancellation check cancels
    /// the job (Swift's task-cancellation handler).
    ///
    /// # Errors
    /// [`ScanError::Cancelled`] when cancelled, or the pool's shutdown error.
    pub fn wait(mut self) -> Result<AtomicDirectorySummary, ScanError> {
        loop {
            if let Some(result) = self.completion.take_ready(CANCELLATION_POLL_INTERVAL) {
                self.is_resolved = true;
                return result;
            }
            if (self.cancellation_check)().is_err()
                && let Some(job_id) = self.job_id
            {
                PoolShared::cancel_job(&self.shared, job_id, ScanError::Cancelled);
            }
        }
    }

    /// The result, if the job has finished.
    pub fn try_result(&mut self) -> Option<Result<AtomicDirectorySummary, ScanError>> {
        if self.is_resolved {
            return None;
        }
        let result = lock(&self.completion.result).take();
        self.is_resolved = result.is_some();
        result
    }

    /// Cancels the job; `wait` then returns [`ScanError::Cancelled`].
    pub fn cancel(&self) {
        if let Some(job_id) = self.job_id {
            PoolShared::cancel_job(&self.shared, job_id, ScanError::Cancelled);
        }
    }
}

impl<F: FileSystem + 'static> Drop for AtomicSummaryTicket<F> {
    fn drop(&mut self) {
        if !self.is_resolved {
            self.cancel();
        }
    }
}

impl<F: FileSystem + 'static> AtomicDirectorySummaryPool<F> {
    /// A pool of `max(1, worker_limit)` workers with the default options.
    #[must_use]
    pub fn new(fs: Arc<F>, worker_limit: usize) -> Self {
        Self::with_options(fs, worker_limit, AtomicSummaryPoolOptions::default())
    }

    #[must_use]
    pub fn with_options(fs: Arc<F>, worker_limit: usize, options: AtomicSummaryPoolOptions) -> Self {
        Self {
            shared: Arc::new(PoolShared {
                fs,
                state: Mutex::new(PoolState {
                    next_job_id: 0,
                    next_lease_id: 0,
                    jobs: BTreeMap::new(),
                    runnable_job_ids: VecDeque::new(),
                    workers: Vec::new(),
                    has_started: false,
                    accepts_jobs: true,
                    shutdown_error: None,
                    has_notified_shutdown: false,
                }),
                work_available: Condvar::new(),
                worker_limit: worker_limit.max(1),
                worker_observer: options.worker_observer,
                progress: ProgressCoordinator::new(options.progress_emission_interval, options.progress_now),
            }),
        }
    }

    /// The file system the workers read.
    #[must_use]
    pub fn file_system(&self) -> &Arc<F> {
        &self.shared.fs
    }

    #[must_use]
    pub fn worker_limit(&self) -> usize {
        self.shared.worker_limit
    }

    /// Publishes `metrics` as the new base under the summary overlay, when
    /// due or forced, and waits until the publication is delivered.
    pub fn update_progress(
        &self,
        metrics: &ScanMetrics,
        sink: &ProgressSink,
        current_path: Option<&str>,
        force: bool,
    ) {
        self.shared
            .progress
            .update_base(metrics, sink, current_path, force);
    }

    /// Publishes the current path when due.
    pub fn report_current_path(&self, current_path: &str, sink: &ProgressSink) {
        self.shared.progress.report_current_path(current_path, sink);
    }

    /// Starts the fixed worker set. Calling this more than once has no effect.
    pub fn start(&self) {
        let mut state = lock(&self.shared.state);
        if state.has_started {
            return;
        }
        state.has_started = true;
        for index in 0..self.shared.worker_limit {
            let shared = Arc::clone(&self.shared);
            let worker = std::thread::Builder::new()
                .name(format!("radix-summary-{index}"))
                .spawn(move || PoolShared::worker_loop(&shared))
                .expect("spawning a summary worker thread");
            state.workers.push(worker);
        }
    }

    /// Stops accepting jobs, drains registered jobs, and joins every worker.
    pub fn finish(&self) {
        let workers = {
            let mut state = lock(&self.shared.state);
            state.accepts_jobs = false;
            std::mem::take(&mut state.workers)
        };
        self.shared.work_available.notify_all();
        for worker in workers {
            let _ = worker.join();
        }
        self.shared.progress.flush_emissions();
        self.notify_shutdown_once();
    }

    /// Fails all registered jobs with `error`, wakes workers, and joins them.
    pub fn cancel_and_finish(&self, error: ScanError) {
        let mut actions = Vec::new();
        let workers = {
            let mut state = lock(&self.shared.state);
            state.accepts_jobs = false;
            for (id, job) in std::mem::take(&mut state.jobs) {
                job.token.invalidate();
                actions.push(CompletionAction::Failure(job.completion, duplicate_error(&error)));
                self.shared.progress.cancel(id, None);
            }
            state.runnable_job_ids.clear();
            state.shutdown_error = Some(error);
            std::mem::take(&mut state.workers)
        };
        self.shared.work_available.notify_all();
        for action in actions {
            action.resume();
        }
        for worker in workers {
            let _ = worker.join();
        }
        self.shared.progress.flush_emissions();
        self.notify_shutdown_once();
    }

    fn notify_shutdown_once(&self) {
        let should_notify = {
            let mut state = lock(&self.shared.state);
            !std::mem::replace(&mut state.has_notified_shutdown, true)
        };
        if should_notify && let Some(observer) = &self.shared.worker_observer {
            (observer.did_shutdown)();
        }
    }

    /// Summarizes a request, blocking until it is done.
    ///
    /// # Errors
    /// [`ScanError::Cancelled`] when the request's check cancels or the pool
    /// no longer accepts jobs, or the pool's shutdown error.
    pub fn summarize(
        &self,
        request: AtomicSummaryPoolRequest<F>,
    ) -> Result<AtomicDirectorySummary, ScanError> {
        self.submit(request).wait()
    }

    /// Registers a job and returns without waiting (starting the workers if
    /// needed). A failing cancellation check or a closed pool resolves the
    /// ticket immediately.
    pub fn submit(&self, request: AtomicSummaryPoolRequest<F>) -> AtomicSummaryTicket<F> {
        self.start();
        let completion = Arc::new(JobCompletion::default());
        let cancellation_check = Arc::clone(&request.cancellation_check);
        let mut ticket = AtomicSummaryTicket {
            shared: Arc::clone(&self.shared),
            job_id: None,
            completion: Arc::clone(&completion),
            cancellation_check,
            is_resolved: false,
        };
        if let Err(cancelled) = (request.cancellation_check)() {
            completion.resolve(Err(cancelled.into()));
            return ticket;
        }

        let AtomicSummaryPoolRequest {
            path,
            expected_root_identity,
            include_hidden_files,
            treat_packages_as_directories,
            progress_weight,
            progress_kind,
            represented_item_count,
            owner_node_id,
            exclusion_matcher,
            metadata_loader,
            volume_boundary_policy,
            cancellation_check,
            metrics,
            progress_sink,
            resume_state,
        } = request;
        let request = Arc::new(JobRequest {
            path,
            expected_root_identity,
            include_hidden_files,
            treat_packages_as_directories,
            owner_node_id,
            exclusion_matcher,
            metadata_loader,
            volume_boundary_policy,
            cancellation_check,
        });
        let (accumulator, initial_items, initial_visited_items) = match resume_state {
            Some(resume) => (
                AtomicSummaryAccumulator::new(Some(resume.partial)),
                resume.work_items,
                resume.visited_item_count,
            ),
            None => (
                initial_accumulator(self.shared.fs.as_ref(), &request.path),
                vec![request.root_work_item()],
                0,
            ),
        };
        let path = request.path.clone();

        let mut completed = None;
        let rejection = {
            let mut state = lock(&self.shared.state);
            if let Some(error) = &state.shutdown_error {
                Some(duplicate_error(error))
            } else if !state.accepts_jobs {
                Some(ScanError::Cancelled)
            } else {
                let id = state.next_job_id;
                state.next_job_id += 1;
                ticket.job_id = Some(id);
                let job = Job {
                    request: Arc::clone(&request),
                    completion: Arc::clone(&completion),
                    generation: 0,
                    token: Arc::new(GenerationToken::default()),
                    accumulator,
                    pending_items: initial_items,
                    active_lease_count: 0,
                    forces_foundation_traversal: false,
                    is_runnable: false,
                };
                self.shared.progress.register(
                    id,
                    job.generation,
                    progress_weight,
                    progress_kind,
                    represented_item_count,
                    initial_visited_items,
                    i64::try_from(job.pending_items.len()).unwrap_or(i64::MAX),
                    &metrics,
                    &progress_sink,
                );
                state.jobs.insert(id, job);
                make_runnable(&mut state, id);
                completed = complete_job_if_needed(&mut state, id).map(|action| (id, action));
                None
            }
        };
        self.shared.work_available.notify_all();

        if let Some(error) = rejection {
            completion.resolve(Err(error));
        } else if let Some((id, action)) = completed {
            self.shared.progress.finish(id, &path);
            action.resume();
        }
        ticket
    }
}

fn make_runnable<F: FileSystem>(state: &mut PoolState<F>, job_id: u64) {
    let Some(job) = state.jobs.get_mut(&job_id) else {
        return;
    };
    if job.pending_items.is_empty() || job.is_runnable {
        return;
    }
    job.is_runnable = true;
    state.runnable_job_ids.push_back(job_id);
}

fn decrement_active<F: FileSystem>(job: &mut Job<F>, generation: u64) {
    if generation == job.generation {
        job.active_lease_count -= 1;
    }
}

fn complete_job_if_needed<F: FileSystem>(state: &mut PoolState<F>, job_id: u64) -> Option<CompletionAction> {
    let job = state.jobs.get(&job_id)?;
    if !job.pending_items.is_empty() || job.active_lease_count != 0 {
        return None;
    }
    let job = state.jobs.remove(&job_id)?;
    state.runnable_job_ids.retain(|id| *id != job_id);
    Some(CompletionAction::Success(
        job.completion,
        Box::new(job.accumulator),
    ))
}

impl<F: FileSystem + 'static> PoolShared<F> {
    fn workers_should_stop(state: &PoolState<F>) -> bool {
        state.shutdown_error.is_some() || (!state.accepts_jobs && state.jobs.is_empty())
    }

    fn next_lease(&self, state: &mut PoolState<F>) -> Option<Lease<F>> {
        while let Some(job_id) = state.runnable_job_ids.pop_front() {
            let lease_id = state.next_lease_id;
            let Some(job) = state.jobs.get_mut(&job_id) else {
                continue;
            };
            job.is_runnable = false;
            let Some(item) = job.pending_items.pop() else {
                continue;
            };
            job.active_lease_count += 1;
            let lease = Lease {
                job_id,
                generation: job.generation,
                lease_id,
                token: Arc::clone(&job.token),
                item,
                request: Arc::clone(&job.request),
                forces_foundation_traversal: job.forces_foundation_traversal,
            };
            state.next_lease_id += 1;
            make_runnable(state, job_id);
            self.progress.work_started(job_id, lease.generation, lease_id);
            return Some(lease);
        }
        None
    }

    fn take_work(&self) -> Option<Lease<F>> {
        let mut state = lock(&self.state);
        loop {
            if let Some(lease) = self.next_lease(&mut state) {
                return Some(lease);
            }
            if Self::workers_should_stop(&state) {
                return None;
            }
            state = self
                .work_available
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn worker_loop(shared: &Arc<Self>) {
        while let Some(lease) = shared.take_work() {
            let Lease {
                job_id,
                generation,
                lease_id,
                token,
                item,
                request,
                forces_foundation_traversal,
            } = lease;
            let owner = item.owner_node_id.clone();
            let item_path = item.path.clone();
            if let Some(observer) = &shared.worker_observer {
                (observer.did_start)(&owner, &item_path);
            }
            let inner = &*request;
            let result = {
                let progress = &shared.progress;
                let mut reporter = AtomicSummaryProgressReporter::new(|delta, current_path: &str| {
                    progress.record_visited(job_id, generation, lease_id, delta, current_path);
                });
                let request_check = &inner.cancellation_check;
                let lease_token = &token;
                let mut check = || {
                    request_check()?;
                    lease_token.check()
                };
                let traversal = SummaryTraversal {
                    fs: &shared.fs,
                    include_hidden_files: inner.include_hidden_files,
                    exclusion_matcher: &inner.exclusion_matcher,
                    metadata_loader: &inner.metadata_loader,
                };
                process_pooled_work_item(
                    &traversal,
                    item,
                    &mut check,
                    &mut reporter,
                    forces_foundation_traversal,
                )
            };
            if let Some(observer) = &shared.worker_observer {
                (observer.did_finish)(&owner, &item_path);
            }
            let lease = LeaseKey {
                job_id,
                generation,
                lease_id,
                path: item_path,
            };
            match result {
                Ok(result) => Self::complete(shared, &lease, result),
                Err(AtomicSummaryWorkError::RootFallbackRequired) => {
                    Self::restart_using_foundation(shared, &lease)
                }
                Err(AtomicSummaryWorkError::Cancelled) if token.is_invalidated() => {
                    Self::discard(shared, &lease)
                }
                Err(AtomicSummaryWorkError::Cancelled) => Self::fail(shared, &lease, ScanError::Cancelled),
            }
        }
    }

    fn complete(shared: &Arc<Self>, lease: &LeaseKey, result: crate::summary::AtomicSummaryWorkResult<F>) {
        let discovered = i64::try_from(result.pending_items.len()).unwrap_or(i64::MAX);
        let action = {
            let mut state = lock(&shared.state);
            let mut action = None;
            if let Some(job) = state.jobs.get_mut(&lease.job_id) {
                decrement_active(job, lease.generation);
                if job.generation == lease.generation {
                    job.accumulator.merge(result.partial);
                    job.pending_items.extend(result.pending_items);
                    make_runnable(&mut state, lease.job_id);
                    action = complete_job_if_needed(&mut state, lease.job_id);
                }
            }
            action
        };
        shared.work_available.notify_all();
        shared.progress.work_finished(
            lease.job_id,
            lease.generation,
            lease.lease_id,
            discovered,
            &lease.path,
        );
        if let Some(action) = action {
            shared.progress.finish(lease.job_id, &lease.path);
            action.resume();
        }
    }

    fn restart_using_foundation(shared: &Arc<Self>, lease: &LeaseKey) {
        let (restart, dropped_items) = {
            let mut state = lock(&shared.state);
            let mut restart = None;
            let mut dropped_items = Vec::new();
            if let Some(job) = state.jobs.get_mut(&lease.job_id) {
                decrement_active(job, lease.generation);
                if job.generation == lease.generation {
                    job.token.invalidate();
                    job.generation += 1;
                    job.active_lease_count = 0;
                    job.token = Arc::new(GenerationToken::default());
                    // Dropping the probe's work items closes their cursors.
                    dropped_items = std::mem::take(&mut job.pending_items);
                    restart = Some((Arc::clone(&job.request), job.generation));
                }
            }
            (restart, dropped_items)
        };
        drop(dropped_items);

        let Some((request, restart_generation)) = restart else {
            shared.work_available.notify_all();
            return;
        };
        let inner = &*request;
        let accumulator = initial_accumulator(shared.fs.as_ref(), &inner.path);
        // Advance progress bookkeeping before the restarted item can be leased.
        // Otherwise `work_started` can race against the previous generation and
        // reject the new lease's first visits.
        shared
            .progress
            .restart(lease.job_id, restart_generation, 1, &inner.path);
        {
            let mut state = lock(&shared.state);
            if let Some(job) = state
                .jobs
                .get_mut(&lease.job_id)
                .filter(|job| job.generation == restart_generation)
            {
                job.accumulator = accumulator;
                job.forces_foundation_traversal = true;
                job.pending_items.push(inner.root_work_item());
                make_runnable(&mut state, lease.job_id);
            }
        }
        shared.work_available.notify_all();
    }

    fn discard(shared: &Arc<Self>, lease: &LeaseKey) {
        {
            let mut state = lock(&shared.state);
            if let Some(job) = state.jobs.get_mut(&lease.job_id) {
                decrement_active(job, lease.generation);
            }
        }
        shared.work_available.notify_all();
    }

    fn fail(shared: &Arc<Self>, lease: &LeaseKey, error: ScanError) {
        let action = {
            let mut state = lock(&shared.state);
            let mut action = None;
            if let Some(job) = state.jobs.get_mut(&lease.job_id) {
                decrement_active(job, lease.generation);
                if job.generation == lease.generation {
                    job.token.invalidate();
                    if let Some(job) = state.jobs.remove(&lease.job_id) {
                        state.runnable_job_ids.retain(|id| *id != lease.job_id);
                        action = Some(CompletionAction::Failure(job.completion, error));
                    }
                }
            }
            action
        };
        shared.work_available.notify_all();
        if let Some(action) = action {
            shared.progress.cancel(lease.job_id, Some(&lease.path));
            action.resume();
        }
    }

    fn cancel_job(shared: &Arc<Self>, job_id: u64, error: ScanError) {
        let action = {
            let mut state = lock(&shared.state);
            let job = state.jobs.remove(&job_id);
            job.map(|job| {
                job.token.invalidate();
                state.runnable_job_ids.retain(|id| *id != job_id);
                CompletionAction::Failure(job.completion, error)
            })
        };
        shared.work_available.notify_all();
        shared.progress.cancel(job_id, None);
        if let Some(action) = action {
            action.resume();
        }
    }
}

/// What the pool needs to settle a lease after its item was consumed.
#[derive(Debug)]
struct LeaseKey {
    job_id: u64,
    generation: u64,
    lease_id: u64,
    path: String,
}
