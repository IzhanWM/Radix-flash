//! The JSON messages, named as the Swift types name them.

use std::collections::{HashMap, HashSet};

use radix_core::progress::ScanMetrics;
use radix_core::record::{FileIdentity, ResourceEvidence, ScanWarning, Timestamp, WarningCategory};
use radix_core::snapshot::{ScanOptions, ScanSnapshot, ScanTarget, ScanTargetKind};
use radix_core::volume::VolumeCapacitySnapshot;
use radix_scan::rescan;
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
    /// Whether to open every folder that would otherwise be grouped.
    #[serde(default)]
    pub expands_fully: bool,
    /// The folders that were opened in the baseline, which stay open.
    #[serde(default)]
    pub expanded_directories: ExpandedDirectories,
}

/// An update of a finished scan, whose tree is passed along.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RescanRequest {
    pub target: Target,
    pub options: Options,
    pub warnings: Vec<Warning>,
    pub expanded_directories: ExpandedDirectories,
    pub update: Update,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Update {
    /// Read what changed since the scan.
    #[serde(rename_all = "camelCase")]
    Changes {
        /// Seconds since Foundation's reference date.
        since: f64,
        /// Where to start and stop reading the change log. Without it, `events`
        /// and `files_open_for_writing` hold what the app found.
        history: Option<History>,
        #[serde(default)]
        events: Vec<Event>,
        relisted_folders: Vec<String>,
        #[serde(default)]
        files_open_for_writing: Vec<String>,
    },
    /// Put a new scan of this folder, passed along, in its place.
    Folder { path: String, warnings: Vec<Warning> },
}

#[derive(Clone, Debug, Deserialize)]
pub struct History {
    pub since: Checkpoint,
    pub through: Checkpoint,
}

/// Swift `ScanIncrementalCheckpoint` without its date.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Checkpoint {
    pub volume_uuid: String,
    pub event_id: u64,
}

impl From<Checkpoint> for rescan::history::Checkpoint {
    fn from(checkpoint: Checkpoint) -> Self {
        Self {
            volume_uuid: checkpoint.volume_uuid,
            event_id: checkpoint.event_id,
        }
    }
}

/// Swift `FileSystemEventRecord`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub path: String,
    pub flags: u32,
    pub file_id: Option<u64>,
}

impl From<Event> for rescan::FileSystemEventRecord {
    fn from(event: Event) -> Self {
        Self {
            path: event.path,
            flags: rescan::FileSystemEventFlags(event.flags),
            file_id: event.file_id,
        }
    }
}

/// Swift `ScanSnapshot.expandedDirectories`.
pub type ExpandedDirectories = HashMap<String, Vec<Identity>>;

pub(crate) fn expanded_directories(
    directories: ExpandedDirectories,
) -> HashMap<String, HashSet<FileIdentity>> {
    directories
        .into_iter()
        .map(|(id, members)| (id, members.into_iter().map(FileIdentity::from).collect()))
        .collect()
}

/// Swift `FileIdentity`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    /// The scan device of a resource identifier.
    pub device: Option<u64>,
    /// Missing for a resource identifier.
    pub inode: Option<u64>,
    pub volume_token: Option<u64>,
    /// The resource identifier, or the one that backs up device and inode.
    pub identifier: Option<Vec<u8>>,
    /// The bits of the date, which text could round.
    pub birth_time_bits: Option<u64>,
}

impl From<Identity> for FileIdentity {
    fn from(identity: Identity) -> Self {
        let birth_time = identity
            .birth_time_bits
            .map(|bits| Timestamp::from_reference_seconds(f64::from_bits(bits)));
        match identity.inode {
            Some(inode) => Self::FileSystem {
                device: identity.device.unwrap_or_default(),
                inode,
                resource_evidence: identity
                    .volume_token
                    .map(ResourceEvidence::VolumeToken)
                    .or_else(|| identity.identifier.map(ResourceEvidence::Identifier)),
                birth_time,
            },
            None => Self::ResourceIdentifier {
                data: identity.identifier.unwrap_or_default(),
                scan_device: identity.device,
                birth_time,
            },
        }
    }
}

impl From<&FileIdentity> for Identity {
    fn from(identity: &FileIdentity) -> Self {
        let birth_time_bits = identity.birth_time().map(Timestamp::bit_pattern);
        match identity {
            FileIdentity::ResourceIdentifier {
                data, scan_device, ..
            } => Self {
                device: *scan_device,
                inode: None,
                volume_token: None,
                identifier: Some(data.clone()),
                birth_time_bits,
            },
            FileIdentity::FileSystem {
                device,
                inode,
                resource_evidence,
                ..
            } => {
                let (volume_token, identifier) = match resource_evidence {
                    Some(ResourceEvidence::VolumeToken(token)) => (Some(*token), None),
                    Some(ResourceEvidence::Identifier(data)) => (None, Some(data.clone())),
                    None => (None, None),
                };
                Self {
                    device: Some(*device),
                    inode: Some(*inode),
                    volume_token,
                    identifier,
                    birth_time_bits,
                }
            }
        }
    }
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

impl From<Options> for ScanOptions {
    fn from(source: Options) -> Self {
        let mut options = Self::default();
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
        options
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
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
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

impl From<Capacity> for VolumeCapacitySnapshot {
    fn from(capacity: Capacity) -> Self {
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
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Warning {
    pub path: String,
    pub message: String,
    pub category: String,
    pub affects_coverage: bool,
}

impl From<&ScanWarning> for Warning {
    fn from(warning: &ScanWarning) -> Self {
        Self {
            path: warning.path.clone(),
            message: warning.message.clone(),
            category: warning.category.raw_value().to_owned(),
            affects_coverage: warning.affects_coverage,
        }
    }
}

impl From<Warning> for ScanWarning {
    fn from(warning: Warning) -> Self {
        let category = if warning.category == WarningCategory::PermissionDenied.raw_value() {
            WarningCategory::PermissionDenied
        } else {
            WarningCategory::FileSystem
        };
        Self {
            path: warning.path,
            message: warning.message,
            category,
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
    pub expanded_directories: ExpandedDirectories,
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
            expanded_directories: snapshot
                .expanded_directories
                .iter()
                .map(|(id, members)| (id.clone(), members.iter().map(Identity::from).collect()))
                .collect(),
        }
    }
}

/// Swift `IncrementalRescan.Progress`.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum RescanProgress {
    Reading {
        path: String,
        completed: usize,
        total: usize,
    },
    UpdatingTree {
        read_folder_count: usize,
    },
}

impl From<rescan::Progress> for RescanProgress {
    fn from(progress: rescan::Progress) -> Self {
        match progress {
            rescan::Progress::Reading {
                path,
                completed,
                total,
            } => Self::Reading {
                path,
                completed,
                total,
            },
            rescan::Progress::UpdatingTree { read_folder_count } => Self::UpdatingTree { read_folder_count },
        }
    }
}

/// Swift `IncrementalRescan.Outcome`.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum RescanOutcome {
    Unchanged,
    /// The new tree came just before.
    Updated {
        warnings: Vec<Warning>,
    },
    NeedsFullScan {
        reason: &'static str,
        diagnostic: Option<String>,
    },
    /// The scan has no such folder.
    MissingFolder,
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
    /// A saved scan could not be read or written: the case of Swift's
    /// `ScanArchiveError` and what it says.
    Archive {
        case: &'static str,
        detail: String,
    },
    /// A fault in the engine or its caller.
    Internal {
        message: String,
    },
}

/// Two scans to compare; their trees are passed along.
#[derive(Clone, Debug, Deserialize)]
pub struct Comparison {
    pub before: ComparedScan,
    pub after: ComparedScan,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ComparedScan {
    pub target: Target,
    pub warnings: Vec<Warning>,
}

/// Capacity to account for in a scan of a volume.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reconciliation {
    pub target: Target,
    pub capacity: Capacity,
    pub has_active_exclusions: bool,
}

/// A scan to save; its tree is passed along.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveExport {
    pub path: String,
    pub app_version: Option<String>,
    pub format_version: i64,
    pub keep_both: bool,
    /// A UUID.
    pub id: String,
    pub target: Target,
    pub started_at: f64,
    pub finished_at: Option<f64>,
    pub is_complete: bool,
    pub warnings: Vec<Warning>,
    pub options: Option<Options>,
    pub volume_capacity: Option<Capacity>,
}

/// A path to read or one that was written.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ArchivePath {
    pub path: String,
}

/// Swift `ScanArchiveProgress`; the app has its own messages.
#[derive(Clone, Debug, Serialize)]
pub struct ArchiveProgress {
    pub phase: &'static str,
    pub completed: usize,
    pub total: Option<usize>,
}

/// What an opened scan holds besides its manifest and tree.
#[derive(Clone, Debug, Serialize)]
pub struct ArchiveContents {
    pub warnings: Vec<Warning>,
}

/// What a preview holds besides the manifest.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchivePreview {
    pub archive_size: i64,
    pub total_allocated_size: i64,
    pub total_logical_size: i64,
    pub file_count: i64,
    pub directory_count: i64,
    pub accessible_item_count: i64,
    pub inaccessible_item_count: i64,
}
