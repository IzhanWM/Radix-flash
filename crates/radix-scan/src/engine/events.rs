//! What a scan reports while it runs (Swift `ScanProgressEvent`,
//! `ScanExecutionMode`, `IncrementalRescanFallbackReason`) and how it treats
//! directories a previous snapshot expanded (Swift
//! `ScanDirectoryMaterialization`).

use radix_core::progress::ScanMetrics;
use radix_core::record::ScanWarning;
use radix_core::snapshot::ScanSnapshot;

/// Why an incremental rescan fell back to a full scan (Swift
/// `IncrementalRescanFallbackReason`). The engine never produces these;
/// they travel in [`ScanExecutionMode::FullFallback`] for the incremental
/// service built on top of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum IncrementalRescanFallbackReason {
    IncompleteBaseline,
    ReadOnlyBaseline,
    VolumeTarget,
    ChangedTarget,
    ChangedScanOptions,
    CheckpointUnavailable,
    TargetIdentityUnavailable,
    TargetIdentityChanged,
    EventHistoryUnavailable,
    UserDroppedEvents,
    KernelDroppedEvents,
    EventIdsWrapped,
    WatchedRootChanged,
    NestedVolumeChanged,
    CloneTopologyChanged,
    ChangedScanRoot,
    EventOutsideTarget,
    NoMaterializedAncestor,
    AutoSummarizedBoundary,
    IncrementalWorkTooBroad,
    SharedAllocationTopologyChanged,
    DirectoryRelistFailed,
    ChangedSubtreeUnavailable,
    SubtreeRescanFailed,
    SubtreeResultUnavailable,
    TreeUpdateFailed,
}

/// The work backing the active scan (Swift `ScanExecutionMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScanExecutionMode {
    Full,
    PreparingIncremental,
    Incremental,
    IncrementalNoChanges,
    FullFallback(IncrementalRescanFallbackReason),
}

/// One event of a scan (Swift `ScanProgressEvent`).
///
/// [`super::ScanEngine::scan`] reports `Progress` and `Warning` through its
/// callback and returns the snapshot; [`super::ScanStream`] yields all
/// four, ending with `Finished`. The engine itself never emits
/// `ExecutionMode`; services that wrap it (incremental rescans) do.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum ScanProgressEvent {
    ExecutionMode(ScanExecutionMode),
    Progress(ScanMetrics),
    Warning(ScanWarning),
    Finished(Box<ScanSnapshot>),
}

/// Which directories a scan materializes (Swift
/// `ScanDirectoryMaterialization`).
#[derive(Clone, Debug, Default)]
pub enum ScanDirectoryMaterialization {
    /// Auto-summaries apply normally.
    #[default]
    Automatic,
    /// Every traversed directory is recorded as expanded in the snapshot.
    ExpandFully,
    /// Directories `baseline` expanded are never auto-summarized, and its
    /// expansions carry over to the new snapshot.
    Preserving(Box<ScanSnapshot>),
}

impl ScanDirectoryMaterialization {
    /// Swift `init(preserving:)`: `Preserving` only when the baseline has
    /// expansions.
    #[must_use]
    pub fn preserving(baseline: Option<&ScanSnapshot>) -> Self {
        match baseline {
            Some(baseline) if !baseline.expanded_directories.is_empty() => {
                Self::Preserving(Box::new(baseline.clone()))
            }
            _ => Self::Automatic,
        }
    }
}
