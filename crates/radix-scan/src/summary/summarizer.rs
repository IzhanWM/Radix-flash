//! The engine-facing summarizer (Swift `AtomicDirectorySummarizer.swift`).

use std::fmt;
use std::sync::Arc;

use radix_core::exclusion::ScanExclusionMatcher;
use radix_core::progress::ScanMetrics;
use radix_core::record::FileIdentity;
use radix_fs::FileSystem;

use crate::diagnostics::ScanDiagnostics;
use crate::entry::{AtomicDirectoryProbeListing, DirectoryEntry};
use crate::metadata::{NodeMetadata, ScanMetadataLoader};
use crate::policy::ScanVolumeBoundaryPolicy;
use crate::summary::models::{
    AtomicDirectoryProbeResumeState, AtomicDirectorySummary, AtomicDirectorySummaryDecision,
    AtomicDirectorySummaryPartial, AtomicSummaryWorkItem, ScanAutoSummaryProfileEvent,
};
use crate::summary::pool::{AtomicDirectorySummaryPool, AtomicSummaryPoolRequest, AtomicSummaryProgressKind};
use crate::summary::probe::{
    AtomicProbeRequest, immediate_children_suggest_atomic_directory, should_run_descendant_atomic_probe,
};
use crate::summary::{ProgressSink, SharedCancellationCheck, SummaryProgressContext};
use crate::{CancellationCheck, ScanError};

/// Receives auto-summary profiling events.
pub type ProfileReporter = Arc<dyn Fn(ScanAutoSummaryProfileEvent) + Send + Sync>;

/// Which gate admitted a candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AtomicSummaryGate {
    ImmediateChildren,
    DescendantProbe,
}

/// Swift `AtomicDirectorySummarizer`: decides whether directories are
/// summarized and submits summaries to the scan's pool. Cheap to clone.
pub struct AtomicDirectorySummarizer<F: FileSystem + 'static> {
    metadata_loader: ScanMetadataLoader,
    diagnostics: Option<Arc<ScanDiagnostics>>,
    summary_pool: Arc<AtomicDirectorySummaryPool<F>>,
    volume_boundary_policy: Arc<ScanVolumeBoundaryPolicy>,
    profile_reporter: Option<ProfileReporter>,
}

impl<F: FileSystem + 'static> Clone for AtomicDirectorySummarizer<F> {
    fn clone(&self) -> Self {
        Self {
            metadata_loader: self.metadata_loader.clone(),
            diagnostics: self.diagnostics.clone(),
            summary_pool: Arc::clone(&self.summary_pool),
            volume_boundary_policy: Arc::clone(&self.volume_boundary_policy),
            profile_reporter: self.profile_reporter.clone(),
        }
    }
}

impl<F: FileSystem + 'static> fmt::Debug for AtomicDirectorySummarizer<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicDirectorySummarizer")
            .field("metadata_loader", &self.metadata_loader)
            .field("summary_pool", &self.summary_pool)
            .field("volume_boundary_policy", &self.volume_boundary_policy)
            .field("has_profile_reporter", &self.profile_reporter.is_some())
            .finish_non_exhaustive()
    }
}

/// The inputs of [`AtomicDirectorySummarizer::summary_decision_if_needed`].
#[derive(Clone)]
pub struct AtomicSummaryDecisionRequest<'a> {
    pub path: &'a str,
    pub child_entries: &'a [DirectoryEntry],
    pub metadata: &'a NodeMetadata,
    pub expected_root_identity: Option<FileIdentity>,
    pub include_hidden_files: bool,
    pub treat_packages_as_directories: bool,
    pub is_node_dependency_layout: bool,
    pub min_file_count: i64,
    pub max_average_file_size: i64,
    pub progress_weight: f64,
    pub exclusion_matcher: &'a Arc<ScanExclusionMatcher>,
    pub cancellation_check: &'a SharedCancellationCheck,
}

impl fmt::Debug for AtomicSummaryDecisionRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicSummaryDecisionRequest")
            .field("path", &self.path)
            .field("child_entries", &self.child_entries.len())
            .field("is_node_dependency_layout", &self.is_node_dependency_layout)
            .field("min_file_count", &self.min_file_count)
            .field("max_average_file_size", &self.max_average_file_size)
            .finish_non_exhaustive()
    }
}

/// The inputs of [`AtomicDirectorySummarizer::summarize`], with Swift's
/// defaults from [`Self::new`].
pub struct SummarizeRequest<F: FileSystem> {
    pub path: String,
    pub include_hidden_files: bool,
    pub treat_packages_as_directories: bool,
    pub progress_weight: f64,
    pub progress_kind: AtomicSummaryProgressKind,
    pub represented_item_count: i64,
    pub owner_node_id: String,
    pub expected_root_identity: Option<FileIdentity>,
    pub exclusion_matcher: Arc<ScanExclusionMatcher>,
    pub cancellation_check: SharedCancellationCheck,
    pub metrics: ScanMetrics,
    pub progress_sink: ProgressSink,
    pub resume_state: Option<AtomicDirectoryProbeResumeState<F>>,
}

impl<F: FileSystem> SummarizeRequest<F> {
    /// Hidden files included, weight 0, an auto-summary, no identity, no
    /// cancellation, no resume state.
    #[must_use]
    pub fn new(
        path: impl Into<String>,
        owner_node_id: impl Into<String>,
        treat_packages_as_directories: bool,
        exclusion_matcher: Arc<ScanExclusionMatcher>,
        progress_sink: ProgressSink,
    ) -> Self {
        Self {
            path: path.into(),
            include_hidden_files: true,
            treat_packages_as_directories,
            progress_weight: 0.0,
            progress_kind: AtomicSummaryProgressKind::AutoSummary,
            represented_item_count: 0,
            owner_node_id: owner_node_id.into(),
            expected_root_identity: None,
            exclusion_matcher,
            cancellation_check: crate::summary::never_cancelled(),
            metrics: ScanMetrics::default(),
            progress_sink,
            resume_state: None,
        }
    }
}

impl<F: FileSystem> fmt::Debug for SummarizeRequest<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SummarizeRequest")
            .field("path", &self.path)
            .field("progress_kind", &self.progress_kind)
            .field("owner_node_id", &self.owner_node_id)
            .field("resume_state", &self.resume_state)
            .finish_non_exhaustive()
    }
}

impl<F: FileSystem + 'static> AtomicDirectorySummarizer<F> {
    /// A summarizer over `summary_pool`'s file system, with unrestricted
    /// volume boundaries.
    #[must_use]
    pub fn new(
        metadata_loader: ScanMetadataLoader,
        summary_pool: Arc<AtomicDirectorySummaryPool<F>>,
    ) -> Self {
        Self {
            metadata_loader,
            diagnostics: None,
            summary_pool,
            volume_boundary_policy: Arc::new(ScanVolumeBoundaryPolicy::unrestricted()),
            profile_reporter: None,
        }
    }

    #[must_use]
    pub fn with_diagnostics(mut self, diagnostics: Option<Arc<ScanDiagnostics>>) -> Self {
        self.diagnostics = diagnostics;
        self
    }

    #[must_use]
    pub fn with_volume_boundary_policy(mut self, policy: Arc<ScanVolumeBoundaryPolicy>) -> Self {
        self.volume_boundary_policy = policy;
        self
    }

    #[must_use]
    pub fn with_profile_reporter(mut self, reporter: Option<ProfileReporter>) -> Self {
        self.profile_reporter = reporter;
        self
    }

    #[must_use]
    pub fn metadata_loader(&self) -> &ScanMetadataLoader {
        &self.metadata_loader
    }

    #[must_use]
    pub fn diagnostics(&self) -> Option<&ScanDiagnostics> {
        self.diagnostics.as_deref()
    }

    #[must_use]
    pub fn summary_pool(&self) -> &Arc<AtomicDirectorySummaryPool<F>> {
        &self.summary_pool
    }

    #[must_use]
    pub fn file_system(&self) -> &Arc<F> {
        self.summary_pool.file_system()
    }

    #[must_use]
    pub fn volume_boundary_policy(&self) -> &Arc<ScanVolumeBoundaryPolicy> {
        &self.volume_boundary_policy
    }

    /// The profiling hook, for the engine's reused-listing event.
    #[must_use]
    pub fn profile_reporter(&self) -> Option<&ProfileReporter> {
        self.profile_reporter.as_ref()
    }

    fn report(&self, event: ScanAutoSummaryProfileEvent) {
        if let Some(reporter) = &self.profile_reporter {
            reporter(event);
        }
    }

    /// Swift `isAtomicSummaryCandidate`: whether a gate admits the directory.
    ///
    /// # Errors
    /// [`radix_core::Cancelled`] when `check` cancels.
    pub fn is_atomic_summary_candidate(
        &self,
        child_entries: &[DirectoryEntry],
        is_node_dependency_layout: bool,
        min_file_count: i64,
        max_average_file_size: i64,
        allows_descendant_probe: bool,
        check: &mut CancellationCheck<'_>,
    ) -> Result<bool, radix_core::Cancelled> {
        Ok(Self::atomic_summary_gate(
            child_entries,
            is_node_dependency_layout,
            min_file_count,
            max_average_file_size,
            allows_descendant_probe,
            check,
        )?
        .is_some())
    }

    fn atomic_summary_gate(
        child_entries: &[DirectoryEntry],
        is_node_dependency_layout: bool,
        min_file_count: i64,
        max_average_file_size: i64,
        allows_descendant_probe: bool,
        check: &mut CancellationCheck<'_>,
    ) -> Result<Option<AtomicSummaryGate>, radix_core::Cancelled> {
        if child_entries.is_empty() {
            return Ok(None);
        }
        if i64::try_from(child_entries.len()).unwrap_or(i64::MAX) >= min_file_count
            && immediate_children_suggest_atomic_directory(child_entries, max_average_file_size, check)?
        {
            return Ok(Some(AtomicSummaryGate::ImmediateChildren));
        }
        if !allows_descendant_probe
            || !should_run_descendant_atomic_probe(child_entries, min_file_count, is_node_dependency_layout)
        {
            return Ok(None);
        }
        Ok(Some(AtomicSummaryGate::DescendantProbe))
    }

    /// Swift `summaryDecisionIfNeeded`: gates the directory, probes it when
    /// needed, and summarizes it when accepted. Blocks until the summary is
    /// done.
    ///
    /// # Errors
    /// [`ScanError::Cancelled`] on cancellation, or the pool's shutdown error.
    pub fn summary_decision_if_needed(
        &self,
        request: &AtomicSummaryDecisionRequest<'_>,
        progress: &mut SummaryProgressContext<'_>,
    ) -> Result<AtomicDirectorySummaryDecision, ScanError> {
        let shared_check = request.cancellation_check;
        let mut check = || shared_check();
        check()?;
        let Some(gate) = Self::atomic_summary_gate(
            request.child_entries,
            request.is_node_dependency_layout,
            request.min_file_count,
            request.max_average_file_size,
            true,
            &mut check,
        )?
        else {
            return Ok(AtomicDirectorySummaryDecision::not_summarized());
        };

        let resume_state = match gate {
            AtomicSummaryGate::ImmediateChildren => {
                let direct_directory_count = request
                    .child_entries
                    .iter()
                    .filter(|entry| {
                        entry
                            .metadata
                            .as_ref()
                            .is_some_and(|metadata| metadata.is_directory)
                    })
                    .count();
                if direct_directory_count <= (request.child_entries.len() / 10).max(8) {
                    let mut partial = AtomicDirectorySummaryPartial::default();
                    partial.update_accessibility(request.metadata.is_readable);
                    let item = AtomicSummaryWorkItem::new(
                        request.path,
                        request.treat_packages_as_directories,
                        request.path,
                    )
                    .with_expected_identity(request.expected_root_identity.clone())
                    .with_volume_boundary_policy(Arc::clone(&self.volume_boundary_policy))
                    .with_buffered_entries(request.child_entries.to_vec())
                    .reloading_missing_buffered_metadata();
                    Some(AtomicDirectoryProbeResumeState::new(partial, vec![item], 0))
                } else {
                    None
                }
            }
            AtomicSummaryGate::DescendantProbe => {
                let probe_request = AtomicProbeRequest {
                    path: request.path,
                    root_entries: request.child_entries,
                    root_metadata: request.metadata,
                    include_hidden_files: request.include_hidden_files,
                    treat_packages_as_directories: request.treat_packages_as_directories,
                    is_node_dependency_layout: request.is_node_dependency_layout,
                    min_file_count: request.min_file_count,
                    max_average_file_size: request.max_average_file_size,
                    exclusion_matcher: request.exclusion_matcher,
                    replay_entry_limit: AtomicDirectoryProbeListing::RETAINED_ENTRY_LIMIT,
                };
                let outcome = self.descendant_atomic_probe_profile(&probe_request, &mut check, progress)?;
                let is_accepted = outcome
                    .profile
                    .suggests_atomic_directory(request.min_file_count, request.max_average_file_size);
                self.report(ScanAutoSummaryProfileEvent::ProbeCompleted {
                    visited_item_count: outcome.visited_item_count,
                    was_accepted: is_accepted,
                });
                if !is_accepted {
                    return Ok(AtomicDirectorySummaryDecision {
                        summary: None,
                        reusable_directory_listings: outcome.reusable_directory_listings,
                        descendant_probe_fully_exhausted: outcome.fully_exhausted,
                    });
                }
                outcome.resume_state
            }
        };

        let summary = self.summarize(SummarizeRequest {
            path: request.path.to_owned(),
            include_hidden_files: request.include_hidden_files,
            treat_packages_as_directories: request.treat_packages_as_directories,
            progress_weight: request.progress_weight,
            progress_kind: AtomicSummaryProgressKind::AutoSummary,
            represented_item_count: i64::try_from(request.child_entries.len()).unwrap_or(i64::MAX),
            owner_node_id: request.path.to_owned(),
            expected_root_identity: request.expected_root_identity.clone(),
            exclusion_matcher: Arc::clone(request.exclusion_matcher),
            cancellation_check: Arc::clone(request.cancellation_check),
            metrics: progress.metrics.clone(),
            progress_sink: Arc::clone(progress.sink),
            resume_state,
        })?;
        self.report(ScanAutoSummaryProfileEvent::DirectorySummarized {
            descendant_file_count: summary.descendant_file_count,
        });
        Ok(AtomicDirectorySummaryDecision {
            summary: Some(summary),
            reusable_directory_listings: std::collections::HashMap::new(),
            descendant_probe_fully_exhausted: false,
        })
    }

    /// Swift `summarize(at:...)`: summarizes a package or accepted directory
    /// through the pool, blocking until it is done.
    ///
    /// # Errors
    /// [`ScanError::Cancelled`] on cancellation, or the pool's shutdown error.
    pub fn summarize(&self, request: SummarizeRequest<F>) -> Result<AtomicDirectorySummary, ScanError> {
        (request.cancellation_check)()?;
        let start = self.diagnostics.as_ref().map(|diagnostics| diagnostics.start());
        let path = request.path.clone();
        let summary = self.summary_pool.summarize(self.pool_request(request))?;
        if let (Some(diagnostics), Some(start)) = (&self.diagnostics, start) {
            diagnostics.record(
                "atomic.summary.pool",
                &path,
                start,
                usize::try_from(summary.descendant_file_count).ok(),
                None,
            );
        }
        Ok(summary)
    }

    /// The pool request for `request`, with this summarizer's loader and
    /// volume boundary policy; for callers that submit without blocking.
    #[must_use]
    pub fn pool_request(&self, request: SummarizeRequest<F>) -> AtomicSummaryPoolRequest<F> {
        AtomicSummaryPoolRequest {
            path: request.path,
            expected_root_identity: request.expected_root_identity,
            include_hidden_files: request.include_hidden_files,
            treat_packages_as_directories: request.treat_packages_as_directories,
            progress_weight: request.progress_weight,
            progress_kind: request.progress_kind,
            represented_item_count: request.represented_item_count,
            owner_node_id: request.owner_node_id,
            exclusion_matcher: request.exclusion_matcher,
            metadata_loader: self.metadata_loader.clone(),
            volume_boundary_policy: Arc::clone(&self.volume_boundary_policy),
            cancellation_check: request.cancellation_check,
            metrics: request.metrics,
            progress_sink: request.progress_sink,
            resume_state: request.resume_state,
        }
    }
}
