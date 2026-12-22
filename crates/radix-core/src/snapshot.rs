//! Port of `ScanTarget`, `ScanOptions` and `ScanSnapshot` (Swift
//! `ScanTarget.swift`, `ScanSnapshot.swift`, `ScanIncrementalModels.swift`).
//!
//! A snapshot is one scan result: the target, the tree, timing, warnings,
//! options, volume capacity, where it came from (live or an imported
//! archive), and the directories the user expanded inside summaries.

use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::cancel::Cancelled;
use crate::path::{has_character_prefix, remainder_below, standardized_path};
use crate::record::{FileIdentity, FileNodeRecord, ScanWarning, Timestamp, UNIX_TO_REFERENCE_DATE_SECONDS};
use crate::stats::AggregateStats;
use crate::store::FileTreeStore;
use crate::tree::NodeIndex;
use crate::volume::{self, VolumeCapacitySnapshot};

/// Identifies a snapshot (a UUID as `u128`).
pub type SnapshotId = u128;

/// A fresh random snapshot ID (UUID version 4).
#[must_use]
pub fn new_snapshot_id() -> SnapshotId {
    uuid::Uuid::new_v4().as_u128()
}

/// The current time as a [`Timestamp`].
#[must_use]
pub fn now() -> Timestamp {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64());
    Timestamp::from_reference_seconds(since_epoch - UNIX_TO_REFERENCE_DATE_SECONDS)
}

/// Whether `path` is `root_path` or inside it; everything is inside `/`.
#[must_use]
pub fn path_is_contained_in(path: &str, root_path: &str) -> bool {
    root_path == "/" || path == root_path || remainder_below(path, root_path).is_some()
}

/// Folder or whole volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScanTargetKind {
    Folder,
    Volume,
}

impl ScanTargetKind {
    /// Swift `rawValue`.
    #[must_use]
    pub const fn raw_value(self) -> &'static str {
        match self {
            Self::Folder => "folder",
            Self::Volume => "volume",
        }
    }
}

/// What was scanned.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ScanTarget {
    pub id: String,
    pub path: String,
    pub display_name: String,
    pub kind: ScanTargetKind,
}

impl ScanTarget {
    /// A target from known values.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        path: impl Into<String>,
        display_name: impl Into<String>,
        kind: ScanTargetKind,
    ) -> Self {
        Self {
            id: id.into(),
            path: path.into(),
            display_name: display_name.into(),
            kind,
        }
    }

    /// A target for `path`: standardized, without the `/.nofollow` and
    /// `/.resolve` prefixes, named after its last component (`/` is the
    /// startup disk), and a volume only for `/` or a path in `mounted_volumes`.
    ///
    /// Symlink resolution and the startup volume's real name need the file
    /// system and are applied by the macOS layer (M2).
    #[must_use]
    pub fn from_path(path: &str, kind: Option<ScanTargetKind>, mounted_volumes: Option<&[String]>) -> Self {
        let normalized = Self::normalized_path(path);
        let kind = kind.unwrap_or_else(|| Self::inferred_kind(&normalized, mounted_volumes));
        let display_name = Self::display_name_for(&normalized);
        Self {
            id: normalized.clone(),
            path: normalized,
            display_name,
            kind,
        }
    }

    /// The standardized path with synthetic resolution prefixes removed.
    #[must_use]
    pub fn normalized_path(path: &str) -> String {
        let standardized = standardized_path(path);
        for prefix in ["/.nofollow", "/.resolve"] {
            if standardized == prefix || has_character_prefix(&standardized, &format!("{prefix}/")) {
                let trimmed = &standardized[prefix.len()..];
                return standardized_path(if trimmed.is_empty() { "/" } else { trimmed });
            }
        }
        standardized
    }

    /// `/` and mounted volume roots are volumes; anything else is a folder.
    #[must_use]
    pub fn inferred_kind(path: &str, mounted_volumes: Option<&[String]>) -> ScanTargetKind {
        let path = standardized_path(path);
        if path == "/" {
            return ScanTargetKind::Volume;
        }
        let is_mounted = mounted_volumes
            .is_some_and(|volumes| volumes.iter().any(|volume| standardized_path(volume) == path));
        if is_mounted {
            ScanTargetKind::Volume
        } else {
            ScanTargetKind::Folder
        }
    }

    /// The last path component, or "Startup Disk" for `/`.
    #[must_use]
    pub fn display_name_for(path: &str) -> String {
        if path == "/" {
            return "Startup Disk".to_owned();
        }
        match path.rsplit('/').next() {
            Some(component) if !component.is_empty() => component.to_owned(),
            _ => path.to_owned(),
        }
    }
}

/// Scan settings recorded with a snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ScanOptions {
    pub include_hidden_files: bool,
    pub treat_packages_as_directories: bool,
    pub auto_summarize_directories: bool,
    pub exclusion_patterns: Vec<String>,
    pub exclusion_root_path: Option<String>,
    /// Minimum file count for auto-summarization (engine default 5,000).
    pub auto_summarize_min_file_count: Option<i64>,
    /// Maximum average file size for auto-summarization (engine default 4 KB).
    pub auto_summarize_max_average_file_size: Option<i64>,
    /// Minimum depth for auto-summarization (engine default 2).
    pub auto_summarize_min_depth_for_summarization: Option<i64>,
    pub atomic_summary_worker_limit: Option<i64>,
    pub directory_classification_worker_limit: Option<i64>,
    pub directory_traversal_worker_limit: Option<i64>,
    legacy_cloud_storage: LegacyCloudStorage,
}

/// Archive-only values retired from scan options. New scans leave them
/// empty; legacy archives keep them so their fingerprints stay exact.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct LegacyCloudStorage {
    pub include_cloud_storage: Option<bool>,
    pub cloud_storage_root_path: Option<String>,
    pub icloud_drive_root_path: Option<String>,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            include_hidden_files: false,
            treat_packages_as_directories: false,
            auto_summarize_directories: true,
            exclusion_patterns: Vec::new(),
            exclusion_root_path: None,
            auto_summarize_min_file_count: None,
            auto_summarize_max_average_file_size: None,
            auto_summarize_min_depth_for_summarization: None,
            atomic_summary_worker_limit: None,
            directory_classification_worker_limit: None,
            directory_traversal_worker_limit: None,
            legacy_cloud_storage: LegacyCloudStorage::default(),
        }
    }
}

impl ScanOptions {
    /// The retired cloud-storage values, as read from an archive.
    #[must_use]
    pub const fn legacy_cloud_storage(&self) -> &LegacyCloudStorage {
        &self.legacy_cloud_storage
    }

    /// These options with retired cloud-storage values (archive reading only).
    #[must_use]
    pub fn with_legacy_cloud_storage(mut self, legacy: LegacyCloudStorage) -> Self {
        self.legacy_cloud_storage = legacy;
        self
    }
}

/// A position in one volume's FSEvents journal.
#[derive(Clone, Debug, PartialEq, Hash, Eq)]
pub struct ScanIncrementalCheckpoint {
    /// Lowercased volume UUID.
    pub volume_uuid: String,
    pub event_id: u64,
    /// Informational; event IDs define the history boundary.
    pub captured_at_bits: u64,
}

impl ScanIncrementalCheckpoint {
    #[must_use]
    pub fn new(volume_uuid: &str, event_id: u64, captured_at: Timestamp) -> Self {
        Self {
            volume_uuid: volume_uuid.to_lowercase(),
            event_id,
            captured_at_bits: captured_at.bit_pattern(),
        }
    }

    /// When the checkpoint was taken.
    #[must_use]
    pub const fn captured_at(&self) -> Timestamp {
        Timestamp::from_reference_seconds(f64::from_bits(self.captured_at_bits))
    }
}

/// How an archive stores paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScanArchivePathMode {
    Absolute,
}

impl ScanArchivePathMode {
    #[must_use]
    pub const fn allows_archived_path_copy(self) -> bool {
        match self {
            Self::Absolute => true,
        }
    }
}

/// Which live actions an imported snapshot allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImportedSnapshotLiveActionCapability {
    Disabled,
    PathValidation,
}

/// Where and how an imported snapshot was read.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportedSnapshotContext {
    pub source_path: String,
    pub imported_at: Timestamp,
    pub path_mode: ScanArchivePathMode,
    pub live_action_capability: ImportedSnapshotLiveActionCapability,
}

/// A live scan or an imported archive.
#[derive(Clone, Debug, PartialEq)]
pub enum ScanSnapshotSource {
    Live,
    Imported(ImportedSnapshotContext),
}

impl ScanSnapshotSource {
    #[must_use]
    pub const fn is_imported(&self) -> bool {
        matches!(self, Self::Imported(_))
    }

    #[must_use]
    pub fn allows_live_path_actions(&self) -> bool {
        match self {
            Self::Live => true,
            Self::Imported(context) => {
                context.live_action_capability == ImportedSnapshotLiveActionCapability::PathValidation
            }
        }
    }

    #[must_use]
    pub const fn allows_archived_path_copy(&self) -> bool {
        match self {
            Self::Live => true,
            Self::Imported(context) => context.path_mode.allows_archived_path_copy(),
        }
    }

    #[must_use]
    pub const fn allows_file_mutation(&self) -> bool {
        matches!(self, Self::Live)
    }
}

/// Everything needed to build a [`ScanSnapshot`].
#[derive(Clone, Debug)]
pub struct SnapshotSpec<'a> {
    pub id: Option<SnapshotId>,
    pub target: ScanTarget,
    pub tree_store: FileTreeStore,
    pub started_at: Timestamp,
    pub tree_read_started_at: Option<Timestamp>,
    pub finished_at: Option<Timestamp>,
    pub scan_warnings: Vec<ScanWarning>,
    pub is_complete: bool,
    pub scan_options: Option<ScanOptions>,
    pub volume_capacity: Option<VolumeCapacitySnapshot>,
    pub source: ScanSnapshotSource,
    pub incremental_checkpoint: Option<ScanIncrementalCheckpoint>,
    pub preserving_expansions_from: Option<&'a ScanSnapshot>,
}

impl SnapshotSpec<'_> {
    /// A live, complete-or-not snapshot spec with no optional parts.
    #[must_use]
    pub fn new(
        target: ScanTarget,
        tree_store: FileTreeStore,
        started_at: Timestamp,
        finished_at: Option<Timestamp>,
        scan_warnings: Vec<ScanWarning>,
        is_complete: bool,
    ) -> Self {
        Self {
            id: None,
            target,
            tree_store,
            started_at,
            tree_read_started_at: None,
            finished_at,
            scan_warnings,
            is_complete,
            scan_options: None,
            volume_capacity: None,
            source: ScanSnapshotSource::Live,
            incremental_checkpoint: None,
            preserving_expansions_from: None,
        }
    }
}

/// One scan result.
#[derive(Clone, Debug)]
pub struct ScanSnapshot {
    pub id: SnapshotId,
    pub target: ScanTarget,
    pub tree_store: FileTreeStore,
    pub started_at: Timestamp,
    /// When reading began for the oldest part of the tree. An incremental
    /// refresh keeps unchanged parts, so this can precede `started_at`.
    pub tree_read_started_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    pub scan_warnings: Vec<ScanWarning>,
    pub is_complete: bool,
    pub scan_options: Option<ScanOptions>,
    pub volume_capacity: Option<VolumeCapacitySnapshot>,
    pub source: ScanSnapshotSource,
    /// Only live snapshots keep a checkpoint.
    pub incremental_checkpoint: Option<ScanIncrementalCheckpoint>,
    /// Expanded summary directories by node ID, with the identities of the
    /// directories each expansion opened.
    pub expanded_directories: HashMap<String, HashSet<FileIdentity>>,
}

/// Decides whether a directory belongs to a user expansion (Swift
/// `expandedDirectoryMatcher`).
#[derive(Clone, Debug)]
pub struct ExpandedDirectoryMatcher {
    store: FileTreeStore,
    memberships: HashMap<NodeIndex, HashSet<FileIdentity>>,
    ancestor_ids: HashSet<String>,
}

impl ExpandedDirectoryMatcher {
    /// Whether the directory `id` with `identity` should stay materialized.
    #[must_use]
    pub fn matches(&self, id: &str, identity: Option<&FileIdentity>) -> bool {
        let Some(identity) = identity else { return false };
        if !was_materialized_directory(&self.store, id, Some(identity)) {
            return false;
        }
        if self.ancestor_ids.contains(id) {
            return true;
        }
        let mut cursor = self.store.node_index(id);
        while let Some(index) = cursor {
            if let Some(members) = self.memberships.get(&index)
                && let Some(member) = members.get(identity)
                && !member.has_conflicting_trash_evidence(identity)
            {
                return true;
            }
            cursor = self.store.parent_index(index);
        }
        false
    }
}

fn was_materialized_directory(store: &FileTreeStore, id: &str, identity: Option<&FileIdentity>) -> bool {
    let Some(identity) = identity else { return false };
    let Some(node) = store.node_by_id(id) else {
        return false;
    };
    if !node.is_directory || node.is_auto_summarized {
        return false;
    }
    node.file_identity
        .as_ref()
        .is_some_and(|original| original == identity && !original.has_conflicting_trash_evidence(identity))
}

impl ScanSnapshot {
    /// Builds a snapshot. Expansions carry over from
    /// `preserving_expansions_from` where the new tree still has them.
    #[must_use]
    pub fn new(spec: SnapshotSpec<'_>) -> Self {
        let expanded_directories = spec
            .preserving_expansions_from
            .map(|baseline| baseline.expanded_directories_in(&spec.tree_store))
            .unwrap_or_default();
        let incremental_checkpoint = if spec.source.allows_file_mutation() {
            spec.incremental_checkpoint
        } else {
            None
        };
        Self {
            id: spec.id.unwrap_or_else(new_snapshot_id),
            target: spec.target,
            tree_store: spec.tree_store,
            started_at: spec.started_at,
            tree_read_started_at: spec.tree_read_started_at.unwrap_or(spec.started_at),
            finished_at: spec.finished_at,
            scan_warnings: spec.scan_warnings,
            is_complete: spec.is_complete,
            scan_options: spec.scan_options,
            volume_capacity: spec.volume_capacity,
            source: spec.source,
            incremental_checkpoint,
            expanded_directories,
        }
    }

    /// A spec copying this snapshot (same ID) with another tree and warnings.
    fn respec(&self, tree_store: FileTreeStore, scan_warnings: Vec<ScanWarning>) -> SnapshotSpec<'_> {
        SnapshotSpec {
            id: Some(self.id),
            target: self.target.clone(),
            tree_store,
            started_at: self.started_at,
            tree_read_started_at: Some(self.tree_read_started_at),
            finished_at: self.finished_at,
            scan_warnings,
            is_complete: self.is_complete,
            scan_options: self.scan_options.clone(),
            volume_capacity: self.volume_capacity,
            source: self.source.clone(),
            incremental_checkpoint: self.incremental_checkpoint.clone(),
            preserving_expansions_from: Some(self),
        }
    }

    /// The matcher for expanded directories, or `None` without expansions.
    #[must_use]
    pub fn expanded_directory_matcher(&self) -> Option<ExpandedDirectoryMatcher> {
        if self.expanded_directories.is_empty() {
            return None;
        }
        let mut memberships = HashMap::new();
        let mut ancestor_ids = HashSet::new();
        for (id, members) in &self.expanded_directories {
            let Some(index) = self.tree_store.node_index(id) else {
                continue;
            };
            memberships.insert(index, members.clone());
            ancestor_ids.extend(
                self.tree_store
                    .path_to(Some(id))
                    .into_iter()
                    .map(|node| node.id.clone()),
            );
        }
        Some(ExpandedDirectoryMatcher {
            store: self.tree_store.clone(),
            memberships,
            ancestor_ids,
        })
    }

    fn expanded_directories_in(&self, tree: &FileTreeStore) -> HashMap<String, HashSet<FileIdentity>> {
        if self.expanded_directories.is_empty() || tree.content_id() == self.tree_store.content_id() {
            return self.expanded_directories.clone();
        }
        let mut retained: HashMap<String, HashSet<FileIdentity>> = HashMap::new();
        for (root_id, members) in &self.expanded_directories {
            let id = if path_is_contained_in(tree.root_id(), root_id) {
                tree.root_id()
            } else {
                root_id.as_str()
            };
            let Some(node) = tree.node_by_id(id) else { continue };
            if !node.is_directory || node.is_auto_summarized {
                continue;
            }
            let Some(identity) = &node.file_identity else {
                continue;
            };
            if !members.contains(identity)
                || !was_materialized_directory(&self.tree_store, id, Some(identity))
            {
                continue;
            }
            retained
                .entry(id.to_owned())
                .or_default()
                .extend(members.iter().cloned());
        }
        retained
    }

    /// The root record.
    #[must_use]
    pub fn root(&self) -> &FileNodeRecord {
        self.tree_store.root()
    }

    /// The tree's totals.
    #[must_use]
    pub const fn aggregate_stats(&self) -> &AggregateStats {
        self.tree_store.aggregate_stats()
    }

    /// Bytes counted beyond the volume's used capacity, when significant.
    #[must_use]
    pub fn overlapping_allocated_bytes(&self) -> Option<i64> {
        volume::overlapping_allocated_bytes(&self.tree_store, self.volume_capacity.as_ref())
    }

    /// This snapshot with another ID and checkpoint.
    #[must_use]
    pub fn with_id(&self, id: SnapshotId, incremental_checkpoint: Option<ScanIncrementalCheckpoint>) -> Self {
        let mut spec = self.respec(self.tree_store.clone(), self.scan_warnings.clone());
        spec.id = Some(id);
        spec.incremental_checkpoint = incremental_checkpoint;
        Self::new(spec)
    }

    /// Removes subtrees and their warnings; `None` when nothing (or the root)
    /// would be removed.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn removing_nodes<S: AsRef<str>>(
        &self,
        ids: &[S],
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Option<Self>, Cancelled> {
        check()?;
        let removal_ids = self.tree_store.top_level_node_ids(ids);
        if removal_ids.is_empty() || removal_ids.iter().any(|id| id == self.tree_store.root_id()) {
            return Ok(None);
        }
        let store = self.tree_store.removing_subtrees(&removal_ids, &mut check)?;
        let mut warnings = Vec::with_capacity(self.scan_warnings.len());
        for warning in &self.scan_warnings {
            check()?;
            if !removal_ids
                .iter()
                .any(|id| path_is_contained_in(&warning.path, id))
            {
                warnings.push(warning.clone());
            }
        }
        Ok(Some(
            Self::new(self.respec(store, warnings)).reconciling_volume_capacity(),
        ))
    }

    /// Applies disjoint subtree rescans as one update: warnings under the
    /// replaced paths are dropped, then the new warnings are merged without
    /// duplicates. `None` when a target is unknown.
    ///
    /// # Errors
    /// [`crate::store::StoreError`] from the tree replacement, or cancellation.
    pub fn replacing_subtrees(
        &self,
        replacements: &HashMap<String, FileTreeStore>,
        additional_warnings: &[ScanWarning],
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Option<Self>, crate::store::StoreError> {
        check()?;
        if replacements.is_empty() {
            return Ok(Some(self.clone()));
        }
        let Some(store) = self.tree_store.replacing_subtrees(replacements, &mut check)? else {
            return Ok(None);
        };
        let mut retained = Vec::with_capacity(self.scan_warnings.len());
        for warning in &self.scan_warnings {
            check()?;
            if !replacements
                .keys()
                .any(|root| path_is_contained_in(&warning.path, root))
            {
                retained.push(warning.clone());
            }
        }
        let warnings = merged_warnings(&retained, additional_warnings);
        Ok(Some(Self::new(self.respec(store, warnings))))
    }

    /// [`Self::replacing_subtrees`] for one target.
    ///
    /// # Errors
    /// As [`Self::replacing_subtrees`].
    pub fn replacing_node(
        &self,
        id: &str,
        replacement: FileTreeStore,
        additional_warnings: &[ScanWarning],
        check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Option<Self>, crate::store::StoreError> {
        self.replacing_subtrees(
            &HashMap::from([(id.to_owned(), replacement)]),
            additional_warnings,
            check,
        )
    }

    /// Marks the snapshot after a subtree refresh, keeping its identity and
    /// checkpoint, and optionally reconciling volume capacity.
    #[must_use]
    pub fn updated_after_subtree_rescan(
        &self,
        finished_at: Timestamp,
        volume_capacity: Option<VolumeCapacitySnapshot>,
        reconciles_volume_capacity: bool,
    ) -> Self {
        let capacity = if self.target.kind == ScanTargetKind::Volume {
            volume_capacity.or(self.volume_capacity)
        } else {
            self.volume_capacity
        };
        let store = if reconciles_volume_capacity {
            let exclusions = self
                .scan_options
                .as_ref()
                .is_some_and(|options| !options.exclusion_patterns.is_empty())
                || volume::has_active_exclusions(&self.tree_store);
            volume::reconciled_store(&self.tree_store, &self.target, capacity.as_ref(), exclusions)
        } else {
            self.tree_store.clone()
        };
        let warnings = volume::updated_warnings(&self.scan_warnings, &store, &self.target, capacity.as_ref());
        let mut spec = self.respec(store, warnings);
        spec.finished_at = Some(finished_at);
        spec.volume_capacity = capacity;
        Self::new(spec)
    }

    /// A new snapshot (new ID) scoped to `target` inside this tree, with the
    /// warnings below it. `None` when the target is not in the tree.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn scoped(
        &self,
        target: ScanTarget,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Option<Self>, Cancelled> {
        check()?;
        let Some(store) = self.tree_store.logical_scope(&target.id, &mut check)? else {
            return Ok(None);
        };
        let mut warnings = Vec::with_capacity(self.scan_warnings.len());
        for warning in &self.scan_warnings {
            check()?;
            if path_is_contained_in(&warning.path, &target.id) {
                warnings.push(warning.clone());
            }
        }
        let mut spec = self.respec(store, warnings);
        spec.id = None;
        spec.target = target;
        Ok(Some(Self::new(spec)))
    }

    fn reconciling_volume_capacity(self) -> Self {
        if self.target.kind != ScanTargetKind::Volume
            || self.volume_capacity.is_none()
            || !volume::has_unattributed_remainder(&self.tree_store)
        {
            return self;
        }
        let store = volume::reconciled_store(
            &self.tree_store,
            &self.target,
            self.volume_capacity.as_ref(),
            volume::has_active_exclusions(&self.tree_store),
        );
        Self::new(self.respec(store, self.scan_warnings.clone()))
    }
}

/// `existing` then `additional`, dropping repeats of (category, path, message).
fn merged_warnings(existing: &[ScanWarning], additional: &[ScanWarning]) -> Vec<ScanWarning> {
    let mut seen = HashSet::new();
    existing
        .iter()
        .chain(additional)
        .filter(|warning| seen.insert((warning.category, warning.path.clone(), warning.message.clone())))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_normalize_paths_and_infer_kinds() {
        let target = ScanTarget::from_path("/.nofollow/Users/alex/./Projects/", None, None);
        assert_eq!(target.id, "/Users/alex/Projects");
        assert_eq!(target.display_name, "Projects");
        assert_eq!(target.kind, ScanTargetKind::Folder);
        let root = ScanTarget::from_path("/.resolve", None, None);
        assert_eq!((root.id.as_str(), root.kind), ("/", ScanTargetKind::Volume));
        let mounted = ["/Volumes/Data".to_owned()];
        assert_eq!(
            ScanTarget::from_path("/Volumes/Data/", None, Some(&mounted)).kind,
            ScanTargetKind::Volume
        );
    }

    #[test]
    fn containment_matches_swift() {
        assert!(path_is_contained_in("/anything", "/"));
        assert!(path_is_contained_in("/a/b", "/a"));
        assert!(path_is_contained_in("/a", "/a"));
        assert!(!path_is_contained_in("/ab", "/a"));
        assert!(path_is_contained_in("/a/\u{301}b", "/a"));
    }

    #[test]
    fn warnings_merge_without_duplicates() {
        use crate::record::WarningCategory;
        let first = ScanWarning::new("/a", "denied", WarningCategory::PermissionDenied);
        let second = ScanWarning::new("/b", "io", WarningCategory::FileSystem);
        let merged = merged_warnings(&[first.clone(), second.clone()], std::slice::from_ref(&first));
        assert_eq!(merged, vec![first, second]);
    }

    #[test]
    fn checkpoints_lowercase_volume_ids() {
        let checkpoint = ScanIncrementalCheckpoint::new("ABC-DEF", 7, Timestamp::from_reference_seconds(1.5));
        assert_eq!(checkpoint.volume_uuid, "abc-def");
        assert_eq!(checkpoint.captured_at(), Timestamp::from_reference_seconds(1.5));
    }
}
