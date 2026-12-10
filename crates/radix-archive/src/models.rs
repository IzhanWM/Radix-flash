//! Archive data model (port of `ScanArchiveModels.swift`).
//!
//! Field names, defaults and version numbers follow the Swift `Codable`
//! types. Decoding mirrors `JSONDecoder` (required keys, `decodeIfPresent`
//! defaults, unknown keys ignored); encoding goes through [`crate::json`] so
//! the bytes match `JSONEncoder`.

use std::collections::HashMap;
use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use radix_core::record::RecordSpec;
use radix_core::snapshot::{
    LegacyCloudStorage, ScanArchivePathMode, ScanOptions, ScanTarget, ScanTargetKind,
};
use radix_core::text::swift_string_cmp;
use radix_core::volume::VolumeCapacitySnapshot;
use radix_core::{
    AggregateStats, CloneIdentity, FileIdentity, FileNodeRecord, ResourceEvidence, ScanWarning, Timestamp,
    WarningCategory,
};
use serde::Deserialize;
use serde::de::{self, Deserializer, MapAccess, Visitor};

use crate::error::ScanArchiveError;
use crate::json::{self, Json, ObjectBuilder};

/// The format identifier stored in every manifest.
pub const FORMAT_IDENTIFIER: &str = "dev.colinkim.radix.scan";

/// Swift `String ==`: canonical equivalence.
pub(crate) fn swift_eq(lhs: &str, rhs: &str) -> bool {
    lhs == rhs || swift_string_cmp(lhs, rhs).is_eq()
}

/// `URL(filePath: path, directoryHint: ...).path`: relative paths resolve
/// against the current directory and a trailing slash is dropped. The rest
/// of the path is kept verbatim (no `.`/`..` or `//` processing).
pub(crate) fn file_url_path(path: &str) -> String {
    let mut absolute = if path.starts_with('/') {
        path.to_owned()
    } else {
        let current =
            std::env::current_dir().map_or_else(|_| "/".to_owned(), |dir| dir.to_string_lossy().into_owned());
        let separator = if current.ends_with('/') { "" } else { "/" };
        format!("{current}{separator}{path}")
    };
    if absolute.len() > 1 && absolute.ends_with('/') {
        absolute.pop();
    }
    absolute
}

/// `URL.lastPathComponent` for a file path.
pub(crate) fn last_path_component(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return if path.is_empty() { "" } else { "/" };
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

/// `parent.url.appending(path: component).path`.
pub(crate) fn appending_component(parent_path: &str, component: &str) -> String {
    if parent_path.ends_with('/') {
        format!("{parent_path}{component}")
    } else {
        format!("{parent_path}/{component}")
    }
}

fn de_timestamp<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Timestamp, D::Error> {
    let text = String::deserialize(deserializer)?;
    json::parse_iso8601(&text)
        .ok_or_else(|| de::Error::custom("Expected date string to be ISO8601-formatted."))
}

fn de_optional_timestamp<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Timestamp>, D::Error> {
    Option::<String>::deserialize(deserializer)?
        .map(|text| {
            json::parse_iso8601(&text)
                .ok_or_else(|| de::Error::custom("Expected date string to be ISO8601-formatted."))
        })
        .transpose()
}

fn de_uuid<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u128, D::Error> {
    let text = String::deserialize(deserializer)?;
    json::parse_uuid(&text).ok_or_else(|| {
        de::Error::custom(format!(
            "Attempted to decode UUID from invalid UUID string: {text}"
        ))
    })
}

fn de_target_kind<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ScanTargetKind, D::Error> {
    match String::deserialize(deserializer)?.as_str() {
        "folder" => Ok(ScanTargetKind::Folder),
        "volume" => Ok(ScanTargetKind::Volume),
        other => Err(de::Error::custom(format!(
            "Cannot initialize ScanTargetKind from invalid String value {other}"
        ))),
    }
}

fn de_path_mode<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ScanArchivePathMode, D::Error> {
    match String::deserialize(deserializer)?.as_str() {
        "absolute" => Ok(ScanArchivePathMode::Absolute),
        other => Err(de::Error::custom(format!(
            "Cannot initialize ScanArchivePathMode from invalid String value {other}"
        ))),
    }
}

fn path_mode_raw(mode: ScanArchivePathMode) -> &'static str {
    match mode {
        ScanArchivePathMode::Absolute => "absolute",
    }
}

/// Wire form of `ScanOptions` (synthesized `Codable`: non-optional
/// properties are required even though they have defaults).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScanOptionsWire {
    include_hidden_files: bool,
    treat_packages_as_directories: bool,
    auto_summarize_directories: bool,
    exclusion_patterns: Vec<String>,
    exclusion_root_path: Option<String>,
    auto_summarize_min_file_count: Option<i64>,
    auto_summarize_max_average_file_size: Option<i64>,
    auto_summarize_min_depth_for_summarization: Option<i64>,
    atomic_summary_worker_limit: Option<i64>,
    directory_classification_worker_limit: Option<i64>,
    directory_traversal_worker_limit: Option<i64>,
    include_cloud_storage: Option<bool>,
    cloud_storage_root_path: Option<String>,
    #[serde(rename = "iCloudDriveRootPath")]
    icloud_drive_root_path: Option<String>,
}

fn de_scan_options<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<ScanOptions>, D::Error> {
    let Some(wire) = Option::<ScanOptionsWire>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let mut options = ScanOptions::default();
    options.include_hidden_files = wire.include_hidden_files;
    options.treat_packages_as_directories = wire.treat_packages_as_directories;
    options.auto_summarize_directories = wire.auto_summarize_directories;
    options.exclusion_patterns = wire.exclusion_patterns;
    options.exclusion_root_path = wire.exclusion_root_path;
    options.auto_summarize_min_file_count = wire.auto_summarize_min_file_count;
    options.auto_summarize_max_average_file_size = wire.auto_summarize_max_average_file_size;
    options.auto_summarize_min_depth_for_summarization = wire.auto_summarize_min_depth_for_summarization;
    options.atomic_summary_worker_limit = wire.atomic_summary_worker_limit;
    options.directory_classification_worker_limit = wire.directory_classification_worker_limit;
    options.directory_traversal_worker_limit = wire.directory_traversal_worker_limit;
    let options = options.with_legacy_cloud_storage(LegacyCloudStorage {
        include_cloud_storage: wire.include_cloud_storage,
        cloud_storage_root_path: wire.cloud_storage_root_path,
        icloud_drive_root_path: wire.icloud_drive_root_path,
    });
    Ok(Some(options))
}

/// `ScanOptions` in its synthesized encoding order.
pub(crate) fn scan_options_json(options: &ScanOptions) -> Json {
    let legacy = options.legacy_cloud_storage();
    ObjectBuilder::new()
        .field("includeHiddenFiles", options.include_hidden_files)
        .field(
            "treatPackagesAsDirectories",
            options.treat_packages_as_directories,
        )
        .field("autoSummarizeDirectories", options.auto_summarize_directories)
        .field(
            "exclusionPatterns",
            options
                .exclusion_patterns
                .iter()
                .map(Json::from)
                .collect::<Vec<_>>(),
        )
        .optional("exclusionRootPath", options.exclusion_root_path.as_ref())
        .optional("autoSummarizeMinFileCount", options.auto_summarize_min_file_count)
        .optional(
            "autoSummarizeMaxAverageFileSize",
            options.auto_summarize_max_average_file_size,
        )
        .optional(
            "autoSummarizeMinDepthForSummarization",
            options.auto_summarize_min_depth_for_summarization,
        )
        .optional("atomicSummaryWorkerLimit", options.atomic_summary_worker_limit)
        .optional(
            "directoryClassificationWorkerLimit",
            options.directory_classification_worker_limit,
        )
        .optional(
            "directoryTraversalWorkerLimit",
            options.directory_traversal_worker_limit,
        )
        .optional("includeCloudStorage", legacy.include_cloud_storage)
        .optional("cloudStorageRootPath", legacy.cloud_storage_root_path.as_ref())
        .optional("iCloudDriveRootPath", legacy.icloud_drive_root_path.as_ref())
        .build()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VolumeCapacityWire {
    total_capacity: i64,
    available_capacity: i64,
    available_capacity_for_important_usage: Option<i64>,
}

fn de_volume_capacity<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<VolumeCapacitySnapshot>, D::Error> {
    Ok(
        Option::<VolumeCapacityWire>::deserialize(deserializer)?.map(|wire| VolumeCapacitySnapshot {
            total_capacity: wire.total_capacity,
            available_capacity: wire.available_capacity,
            available_capacity_for_important_usage: wire.available_capacity_for_important_usage,
        }),
    )
}

fn volume_capacity_json(capacity: &VolumeCapacitySnapshot) -> Json {
    ObjectBuilder::new()
        .field("totalCapacity", capacity.total_capacity)
        .field("availableCapacity", capacity.available_capacity)
        .optional(
            "availableCapacityForImportantUsage",
            capacity.available_capacity_for_important_usage,
        )
        .build()
}

/// `format` and `formatVersion` only, decoded before the full manifest.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanArchiveHeader {
    pub format: String,
    pub format_version: i64,
}

/// The manifest (`manifest.json`).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanArchiveDocument {
    pub format: String,
    pub format_version: i64,
    pub created_by: ScanArchiveCreatedBy,
    #[serde(deserialize_with = "de_timestamp")]
    pub exported_at: Timestamp,
    pub snapshot: ScanArchiveSnapshotSummary,
    pub sections: ScanArchiveSections,
    pub section_encodings: Option<ScanArchiveSectionEncodings>,
    pub section_byte_counts: Option<ScanArchiveSectionByteCounts>,
    pub integrity: ScanArchiveIntegrity,
}

/// Checksums and other values the manifest records for its sections.
#[derive(Clone, Debug)]
pub(crate) struct ManifestSectionInfo {
    pub sections: ScanArchiveSections,
    pub node_checksum: String,
    pub topology_checksum: Option<String>,
    pub warnings_checksum: Option<String>,
    pub stats_checksum: Option<String>,
    pub section_encodings: Option<ScanArchiveSectionEncodings>,
    pub section_byte_counts: Option<ScanArchiveSectionByteCounts>,
}

impl ScanArchiveDocument {
    /// Swift `ScanArchiveDocument.init(exportedAt:appVersion:snapshot:...)`.
    pub(crate) fn new(
        exported_at: Timestamp,
        app_version: &str,
        snapshot: &radix_core::snapshot::ScanSnapshot,
        path_mode: ScanArchivePathMode,
        format_version: i64,
        info: ManifestSectionInfo,
    ) -> Self {
        Self {
            format: FORMAT_IDENTIFIER.to_owned(),
            format_version,
            created_by: ScanArchiveCreatedBy {
                app: "Radix".to_owned(),
                app_version: app_version.to_owned(),
                swift_schema: format!("ScanArchiveV{format_version}"),
            },
            exported_at,
            snapshot: ScanArchiveSnapshotSummary::new(snapshot, path_mode),
            sections: info.sections,
            section_encodings: info.section_encodings,
            section_byte_counts: info.section_byte_counts,
            integrity: ScanArchiveIntegrity {
                algorithm: "sha256".to_owned(),
                nodes: info.node_checksum,
                topology: info.topology_checksum,
                warnings: info.warnings_checksum,
                stats: info.stats_checksum,
                domain: (format_version == 5).then_some(ScanArchiveIntegrityDomain::DecodedSectionBytes),
            },
        }
    }

    pub(crate) fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .field("format", &self.format)
            .field("formatVersion", self.format_version)
            .field("createdBy", self.created_by.to_json())
            .field("exportedAt", json::iso8601_string(self.exported_at))
            .field("snapshot", self.snapshot.to_json())
            .field("sections", self.sections.to_json())
            .optional("sectionEncodings", self.section_encodings.map(|e| e.to_json()))
            .optional("sectionByteCounts", self.section_byte_counts.map(|c| c.to_json()))
            .field("integrity", self.integrity.to_json())
            .build()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanArchiveCreatedBy {
    pub app: String,
    pub app_version: String,
    pub swift_schema: String,
}

impl ScanArchiveCreatedBy {
    fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .field("app", &self.app)
            .field("appVersion", &self.app_version)
            .field("swiftSchema", &self.swift_schema)
            .build()
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanArchiveSnapshotSummary {
    #[serde(deserialize_with = "de_uuid")]
    pub id: u128,
    #[serde(deserialize_with = "de_timestamp")]
    pub started_at: Timestamp,
    #[serde(default, deserialize_with = "de_optional_timestamp")]
    pub finished_at: Option<Timestamp>,
    pub is_complete: bool,
    pub target: ScanArchiveTarget,
    #[serde(rename = "rootID")]
    pub root_id: String,
    pub node_count: i64,
    pub warning_count: i64,
    #[serde(deserialize_with = "de_path_mode")]
    pub path_mode: ScanArchivePathMode,
    #[serde(default, deserialize_with = "de_scan_options")]
    pub scan_options: Option<ScanOptions>,
    pub scan_options_fingerprint: Option<String>,
    #[serde(default, deserialize_with = "de_volume_capacity")]
    pub volume_capacity: Option<VolumeCapacitySnapshot>,
}

impl ScanArchiveSnapshotSummary {
    fn new(snapshot: &radix_core::snapshot::ScanSnapshot, path_mode: ScanArchivePathMode) -> Self {
        Self {
            id: snapshot.id,
            started_at: snapshot.started_at,
            finished_at: snapshot.finished_at,
            is_complete: snapshot.is_complete,
            target: ScanArchiveTarget::new(&snapshot.target),
            root_id: snapshot.tree_store.root_id().to_owned(),
            node_count: i64::try_from(snapshot.tree_store.node_count()).unwrap_or(i64::MAX),
            warning_count: i64::try_from(snapshot.scan_warnings.len()).unwrap_or(i64::MAX),
            path_mode,
            scan_options: snapshot.scan_options.clone(),
            scan_options_fingerprint: scan_options_fingerprint(snapshot.scan_options.as_ref()),
            volume_capacity: snapshot.volume_capacity,
        }
    }

    fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .field("id", json::uuid_string(self.id))
            .field("startedAt", json::iso8601_string(self.started_at))
            .optional("finishedAt", self.finished_at.map(json::iso8601_string))
            .field("isComplete", self.is_complete)
            .field("target", self.target.to_json())
            .field("rootID", &self.root_id)
            .field("nodeCount", self.node_count)
            .field("warningCount", self.warning_count)
            .field("pathMode", path_mode_raw(self.path_mode))
            .optional("scanOptions", self.scan_options.as_ref().map(scan_options_json))
            .optional("scanOptionsFingerprint", self.scan_options_fingerprint.as_ref())
            .optional(
                "volumeCapacity",
                self.volume_capacity.as_ref().map(volume_capacity_json),
            )
            .build()
    }
}

/// Base64 SHA-256 of the options' pretty-printed, key-sorted JSON (Swift
/// `ScanArchiveService.scanOptionsFingerprint`).
#[must_use]
pub fn scan_options_fingerprint(options: Option<&ScanOptions>) -> Option<String> {
    let options = options?;
    let bytes = scan_options_json(options).to_bytes(json::Layout::PrettySorted);
    Some(crate::section::checksum_of(&bytes))
}

/// `ScanArchiveTargetV1`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanArchiveTarget {
    pub path: String,
    pub display_name: String,
    #[serde(deserialize_with = "de_target_kind")]
    pub kind: ScanTargetKind,
}

impl ScanArchiveTarget {
    fn new(target: &ScanTarget) -> Self {
        Self {
            path: target.path.clone(),
            display_name: target.display_name.clone(),
            kind: target.kind,
        }
    }

    /// The model target: ID is the archived path.
    #[must_use]
    pub fn model_target(&self) -> ScanTarget {
        ScanTarget::new(
            self.path.clone(),
            file_url_path(&self.path),
            self.display_name.clone(),
            self.kind,
        )
    }

    fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .field("path", &self.path)
            .field("displayName", &self.display_name)
            .field("kind", self.kind.raw_value())
            .build()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ScanArchiveSections {
    pub nodes: String,
    pub topology: String,
    pub warnings: String,
    pub stats: String,
}

impl ScanArchiveSections {
    fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .field("nodes", &self.nodes)
            .field("topology", &self.topology)
            .field("warnings", &self.warnings)
            .field("stats", &self.stats)
            .build()
    }
}

/// How a section is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScanArchiveSectionEncoding {
    Identity,
    Lzfse,
}

impl ScanArchiveSectionEncoding {
    #[must_use]
    pub const fn raw_value(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Lzfse => "lzfse",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
pub struct ScanArchiveSectionEncodings {
    pub nodes: ScanArchiveSectionEncoding,
    pub topology: ScanArchiveSectionEncoding,
    pub warnings: ScanArchiveSectionEncoding,
    pub stats: ScanArchiveSectionEncoding,
}

impl ScanArchiveSectionEncodings {
    pub const IDENTITY: Self = Self {
        nodes: ScanArchiveSectionEncoding::Identity,
        topology: ScanArchiveSectionEncoding::Identity,
        warnings: ScanArchiveSectionEncoding::Identity,
        stats: ScanArchiveSectionEncoding::Identity,
    };

    pub const VERSION_FIVE: Self = Self {
        nodes: ScanArchiveSectionEncoding::Lzfse,
        topology: ScanArchiveSectionEncoding::Lzfse,
        warnings: ScanArchiveSectionEncoding::Identity,
        stats: ScanArchiveSectionEncoding::Identity,
    };

    fn to_json(self) -> Json {
        ObjectBuilder::new()
            .field("nodes", self.nodes.raw_value())
            .field("topology", self.topology.raw_value())
            .field("warnings", self.warnings.raw_value())
            .field("stats", self.stats.raw_value())
            .build()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
pub struct ScanArchiveSectionByteCounts {
    pub nodes: i64,
    pub topology: i64,
    pub warnings: i64,
    pub stats: i64,
}

impl ScanArchiveSectionByteCounts {
    #[must_use]
    pub const fn are_valid(&self) -> bool {
        self.nodes >= 0 && self.topology >= 0 && self.warnings >= 0 && self.stats >= 0
    }

    fn to_json(self) -> Json {
        ObjectBuilder::new()
            .field("nodes", self.nodes)
            .field("topology", self.topology)
            .field("warnings", self.warnings)
            .field("stats", self.stats)
            .build()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
pub enum ScanArchiveIntegrityDomain {
    #[serde(rename = "decoded-section-bytes")]
    DecodedSectionBytes,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ScanArchiveIntegrity {
    pub algorithm: String,
    pub nodes: String,
    pub topology: Option<String>,
    pub warnings: Option<String>,
    pub stats: Option<String>,
    pub domain: Option<ScanArchiveIntegrityDomain>,
}

impl ScanArchiveIntegrity {
    fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .field("algorithm", &self.algorithm)
            .field("nodes", &self.nodes)
            .optional("topology", self.topology.as_ref())
            .optional("warnings", self.warnings.as_ref())
            .optional("stats", self.stats.as_ref())
            .optional(
                "domain",
                self.domain
                    .map(|ScanArchiveIntegrityDomain::DecodedSectionBytes| "decoded-section-bytes"),
            )
            .build()
    }
}

/// `ScanArchiveFileIdentity.Kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScanArchiveFileIdentityKind {
    ResourceIdentifier = 0,
    FileSystem = 1,
}

impl<'de> Deserialize<'de> for ScanArchiveFileIdentityKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match i64::deserialize(deserializer)? {
            0 => Ok(Self::ResourceIdentifier),
            1 => Ok(Self::FileSystem),
            other => Err(de::Error::custom(format!(
                "Cannot initialize Kind from invalid Int value {other}"
            ))),
        }
    }
}

/// A node's file identity in the archive.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ScanArchiveFileIdentity {
    #[serde(rename = "k")]
    pub kind: ScanArchiveFileIdentityKind,
    #[serde(rename = "r")]
    pub resource_identifier: Option<String>,
    #[serde(rename = "d")]
    pub device: Option<u64>,
    #[serde(rename = "i")]
    pub inode: Option<u64>,
    #[serde(rename = "v")]
    pub volume_token: Option<u64>,
}

impl ScanArchiveFileIdentity {
    fn new(identity: &FileIdentity) -> Self {
        match identity {
            FileIdentity::ResourceIdentifier { data, .. } => Self {
                kind: ScanArchiveFileIdentityKind::ResourceIdentifier,
                resource_identifier: Some(BASE64.encode(data)),
                device: None,
                inode: None,
                volume_token: None,
            },
            FileIdentity::FileSystem { device, inode, .. } => Self {
                kind: ScanArchiveFileIdentityKind::FileSystem,
                resource_identifier: None,
                device: Some(*device),
                inode: Some(*inode),
                volume_token: identity.darwin_identity().map(|darwin| darwin.volume_token),
            },
        }
    }

    /// The model identity.
    ///
    /// # Errors
    /// [`ScanArchiveError::Nodes`] for an invalid or incomplete identity.
    pub fn model_identity(&self) -> Result<FileIdentity, ScanArchiveError> {
        match self.kind {
            ScanArchiveFileIdentityKind::ResourceIdentifier => {
                let data = self
                    .resource_identifier
                    .as_deref()
                    .and_then(|text| BASE64.decode(text).ok())
                    .ok_or_else(|| {
                        ScanArchiveError::Nodes("file identity has invalid resource identifier".to_owned())
                    })?;
                Ok(FileIdentity::resource_identifier(data))
            }
            ScanArchiveFileIdentityKind::FileSystem => {
                let (Some(device), Some(inode)) = (self.device, self.inode) else {
                    return Err(ScanArchiveError::Nodes(
                        "file identity has incomplete file system identity".to_owned(),
                    ));
                };
                Ok(FileIdentity::FileSystem {
                    device,
                    inode,
                    resource_evidence: self.volume_token.map(ResourceEvidence::VolumeToken),
                    birth_time: None,
                })
            }
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        let mut object = CompactObject::new(out);
        object.key("k");
        object.raw(match self.kind {
            ScanArchiveFileIdentityKind::ResourceIdentifier => "0",
            ScanArchiveFileIdentityKind::FileSystem => "1",
        });
        if let Some(text) = &self.resource_identifier {
            object.key("r");
            object.string(text);
        }
        for (key, value) in [("d", self.device), ("i", self.inode), ("v", self.volume_token)] {
            if let Some(value) = value {
                object.key(key);
                object.display(value);
            }
        }
        object.finish();
    }
}

/// A node's clone identity in the archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct ScanArchiveCloneIdentity {
    #[serde(rename = "d")]
    pub device: u64,
    #[serde(rename = "c")]
    pub clone_id: u64,
}

/// A minimal compact JSON object writer for hot node lines.
struct CompactObject<'a> {
    out: &'a mut Vec<u8>,
    first: bool,
}

impl<'a> CompactObject<'a> {
    fn new(out: &'a mut Vec<u8>) -> Self {
        out.push(b'{');
        Self { out, first: true }
    }

    fn key(&mut self, key: &str) {
        if !self.first {
            self.out.push(b',');
        }
        self.first = false;
        json::write_string(self.out, key);
        self.out.push(b':');
    }

    fn raw(&mut self, text: &str) {
        self.out.extend_from_slice(text.as_bytes());
    }

    fn string(&mut self, text: &str) {
        json::write_string(self.out, text);
    }

    fn display(&mut self, value: impl fmt::Display) {
        use std::io::Write as _;
        let _ = write!(self.out, "{value}");
    }

    fn bool(&mut self, value: bool) {
        self.raw(if value { "true" } else { "false" });
    }

    fn finish(self) {
        self.out.push(b'}');
    }
}

/// One node record (Swift `ScanArchiveNode`, single-letter keys).
#[derive(Clone, Debug, PartialEq)]
pub struct ScanArchiveNode {
    pub id: String,
    pub path: Option<String>,
    pub name: String,
    pub is_directory: bool,
    pub is_symbolic_link: bool,
    pub allocated_size: i64,
    pub unduplicated_allocated_size: i64,
    pub data_allocated_size: i64,
    pub logical_size: i64,
    pub descendant_file_count: i64,
    pub last_modified: Option<Timestamp>,
    pub file_identity: Option<ScanArchiveFileIdentity>,
    pub link_count: u64,
    pub clone_identity: Option<ScanArchiveCloneIdentity>,
    pub may_share_data_blocks: bool,
    pub is_package: bool,
    pub is_accessible: bool,
    pub is_self_accessible: bool,
    pub is_synthetic: bool,
    pub is_auto_summarized: bool,
}

#[derive(Deserialize)]
struct ScanArchiveNodeWire {
    i: Option<String>,
    p: Option<String>,
    n: Option<String>,
    d: Option<bool>,
    s: Option<bool>,
    a: i64,
    u: Option<i64>,
    v: Option<i64>,
    l: Option<i64>,
    c: Option<i64>,
    m: Option<f64>,
    f: Option<ScanArchiveFileIdentity>,
    k: Option<u64>,
    o: Option<ScanArchiveCloneIdentity>,
    h: Option<bool>,
    g: Option<bool>,
    r: Option<bool>,
    q: Option<bool>,
    y: Option<bool>,
    z: Option<bool>,
}

impl<'de> Deserialize<'de> for ScanArchiveNode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ScanArchiveNodeWire::deserialize(deserializer)?;
        let is_directory = wire.d.unwrap_or(false);
        let unduplicated_allocated_size = wire.u.unwrap_or(wire.a);
        let is_accessible = wire.r.unwrap_or(true);
        Ok(Self {
            id: wire.i.unwrap_or_default(),
            path: wire.p,
            name: wire.n.unwrap_or_default(),
            is_directory,
            is_symbolic_link: wire.s.unwrap_or(false),
            allocated_size: wire.a,
            unduplicated_allocated_size,
            data_allocated_size: wire.v.unwrap_or(unduplicated_allocated_size),
            logical_size: wire.l.unwrap_or(wire.a),
            descendant_file_count: wire.c.unwrap_or(if is_directory { 0 } else { 1 }),
            last_modified: wire.m.map(json::timestamp_from_unix),
            file_identity: wire.f,
            link_count: wire.k.unwrap_or(1),
            clone_identity: wire.o,
            may_share_data_blocks: wire.h.unwrap_or(false),
            is_package: wire.g.unwrap_or(false),
            is_accessible,
            is_self_accessible: wire.q.unwrap_or(is_accessible),
            is_synthetic: wire.y.unwrap_or(false),
            is_auto_summarized: wire.z.unwrap_or(false),
        })
    }
}

impl ScanArchiveNode {
    /// Swift `ScanArchiveNode.init(_:includesLocation:includesName:)`.
    #[must_use]
    pub fn new(node: &FileNodeRecord, includes_location: bool, includes_name: bool) -> Self {
        Self {
            id: if includes_location {
                node.id.clone()
            } else {
                String::new()
            },
            path: (includes_location && (node.is_synthetic || !swift_eq(&node.path, &node.id)))
                .then(|| node.path.clone()),
            name: if includes_name {
                node.name.clone()
            } else {
                String::new()
            },
            is_directory: node.is_directory,
            is_symbolic_link: node.is_symbolic_link,
            allocated_size: node.allocated_size,
            unduplicated_allocated_size: node.unduplicated_allocated_size,
            data_allocated_size: node.data_allocated_size,
            logical_size: node.logical_size,
            descendant_file_count: node.descendant_file_count,
            last_modified: node.last_modified,
            file_identity: node.file_identity.as_ref().map(ScanArchiveFileIdentity::new),
            link_count: node.link_count,
            clone_identity: node.clone_identity.map(|identity| ScanArchiveCloneIdentity {
                device: identity.device,
                clone_id: identity.clone_id,
            }),
            may_share_data_blocks: node.may_share_data_blocks,
            is_package: node.is_package,
            is_accessible: node.is_accessible,
            is_self_accessible: node.is_self_accessible,
            is_synthetic: node.is_synthetic,
            is_auto_summarized: node.is_auto_summarized,
        }
    }

    /// Appends the custom `encode(to:)` form (defaults omitted).
    ///
    /// # Errors
    /// The text of `JSONEncoder`'s error for a non-finite modification time.
    pub fn write_json(&self, out: &mut Vec<u8>) -> Result<(), String> {
        let modified = match self.last_modified {
            Some(timestamp) => {
                let seconds = json::unix_seconds(timestamp);
                Some(
                    json::swift_double_text(seconds)
                        .ok_or_else(|| format!("Unable to encode Double.{seconds} directly in JSON."))?,
                )
            }
            None => None,
        };
        let mut object = CompactObject::new(out);
        if !self.id.is_empty() {
            object.key("i");
            object.string(&self.id);
        }
        if !self.name.is_empty() {
            object.key("n");
            object.string(&self.name);
        }
        if let Some(path) = &self.path {
            object.key("p");
            object.string(path);
        }
        if self.is_directory {
            object.key("d");
            object.bool(true);
        }
        if self.is_symbolic_link {
            object.key("s");
            object.bool(true);
        }
        object.key("a");
        object.display(self.allocated_size);
        if self.unduplicated_allocated_size != self.allocated_size {
            object.key("u");
            object.display(self.unduplicated_allocated_size);
        }
        if self.data_allocated_size != self.unduplicated_allocated_size {
            object.key("v");
            object.display(self.data_allocated_size);
        }
        if self.logical_size != self.allocated_size {
            object.key("l");
            object.display(self.logical_size);
        }
        let default_descendant_file_count = i64::from(!self.is_directory);
        if self.descendant_file_count != default_descendant_file_count {
            object.key("c");
            object.display(self.descendant_file_count);
        }
        if let Some(text) = &modified {
            object.key("m");
            object.raw(text);
        }
        if let Some(identity) = &self.file_identity {
            object.key("f");
            identity.write(object.out);
        }
        if self.link_count != 1 {
            object.key("k");
            object.display(self.link_count);
        }
        if let Some(identity) = &self.clone_identity {
            object.key("o");
            object.raw("{\"d\":");
            object.display(identity.device);
            object.raw(",\"c\":");
            object.display(identity.clone_id);
            object.raw("}");
        }
        for (key, value) in [("h", self.may_share_data_blocks), ("g", self.is_package)] {
            if value {
                object.key(key);
                object.bool(true);
            }
        }
        if !self.is_accessible {
            object.key("r");
            object.bool(false);
        }
        if self.is_self_accessible != self.is_accessible {
            object.key("q");
            object.bool(self.is_self_accessible);
        }
        for (key, value) in [("y", self.is_synthetic), ("z", self.is_auto_summarized)] {
            if value {
                object.key(key);
                object.bool(true);
            }
        }
        object.finish();
        Ok(())
    }

    /// Swift `modelNode(resolvedID:resolvedPath:resolvedName:locationAlreadyValidated:)`.
    ///
    /// # Errors
    /// [`ScanArchiveError::Nodes`] for empty IDs or paths, negative sizes or
    /// counts, a path that does not match the ID, or a bad file identity.
    pub fn model_node(
        &self,
        resolved_id: Option<&str>,
        resolved_path: Option<&str>,
        resolved_name: Option<&str>,
        location_already_validated: bool,
    ) -> Result<FileNodeRecord, ScanArchiveError> {
        let model_id = resolved_id.unwrap_or(&self.id);
        if model_id.is_empty() {
            return Err(ScanArchiveError::Nodes("node has empty ID".to_owned()));
        }
        let model_path = resolved_path.or(self.path.as_deref()).unwrap_or(model_id);
        if model_path.is_empty() {
            return Err(ScanArchiveError::Nodes(format!("node {model_id} has empty path")));
        }
        if self.allocated_size < 0
            || self.unduplicated_allocated_size < 0
            || self.data_allocated_size < 0
            || self.data_allocated_size > self.unduplicated_allocated_size
            || self.logical_size < 0
        {
            return Err(ScanArchiveError::Nodes(format!(
                "node {model_id} has negative size"
            )));
        }
        if self.descendant_file_count < 0 {
            return Err(ScanArchiveError::Nodes(format!(
                "node {model_id} has negative descendant count"
            )));
        }
        let node_path = file_url_path(model_path);
        if !(location_already_validated || self.is_synthetic || swift_eq(model_id, &node_path)) {
            return Err(ScanArchiveError::Nodes(format!(
                "node {model_id} path does not match ID"
            )));
        }
        let file_identity = self
            .file_identity
            .as_ref()
            .map(ScanArchiveFileIdentity::model_identity)
            .transpose()?;
        Ok(FileNodeRecord::new(RecordSpec {
            id: model_id.to_owned(),
            path: node_path,
            name: resolved_name.unwrap_or(&self.name).to_owned(),
            is_directory: self.is_directory,
            is_symbolic_link: self.is_symbolic_link,
            allocated_size: self.allocated_size,
            unduplicated_allocated_size: Some(self.unduplicated_allocated_size),
            data_allocated_size: Some(self.data_allocated_size),
            logical_size: self.logical_size,
            descendant_file_count: self.descendant_file_count,
            last_modified: self.last_modified,
            file_identity,
            link_count: self.link_count.max(1),
            clone_identity: self.clone_identity.map(|identity| CloneIdentity {
                device: identity.device,
                clone_id: identity.clone_id,
            }),
            may_share_data_blocks: self.may_share_data_blocks,
            is_package: self.is_package,
            is_accessible: self.is_accessible,
            is_self_accessible: self.is_self_accessible,
            is_synthetic: self.is_synthetic,
            is_auto_summarized: self.is_auto_summarized,
        }))
    }
}

/// Version-4 node envelope. Ordinary nodes store one path component and
/// their parent's ordinal instead of repeating their absolute ID; explicit
/// locations are reserved for synthetic and otherwise nonstandard nodes.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ScanArchiveCompactNode {
    #[serde(rename = "x")]
    pub relative_path: Option<String>,
    #[serde(rename = "i")]
    pub explicit_id: Option<String>,
    #[serde(rename = "p")]
    pub explicit_path: Option<String>,
    #[serde(rename = "v")]
    pub payload: ScanArchiveNode,
}

impl ScanArchiveCompactNode {
    /// Swift `ScanArchiveCompactNode.init(_:parent:)`.
    #[must_use]
    pub fn new(node: &FileNodeRecord, parent: Option<&FileNodeRecord>) -> Self {
        let Some(parent) = parent else {
            return Self {
                relative_path: None,
                explicit_id: None,
                explicit_path: None,
                payload: ScanArchiveNode::new(node, false, true),
            };
        };
        let component = last_path_component(&node.path);
        let derived_path = appending_component(&parent.path, component);
        if !node.is_synthetic && swift_eq(&node.id, &node.path) && swift_eq(&derived_path, &node.id) {
            Self {
                relative_path: Some(component.to_owned()),
                explicit_id: None,
                explicit_path: None,
                payload: ScanArchiveNode::new(node, false, !swift_eq(&node.name, component)),
            }
        } else {
            Self {
                relative_path: None,
                explicit_id: Some(node.id.clone()),
                explicit_path: Some(node.path.clone()),
                payload: ScanArchiveNode::new(node, false, true),
            }
        }
    }

    /// Appends the synthesized encoding (`x`, `i`, `p`, `v`).
    ///
    /// # Errors
    /// As [`ScanArchiveNode::write_json`].
    pub fn write_json(&self, out: &mut Vec<u8>) -> Result<(), String> {
        out.push(b'{');
        let mut first = true;
        for (key, value) in [
            ("x", &self.relative_path),
            ("i", &self.explicit_id),
            ("p", &self.explicit_path),
        ] {
            if let Some(value) = value {
                if !first {
                    out.push(b',');
                }
                first = false;
                json::write_string(out, key);
                out.push(b':');
                json::write_string(out, value);
            }
        }
        if !first {
            out.push(b',');
        }
        out.extend_from_slice(b"\"v\":");
        self.payload.write_json(out)?;
        out.push(b'}');
        Ok(())
    }
}

/// Ordinal topology (`topology.json`). Child lists keep their file order;
/// a repeated key keeps its first position and its last value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanArchiveTopology {
    pub root_ordinal: i64,
    pub child_ordinals_by_ordinal: Vec<(String, Vec<i64>)>,
}

struct OrderedChildMap(Vec<(String, Vec<i64>)>);

impl<'de> Deserialize<'de> for OrderedChildMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVisitor;
        impl<'de> Visitor<'de> for MapVisitor {
            type Value = OrderedChildMap;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a dictionary of child ordinals")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries: Vec<(String, Vec<i64>)> = Vec::new();
                let mut positions: HashMap<String, usize> = HashMap::new();
                while let Some((key, children)) = map.next_entry::<String, Vec<i64>>()? {
                    if let Some(&position) = positions.get(&key) {
                        entries[position].1 = children;
                    } else {
                        positions.insert(key.clone(), entries.len());
                        entries.push((key, children));
                    }
                }
                Ok(OrderedChildMap(entries))
            }
        }
        deserializer.deserialize_map(MapVisitor)
    }
}

#[derive(Deserialize)]
struct ScanArchiveTopologyWire {
    r: i64,
    c: OrderedChildMap,
}

impl<'de> Deserialize<'de> for ScanArchiveTopology {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ScanArchiveTopologyWire::deserialize(deserializer)?;
        Ok(Self {
            root_ordinal: wire.r,
            child_ordinals_by_ordinal: wire.c.0,
        })
    }
}

/// Topology with node IDs instead of ordinals (legacy v3 import).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanArchiveResolvedTopology {
    pub root_id: String,
    pub child_ids_by_id: Vec<(String, Vec<String>)>,
}

/// `Int(key)` that also round-trips through `String(_:)`.
pub(crate) fn canonical_ordinal(key: &str) -> Option<i64> {
    let value: i64 = key.parse().ok()?;
    (value.to_string() == key).then_some(value)
}

fn ordinal_index(ordinal: i64, count: usize) -> Option<usize> {
    usize::try_from(ordinal).ok().filter(|&index| index < count)
}

impl ScanArchiveTopology {
    /// Swift `resolvedTopology(orderedNodeIDs:)`.
    ///
    /// # Errors
    /// [`ScanArchiveError::Topology`] for invalid or out-of-range ordinals.
    pub fn resolved_topology(
        &self,
        ordered_node_ids: &[String],
    ) -> Result<ScanArchiveResolvedTopology, ScanArchiveError> {
        let count = ordered_node_ids.len();
        let Some(root) = ordinal_index(self.root_ordinal, count) else {
            return Err(ScanArchiveError::Topology(format!(
                "root ordinal {} is out of range",
                self.root_ordinal
            )));
        };
        let mut child_ids_by_id: Vec<(String, Vec<String>)> =
            Vec::with_capacity(self.child_ordinals_by_ordinal.len());
        let mut positions: HashMap<&str, usize> = HashMap::new();
        for (parent_key, child_ordinals) in &self.child_ordinals_by_ordinal {
            let Some(parent_ordinal) = canonical_ordinal(parent_key) else {
                return Err(ScanArchiveError::Topology(format!(
                    "parent ordinal {parent_key} is invalid"
                )));
            };
            let Some(parent) = ordinal_index(parent_ordinal, count) else {
                return Err(ScanArchiveError::Topology(format!(
                    "parent ordinal {parent_ordinal} is out of range"
                )));
            };
            let mut child_ids = Vec::with_capacity(child_ordinals.len());
            for &child_ordinal in child_ordinals {
                let Some(child) = ordinal_index(child_ordinal, count) else {
                    return Err(ScanArchiveError::Topology(format!(
                        "child ordinal {child_ordinal} is out of range"
                    )));
                };
                child_ids.push(ordered_node_ids[child].clone());
            }
            let parent_id = ordered_node_ids[parent].as_str();
            if let Some(&position) = positions.get(parent_id) {
                child_ids_by_id[position].1 = child_ids;
            } else {
                positions.insert(parent_id, child_ids_by_id.len());
                child_ids_by_id.push((parent_id.to_owned(), child_ids));
            }
        }
        Ok(ScanArchiveResolvedTopology {
            root_id: ordered_node_ids[root].clone(),
            child_ids_by_id,
        })
    }
}

/// `ScanArchiveWarningV1`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanArchiveWarning {
    pub path: String,
    pub message: String,
    pub category: String,
    pub affects_coverage: Option<bool>,
}

impl ScanArchiveWarning {
    #[must_use]
    pub fn new(warning: &ScanWarning) -> Self {
        Self {
            path: warning.path.clone(),
            message: warning.message.clone(),
            category: warning.category.raw_value().to_owned(),
            affects_coverage: Some(warning.affects_coverage),
        }
    }

    /// The model warning; coverage defaults to affected for older archives.
    ///
    /// # Errors
    /// [`ScanArchiveError::Manifest`] for an unknown category.
    pub fn model_warning(&self) -> Result<ScanWarning, ScanArchiveError> {
        let category = match self.category.as_str() {
            "permissionDenied" => WarningCategory::PermissionDenied,
            "fileSystem" => WarningCategory::FileSystem,
            other => {
                return Err(ScanArchiveError::Manifest(format!(
                    "unknown warning category {other}"
                )));
            }
        };
        Ok(ScanWarning {
            path: self.path.clone(),
            message: self.message.clone(),
            category,
            affects_coverage: self.affects_coverage.unwrap_or(true),
        })
    }

    pub(crate) fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .field("path", &self.path)
            .field("message", &self.message)
            .field("category", &self.category)
            .optional("affectsCoverage", self.affects_coverage)
            .build()
    }
}

/// `ScanArchiveStatsV1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanArchiveStats {
    pub total_allocated_size: i64,
    pub total_logical_size: i64,
    pub file_count: i64,
    pub directory_count: i64,
    pub accessible_item_count: i64,
    pub inaccessible_item_count: i64,
}

impl ScanArchiveStats {
    #[must_use]
    pub const fn new(stats: &AggregateStats) -> Self {
        Self {
            total_allocated_size: stats.total_allocated_size,
            total_logical_size: stats.total_logical_size,
            file_count: stats.file_count,
            directory_count: stats.directory_count,
            accessible_item_count: stats.accessible_item_count,
            inaccessible_item_count: stats.inaccessible_item_count,
        }
    }

    #[must_use]
    pub fn matches(&self, stats: &AggregateStats) -> bool {
        *self == Self::new(stats)
    }

    /// # Errors
    /// [`ScanArchiveError::Stats`] for negative totals or counts.
    pub fn validate(&self) -> Result<(), ScanArchiveError> {
        if self.total_allocated_size < 0 || self.total_logical_size < 0 {
            return Err(ScanArchiveError::Stats(
                "snapshot totals cannot be negative".to_owned(),
            ));
        }
        if self.file_count < 0
            || self.directory_count < 0
            || self.accessible_item_count < 0
            || self.inaccessible_item_count < 0
        {
            return Err(ScanArchiveError::Stats(
                "snapshot item counts cannot be negative".to_owned(),
            ));
        }
        Ok(())
    }

    pub(crate) fn to_json(self) -> Json {
        ObjectBuilder::new()
            .field("totalAllocatedSize", self.total_allocated_size)
            .field("totalLogicalSize", self.total_logical_size)
            .field("fileCount", self.file_count)
            .field("directoryCount", self.directory_count)
            .field("accessibleItemCount", self.accessible_item_count)
            .field("inaccessibleItemCount", self.inaccessible_item_count)
            .build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_path_helpers_match_foundation() {
        assert_eq!(file_url_path("/a/b/"), "/a/b");
        assert_eq!(file_url_path("/"), "/");
        assert_eq!(file_url_path("/scan//file"), "/scan//file");
        assert_eq!(last_path_component("/a/b"), "b");
        assert_eq!(last_path_component("/"), "/");
        assert_eq!(appending_component("/", "a"), "/a");
        assert_eq!(appending_component("/x", "a"), "/x/a");
    }

    #[test]
    fn canonical_ordinals_reject_noncanonical_keys() {
        assert_eq!(canonical_ordinal("12"), Some(12));
        assert_eq!(canonical_ordinal("012"), None);
        assert_eq!(canonical_ordinal("+1"), None);
        assert_eq!(canonical_ordinal("-0"), None);
        assert_eq!(canonical_ordinal("-3"), Some(-3));
    }

    #[test]
    fn node_defaults_follow_decode_if_present() {
        let node: ScanArchiveNode = serde_json::from_str(r#"{"a":5,"d":true}"#).unwrap();
        assert_eq!(node.unduplicated_allocated_size, 5);
        assert_eq!(node.data_allocated_size, 5);
        assert_eq!(node.logical_size, 5);
        assert_eq!(node.descendant_file_count, 0);
        assert_eq!(node.link_count, 1);
        assert!(node.is_accessible && node.is_self_accessible);
        let mut out = Vec::new();
        node.write_json(&mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), r#"{"d":true,"a":5}"#);
    }
}
