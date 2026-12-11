//! Port of `ScanMetadataLoader.swift`: [`NodeMetadata`], the loader that
//! builds it from [`radix_fs::EntryMetadata`], the identity-preservation
//! rules of `FileIdentity`, and the per-volume capability caches.
//!
//! Swift has two metadata paths:
//!
//! - bulk enumeration (`BulkDirectoryEnumerator.materializedEntry`), which
//!   takes everything from `getattrlistbulk`; the Rust form is
//!   [`ScanMetadataLoader::entry_metadata`];
//! - Foundation (`ScanMetadataLoader.metadata(for:)`), used for the scan root
//!   and for entries without prefetched metadata; the Rust form is
//!   [`ScanMetadataLoader::metadata`], which reads `lstat`-equivalent
//!   metadata through [`FileSystem::metadata`] and adds what only Foundation
//!   knows through injectable providers.
//!
//! # Foundation seams
//!
//! | Swift input | Rust seam | Default |
//! |---|---|---|
//! | `URLResourceValues.isPackage` | [`PackageClassifier`] with a [`crate::package::FoundationPackageProvider`] | not a package |
//! | `fileResourceIdentifier` + `creationDate` | [`ResourceIdentityProvider`] | none: the file-system identity is used |
//! | `volumeAvailableCapacityForImportantUsage` | [`ImportantUsageCapacityProvider`] | the backend's value, else none |
//! | `volumeSupportsHardLinks` | [`LinkCountProbe`] | unknown |
//! | `getattrlist` clone probe | [`CloneProbe`] | unknown |

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::{Arc, Mutex};

use radix_core::path::{has_character_prefix, standardized_path};
use radix_core::record::{
    CloneIdentity, FileIdentity, FileNodeRecord, RecordSpec, ResourceEvidence, Timestamp,
};
use radix_core::shared_allocation::{EntryAllocation, SharedAllocationClaim, claim_for_entry};
use radix_core::snapshot::ScanTarget;
use radix_core::volume::VolumeCapacitySnapshot;
use radix_fs::{EntryMetadata, FileSystem};
use unicode_segmentation::UnicodeSegmentation;

use crate::diagnostics::ScanDiagnostics;
use crate::package::{ClassificationSource, PackageClassifier};
use crate::policy::FirmlinkRoots;

/// Darwin's `SF_DATALESS` file flag.
pub const SF_DATALESS: u32 = 0x4000_0000;

/// Swift `ScanMetadataLoader.isDataless(fileFlags:)`.
#[must_use]
pub const fn is_dataless(file_flags: Option<u32>) -> bool {
    match file_flags {
        Some(flags) => flags & SF_DATALESS != 0,
        None => false,
    }
}

// MARK: - NodeMetadata

/// Swift `NodeMetadata`: what the scanner knows about one item.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeMetadata {
    pub is_directory: bool,
    pub is_package: bool,
    pub is_symbolic_link: bool,
    /// Content not materialized locally (cloud placeholder).
    pub is_dataless: bool,
    pub logical_size: i64,
    pub allocated_size: i64,
    /// The data fork, within `0..=allocated_size`.
    pub data_allocated_size: i64,
    pub last_modified: Option<Timestamp>,
    pub is_readable: bool,
    pub volume_capacity: Option<VolumeCapacitySnapshot>,
    pub file_identity: Option<FileIdentity>,
    pub is_mount_point: bool,
    pub link_count: u64,
    pub clone_identity: Option<CloneIdentity>,
    pub may_share_data_blocks: bool,
}

/// Inputs for [`NodeMetadata::new`], with Swift's defaults.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeMetadataSpec {
    pub is_directory: bool,
    pub is_package: bool,
    pub is_symbolic_link: bool,
    pub is_dataless: bool,
    pub logical_size: i64,
    pub allocated_size: i64,
    /// Defaults to `allocated_size`.
    pub data_allocated_size: Option<i64>,
    pub last_modified: Option<Timestamp>,
    pub is_readable: bool,
    pub volume_capacity: Option<VolumeCapacitySnapshot>,
    pub file_identity: Option<FileIdentity>,
    pub is_mount_point: bool,
    pub link_count: u64,
    pub clone_identity: Option<CloneIdentity>,
    pub may_share_data_blocks: bool,
}

impl Default for NodeMetadataSpec {
    fn default() -> Self {
        Self {
            is_directory: false,
            is_package: false,
            is_symbolic_link: false,
            is_dataless: false,
            logical_size: 0,
            allocated_size: 0,
            data_allocated_size: None,
            last_modified: None,
            is_readable: true,
            volume_capacity: None,
            file_identity: None,
            is_mount_point: false,
            link_count: 1,
            clone_identity: None,
            may_share_data_blocks: false,
        }
    }
}

impl NodeMetadata {
    /// Swift's initializer: the data allocation defaults to the allocated
    /// size and is clamped to `0..=max(allocated_size, 0)`.
    #[must_use]
    pub fn new(spec: NodeMetadataSpec) -> Self {
        let data_allocated_size = spec
            .data_allocated_size
            .unwrap_or(spec.allocated_size)
            .max(0)
            .min(spec.allocated_size.max(0));
        Self {
            is_directory: spec.is_directory,
            is_package: spec.is_package,
            is_symbolic_link: spec.is_symbolic_link,
            is_dataless: spec.is_dataless,
            logical_size: spec.logical_size,
            allocated_size: spec.allocated_size,
            data_allocated_size,
            last_modified: spec.last_modified,
            is_readable: spec.is_readable,
            volume_capacity: spec.volume_capacity,
            file_identity: spec.file_identity,
            is_mount_point: spec.is_mount_point,
            link_count: spec.link_count,
            clone_identity: spec.clone_identity,
            may_share_data_blocks: spec.may_share_data_blocks,
        }
    }

    /// The allocation facts for shared-allocation claims.
    #[must_use]
    pub fn entry_allocation(&self) -> EntryAllocation<'_> {
        EntryAllocation {
            is_directory: self.is_directory,
            is_symbolic_link: self.is_symbolic_link,
            link_count: self.link_count,
            file_identity: self.file_identity.as_ref(),
            clone_identity: self.clone_identity,
            allocated_size: self.allocated_size,
            data_allocated_size: self.data_allocated_size,
        }
    }

    /// Swift `SharedAllocationDeduplicator.claim(for:ownerNodeID:path:)`.
    #[must_use]
    pub fn shared_allocation_claim(
        &self,
        owner_node_id: &str,
        path: impl FnOnce() -> String,
    ) -> Option<SharedAllocationClaim> {
        claim_for_entry(&self.entry_allocation(), owner_node_id, path)
    }

    /// Swift `ScanEngine.makeFileNode(url:metadata:)`: the leaf record for
    /// the item at `path`.
    #[must_use]
    pub fn file_node(&self, path: &str) -> FileNodeRecord {
        FileNodeRecord::new(RecordSpec {
            id: path.to_owned(),
            path: path.to_owned(),
            name: ScanTarget::display_name_for(path),
            is_directory: self.is_directory,
            is_symbolic_link: self.is_symbolic_link,
            allocated_size: self.allocated_size,
            unduplicated_allocated_size: None,
            data_allocated_size: Some(self.data_allocated_size),
            logical_size: self.logical_size,
            descendant_file_count: i64::from(!(self.is_directory || self.is_symbolic_link)),
            last_modified: self.last_modified,
            file_identity: self.file_identity.clone(),
            link_count: self.link_count,
            clone_identity: self.clone_identity,
            may_share_data_blocks: self.may_share_data_blocks,
            is_package: self.is_package,
            is_accessible: self.is_readable,
            is_self_accessible: self.is_readable,
            is_synthetic: false,
            is_auto_summarized: false,
        })
    }
}

// MARK: - Identity preservation

/// The identity-merging rules of Swift's `FileIdentity` extension.
pub trait FileIdentityExt: Sized {
    /// Swift `preservingScanDevice(from:)`: a resource identity gains the
    /// `lstat` device when the `lstat` identity names the same file.
    /// Prefetched metadata and `lstat` may observe different files.
    #[must_use]
    fn preserving_scan_device(self, status_identity: Option<&FileIdentity>) -> Self;

    /// Swift `preservingResourceIdentity(from:isDirectory:)`: a device/inode
    /// identity keeps the prefetched resource identifier as Trash evidence,
    /// or yields to the resource identity when they name different files.
    #[must_use]
    fn preserving_resource_identity(
        self,
        resource_identity: Option<&FileIdentity>,
        is_directory: bool,
    ) -> Self;
}

impl FileIdentityExt for FileIdentity {
    fn preserving_scan_device(self, status_identity: Option<&FileIdentity>) -> Self {
        let Self::ResourceIdentifier { birth_time, .. } = &self else {
            return self;
        };
        let birth_time = *birth_time;
        let Some(status @ Self::FileSystem { device, inode, .. }) = status_identity else {
            return self;
        };
        if self.darwin_identity().map(|identity| identity.file_id) != Some(*inode)
            || self.has_conflicting_trash_evidence(status)
        {
            return self;
        }
        let device = *device;
        match self {
            Self::ResourceIdentifier { data, .. } => Self::ResourceIdentifier {
                data,
                scan_device: Some(device),
                birth_time,
            },
            other @ Self::FileSystem { .. } => other,
        }
    }

    fn preserving_resource_identity(
        self,
        resource_identity: Option<&FileIdentity>,
        is_directory: bool,
    ) -> Self {
        let Self::FileSystem {
            device,
            inode,
            resource_evidence,
            ..
        } = &self
        else {
            return self;
        };
        let (device, inode) = (*device, *inode);
        let identifier = resource_identity.and_then(FileIdentity::trash_resource_identifier);
        let (Some(resource_identity), Some(identifier)) = (resource_identity, identifier) else {
            // Swift rebuilds the identity without its birth time here.
            return Self::FileSystem {
                device,
                inode,
                resource_evidence: resource_evidence.clone(),
                birth_time: None,
            };
        };
        // On some volumes a directory's resource ID and stat inode have separate namespaces.
        if !is_directory
            && (resource_identity
                .darwin_identity()
                .map(|identity| identity.file_id)
                != Some(inode)
                || self.has_conflicting_trash_evidence(resource_identity))
        {
            return resource_identity.clone();
        }
        Self::FileSystem {
            device,
            inode,
            resource_evidence: Some(ResourceEvidence::Identifier(identifier.to_vec())),
            birth_time: resource_identity.birth_time(),
        }
    }
}

// MARK: - Volume capability caches

/// Thread-safe lookup of capabilities that are constant for every item on
/// a mounted volume (Swift `VolumeCapabilityCache`).
#[derive(Debug, Default)]
struct VolumeCapabilityCache {
    value_by_root_path: Mutex<HashMap<String, bool>>,
}

impl VolumeCapabilityCache {
    fn value(&self, path: &str) -> Option<bool> {
        let path = normalized_cache_path(path);
        let mounted_root = inferred_mounted_root(&path);
        let values = self
            .value_by_root_path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut result: Option<(usize, bool)> = None;
        for (root, value) in values.iter() {
            if !cache_contains(&path, root)
                || mounted_root
                    .as_deref()
                    .is_some_and(|mounted| !cache_contains(root, mounted))
            {
                continue;
            }
            let length = root.graphemes(true).count();
            if result.is_none_or(|(best, _)| length > best) {
                result = Some((length, *value));
            }
        }
        result.map(|(_, value)| value)
    }

    fn store(&self, value: bool, path: &str, volume_root_path: Option<&str>) {
        let path = normalized_cache_path(path);
        let Some(root) = volume_root_path
            .map(normalized_cache_path)
            .or_else(|| inferred_mounted_root(&path))
        else {
            return;
        };
        self.value_by_root_path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(root, value);
    }
}

fn cache_contains(path: &str, root: &str) -> bool {
    if root == "/" {
        path.starts_with('/')
    } else {
        path == root || has_character_prefix(path, &format!("{root}/"))
    }
}

fn inferred_mounted_root(path: &str) -> Option<String> {
    let mut components = path.split('/').filter(|component| !component.is_empty());
    match (components.next(), components.next()) {
        (Some("Volumes"), Some(volume)) => Some(format!("/Volumes/{volume}")),
        _ => None,
    }
}

/// Normalizes a cache key without probing whether the path is a directory.
fn normalized_cache_path(path: &str) -> String {
    standardized_path(path)
}

/// Swift `LinkCountCapabilityCache.ProbeResult`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkCountProbeResult {
    pub volume_root_path: Option<String>,
    pub supports_hard_links: Option<bool>,
    /// The probe's error, for diagnostics.
    pub error_description: Option<String>,
}

/// Foundation's `volumeURL` and `volumeSupportsHardLinks` for a path.
/// The default reports both as unknown.
pub type LinkCountProbe = Arc<dyn Fn(&str) -> LinkCountProbeResult + Send + Sync>;

/// Swift `LinkCountCapabilityCache`: whether a file without a link count
/// needs an `lstat` to find hard links, cached per volume.
///
/// The trait-based backends always report a link count, so the loader does
/// not need this; it is kept for backends or callers whose metadata can
/// lack one.
#[derive(Clone)]
pub struct LinkCountCapabilityCache {
    probe: LinkCountProbe,
    cache: Arc<VolumeCapabilityCache>,
}

impl fmt::Debug for LinkCountCapabilityCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkCountCapabilityCache")
            .field("cache", &self.cache)
            .finish_non_exhaustive()
    }
}

impl Default for LinkCountCapabilityCache {
    fn default() -> Self {
        Self::new(Arc::new(|_| LinkCountProbeResult::default()))
    }
}

impl LinkCountCapabilityCache {
    #[must_use]
    pub fn new(probe: LinkCountProbe) -> Self {
        Self {
            probe,
            cache: Arc::default(),
        }
    }

    /// Whether a file at `path` whose link count is missing needs an
    /// `lstat`: unless its volume is known not to support hard links.
    pub fn requires_file_system_info_when_link_count_missing(
        &self,
        path: &str,
        diagnostics: Option<&ScanDiagnostics>,
    ) -> bool {
        if let Some(cached) = self.cache.value(path) {
            return cached;
        }
        let start = diagnostics.map(ScanDiagnostics::start);
        let probe = (self.probe)(path);
        let requires = probe.supports_hard_links != Some(false);
        self.cache
            .store(requires, path, probe.volume_root_path.as_deref());
        if let (Some(diagnostics), Some(start)) = (diagnostics, start) {
            let mut fields = vec![
                format!(
                    "supports_hard_links={}",
                    probe
                        .supports_hard_links
                        .map_or_else(|| "unknown".to_owned(), |value| value.to_string())
                ),
                format!("fallback_lstat={requires}"),
            ];
            if let Some(root) = &probe.volume_root_path {
                fields.push(format!("volume={root}"));
            }
            if let Some(error) = &probe.error_description {
                fields.push(format!("error={error}"));
            }
            diagnostics.record(
                "metadata.link_count_capability_probe",
                path,
                start,
                None,
                Some(fields.join(" ")),
            );
        }
        requires
    }
}

/// Swift `CloneMappingCapabilityCache.ProbeResult`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CloneProbeResult {
    pub identity: Option<CloneIdentity>,
    pub may_share_data_blocks: bool,
    /// Whether the volume exposes clone mapping, when known.
    pub supports_clone_mapping: Option<bool>,
}

/// The per-file clone probe (Swift `getattrlist` with `ATTR_CMNEXT_CLONEID`).
/// The default reports support as unknown.
pub type CloneProbe = Arc<dyn Fn(&str) -> CloneProbeResult + Send + Sync>;

/// Foundation's `volumeURL` path for a path; the default is unknown.
pub type VolumeRootProvider = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Swift `CloneMappingCapabilityCache`: skips clone probes on volumes that do
/// not expose clone mapping. Supported volumes still need one probe per
/// regular file, because the clone identity is file-specific.
#[derive(Clone)]
pub struct CloneMappingCapabilityCache {
    probe: CloneProbe,
    volume_root: VolumeRootProvider,
    cache: Arc<VolumeCapabilityCache>,
}

impl fmt::Debug for CloneMappingCapabilityCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CloneMappingCapabilityCache")
            .field("cache", &self.cache)
            .finish_non_exhaustive()
    }
}

impl Default for CloneMappingCapabilityCache {
    fn default() -> Self {
        Self::new(Arc::new(|_| CloneProbeResult::default()), Arc::new(|_| None))
    }
}

impl CloneMappingCapabilityCache {
    #[must_use]
    pub fn new(probe: CloneProbe, volume_root: VolumeRootProvider) -> Self {
        Self {
            probe,
            volume_root,
            cache: Arc::default(),
        }
    }

    /// The clone identity and shared-blocks flag of the file at `path`.
    #[must_use]
    pub fn clone_metadata(&self, path: &str) -> (Option<CloneIdentity>, bool) {
        let cached_support = self.cache.value(path);
        if cached_support == Some(false) {
            return (None, false);
        }
        let probe = (self.probe)(path);
        if cached_support.is_none()
            && let Some(supports) = probe.supports_clone_mapping
        {
            self.cache
                .store(supports, path, (self.volume_root)(path).as_deref());
        }
        (probe.identity, probe.may_share_data_blocks)
    }
}

// MARK: - Loader

/// Foundation's resource identity of a path: `fileResourceIdentifier` with
/// `creationDate` as the birth time, as a
/// [`FileIdentity::ResourceIdentifier`]. The macOS platform layer provides
/// it; without a provider, the loader keeps the file-system identity, which
/// is what Swift's bulk path reports.
pub type ResourceIdentityProvider = Arc<dyn Fn(&str) -> Option<FileIdentity> + Send + Sync>;

/// Foundation's `volumeAvailableCapacityForImportantUsage` for a path, used
/// when the backend's [`radix_fs::VolumeCapacity`] lacks it. The default is
/// unknown.
pub type ImportantUsageCapacityProvider = Arc<dyn Fn(&str) -> Option<i64> + Send + Sync>;

/// Swift `ScanMetadataLoader`. Cheap to clone and shareable across workers.
#[derive(Clone)]
pub struct ScanMetadataLoader {
    diagnostics: Option<Arc<ScanDiagnostics>>,
    package_classifier: PackageClassifier,
    resource_identity: Option<ResourceIdentityProvider>,
    important_usage_capacity: ImportantUsageCapacityProvider,
    clone_mapping: Option<CloneMappingCapabilityCache>,
    firmlinks: Arc<FirmlinkRoots>,
}

impl fmt::Debug for ScanMetadataLoader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScanMetadataLoader")
            .field("package_classifier", &self.package_classifier)
            .field("has_resource_identity", &self.resource_identity.is_some())
            .field("clone_mapping", &self.clone_mapping)
            .field("firmlinks", &self.firmlinks)
            .finish_non_exhaustive()
    }
}

impl Default for ScanMetadataLoader {
    fn default() -> Self {
        Self {
            diagnostics: None,
            package_classifier: PackageClassifier::default(),
            resource_identity: None,
            important_usage_capacity: Arc::new(|_| None),
            clone_mapping: None,
            firmlinks: FirmlinkRoots::system(),
        }
    }
}

impl ScanMetadataLoader {
    /// A loader with the default providers and the system's firmlinks.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records timings into `diagnostics`.
    #[must_use]
    pub fn with_diagnostics(mut self, diagnostics: Option<Arc<ScanDiagnostics>>) -> Self {
        self.diagnostics = diagnostics;
        self
    }

    #[must_use]
    pub fn with_package_classifier(mut self, classifier: PackageClassifier) -> Self {
        self.package_classifier = classifier;
        self
    }

    #[must_use]
    pub fn with_resource_identity(mut self, provider: ResourceIdentityProvider) -> Self {
        self.resource_identity = Some(provider);
        self
    }

    #[must_use]
    pub fn with_important_usage_capacity(mut self, provider: ImportantUsageCapacityProvider) -> Self {
        self.important_usage_capacity = provider;
        self
    }

    /// Probes clone identities through `cache` for files whose backend
    /// metadata has none.
    #[must_use]
    pub fn with_clone_mapping(mut self, cache: CloneMappingCapabilityCache) -> Self {
        self.clone_mapping = Some(cache);
        self
    }

    #[must_use]
    pub fn with_firmlinks(mut self, firmlinks: Arc<FirmlinkRoots>) -> Self {
        self.firmlinks = firmlinks;
        self
    }

    /// The diagnostics this loader records into.
    #[must_use]
    pub fn diagnostics(&self) -> Option<&ScanDiagnostics> {
        self.diagnostics.as_deref()
    }

    /// The shared diagnostics handle, for components that record into the
    /// same report (the summarizer).
    #[must_use]
    pub fn diagnostics_handle(&self) -> Option<Arc<ScanDiagnostics>> {
        self.diagnostics.clone()
    }

    /// The startup-volume firmlink roots.
    #[must_use]
    pub fn firmlinks(&self) -> &FirmlinkRoots {
        &self.firmlinks
    }

    /// Swift `metadata(for:includeVolumeDetails:)`: reads the item at `path`
    /// without following a final symlink.
    ///
    /// # Errors
    /// The file system's metadata error.
    pub fn metadata<F: FileSystem + ?Sized>(
        &self,
        fs: &F,
        path: &str,
        include_volume_details: bool,
    ) -> io::Result<NodeMetadata> {
        let start = self.diagnostics.as_ref().map(|diagnostics| diagnostics.start());
        let entry = match fs.metadata(path) {
            Ok(entry) => {
                self.record("metadata.resource_values", path, start, None);
                entry
            }
            Err(error) => {
                self.record(
                    "metadata.resource_values.error",
                    path,
                    start,
                    Some(format!(
                        "error={}",
                        crate::warnings::diagnostic_error_description(&error)
                    )),
                );
                return Err(error);
            }
        };
        Ok(self.prefetched_metadata(fs, path, &entry, include_volume_details, true))
    }

    /// Swift `metadata(for:prefetchedResourceValues:...)`: Foundation-path
    /// metadata from an already read `entry`.
    ///
    /// Identity rules, as Swift: a symlink takes the `lstat` identity and
    /// link count (when `loads_symbolic_link_file_system_info`); a directory
    /// prefers the `lstat` identity; a hard-linked file prefers it too; any
    /// other file keeps its resource identity. The result then merges the
    /// resource identifier as evidence and the `lstat` device.
    pub fn prefetched_metadata<F: FileSystem + ?Sized>(
        &self,
        fs: &F,
        path: &str,
        entry: &EntryMetadata,
        include_volume_details: bool,
        loads_symbolic_link_file_system_info: bool,
    ) -> NodeMetadata {
        let is_directory = entry.is_directory;
        let is_symbolic_link = entry.is_symbolic_link;
        let is_package = is_directory && self.is_package_directory(fs, path, entry.finder_package_flag);
        let status_identity = entry.file_identity.as_ref();
        let resource_identity = self
            .resource_identity
            .as_ref()
            .and_then(|provider| provider(path));
        let has_resource_provider = self.resource_identity.is_some();

        let file_identity = if is_symbolic_link {
            if loads_symbolic_link_file_system_info {
                entry.file_identity.clone()
            } else {
                resource_identity.clone()
            }
        } else if (is_directory && loads_symbolic_link_file_system_info)
            || (!is_directory && entry.link_count > 1)
        {
            entry.file_identity.clone().or_else(|| resource_identity.clone())
        } else if has_resource_provider {
            resource_identity.clone()
        } else {
            // No Foundation: keep the bulk path's device/inode identity.
            entry.file_identity.clone()
        };
        let link_count = if is_directory { 1 } else { entry.link_count.max(1) };
        let file_identity = file_identity.map(|identity| {
            identity
                .preserving_resource_identity(resource_identity.as_ref(), is_directory && !is_symbolic_link)
                .preserving_scan_device(status_identity)
        });

        let (clone_identity, may_share_data_blocks) = if is_directory || is_symbolic_link {
            (None, false)
        } else {
            match &self.clone_mapping {
                Some(cache) if entry.clone_identity.is_none() => cache.clone_metadata(path),
                _ => (entry.clone_identity, entry.may_share_data_blocks),
            }
        };

        let volume_capacity = if include_volume_details {
            fs.volume_capacity(path)
                .ok()
                .map(|capacity| VolumeCapacitySnapshot {
                    total_capacity: capacity.total,
                    available_capacity: capacity.available,
                    available_capacity_for_important_usage: capacity
                        .available_for_important_usage
                        .or_else(|| (self.important_usage_capacity)(path)),
                })
        } else {
            None
        };

        NodeMetadata::new(NodeMetadataSpec {
            is_directory,
            is_package,
            is_symbolic_link,
            is_dataless: entry.is_dataless,
            logical_size: entry.logical_size,
            allocated_size: entry.allocated_size,
            data_allocated_size: Some(entry.data_allocated_size),
            last_modified: entry.last_modified,
            is_readable: entry.is_readable,
            volume_capacity,
            file_identity,
            // Foundation metadata never reports mount points.
            is_mount_point: false,
            link_count,
            clone_identity,
            may_share_data_blocks,
        })
    }

    /// Swift `atomicSummaryMetadata(for:prefetchedResourceValues:)`: like
    /// [`Self::prefetched_metadata`], without the symlink `lstat` identity.
    pub fn atomic_summary_metadata<F: FileSystem + ?Sized>(
        &self,
        fs: &F,
        path: &str,
        entry: &EntryMetadata,
    ) -> NodeMetadata {
        self.prefetched_metadata(fs, path, entry, false, false)
    }

    /// Swift `BulkDirectoryEnumerator.materializedEntry`: the metadata of a
    /// listed child named `name` at `path`.
    ///
    /// A mount point's listing describes the covered directory, and a
    /// firmlink's listing describes the sealed volume; opening either reaches
    /// another object, so its identity is read from the path instead.
    pub fn entry_metadata<F: FileSystem + ?Sized>(
        &self,
        fs: &F,
        path: &str,
        name: &str,
        entry: &EntryMetadata,
        loads_package_metadata: bool,
    ) -> NodeMetadata {
        let is_package = entry.is_directory
            && loads_package_metadata
            && self.is_package_directory(fs, path, entry.finder_package_flag);
        let opens_another_object =
            entry.is_mount_point || (entry.is_directory && self.firmlinks.is_root_named(path, name));
        let file_identity = if opens_another_object {
            self.file_system_identity(fs, path).ok()
        } else {
            entry.file_identity.clone()
        };
        NodeMetadata::new(NodeMetadataSpec {
            is_directory: entry.is_directory,
            is_package,
            is_symbolic_link: entry.is_symbolic_link,
            // Swift's enumerator drops dataless entries before this point.
            is_dataless: entry.is_dataless,
            logical_size: entry.logical_size,
            allocated_size: entry.allocated_size,
            data_allocated_size: Some(entry.data_allocated_size),
            last_modified: entry.last_modified,
            is_readable: entry.is_readable,
            volume_capacity: None,
            file_identity,
            is_mount_point: entry.is_mount_point,
            link_count: entry.link_count,
            clone_identity: entry.clone_identity,
            may_share_data_blocks: entry.may_share_data_blocks,
        })
    }

    /// Swift `isPackageDirectory(at:hasFinderPackageFlag:)`.
    pub fn is_package_directory<F: FileSystem + ?Sized>(
        &self,
        fs: &F,
        path: &str,
        has_finder_package_flag: Option<bool>,
    ) -> bool {
        let start = self.diagnostics.as_ref().map(|diagnostics| diagnostics.start());
        let classification = self
            .package_classifier
            .classification(fs, path, has_finder_package_flag);
        let operation = match classification.source {
            ClassificationSource::Foundation => "metadata.package",
            ClassificationSource::FastNegative => "metadata.package.fast_negative",
            ClassificationSource::FinderInfo => "metadata.package.finder_info",
        };
        self.record(operation, path, start, None);
        classification.is_package
    }

    /// Swift `fileSystemIdentity(at:)`: the current device/inode identity of
    /// `path`, used to protect path-based work from replacement.
    ///
    /// # Errors
    /// `ESTALE` when the identity cannot be read or is not a device/inode pair.
    pub fn file_system_identity<F: FileSystem + ?Sized>(
        &self,
        fs: &F,
        path: &str,
    ) -> io::Result<FileIdentity> {
        let start = self.diagnostics.as_ref().map(|diagnostics| diagnostics.start());
        let identity = fs.metadata(path).ok().and_then(|entry| entry.file_identity);
        self.record("metadata.lstat", path, start, None);
        identity
            .filter(FileIdentity::is_file_system_identity)
            .ok_or_else(stale_file_system_identity_error)
    }

    /// Swift `validateFileSystemIdentity(_:at:)`: best-effort callers pass
    /// `None`; protected callers fail closed when `path` no longer names the
    /// object they discovered.
    ///
    /// # Errors
    /// `ESTALE` when the identity is missing or different.
    pub fn validate_file_system_identity<F: FileSystem + ?Sized>(
        &self,
        fs: &F,
        expected_identity: Option<&FileIdentity>,
        path: &str,
    ) -> io::Result<()> {
        let Some(expected) = expected_identity.filter(|identity| identity.is_file_system_identity()) else {
            return Ok(());
        };
        if self.file_system_identity(fs, path)? == *expected {
            Ok(())
        } else {
            Err(stale_file_system_identity_error())
        }
    }

    /// Swift `datalessStatus(at:)`: the `lstat` metadata when the item is dataless.
    pub fn dataless_status<F: FileSystem + ?Sized>(&self, fs: &F, path: &str) -> Option<EntryMetadata> {
        fs.metadata(path).ok().filter(|entry| entry.is_dataless)
    }

    fn record(&self, operation: &str, path: &str, start: Option<std::time::Instant>, detail: Option<String>) {
        if let (Some(diagnostics), Some(start)) = (&self.diagnostics, start) {
            diagnostics.record(operation, path, start, None, detail);
        }
    }
}

fn stale_file_system_identity_error() -> io::Error {
    io::Error::from_raw_os_error(libc::ESTALE)
}
