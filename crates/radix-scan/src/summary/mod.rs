//! Atomic directory summaries: the auto-summary probe, the package and
//! auto-summary summarizer, and the scan-scoped worker pool (Swift
//! `AtomicDirectorySummaryModels.swift`, `AtomicDirectorySummaryProbe.swift`,
//! `AtomicDirectorySummarizer.swift`, `AtomicDirectoryParallelSummary.swift`
//! and `AtomicDirectorySummaryPool.swift`).
//!
//! # Design
//!
//! A summary replaces a subtree with one node carrying its totals. Packages
//! are always summarized; ordinary directories are summarized when a cheap
//! *gate* and, if needed, a bounded depth-first *probe* say they are a dense
//! cache of small files ([`AtomicDirectorySummarizer::summary_decision_if_needed`]).
//! An accepted probe hands its open directory frames to the pool as a
//! [`AtomicDirectoryProbeResumeState`], so nothing it read is read twice; a
//! rejected one returns the listings it completed so ordinary traversal can
//! reuse them.
//!
//! - [`models`] — the summary, partial, work-item, resume-state, outcome and
//!   profile types.
//! - [`listing`] — [`SummaryCursor`], the Rust form of Swift's
//!   `BulkDirectoryEnumerator.Cursor` over [`radix_fs::Directory`], and the
//!   path-based "Foundation" listing used by fallbacks.
//! - [`probe`] — thresholds, the gate predicates and the probe walk.
//! - [`parallel`] — processing of one pooled work item (one directory) and the
//!   per-job accumulator.
//! - [`pool`] — [`AtomicDirectorySummaryPool`] and its progress coordinator.
//! - [`summarizer`] — [`AtomicDirectorySummarizer`], the engine-facing API.
//!
//! # Threading
//!
//! Swift runs the pool on `workerLimit` Swift tasks, parks idle workers on
//! checked continuations, and resumes `summarize` callers through checked
//! continuations. Here the pool owns `worker_limit` `std::thread` workers
//! that wait on one [`std::sync::Condvar`]; all scheduler state (jobs,
//! round-robin runnable queue, generations) lives behind one
//! [`std::sync::Mutex`], exactly the state Swift guards with its
//! `NSCondition`. A submitted job is an [`AtomicSummaryTicket`]: waiting on
//! it blocks the caller and polls the request's cancellation check, the
//! counterpart of Swift's task-cancellation handler.
//!
//! Progress goes to a [`ProgressSink`] (Swift's `AsyncThrowingStream`
//! continuation). As in Swift, publications are computed under the
//! coordinator lock but delivered on a serial emitter (here a dedicated
//! thread fed by a channel), so a sink never runs under a pool lock and
//! publication order is preserved. `update_progress` and
//! `report_current_path` flush the emitter before returning when they
//! published, like Swift's `flushEmissions()`.
//!
//! # File-system fallbacks
//!
//! Swift's bulk enumerator throws `StreamError.unavailable` when
//! `getattrlistbulk` cannot describe a directory; the summarizer then
//! re-lists through Foundation. The Rust backends surface the same event as
//! an [`std::io::ErrorKind::Unsupported`] batch error, after which the
//! directory relists from the start. The summary code maps that error to
//! Swift's `unavailable` at every site (probe fallback, per-item Foundation
//! retry, root restart), and the "Foundation" paths ([`listing::foundation_directory_contents`])
//! read the directory by path, discard the batches read before an
//! `Unsupported` error, and keep reading.

pub mod listing;
pub mod models;
pub mod parallel;
pub mod pool;
pub mod probe;
pub mod summarizer;

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use radix_core::Cancelled;
use radix_core::progress::ScanMetrics;

pub use listing::{CursorBatch, ListingError, SummaryCursor};
pub use models::{
    AtomicDirectoryProbeOutcome, AtomicDirectoryProbeProfile, AtomicDirectoryProbeResumeState,
    AtomicDirectorySummary, AtomicDirectorySummaryDecision, AtomicDirectorySummaryPartial,
    AtomicSummaryWorkItem, AtomicSummaryWorkResult, ScanAutoSummaryProfileEvent,
};
pub use parallel::{
    AtomicSummaryAccumulator, AtomicSummaryProgressReporter, AtomicSummaryWorkError, SummaryTraversal,
};
pub use pool::{
    AtomicDirectorySummaryPool, AtomicSummaryPoolOptions, AtomicSummaryPoolRequest,
    AtomicSummaryProgressKind, AtomicSummaryTicket, AtomicSummaryWorkerObserver,
};
pub use summarizer::{AtomicDirectorySummarizer, AtomicSummaryDecisionRequest, SummarizeRequest};

/// Receives progress publications (Swift's
/// `AsyncThrowingStream<ScanProgressEvent, Error>.Continuation` yielding
/// `.progress`). Called on the pool's emitter thread, never under a pool lock.
pub type ProgressSink = Arc<dyn Fn(&ScanMetrics) + Send + Sync>;

/// A sink that drops every publication.
#[must_use]
pub fn discarding_progress_sink() -> ProgressSink {
    Arc::new(|_| {})
}

/// A cancellation check shared by the pool's workers and the waiting caller
/// (Swift `@Sendable () throws -> Void`).
pub type SharedCancellationCheck = Arc<dyn Fn() -> Result<(), Cancelled> + Send + Sync>;

/// A shared check that never cancels.
#[must_use]
pub fn never_cancelled() -> SharedCancellationCheck {
    Arc::new(|| Ok(()))
}

/// The probe heartbeat's minimum interval (Swift's `0.15` seconds).
pub const PROGRESS_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(150);

/// Swift `ScanEmissionState`: when the engine (or a probe) last published.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanEmissionState {
    /// `None` is Swift's `Date.distantPast`.
    pub last_progress_emission: Option<Instant>,
}

impl ScanEmissionState {
    /// Whether `interval` has passed since the last emission at `now`.
    #[must_use]
    pub fn is_due(&self, now: Instant, interval: Duration) -> bool {
        self.last_progress_emission
            .is_none_or(|last| now.saturating_duration_since(last) >= interval)
    }
}

/// The progress state a probe updates: the caller's metrics, its emission
/// throttle, and where publications go.
pub struct SummaryProgressContext<'a> {
    pub metrics: &'a mut ScanMetrics,
    pub emission_state: &'a mut ScanEmissionState,
    pub sink: &'a ProgressSink,
}

impl fmt::Debug for SummaryProgressContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SummaryProgressContext")
            .field("metrics", &self.metrics)
            .field("emission_state", &self.emission_state)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use radix_fs::posix::PosixFileSystem;

    #[test]
    fn pool_types_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        fn assert_send<T: Send>() {}
        assert_send_sync::<AtomicDirectorySummaryPool<PosixFileSystem>>();
        assert_send_sync::<AtomicDirectorySummarizer<PosixFileSystem>>();
        assert_send::<AtomicSummaryTicket<PosixFileSystem>>();
        assert_send::<AtomicSummaryPoolRequest<PosixFileSystem>>();
        assert_send::<AtomicDirectoryProbeOutcome<PosixFileSystem>>();
    }

    #[test]
    fn emission_state_is_due_after_interval() {
        let now = Instant::now();
        let mut state = ScanEmissionState::default();
        assert!(state.is_due(now, PROGRESS_HEARTBEAT_INTERVAL));
        state.last_progress_emission = Some(now);
        assert!(!state.is_due(now + Duration::from_millis(149), PROGRESS_HEARTBEAT_INTERVAL));
        assert!(state.is_due(now + PROGRESS_HEARTBEAT_INTERVAL, PROGRESS_HEARTBEAT_INTERVAL));
    }
}
