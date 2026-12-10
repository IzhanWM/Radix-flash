//! Scan policy: `ScanEngine.ScanBehavior`, `ScanMountedFileSystem`,
//! `ScanVolumeBoundaryPolicy`, `ScanConcurrencyPolicy`, the auto-summary
//! thresholds, the startup-volume firmlink roots (from
//! `TrashSafetyPolicy.swift`), and the pure static helpers of
//! `ScanEngine.swift` that do not need the scheduler.

use std::collections::HashSet;
use std::io;
use std::sync::{Arc, OnceLock};

use radix_core::path::{has_character_prefix, standardized_path};
use radix_core::snapshot::{ScanOptions, ScanTarget, ScanTargetKind};
use radix_core::text::swift_string_cmp;
use unicode_segmentation::UnicodeSegmentation;

use crate::entry::DirectoryEntry;
use crate::metadata::NodeMetadata;
use crate::{last_path_component, parent_path};

/// Swift `ScanEngine.AtomicDirectoryThresholds`: directories exceeding both
/// thresholds are summarized instead of expanded.
pub mod atomic_directory_thresholds {
    /// Minimum file count to consider a directory for atomic treatment.
    pub const MIN_FILE_COUNT: i64 = 5_000;
    /// Maximum average file size, in bytes, for atomic treatment.
    pub const MAX_AVERAGE_FILE_SIZE: i64 = 4_096;
    /// Minimum depth (0 is the scan root) at which atomic treatment applies.
    pub const MIN_DEPTH_FOR_SUMMARIZATION: i64 = 2;
}

/// Entries kept from a rejected auto-summary probe for normal traversal
/// (Swift `AtomicDirectoryProbeListing.retainedEntryLimit`).
pub const AUTO_SUMMARY_PROBE_REUSE_ENTRY_LIMIT: usize =
    crate::entry::AtomicDirectoryProbeListing::RETAINED_ENTRY_LIMIT;

/// Relative progress weight of a traversable directory child versus a file.
/// A subdirectory hides an unscanned subtree, so it gets a larger share.
pub const DIRECTORY_CHILD_WEIGHT_UNITS: f64 = 8.0;

// MARK: - Behavior

/// Swift `ScanEngine.ScanBehavior`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct ScanBehavior {
    /// Skip `/dev`, `/Volumes`, `/.vol`, `/.file` and `/System/Volumes`.
    pub excludes_startup_volume_internals: bool,
}

impl ScanBehavior {
    /// Startup-volume internals are excluded only for a volume scan of `/`.
    #[must_use]
    pub fn scanning(target: &ScanTarget) -> Self {
        Self {
            excludes_startup_volume_internals: target.kind == ScanTargetKind::Volume && target.path == "/",
        }
    }

    /// Swift `shouldFilterStartupVolumeInternals(under:behavior:)`.
    #[must_use]
    pub fn filters_startup_volume_internals(self, parent_path: &str) -> bool {
        self.excludes_startup_volume_internals && (parent_path == "/" || parent_path == "/System")
    }
}

// MARK: - Mounts and volume boundaries

/// Swift `ScanEngine.ScanMountedFileSystem`: one `getmntinfo` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanMountedFileSystem {
    pub mount_path: String,
    pub device_name: String,
    pub file_system_type: String,
    /// The mount's device ID; only read for APFS mounts.
    pub device_id: Option<u64>,
}

impl ScanMountedFileSystem {
    #[must_use]
    pub fn new(
        mount_path: impl Into<String>,
        device_name: impl Into<String>,
        file_system_type: impl Into<String>,
        device_id: Option<u64>,
    ) -> Self {
        Self {
            mount_path: mount_path.into(),
            device_name: device_name.into(),
            file_system_type: file_system_type.into(),
            device_id,
        }
    }
}

/// Swift `ScanEngine.ScanVolumeBoundaryPolicy`: whether traversal may cross
/// a device boundary.
///
/// Nested mounts become leaves so their bytes are not folded into the scanned
/// tree, while firmlinked volumes of the scan root's own APFS container stay
/// traversable (a startup scan must reach the Data volume). A mount point the
/// kernel reports is a boundary even within the container: the Data volume
/// shares the startup volume's device ID.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ScanVolumeBoundaryPolicy {
    root_device_id: Option<u64>,
    container_device_ids: HashSet<u64>,
}

impl ScanVolumeBoundaryPolicy {
    /// A policy that never stops descent.
    #[must_use]
    pub fn unrestricted() -> Self {
        Self::default()
    }

    /// Resolves the policy for a scan rooted at `root_path` on `root_device_id`.
    #[must_use]
    pub fn resolve(
        root_path: &str,
        root_device_id: Option<u64>,
        mounted_file_systems: &[ScanMountedFileSystem],
    ) -> Self {
        let normalized_root_path = normalized_mount_path(root_path);
        // Swift `max(by:)` keeps the first of equally long mount paths.
        let mut root_mount: Option<(&ScanMountedFileSystem, usize)> = None;
        for mount in mounted_file_systems {
            if !is_path_within(normalized_root_path, normalized_mount_path(&mount.mount_path)) {
                continue;
            }
            let length = mount.mount_path.graphemes(true).count();
            if root_mount.is_none_or(|(_, best)| best < length) {
                root_mount = Some((mount, length));
            }
        }
        let Some(root_container_id) = root_mount.and_then(|(mount, _)| container_identifier(mount)) else {
            return Self {
                root_device_id,
                container_device_ids: HashSet::new(),
            };
        };
        let container_device_ids = mounted_file_systems
            .iter()
            .filter(|mount| {
                mount.file_system_type == "apfs"
                    && container_identifier(mount).as_deref() == Some(root_container_id.as_str())
            })
            .filter_map(|mount| mount.device_id)
            .collect();
        Self {
            root_device_id,
            container_device_ids,
        }
    }

    /// Whether descent into a child on `child_device_id` must stop.
    #[must_use]
    pub fn should_stop_descent(&self, child_device_id: Option<u64>, is_mount_point: bool) -> bool {
        let Some(root_device_id) = self.root_device_id else {
            return false;
        };
        let Some(child_device_id) = child_device_id.filter(|_| !is_mount_point) else {
            return true;
        };
        if child_device_id == root_device_id {
            return false;
        }
        !self.container_device_ids.contains(&child_device_id)
    }

    /// Whether children need a device identity for the boundary check.
    #[must_use]
    pub const fn requires_child_device_identity(&self) -> bool {
        self.root_device_id.is_some()
    }

    /// The `EXDEV` error that turns a boundary into a leaf with a warning.
    #[must_use]
    pub fn descent_boundary_error(
        &self,
        child_device_id: Option<u64>,
        is_mount_point: bool,
    ) -> Option<io::Error> {
        self.should_stop_descent(child_device_id, is_mount_point)
            .then(|| io::Error::from_raw_os_error(libc::EXDEV))
    }
}

fn normalized_mount_path(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && !path.is_empty() {
        "/"
    } else {
        trimmed
    }
}

fn is_path_within(path: &str, mount_path: &str) -> bool {
    if mount_path == "/" {
        return path.starts_with('/');
    }
    path == mount_path || has_character_prefix(path, &format!("{mount_path}/"))
}

/// APFS synthesizer names encode the container in the disk number:
/// `disk3s5` and `disk3s1s1` both belong to container `disk3`. Other device
/// names are their own container.
fn container_identifier(mount: &ScanMountedFileSystem) -> Option<String> {
    let device_name = last_path_component(&mount.device_name);
    if let Some(container) = apfs_container(device_name) {
        return Some(container);
    }
    (!device_name.is_empty()).then(|| device_name.to_owned())
}

/// Matches `^disk(\d+)(s\d+)+$` and returns `disk` plus the first number.
fn apfs_container(name: &str) -> Option<String> {
    let rest = name.strip_prefix("disk")?;
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let disk_digits = digits(rest);
    if disk_digits == 0 {
        return None;
    }
    let mut tail = &rest[disk_digits..];
    let mut slices = 0;
    while let Some(after_s) = tail.strip_prefix('s') {
        let count = digits(after_s);
        if count == 0 {
            return None;
        }
        tail = &after_s[count..];
        slices += 1;
    }
    (slices > 0 && tail.is_empty()).then(|| format!("disk{}", &rest[..disk_digits]))
}

// MARK: - Firmlinks

/// One line of `/usr/share/firmlinks` (Swift `TrashSafetyPolicy.FirmlinkEntry`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmlinkEntry {
    pub visible_path: String,
    pub data_relative_path: String,
}

/// The startup volume's firmlink roots (the firmlink part of Swift
/// `TrashSafetyPolicy`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmlinkRoots {
    root_paths: HashSet<String>,
    root_names: HashSet<String>,
}

const FIRMLINK_FILE_PATH: &str = "/usr/share/firmlinks";

const FALLBACK_FIRMLINKS: &[(&str, &str)] = &[
    ("/AppleInternal", "AppleInternal"),
    ("/Applications", "Applications"),
    ("/Library", "Library"),
    ("/System/Library/Caches", "System/Library/Caches"),
    ("/System/Library/Assets", "System/Library/Assets"),
    (
        "/System/Library/PreinstalledAssets",
        "System/Library/PreinstalledAssets",
    ),
    ("/System/Library/AssetsV2", "System/Library/AssetsV2"),
    (
        "/System/Library/PreinstalledAssetsV2",
        "System/Library/PreinstalledAssetsV2",
    ),
    (
        "/System/Library/CoreServices/CoreTypes.bundle/Contents/Library",
        "System/Library/CoreServices/CoreTypes.bundle/Contents/Library",
    ),
    ("/System/Library/Speech", "System/Library/Speech"),
    ("/Users", "Users"),
    ("/Volumes", "Volumes"),
    ("/cores", "cores"),
    ("/opt", "opt"),
    ("/pkg", "pkg"),
    ("/private", "private"),
    ("/usr/local", "usr/local"),
    ("/usr/libexec/cups", "usr/libexec/cups"),
    ("/usr/share/snmp", "usr/share/snmp"),
];

impl FirmlinkRoots {
    /// Roots from parsed entries.
    #[must_use]
    pub fn from_entries(entries: &[FirmlinkEntry]) -> Self {
        Self {
            root_paths: entries
                .iter()
                .map(|entry| standardized_path(&entry.visible_path))
                .collect(),
            root_names: entries
                .iter()
                .map(|entry| last_path_component(&entry.visible_path).to_owned())
                .collect(),
        }
    }

    /// No firmlinks (non-macOS file systems in tests).
    #[must_use]
    pub fn empty() -> Self {
        Self::from_entries(&[])
    }

    /// Swift's built-in list, used when `/usr/share/firmlinks` is missing or empty.
    #[must_use]
    pub fn fallback_entries() -> Vec<FirmlinkEntry> {
        FALLBACK_FIRMLINKS
            .iter()
            .map(|(visible, data)| FirmlinkEntry {
                visible_path: (*visible).to_owned(),
                data_relative_path: (*data).to_owned(),
            })
            .collect()
    }

    /// The system's roots: `/usr/share/firmlinks`, else the fallback list,
    /// read once per process as Swift's static does.
    #[must_use]
    pub fn system() -> Arc<Self> {
        static SYSTEM: OnceLock<Arc<FirmlinkRoots>> = OnceLock::new();
        SYSTEM
            .get_or_init(|| {
                let entries = std::fs::read_to_string(FIRMLINK_FILE_PATH)
                    .map(|contents| parse_firmlink_entries(&contents))
                    .unwrap_or_default();
                let entries = if entries.is_empty() {
                    Self::fallback_entries()
                } else {
                    entries
                };
                Arc::new(Self::from_entries(&entries))
            })
            .clone()
    }

    /// Swift `isStartupVolumeFirmlinkRoot(_:)`.
    #[must_use]
    pub fn is_root(&self, path: &str) -> bool {
        self.root_paths.contains(&standardized_path(path))
    }

    /// Swift `isStartupVolumeFirmlinkRoot(_:named:)`: checks the name first,
    /// so most directories need no path normalization.
    #[must_use]
    pub fn is_root_named(&self, path: &str, name: &str) -> bool {
        self.root_names.contains(name) && self.is_root(path)
    }
}

/// Swift `TrashSafetyPolicy.parseFirmlinkEntries(_:)`.
#[must_use]
pub fn parse_firmlink_entries(contents: &str) -> Vec<FirmlinkEntry> {
    contents
        .split(['\n', '\r', '\u{0B}', '\u{0C}', '\u{85}', '\u{2028}', '\u{2029}'])
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return None;
            }
            let mut parts = trimmed.split([' ', '\t']).filter(|part| !part.is_empty());
            let visible_path = parts.next()?;
            let data_relative_path = parts
                .next()
                .map_or_else(|| visible_path.trim_start_matches('/').to_owned(), str::to_owned);
            (!data_relative_path.is_empty()).then(|| FirmlinkEntry {
                visible_path: visible_path.to_owned(),
                data_relative_path,
            })
        })
        .collect()
}

/// Swift `ScanEngine.verifiesDirectoryIdentity(at:)`: startup-volume
/// firmlinks resolve from the sealed System volume into the Data volume, so
/// their listed identity never matches the opened descriptor.
#[must_use]
pub fn verifies_directory_identity(path: &str, firmlinks: &FirmlinkRoots) -> bool {
    !firmlinks.is_root(path)
}

// MARK: - Concurrency

/// Swift `ProcessInfo.ThermalState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum ThermalState {
    #[default]
    Nominal,
    Fair,
    Serious,
    Critical,
}

/// Worker-count overrides from the `RADIX_SCAN_*_WORKERS` variables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct WorkerEnvironment {
    /// `RADIX_SCAN_ATOMIC_SUMMARY_WORKERS`.
    pub atomic_summary: Option<i64>,
    /// `RADIX_SCAN_DIRECTORY_TRAVERSAL_WORKERS`.
    pub directory_traversal: Option<i64>,
    /// `RADIX_SCAN_DIRECTORY_CLASSIFICATION_WORKERS`.
    pub directory_classification: Option<i64>,
}

impl WorkerEnvironment {
    /// Reads the variables; unparsable values are ignored, as Swift's `Int(_:)` does.
    #[must_use]
    pub fn from_process() -> Self {
        let read = |key: &str| {
            std::env::var(key)
                .ok()
                .and_then(|value| value.parse::<i64>().ok())
        };
        Self {
            atomic_summary: read("RADIX_SCAN_ATOMIC_SUMMARY_WORKERS"),
            directory_traversal: read("RADIX_SCAN_DIRECTORY_TRAVERSAL_WORKERS"),
            directory_classification: read("RADIX_SCAN_DIRECTORY_CLASSIFICATION_WORKERS"),
        }
    }
}

/// The `ProcessInfo` inputs of Swift `ScanConcurrencyPolicy`.
///
/// [`SystemConditions::current`] reads the processor count and the worker
/// variables; the low-power and thermal state come from Foundation on macOS
/// and default to off and nominal until the platform layer provides them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemConditions {
    /// `ProcessInfo.activeProcessorCount`.
    pub active_processor_count: usize,
    /// `ProcessInfo.isLowPowerModeEnabled`.
    pub is_low_power_mode_enabled: bool,
    /// `ProcessInfo.thermalState`.
    pub thermal_state: ThermalState,
    pub worker_environment: WorkerEnvironment,
}

impl SystemConditions {
    /// The current process's conditions (see the type documentation).
    #[must_use]
    pub fn current() -> Self {
        Self {
            active_processor_count: std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
            is_low_power_mode_enabled: false,
            thermal_state: ThermalState::Nominal,
            worker_environment: WorkerEnvironment::from_process(),
        }
    }

    /// Fixed conditions without overrides, for tests and benchmarks.
    #[must_use]
    pub fn with_processors(active_processor_count: usize) -> Self {
        Self {
            active_processor_count,
            is_low_power_mode_enabled: false,
            thermal_state: ThermalState::Nominal,
            worker_environment: WorkerEnvironment::default(),
        }
    }
}

/// Swift `ScanEngine.ScanConcurrencyPolicy`.
#[derive(Clone, Copy, Debug)]
pub struct ScanConcurrencyPolicy;

impl ScanConcurrencyPolicy {
    /// Directory listings at least this long are classified in parallel.
    pub const DIRECTORY_CLASSIFICATION_PARALLEL_THRESHOLD: usize = 128;
    /// Caps prepared-node storage per leaf-preparation task.
    pub const ORDINARY_LEAF_PREPARATION_BATCH_LIMIT: usize = 2_048;
    /// Bounds metadata retained between a rejected probe and traversal.
    pub const AUTO_SUMMARY_PROBE_REUSE_ENTRY_LIMIT: usize = AUTO_SUMMARY_PROBE_REUSE_ENTRY_LIMIT;
    /// Shared budget for concurrent child metadata reads.
    pub const DIRECTORY_METADATA_WORKER_BUDGET_MAXIMUM: usize = 16;

    /// Atomic-summary workers: option, variable, else `clamp(cpu, 4, 8)`.
    #[must_use]
    pub fn atomic_summary_worker_limit(options: &ScanOptions, conditions: &SystemConditions) -> usize {
        configured_worker_limit(
            options.atomic_summary_worker_limit,
            conditions.worker_environment.atomic_summary,
        )
        .unwrap_or_else(|| hardware_aware_worker_limit(conditions, 4, 1, 8))
    }

    /// Directory-traversal workers: option, variable, else `clamp(cpu / 2, 2, 8)`.
    #[must_use]
    pub fn directory_traversal_worker_limit(options: &ScanOptions, conditions: &SystemConditions) -> usize {
        configured_worker_limit(
            options.directory_traversal_worker_limit,
            conditions.worker_environment.directory_traversal,
        )
        .unwrap_or_else(|| hardware_aware_worker_limit(conditions, 2, 2, 8))
    }

    /// Directory-classification workers: option, variable, else `clamp(cpu / 2, 2, 8)`.
    #[must_use]
    pub fn directory_classification_worker_limit(
        options: &ScanOptions,
        conditions: &SystemConditions,
    ) -> usize {
        configured_worker_limit(
            options.directory_classification_worker_limit,
            conditions.worker_environment.directory_classification,
        )
        .unwrap_or_else(|| hardware_aware_worker_limit(conditions, 2, 2, 8))
    }

    /// Per-directory classification workers when several directories are
    /// traversed at once: the shared metadata budget split between them.
    #[must_use]
    pub fn effective_directory_classification_worker_limit(
        traversal_worker_limit: usize,
        classification_worker_limit: usize,
        conditions: &SystemConditions,
    ) -> usize {
        if traversal_worker_limit <= 1 {
            return classification_worker_limit;
        }
        let shared_budget = shared_metadata_worker_budget(conditions);
        let per_directory_limit = (shared_budget / traversal_worker_limit.max(1)).max(1);
        classification_worker_limit.min(per_directory_limit)
    }
}

fn configured_worker_limit(option_limit: Option<i64>, environment_limit: Option<i64>) -> Option<usize> {
    option_limit
        .or(environment_limit)
        .map(|limit| usize::try_from(limit.max(1)).unwrap_or(usize::MAX))
}

fn shared_metadata_worker_budget(conditions: &SystemConditions) -> usize {
    let processors = conditions.active_processor_count.max(1);
    throttled_for_power_and_heat(
        conditions,
        processors
            .saturating_mul(2)
            .clamp(4, ScanConcurrencyPolicy::DIRECTORY_METADATA_WORKER_BUDGET_MAXIMUM),
        2,
    )
}

fn hardware_aware_worker_limit(
    conditions: &SystemConditions,
    minimum: usize,
    processor_divisor: usize,
    maximum: usize,
) -> usize {
    let processors = conditions.active_processor_count.max(1);
    throttled_for_power_and_heat(
        conditions,
        (processors / processor_divisor.max(1)).clamp(minimum, maximum),
        1,
    )
}

fn throttled_for_power_and_heat(
    conditions: &SystemConditions,
    limit: usize,
    fair_thermal_reduction: usize,
) -> usize {
    let mut limit = limit;
    if conditions.is_low_power_mode_enabled {
        limit = (limit / 2).max(1);
    }
    match conditions.thermal_state {
        ThermalState::Serious | ThermalState::Critical => limit = (limit / 2).max(1),
        ThermalState::Fair => limit = limit.saturating_sub(fair_thermal_reduction).max(1),
        ThermalState::Nominal => {}
    }
    limit
}

/// Swift `ScanEngine.shallowRelistWorkerLimit(for:)`.
#[must_use]
pub fn shallow_relist_worker_limit(options: &ScanOptions, conditions: &SystemConditions) -> usize {
    ScanConcurrencyPolicy::directory_traversal_worker_limit(options, conditions)
}

/// Swift `ScanEngine.shallowRelistClassificationWorkerLimit(for:relistWorkerLimit:)`.
#[must_use]
pub fn shallow_relist_classification_worker_limit(
    options: &ScanOptions,
    relist_worker_limit: usize,
    conditions: &SystemConditions,
) -> usize {
    ScanConcurrencyPolicy::effective_directory_classification_worker_limit(
        relist_worker_limit,
        ScanConcurrencyPolicy::directory_classification_worker_limit(options, conditions),
        conditions,
    )
}

// MARK: - Auto-summary helpers

/// Swift `AtomicDirectorySummarizer.isNodeDependencyLayoutDirectory(at:)`:
/// `node_modules`, `.pnpm`, and `@scope` directories directly inside them.
#[must_use]
pub fn is_node_dependency_layout_directory(path: &str) -> bool {
    let name = last_path_component(path);
    if name == "node_modules" || name == ".pnpm" {
        return true;
    }
    if !name.starts_with('@') {
        return false;
    }
    let parent_name = last_path_component(parent_path(path));
    parent_name == "node_modules" || parent_name == ".pnpm"
}

/// Swift `ScanEngine.relativeDepth(of:under:)`: the number of components
/// `directory_path` adds to `root_path`, or `None` outside it. Components
/// compare with Swift `String` equality.
#[must_use]
pub fn relative_depth(directory_path: &str, root_path: &str) -> Option<i64> {
    let root = standardized_path(root_path);
    let directory = standardized_path(directory_path);
    let root_components: Vec<&str> = root.split('/').filter(|c| !c.is_empty()).collect();
    let directory_components: Vec<&str> = directory.split('/').filter(|c| !c.is_empty()).collect();
    if directory_components.len() < root_components.len()
        || !root_components
            .iter()
            .zip(&directory_components)
            .all(|(lhs, rhs)| swift_string_cmp(lhs, rhs).is_eq())
    {
        return None;
    }
    i64::try_from(directory_components.len() - root_components.len()).ok()
}

/// Swift `ScanEngine.canProbeForAutoSummary(depth:minimumDepth:isNodeDependencyLayout:)`.
#[must_use]
pub const fn can_probe_for_auto_summary(
    depth: i64,
    minimum_depth: i64,
    is_node_dependency_layout: bool,
) -> bool {
    depth >= minimum_depth || (depth >= 1 && is_node_dependency_layout)
}

/// Swift `ScanEngine.requiresDeepScanForAutoSummary(at:scanTarget:options:)`.
#[must_use]
pub fn requires_deep_scan_for_auto_summary(
    directory_path: &str,
    target: &ScanTarget,
    options: &ScanOptions,
) -> bool {
    if !options.auto_summarize_directories {
        return false;
    }
    let Some(depth) = relative_depth(directory_path, &target.path) else {
        return false;
    };
    let minimum_depth = options
        .auto_summarize_min_depth_for_summarization
        .unwrap_or(atomic_directory_thresholds::MIN_DEPTH_FOR_SUMMARIZATION);
    can_probe_for_auto_summary(
        depth,
        minimum_depth,
        is_node_dependency_layout_directory(directory_path),
    )
}

/// Swift `ScanEngine.subtreeScanOptions(_:at:scanTarget:)`: shifts the
/// summary depth so a subtree rescan summarizes what a full scan would.
#[must_use]
pub fn subtree_scan_options(options: &ScanOptions, subtree_path: &str, target: &ScanTarget) -> ScanOptions {
    if !options.auto_summarize_directories {
        return options.clone();
    }
    let Some(depth) = relative_depth(subtree_path, &target.path) else {
        return options.clone();
    };
    let mut adjusted = options.clone();
    let minimum_depth = options
        .auto_summarize_min_depth_for_summarization
        .unwrap_or(atomic_directory_thresholds::MIN_DEPTH_FOR_SUMMARIZATION);
    adjusted.auto_summarize_min_depth_for_summarization = Some(minimum_depth.saturating_sub(depth).max(0));
    if depth >= 1 && is_node_dependency_layout_directory(subtree_path) {
        adjusted.auto_summarize_min_depth_for_summarization = Some(0);
    }
    adjusted
}

// MARK: - Traversal helpers

/// Swift `isLikelyTraversableDirectory(metadata:url:isDirectoryHint:)`.
/// Classifies an item the same way at discovery and at pop time, so the
/// frontier accounting stays balanced. Without metadata or a hint, a path
/// string carries no directory hint, so the item is not a directory.
#[must_use]
pub fn is_likely_traversable_directory(
    metadata: Option<&NodeMetadata>,
    is_directory_hint: Option<bool>,
) -> bool {
    match metadata {
        Some(metadata) => metadata.is_directory && !metadata.is_symbolic_link,
        None => is_directory_hint.unwrap_or(false),
    }
}

/// [`is_likely_traversable_directory`] for an entry.
#[must_use]
pub fn is_likely_traversable_entry(entry: &DirectoryEntry) -> bool {
    is_likely_traversable_directory(entry.metadata.as_ref(), entry.is_directory_hint)
}

/// Swift `traversalWeightUnits(for:)`.
#[must_use]
pub fn traversal_weight_units(entry: &DirectoryEntry) -> f64 {
    if is_likely_traversable_entry(entry) {
        DIRECTORY_CHILD_WEIGHT_UNITS
    } else {
        1.0
    }
}

/// Swift `shouldTraverseDirectory(metadata:options:)`.
#[must_use]
pub fn should_traverse_directory(metadata: &NodeMetadata, options: &ScanOptions) -> bool {
    metadata.is_directory
        && !metadata.is_symbolic_link
        && !metadata.is_dataless
        && (!metadata.is_package || options.treat_packages_as_directories)
}

/// Swift `ScanEngine.shouldReconcileVolumeCapacity(fileSystemType:)`: every
/// file system except APFS, whose capacity is container-wide.
#[must_use]
pub fn should_reconcile_volume_capacity(file_system_type: &str) -> bool {
    let normalized = file_system_type.trim().to_lowercase();
    !normalized.is_empty() && normalized != "apfs"
}

/// Swift `estimatedTotalBytes(for:metadata:)`, with the volume's file-system
/// type already looked up (`None` when unknown).
#[must_use]
pub fn estimated_total_bytes(
    target: &ScanTarget,
    metadata: &NodeMetadata,
    file_system_type: Option<&str>,
) -> i64 {
    match (target.kind, metadata.volume_capacity, file_system_type) {
        (ScanTargetKind::Volume, Some(capacity), Some(file_system_type))
            if should_reconcile_volume_capacity(file_system_type) =>
        {
            capacity.used_capacity().max(metadata.allocated_size)
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apfs_container_names() {
        assert_eq!(apfs_container("disk3s5").as_deref(), Some("disk3"));
        assert_eq!(apfs_container("disk1s1s1").as_deref(), Some("disk1"));
        assert_eq!(apfs_container("disk12s3").as_deref(), Some("disk12"));
        assert_eq!(apfs_container("disk3"), None);
        assert_eq!(apfs_container("disk3s"), None);
        assert_eq!(apfs_container("disks1"), None);
        assert_eq!(apfs_container("disk3s1x"), None);
    }

    #[test]
    fn firmlink_file_parsing() {
        let entries =
            parse_firmlink_entries("# comment\n/Users\tUsers\n\n  /opt  \n/\n/Library Library extra\n");
        assert_eq!(
            entries,
            vec![
                FirmlinkEntry {
                    visible_path: "/Users".into(),
                    data_relative_path: "Users".into()
                },
                FirmlinkEntry {
                    visible_path: "/opt".into(),
                    data_relative_path: "opt".into()
                },
                FirmlinkEntry {
                    visible_path: "/Library".into(),
                    data_relative_path: "Library".into()
                },
            ]
        );
        let roots = FirmlinkRoots::from_entries(&entries);
        assert!(roots.is_root("/Users"));
        assert!(roots.is_root("/Users/"));
        assert!(roots.is_root_named("/Users", "Users"));
        assert!(!roots.is_root("/Users/me"));
        assert!(!verifies_directory_identity("/opt", &roots));
        assert!(verifies_directory_identity("/opt/x", &roots));
    }
}
