//! The JSON messages, named as the Swift types name them.

use radix_core::progress::ScanMetrics;
use radix_core::record::ScanWarning;
use radix_core::snapshot::{ScanOptions, ScanSnapshot, ScanTarget, ScanTargetKind};
use radix_core::volume::VolumeCapacitySnapshot;
use serde::{Deserialize, Serialize};

/// A scan to run.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    pub target: Target,
    /// The scan whose rules apply; differs from `target` when one folder of
    /// a scan is read again.
    pub scan_target: Target,
    pub options: Options,
}

/// Swift `ScanTarget`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub id: String,
    pub path: String,
    pub display_name: String,
    pub is_volume: bool,
}

/// Swift `ScanOptions`, as its `Codable` conformance writes it.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Options {
    pub include_hidden_files: bool,
    pub treat_packages_as_directories: bool,
    pub auto_summarize_directories: bool,
    pub exclusion_patterns: Vec<String>,
    pub exclusion_root_path: Option<String>,
    pub auto_summarize_min_file_count: Option<i64>,
    pub auto_summarize_max_average_file_size: Option<i64>,
    pub auto_summarize_min_depth_for_summarization: Option<i64>,
    pub atomic_summary_worker_limit: Option<i64>,
    pub directory_classification_worker_limit: Option<i64>,
    pub directory_traversal_worker_limit: Option<i64>,
}

impl Request {
    pub(crate) fn into_parts(self) -> (ScanTarget, ScanTarget, ScanOptions) {
        let mut options = ScanOptions::default();
        let source = self.options;
        options.include_hidden_files = source.include_hidden_files;
        options.treat_packages_as_directories = source.treat_packages_as_directories;
        options.auto_summarize_directories = source.auto_summarize_directories;
        options.exclusion_patterns = source.exclusion_patterns;
        options.exclusion_root_path = source.exclusion_root_path;
        options.auto_summarize_min_file_count = source.auto_summarize_min_file_count;
        options.auto_summarize_max_average_file_size = source.auto_summarize_max_average_file_size;
        options.auto_summarize_min_depth_for_summarization =
            source.auto_summarize_min_depth_for_summarization;
        options.atomic_summary_worker_limit = source.atomic_summary_worker_limit;
        options.directory_classification_worker_limit = source.directory_classification_worker_limit;
        options.directory_traversal_worker_limit = source.directory_traversal_worker_limit;
        (self.target.into(), self.scan_target.into(), options)
    }
}

impl From<Target> for ScanTarget {
    fn from(target: Target) -> Self {
        Self {
            id: target.id,
            path: target.path,
            display_name: target.display_name,
            kind: if target.is_volume {
                ScanTargetKind::Volume
            } else {
                ScanTargetKind::Folder
            },
        }
    }
}

/// Swift `VolumeCapacitySnapshot`.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Capacity {
    pub total_capacity: i64,
    pub available_capacity: i64,
    pub available_capacity_for_important_usage: Option<i64>,
}

impl From<VolumeCapacitySnapshot> for Capacity {
    fn from(capacity: VolumeCapacitySnapshot) -> Self {
        Self {
            total_capacity: capacity.total_capacity,
            available_capacity: capacity.available_capacity,
            available_capacity_for_important_usage: capacity.available_capacity_for_important_usage,
        }
    }
}

/// The parts of Swift `ScanMetrics` that anything outside the scanner reads.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Metrics {
    pub files_visited: i64,
    pub directories_visited: i64,
    pub bytes_discovered: i64,
    pub current_path: String,
    pub discovered_items: i64,
    pub completed_items: i64,
    pub estimated_total_bytes: i64,
    pub volume_capacity: Option<Capacity>,
    pub finalization_fraction: f64,
    pub enumerated_directory_count: i64,
    pub pending_directory_count: i64,
    pub discovered_directory_count: i64,
    pub progress_fraction: f64,
    pub is_finalizing: bool,
}

impl From<&ScanMetrics> for Metrics {
    fn from(metrics: &ScanMetrics) -> Self {
        Self {
            files_visited: metrics.files_visited,
            directories_visited: metrics.directories_visited,
            bytes_discovered: metrics.bytes_discovered,
            current_path: metrics.current_path.clone(),
            discovered_items: metrics.discovered_items,
            completed_items: metrics.completed_items,
            estimated_total_bytes: metrics.estimated_total_bytes,
            volume_capacity: metrics.volume_capacity.map(Capacity::from),
            finalization_fraction: metrics.finalization_fraction,
            enumerated_directory_count: metrics.enumerated_directory_count,
            pending_directory_count: metrics.pending_directory_count,
            discovered_directory_count: metrics.discovered_directory_count,
            progress_fraction: metrics.progress_fraction,
            is_finalizing: metrics.is_finalizing,
        }
    }
}

/// Swift `ScanWarning`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Warning {
    pub path: String,
    pub message: String,
    pub category: &'static str,
    pub affects_coverage: bool,
}

impl From<&ScanWarning> for Warning {
    fn from(warning: &ScanWarning) -> Self {
        Self {
            path: warning.path.clone(),
            message: warning.message.clone(),
            category: warning.category.raw_value(),
            affects_coverage: warning.affects_coverage,
        }
    }
}

/// What a finished snapshot holds besides its tree. Dates are seconds since
/// Foundation's reference date.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Finished {
    pub started_at: f64,
    pub finished_at: Option<f64>,
    pub is_complete: bool,
    pub warnings: Vec<Warning>,
    pub volume_capacity: Option<Capacity>,
}

impl From<&ScanSnapshot> for Finished {
    fn from(snapshot: &ScanSnapshot) -> Self {
        Self {
            started_at: f64::from_bits(snapshot.started_at.bit_pattern()),
            finished_at: snapshot
                .finished_at
                .map(|date| f64::from_bits(date.bit_pattern())),
            is_complete: snapshot.is_complete,
            warnings: snapshot.scan_warnings.iter().map(Warning::from).collect(),
            volume_capacity: snapshot.volume_capacity.map(Capacity::from),
        }
    }
}

/// Why a scan did not finish.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Failure {
    Cancelled,
    CloudOnlyRoot,
    MissingRootNode,
    /// The scan root could not be read.
    Posix {
        code: i32,
    },
    /// A fault in the engine or its caller.
    Internal {
        message: String,
    },
}
