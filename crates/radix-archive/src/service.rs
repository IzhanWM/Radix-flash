//! Export, preview and import of `.radixscan` packages (port of
//! `ScanArchiveService.swift`).
//!
//! Swift's `Task.checkCancellation()` becomes the `check` callback, and the
//! `ScanArchiveProgressReporter` stream becomes an optional progress
//! callback. Everything else (validation order, limits, error cases and
//! messages, file names, version handling) follows the Swift service.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use radix_core::Cancelled;
use radix_core::snapshot::{
    self, ImportedSnapshotContext, ImportedSnapshotLiveActionCapability, ScanArchivePathMode, ScanSnapshot,
    ScanSnapshotSource, SnapshotSpec,
};
use radix_core::{ScanWarning, Timestamp, WarningCategory};
use serde::de::DeserializeOwned;

use crate::error::ScanArchiveError;
use crate::fs_ops;
use crate::json::{self, Layout};
use crate::models::{
    FORMAT_IDENTIFIER, ManifestSectionInfo, ScanArchiveDocument, ScanArchiveHeader,
    ScanArchiveIntegrityDomain, ScanArchiveSectionEncoding, ScanArchiveSectionEncodings, ScanArchiveSections,
    ScanArchiveStats, ScanArchiveTarget, ScanArchiveTopology, ScanArchiveWarning, scan_options_fingerprint,
};
use crate::node_io;
use crate::section::{self, ScanArchiveSectionReader, SectionFailure, io_description};
use crate::tree_io;

/// The package extension, without the dot.
pub const FILE_EXTENSION: &str = "radixscan";
/// The format version written by default.
pub const CURRENT_FORMAT_VERSION: i64 = 6;
const OLDEST_SUPPORTED_FORMAT_VERSION: i64 = 3;

const MANIFEST_FILE_NAME: &str = "manifest.json";
const NODES_FILE_NAME: &str = "nodes.jsonl";
const COMPRESSED_NODES_FILE_NAME: &str = "nodes.jsonl.lzfse";
const TREE_FILE_NAME: &str = "tree.bin";
const TOPOLOGY_FILE_NAME: &str = "topology.json";
const COMPRESSED_TOPOLOGY_FILE_NAME: &str = "topology.json.lzfse";
const WARNINGS_FILE_NAME: &str = "warnings.json";
const STATS_FILE_NAME: &str = "stats.json";

const MAXIMUM_MANIFEST_BYTE_COUNT: usize = 1_024 * 1_024;
const MAXIMUM_STATS_BYTE_COUNT: usize = 256 * 1_024;
const MAXIMUM_TOPOLOGY_BYTE_COUNT: i64 = 512 * 1_024 * 1_024;
const MAXIMUM_WARNINGS_BYTE_COUNT: i64 = 64 * 1_024 * 1_024;
const SECTION_READ_CHUNK_BYTE_COUNT: usize = 64 * 1_024;

/// Progress is reported for the first unit and every 512th
/// (`ScanArchiveProgressReporting`).
pub(crate) const fn should_report_progress(completed_unit_count: usize) -> bool {
    completed_unit_count.is_multiple_of(512)
}

/// What an archive operation is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScanArchiveProgressPhase {
    Preparing,
    WritingNodes,
    WritingTopology,
    WritingMetadata,
    ReadingManifest,
    ReadingNodes,
    ReadingTopology,
    ValidatingTopology,
    ReadingMetadata,
    RebuildingSnapshot,
    OpeningSnapshot,
}

impl ScanArchiveProgressPhase {
    /// Swift `rawValue`.
    #[must_use]
    pub const fn raw_value(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::WritingNodes => "writingNodes",
            Self::WritingTopology => "writingTopology",
            Self::WritingMetadata => "writingMetadata",
            Self::ReadingManifest => "readingManifest",
            Self::ReadingNodes => "readingNodes",
            Self::ReadingTopology => "readingTopology",
            Self::ValidatingTopology => "validatingTopology",
            Self::ReadingMetadata => "readingMetadata",
            Self::RebuildingSnapshot => "rebuildingSnapshot",
            Self::OpeningSnapshot => "openingSnapshot",
        }
    }
}

/// One progress update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanArchiveProgress {
    pub phase: ScanArchiveProgressPhase,
    pub completed_unit_count: usize,
    pub total_unit_count: Option<usize>,
    pub message: String,
}

impl ScanArchiveProgress {
    /// A progress update without unit counts.
    #[must_use]
    pub fn new(phase: ScanArchiveProgressPhase, message: &str) -> Self {
        Self {
            phase,
            completed_unit_count: 0,
            total_unit_count: None,
            message: message.to_owned(),
        }
    }

    /// A progress update with unit counts.
    #[must_use]
    pub fn counted(phase: ScanArchiveProgressPhase, completed: usize, total: usize, message: &str) -> Self {
        Self {
            phase,
            completed_unit_count: completed,
            total_unit_count: Some(total),
            message: message.to_owned(),
        }
    }

    /// `completed / total` clamped to `0...1`, when a positive total is known.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn fraction_completed(&self) -> Option<f64> {
        let total = self.total_unit_count.filter(|&total| total > 0)?;
        Some((self.completed_unit_count as f64 / total as f64).clamp(0.0, 1.0))
    }
}

/// Phases timed by the import profile reporter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScanArchiveImportProfilePhase {
    ReadArchiveMetadata,
    PrepareTopology,
    ReadAndMaterializeNodes,
    NodeIoWork,
    NodeDecodeWork,
    NodeDecodeWait,
    NodeMaterializationWork,
    FinalizeTreeStore,
    FinishSnapshot,
}

impl ScanArchiveImportProfilePhase {
    pub const ALL: [Self; 9] = [
        Self::ReadArchiveMetadata,
        Self::PrepareTopology,
        Self::ReadAndMaterializeNodes,
        Self::NodeIoWork,
        Self::NodeDecodeWork,
        Self::NodeDecodeWait,
        Self::NodeMaterializationWork,
        Self::FinalizeTreeStore,
        Self::FinishSnapshot,
    ];

    /// Swift `rawValue`.
    #[must_use]
    pub const fn raw_value(self) -> &'static str {
        match self {
            Self::ReadArchiveMetadata => "read_archive_metadata",
            Self::PrepareTopology => "prepare_topology",
            Self::ReadAndMaterializeNodes => "read_and_materialize_nodes",
            Self::NodeIoWork => "node_io_work",
            Self::NodeDecodeWork => "node_decode_work",
            Self::NodeDecodeWait => "node_decode_wait",
            Self::NodeMaterializationWork => "node_materialization_work",
            Self::FinalizeTreeStore => "finalize_tree_store",
            Self::FinishSnapshot => "finish_snapshot",
        }
    }
}

/// Receives import phase durations; called from worker threads too.
pub type ImportProfileReporter = dyn Fn(ScanArchiveImportProfilePhase, Duration) + Send + Sync;

/// A progress callback.
pub type ProgressCallback<'a> = &'a mut dyn FnMut(&ScanArchiveProgress);

/// Export settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanArchiveExportOptions {
    pub path_mode: ScanArchivePathMode,
    /// Recorded in the manifest; `"unknown"` when `None`.
    pub app_version: Option<String>,
    /// 4 to 6.
    pub format_version: i64,
    /// Keep an existing package and add a ` (n)` suffix instead of replacing it.
    pub keep_both: bool,
}

impl Default for ScanArchiveExportOptions {
    fn default() -> Self {
        Self {
            path_mode: ScanArchivePathMode::Absolute,
            app_version: None,
            format_version: CURRENT_FORMAT_VERSION,
            keep_both: false,
        }
    }
}

/// Where the package was installed (may carry a keep-both suffix).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanArchiveExportResult {
    pub archive_path: PathBuf,
}

/// An imported snapshot and the manifest it came with.
#[derive(Clone, Debug)]
pub struct ScanArchiveImportResult {
    pub archive_path: PathBuf,
    pub snapshot: ScanSnapshot,
    pub manifest: ScanArchiveDocument,
}

/// Manifest and stats metadata, read without the tree sections.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanArchivePreview {
    pub archive_path: PathBuf,
    pub archive_size: i64,
    pub exported_at: Timestamp,
    pub app_version: String,
    pub target: ScanArchiveTarget,
    pub started_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    pub is_complete: bool,
    pub node_count: i64,
    pub warning_count: i64,
    pub total_allocated_size: i64,
    pub total_logical_size: i64,
    pub file_count: i64,
    pub directory_count: i64,
    pub accessible_item_count: i64,
    pub inaccessible_item_count: i64,
    pub scan_options: Option<radix_core::snapshot::ScanOptions>,
    pub manifest: ScanArchiveDocument,
}

impl ScanArchivePreview {
    fn new(
        archive_path: PathBuf,
        archive_size: i64,
        manifest: &ScanArchiveDocument,
        stats: ScanArchiveStats,
    ) -> Self {
        Self {
            archive_path,
            archive_size,
            exported_at: manifest.exported_at,
            app_version: manifest.created_by.app_version.clone(),
            target: manifest.snapshot.target.clone(),
            started_at: manifest.snapshot.started_at,
            finished_at: manifest.snapshot.finished_at,
            is_complete: manifest.snapshot.is_complete,
            node_count: manifest.snapshot.node_count,
            warning_count: manifest.snapshot.warning_count,
            total_allocated_size: stats.total_allocated_size,
            total_logical_size: stats.total_logical_size,
            file_count: stats.file_count,
            directory_count: stats.directory_count,
            accessible_item_count: stats.accessible_item_count,
            inaccessible_item_count: stats.inaccessible_item_count,
            scan_options: manifest.snapshot.scan_options.clone(),
            manifest: manifest.clone(),
        }
    }
}

/// Shared state of one archive operation.
pub(crate) struct Operation<'a> {
    profile: Option<&'a ImportProfileReporter>,
    progress: Option<ProgressCallback<'a>>,
    check: &'a mut dyn FnMut() -> Result<(), Cancelled>,
}

impl<'a> Operation<'a> {
    pub(crate) fn check(&mut self) -> Result<(), Cancelled> {
        (self.check)()
    }

    pub(crate) fn check_every_256(&mut self, offset: usize) -> Result<(), Cancelled> {
        if offset.is_multiple_of(256) {
            self.check()
        } else {
            Ok(())
        }
    }

    /// The raw check, for section readers and writers.
    pub(crate) fn checker(&mut self) -> &mut dyn FnMut() -> Result<(), Cancelled> {
        &mut *self.check
    }

    pub(crate) fn report(&mut self, progress: ScanArchiveProgress) {
        if let Some(callback) = &mut self.progress {
            callback(&progress);
        }
    }

    pub(crate) const fn profile_reporter(&self) -> Option<&'a ImportProfileReporter> {
        self.profile
    }

    pub(crate) fn profile_start(&self) -> Option<Instant> {
        self.profile.map(|_| Instant::now())
    }

    pub(crate) fn finish_profile(&self, phase: ScanArchiveImportProfilePhase, started_at: Option<Instant>) {
        if let (Some(reporter), Some(started_at)) = (self.profile, started_at) {
            reporter(phase, started_at.elapsed());
        }
    }
}

/// Shortens a progress callback's lifetime to the current operation.
fn reborrow<'a>(progress: &'a mut Option<ProgressCallback<'_>>) -> Option<ProgressCallback<'a>> {
    match progress {
        Some(callback) => Some(&mut **callback),
        None => None,
    }
}

/// Removes the temporary package unless installation succeeded.
struct TemporaryPackage {
    path: PathBuf,
    installed: bool,
}

impl Drop for TemporaryPackage {
    fn drop(&mut self) {
        if !self.installed {
            let _ = fs_ops::remove_item(&self.path);
        }
    }
}

/// Maps a section failure: cancellation stays cancellation, anything else
/// goes through `map_error` with its description.
pub(crate) fn map_section_failure(
    failure: SectionFailure,
    map_error: impl FnOnce(String) -> ScanArchiveError,
) -> ScanArchiveError {
    match failure {
        SectionFailure::Cancelled => ScanArchiveError::Cancelled,
        other => map_error(other.description()),
    }
}

/// Maps a write-side section failure to the error Swift would let through.
pub(crate) fn map_write_failure(failure: SectionFailure) -> ScanArchiveError {
    match failure {
        SectionFailure::Cancelled => ScanArchiveError::Cancelled,
        SectionFailure::Stream(error) => ScanArchiveError::SectionStream(error),
        SectionFailure::Io(error, _) => ScanArchiveError::io(&error),
    }
}

/// `DecodingError.localizedDescription`.
pub(crate) fn decoding_error_description(error: &serde_json::Error) -> String {
    if error.is_data() && error.to_string().starts_with("missing field") {
        "The data couldn’t be read because it is missing.".to_owned()
    } else {
        "The data couldn’t be read because it isn’t in the correct format.".to_owned()
    }
}

fn decode_json<T: DeserializeOwned>(
    data: &[u8],
    map_error: impl FnOnce(String) -> ScanArchiveError,
) -> Result<T, ScanArchiveError> {
    serde_json::from_slice(data).map_err(|error| map_error(decoding_error_description(&error)))
}

fn exceeds_supported_size() -> String {
    "section exceeds supported size".to_owned()
}

fn bounded_section_size(
    item_count: i64,
    base_byte_count: i64,
    byte_count_per_item: i64,
    absolute_maximum: i64,
) -> i64 {
    if item_count <= 0 {
        return base_byte_count.min(absolute_maximum);
    }
    item_count
        .checked_mul(byte_count_per_item)
        .and_then(|item_bytes| base_byte_count.checked_add(item_bytes))
        .map_or(absolute_maximum, |total| total.min(absolute_maximum))
}

fn maximum_topology_size(node_count: i64) -> usize {
    let size = bounded_section_size(node_count, 64 * 1_024, 96, MAXIMUM_TOPOLOGY_BYTE_COUNT);
    usize::try_from(size).unwrap_or(usize::MAX)
}

fn maximum_warnings_size(warning_count: i64) -> usize {
    let size = bounded_section_size(warning_count, 64 * 1_024, 64 * 1_024, MAXIMUM_WARNINGS_BYTE_COUNT);
    usize::try_from(size).unwrap_or(usize::MAX)
}

fn repaired_stats_warning(root_id: &str) -> ScanWarning {
    ScanWarning {
        path: root_id.to_owned(),
        message: "Archive stats did not match node payload. Radix repaired totals during import.".to_owned(),
        category: WarningCategory::FileSystem,
        affects_coverage: false,
    }
}

/// `URL.pathExtension.lowercased() == "radixscan"`.
fn validate_archive_extension(path: &Path) -> Result<(), ScanArchiveError> {
    let matches = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.to_lowercase() == FILE_EXTENSION);
    if matches {
        Ok(())
    } else {
        Err(ScanArchiveError::InvalidArchivePackage(format!(
            "expected a .{FILE_EXTENSION} package"
        )))
    }
}

fn validate_package(path: &Path) -> Result<(), ScanArchiveError> {
    validate_archive_extension(path)?;
    if fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
        Ok(())
    } else {
        Err(ScanArchiveError::InvalidArchivePackage(format!(
            "expected a .{FILE_EXTENSION} package directory"
        )))
    }
}

fn validate_manifest_header(format: &str, format_version: i64) -> Result<(), ScanArchiveError> {
    if format != FORMAT_IDENTIFIER {
        return Err(ScanArchiveError::UnsupportedFormat(format.to_owned()));
    }
    if !(OLDEST_SUPPORTED_FORMAT_VERSION..=CURRENT_FORMAT_VERSION).contains(&format_version) {
        return Err(ScanArchiveError::UnsupportedVersion(format_version));
    }
    Ok(())
}

fn validate_manifest(manifest: &ScanArchiveDocument) -> Result<(), ScanArchiveError> {
    validate_manifest_header(&manifest.format, manifest.format_version)?;
    let summary = &manifest.snapshot;
    if !summary.is_complete {
        return Err(ScanArchiveError::Manifest("snapshot is not complete".to_owned()));
    }
    if summary.node_count <= 0 {
        return Err(ScanArchiveError::Manifest("snapshot has no nodes".to_owned()));
    }
    if summary.node_count > i64::from(u32::MAX) {
        return Err(ScanArchiveError::Nodes(format!(
            "manifest expected {} nodes, exceeding the supported node count",
            summary.node_count
        )));
    }
    if summary.root_id.is_empty() || !crate::models::swift_eq(&summary.root_id, &summary.target.path) {
        return Err(ScanArchiveError::Manifest(
            "snapshot root does not match target path".to_owned(),
        ));
    }
    if let Some(options) = &summary.scan_options
        && scan_options_fingerprint(Some(options)) != summary.scan_options_fingerprint
    {
        return Err(ScanArchiveError::Integrity(
            "scan options fingerprint mismatch".to_owned(),
        ));
    }
    let integrity = &manifest.integrity;
    if integrity.algorithm != "sha256" {
        return Err(ScanArchiveError::Integrity(format!(
            "unsupported integrity algorithm {}",
            integrity.algorithm
        )));
    }
    // Only versions 3 to 5 store the hierarchy in its own section.
    let has_topology = manifest.format_version <= 5;
    if manifest.sections.topology.is_some() != has_topology {
        return Err(ScanArchiveError::Manifest(
            "invalid topology section path".to_owned(),
        ));
    }
    if manifest.format_version >= 5 {
        if integrity.domain != ScanArchiveIntegrityDomain::for_version(manifest.format_version) {
            return Err(ScanArchiveError::Integrity(
                "unsupported or missing integrity domain".to_owned(),
            ));
        }
        let present = |value: &Option<String>| value.as_deref().is_some_and(|text| !text.is_empty());
        if integrity.nodes.is_empty()
            || has_topology && !present(&integrity.topology)
            || !present(&integrity.warnings)
            || !present(&integrity.stats)
        {
            return Err(ScanArchiveError::Integrity(
                "snapshot section checksums are incomplete".to_owned(),
            ));
        }
        if !manifest
            .section_byte_counts
            .is_some_and(|counts| counts.are_valid() && counts.topology.is_some() == has_topology)
        {
            return Err(ScanArchiveError::Integrity(
                "snapshot section byte counts are incomplete or invalid".to_owned(),
            ));
        }
    }
    Ok(())
}

fn resolved_section_encodings(
    manifest: &ScanArchiveDocument,
) -> Result<ScanArchiveSectionEncodings, ScanArchiveError> {
    let expected = match manifest.format_version {
        3 | 4 => return Ok(ScanArchiveSectionEncodings::IDENTITY),
        5 => ScanArchiveSectionEncodings::VERSION_FIVE,
        6 => ScanArchiveSectionEncodings::VERSION_SIX,
        other => return Err(ScanArchiveError::UnsupportedVersion(other)),
    };
    if manifest.section_encodings == Some(expected) {
        Ok(expected)
    } else {
        Err(ScanArchiveError::Manifest(
            "snapshot section encodings are unsupported or incomplete".to_owned(),
        ))
    }
}

fn section_path(name: &str, archive: &Path, description: &str) -> Result<PathBuf, ScanArchiveError> {
    let invalid = || ScanArchiveError::Manifest(format!("invalid {description} section path"));
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return Err(invalid());
    }
    let path = archive.join(name);
    if fs::read_link(&path).is_ok() {
        return Err(invalid());
    }
    Ok(path)
}

fn file_byte_count(path: &Path) -> io::Result<Result<i64, ScanArchiveError>> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Ok(Err(ScanArchiveError::Integrity(
            "archive section is not a regular file".to_owned(),
        )));
    }
    Ok(Ok(i64::try_from(metadata.len()).unwrap_or(i64::MAX)))
}

fn validate_section_byte_count(
    expected: i64,
    path: &Path,
    description: &str,
) -> Result<(), ScanArchiveError> {
    let actual = file_byte_count(path).map_err(|_| {
        ScanArchiveError::Integrity(format!("{description} section is missing or unreadable"))
    })??;
    if actual == expected {
        Ok(())
    } else {
        Err(ScanArchiveError::Integrity(format!(
            "{description} stored byte count mismatch"
        )))
    }
}

fn read_data(
    path: &Path,
    maximum_byte_count: usize,
    map_error: &dyn Fn(String) -> ScanArchiveError,
    check: &mut dyn FnMut() -> Result<(), Cancelled>,
) -> Result<Vec<u8>, ScanArchiveError> {
    let mut file = File::open(path).map_err(|error| map_error(io_description(&error, path)))?;
    let mut data = Vec::with_capacity(maximum_byte_count.min(SECTION_READ_CHUNK_BYTE_COUNT));
    let mut chunk = vec![0; SECTION_READ_CHUNK_BYTE_COUNT];
    loop {
        check()?;
        let remaining = maximum_byte_count - data.len();
        let next = SECTION_READ_CHUNK_BYTE_COUNT.min(remaining.saturating_add(1));
        let read = match file.read(&mut chunk[..next]) {
            Ok(0) => return Ok(data),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(map_error(io_description(&error, path))),
        };
        data.extend_from_slice(&chunk[..read]);
        if data.len() > maximum_byte_count {
            return Err(map_error(exceeds_supported_size()));
        }
    }
}

fn read_section_data(
    path: &Path,
    maximum_byte_count: usize,
    encoding: ScanArchiveSectionEncoding,
    expected_checksum: Option<&str>,
    description: &str,
    map_error: &dyn Fn(String) -> ScanArchiveError,
    check: &mut dyn FnMut() -> Result<(), Cancelled>,
) -> Result<Vec<u8>, ScanArchiveError> {
    let mut reader = ScanArchiveSectionReader::open_checked(path, encoding)
        .map_err(|failure| map_section_failure(failure, map_error))?;
    let mut data = Vec::with_capacity(maximum_byte_count.min(SECTION_READ_CHUNK_BYTE_COUNT));
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    loop {
        let remaining = maximum_byte_count - data.len();
        let next = SECTION_READ_CHUNK_BYTE_COUNT.min(remaining.saturating_add(1));
        let chunk = reader
            .read_checked(next, check)
            .map_err(|failure| map_section_failure(failure, map_error))?;
        if chunk.is_empty() {
            break;
        }
        data.extend_from_slice(&chunk);
        sha2::Digest::update(&mut hasher, &chunk);
        if data.len() > maximum_byte_count {
            return Err(map_error(exceeds_supported_size()));
        }
    }
    if let Some(expected) = expected_checksum
        && section::checksum_text(hasher) != expected
    {
        return Err(ScanArchiveError::Integrity(format!(
            "{description} checksum mismatch"
        )));
    }
    Ok(data)
}

struct JsonSection<'a> {
    path: &'a Path,
    maximum_byte_count: usize,
    encoding: ScanArchiveSectionEncoding,
    expected_checksum: Option<&'a str>,
    description: &'a str,
}

fn read_json<T: DeserializeOwned>(
    section: &JsonSection<'_>,
    map_error: &dyn Fn(String) -> ScanArchiveError,
    check: &mut dyn FnMut() -> Result<(), Cancelled>,
) -> Result<T, ScanArchiveError> {
    let data =
        if section.encoding == ScanArchiveSectionEncoding::Identity && section.expected_checksum.is_none() {
            read_data(section.path, section.maximum_byte_count, map_error, check)?
        } else {
            read_section_data(
                section.path,
                section.maximum_byte_count,
                section.encoding,
                section.expected_checksum,
                section.description,
                map_error,
                check,
            )?
        };
    decode_json(&data, map_error)
}

/// Writes `json` compactly to `path` and returns its checksum.
fn write_json(json: &json::Json, path: &Path) -> Result<String, ScanArchiveError> {
    let data = json.to_bytes(Layout::Compact);
    fs::write(path, &data).map_err(|error| ScanArchiveError::io(&error))?;
    Ok(section::checksum_of(&data))
}

fn archive_logical_size(
    archive: &Path,
    check: &mut dyn FnMut() -> Result<(), Cancelled>,
) -> Result<i64, ScanArchiveError> {
    let failure = |error: &io::Error| {
        ScanArchiveError::InvalidArchivePackage(format!(
            "could not calculate snapshot size: {}",
            io_description(error, archive)
        ))
    };
    let mut total: i64 = 0;
    let mut directories = vec![archive.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(&directory).map_err(|error| failure(&error))? {
            check()?;
            let entry = entry.map_err(|error| failure(&error))?;
            let metadata = entry.path().symlink_metadata().map_err(|error| failure(&error))?;
            if metadata.is_dir() {
                directories.push(entry.path());
            }
            if !metadata.is_file() {
                continue;
            }
            let size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
            total = total.checked_add(size).ok_or_else(|| {
                ScanArchiveError::InvalidArchivePackage("snapshot size exceeds supported range".to_owned())
            })?;
        }
    }
    Ok(total)
}

/// Imports and exports `.radixscan` packages.
#[derive(Default)]
pub struct ScanArchiveService {
    import_profile_reporter: Option<Box<ImportProfileReporter>>,
}

impl std::fmt::Debug for ScanArchiveService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanArchiveService")
            .field("profiles_imports", &self.import_profile_reporter.is_some())
            .finish()
    }
}

impl ScanArchiveService {
    /// A service without import profiling.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A service that reports import phase durations.
    #[must_use]
    pub fn with_import_profile_reporter(
        reporter: impl Fn(ScanArchiveImportProfilePhase, Duration) + Send + Sync + 'static,
    ) -> Self {
        Self {
            import_profile_reporter: Some(Box::new(reporter)),
        }
    }

    fn operation<'a>(
        &'a self,
        progress: Option<ProgressCallback<'a>>,
        check: &'a mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Operation<'a> {
        Operation {
            profile: self.import_profile_reporter.as_deref(),
            progress,
            check,
        }
    }

    /// Base64 SHA-256 of the options' pretty-printed JSON.
    #[must_use]
    pub fn scan_options_fingerprint(options: Option<&radix_core::snapshot::ScanOptions>) -> Option<String> {
        scan_options_fingerprint(options)
    }

    /// Writes `snapshot` to `destination` (a `.radixscan` package path).
    ///
    /// The package is assembled next to the destination and installed only
    /// after every section was written; an existing package is replaced, or
    /// kept with `keep_both`.
    ///
    /// # Errors
    /// [`ScanArchiveError::IncompleteSnapshot`], an unsupported version, a
    /// wrong extension, write failures and cancellation.
    pub fn export(
        &self,
        snapshot: &ScanSnapshot,
        destination: &Path,
        options: &ScanArchiveExportOptions,
        progress: Option<ProgressCallback<'_>>,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<ScanArchiveExportResult, ScanArchiveError> {
        let mut progress = progress;
        let mut op = self.operation(reborrow(&mut progress), &mut check);
        op.check()?;
        if !snapshot.is_complete {
            return Err(ScanArchiveError::IncompleteSnapshot);
        }
        let encodings = match options.format_version {
            4 => ScanArchiveSectionEncodings::IDENTITY,
            5 => ScanArchiveSectionEncodings::VERSION_FIVE,
            6 => ScanArchiveSectionEncodings::VERSION_SIX,
            other => return Err(ScanArchiveError::UnsupportedVersion(other)),
        };
        validate_archive_extension(destination)?;

        let mut package = TemporaryPackage {
            path: create_temporary_archive_directory(destination)?,
            installed: false,
        };
        let archive = package.path.clone();
        let has_integrity = options.format_version >= 5;
        let sections = ScanArchiveSections {
            nodes: match encodings.nodes {
                ScanArchiveSectionEncoding::Identity => NODES_FILE_NAME,
                ScanArchiveSectionEncoding::Lzfse => COMPRESSED_NODES_FILE_NAME,
                ScanArchiveSectionEncoding::ColumnarLzfse => TREE_FILE_NAME,
            }
            .to_owned(),
            topology: encodings.topology.map(|encoding| {
                if encoding == ScanArchiveSectionEncoding::Lzfse {
                    COMPRESSED_TOPOLOGY_FILE_NAME
                } else {
                    TOPOLOGY_FILE_NAME
                }
                .to_owned()
            }),
            warnings: WARNINGS_FILE_NAME.to_owned(),
            stats: STATS_FILE_NAME.to_owned(),
        };
        let nodes_path = archive.join(&sections.nodes);
        let topology_path = sections.topology.as_ref().map(|name| archive.join(name));
        let warnings_path = archive.join(&sections.warnings);
        let stats_path = archive.join(&sections.stats);
        let manifest_path = archive.join(MANIFEST_FILE_NAME);

        op.report(ScanArchiveProgress::new(
            ScanArchiveProgressPhase::Preparing,
            "Preparing archive",
        ));
        let (node_checksum, topology_checksum) = match (&topology_path, encodings.topology) {
            (Some(topology_path), Some(encoding)) => {
                let nodes =
                    node_io::write_nodes(&snapshot.tree_store, &nodes_path, encodings.nodes, &mut op)?;
                op.check()?;
                op.report(ScanArchiveProgress::new(
                    ScanArchiveProgressPhase::WritingTopology,
                    "Writing topology",
                ));
                let topology =
                    node_io::write_topology(&snapshot.tree_store, topology_path, encoding, &mut op)?;
                (nodes, Some(topology))
            }
            _ => (
                tree_io::write_tree(&snapshot.tree_store, &nodes_path, &mut op)?,
                None,
            ),
        };

        op.report(ScanArchiveProgress::new(
            ScanArchiveProgressPhase::WritingMetadata,
            "Writing metadata",
        ));
        let warnings = json::Json::Array(
            snapshot
                .scan_warnings
                .iter()
                .map(|warning| ScanArchiveWarning::new(warning).to_json())
                .collect(),
        );
        let warnings_checksum = write_json(&warnings, &warnings_path)?;
        let stats_checksum = write_json(
            &ScanArchiveStats::new(snapshot.aggregate_stats()).to_json(),
            &stats_path,
        )?;
        let section_byte_counts = if has_integrity {
            let count = |path: &Path| -> Result<i64, ScanArchiveError> {
                file_byte_count(path).map_err(|error| ScanArchiveError::io(&error))?
            };
            Some(crate::models::ScanArchiveSectionByteCounts {
                nodes: count(&nodes_path)?,
                topology: topology_path.as_deref().map(count).transpose()?,
                warnings: count(&warnings_path)?,
                stats: count(&stats_path)?,
            })
        } else {
            None
        };

        let manifest = ScanArchiveDocument::new(
            snapshot::now(),
            options.app_version.as_deref().unwrap_or("unknown"),
            snapshot,
            options.path_mode,
            options.format_version,
            ManifestSectionInfo {
                sections,
                node_checksum,
                topology_checksum: topology_checksum.filter(|_| has_integrity),
                warnings_checksum: has_integrity.then_some(warnings_checksum),
                stats_checksum: has_integrity.then_some(stats_checksum),
                section_encodings: has_integrity.then_some(encodings),
                section_byte_counts,
            },
        );
        write_json(&manifest.to_json(), &manifest_path)?;

        op.check()?;
        let installed = install_archive(&archive, destination, options.keep_both)?;
        package.installed = true;
        Ok(ScanArchiveExportResult {
            archive_path: installed,
        })
    }

    fn read_validated_manifest(
        source: &Path,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<ScanArchiveDocument, ScanArchiveError> {
        validate_package(source)?;
        let manifest_data = read_data(
            &source.join(MANIFEST_FILE_NAME),
            MAXIMUM_MANIFEST_BYTE_COUNT,
            &ScanArchiveError::Manifest,
            check,
        )?;
        let header: ScanArchiveHeader = decode_json(&manifest_data, ScanArchiveError::Manifest)?;
        validate_manifest_header(&header.format, header.format_version)?;
        let manifest: ScanArchiveDocument = decode_json(&manifest_data, ScanArchiveError::Manifest)?;
        validate_manifest(&manifest)?;
        Ok(manifest)
    }

    /// Reads the manifest and stats of a package without its tree sections.
    ///
    /// # Errors
    /// Package, manifest, stats and integrity errors, and cancellation.
    pub fn preview_snapshot(
        &self,
        source: &Path,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<ScanArchivePreview, ScanArchiveError> {
        check()?;
        let manifest = Self::read_validated_manifest(source, &mut check)?;
        let encodings = resolved_section_encodings(&manifest)?;
        let stats_path = section_path(&manifest.sections.stats, source, "stats")?;
        if let Some(counts) = manifest.section_byte_counts {
            validate_section_byte_count(counts.stats, &stats_path, "stats")?;
        }
        let stats: ScanArchiveStats = read_json(
            &JsonSection {
                path: &stats_path,
                maximum_byte_count: MAXIMUM_STATS_BYTE_COUNT,
                encoding: encodings.stats,
                expected_checksum: manifest.integrity.stats.as_deref(),
                description: "stats",
            },
            &ScanArchiveError::Stats,
            &mut check,
        )?;
        stats.validate()?;
        let archive_size = archive_logical_size(source, &mut check)?;
        Ok(ScanArchivePreview::new(
            source.to_path_buf(),
            archive_size,
            &manifest,
            stats,
        ))
    }

    /// Reads a package into a snapshot.
    ///
    /// # Errors
    /// Package, manifest, node, topology, integrity and stats errors, and
    /// cancellation.
    #[allow(clippy::too_many_lines)]
    pub fn import_snapshot(
        &self,
        source: &Path,
        progress: Option<ProgressCallback<'_>>,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<ScanArchiveImportResult, ScanArchiveError> {
        let mut progress = progress;
        let mut op = self.operation(reborrow(&mut progress), &mut check);
        let metadata_started_at = op.profile_start();
        op.check()?;
        op.report(ScanArchiveProgress::new(
            ScanArchiveProgressPhase::ReadingManifest,
            "Reading manifest",
        ));
        let manifest = Self::read_validated_manifest(source, op.checker())?;
        let encodings = resolved_section_encodings(&manifest)?;

        let nodes_path = section_path(&manifest.sections.nodes, source, "nodes")?;
        let topology_path = manifest
            .sections
            .topology
            .as_ref()
            .map(|name| section_path(name, source, "topology"))
            .transpose()?;
        let warnings_path = section_path(&manifest.sections.warnings, source, "warnings")?;
        let stats_path = section_path(&manifest.sections.stats, source, "stats")?;
        if let Some(counts) = manifest.section_byte_counts {
            validate_section_byte_count(counts.nodes, &nodes_path, "nodes")?;
            if let (Some(count), Some(path)) = (counts.topology, &topology_path) {
                validate_section_byte_count(count, path, "topology")?;
            }
            validate_section_byte_count(counts.warnings, &warnings_path, "warnings")?;
            validate_section_byte_count(counts.stats, &stats_path, "stats")?;
        }
        let archived_stats: ScanArchiveStats = read_json(
            &JsonSection {
                path: &stats_path,
                maximum_byte_count: MAXIMUM_STATS_BYTE_COUNT,
                encoding: encodings.stats,
                expected_checksum: manifest.integrity.stats.as_deref(),
                description: "stats",
            },
            &ScanArchiveError::Stats,
            op.checker(),
        )?;
        archived_stats.validate()?;

        // Validated against `u32::MAX` above.
        let expected_node_count = usize::try_from(manifest.snapshot.node_count).unwrap_or(usize::MAX);
        let tree_store = if let (Some(topology_path), Some(encoding)) = (&topology_path, encodings.topology) {
            op.report(ScanArchiveProgress::new(
                ScanArchiveProgressPhase::ReadingTopology,
                "Reading topology",
            ));
            let archived_topology: ScanArchiveTopology = read_json(
                &JsonSection {
                    path: topology_path,
                    maximum_byte_count: maximum_topology_size(manifest.snapshot.node_count),
                    encoding,
                    expected_checksum: manifest.integrity.topology.as_deref(),
                    description: "topology",
                },
                &ScanArchiveError::Topology,
                op.checker(),
            )?;
            op.finish_profile(
                ScanArchiveImportProfilePhase::ReadArchiveMetadata,
                metadata_started_at,
            );
            node_io::read_tree_store(
                &node_io::NodeSection {
                    path: &nodes_path,
                    expected_checksum: &manifest.integrity.nodes,
                    expected_node_count,
                    encoding: encodings.nodes,
                },
                manifest.format_version,
                &archived_topology,
                &manifest.snapshot.root_id,
                &mut op,
            )?
        } else {
            op.finish_profile(
                ScanArchiveImportProfilePhase::ReadArchiveMetadata,
                metadata_started_at,
            );
            tree_io::read_tree(
                &nodes_path,
                &manifest.snapshot.root_id,
                expected_node_count,
                &manifest.integrity.nodes,
                &mut op,
            )?
        };

        let finalization_started_at = op.profile_start();
        op.report(ScanArchiveProgress::new(
            ScanArchiveProgressPhase::ReadingMetadata,
            "Reading metadata",
        ));
        let warnings: Vec<ScanArchiveWarning> = read_json(
            &JsonSection {
                path: &warnings_path,
                maximum_byte_count: maximum_warnings_size(manifest.snapshot.warning_count),
                encoding: encodings.warnings,
                expected_checksum: manifest.integrity.warnings.as_deref(),
                description: "warnings",
            },
            &|detail| ScanArchiveError::Manifest(format!("warnings section failed: {detail}")),
            op.checker(),
        )?;
        op.check()?;
        op.report(ScanArchiveProgress::new(
            ScanArchiveProgressPhase::RebuildingSnapshot,
            "Rebuilding snapshot",
        ));

        if i64::try_from(warnings.len()).ok() != Some(manifest.snapshot.warning_count) {
            return Err(ScanArchiveError::Manifest(format!(
                "warning count in manifest: {}, actual count: {}",
                manifest.snapshot.warning_count,
                warnings.len()
            )));
        }
        let mut imported_warnings = warnings
            .iter()
            .map(ScanArchiveWarning::model_warning)
            .collect::<Result<Vec<_>, _>>()?;
        if !archived_stats.matches(tree_store.aggregate_stats()) {
            imported_warnings.push(repaired_stats_warning(tree_store.root_id()));
        }

        let summary = &manifest.snapshot;
        let snapshot = ScanSnapshot::new(SnapshotSpec {
            id: Some(summary.id),
            target: summary.target.model_target(),
            tree_store,
            started_at: summary.started_at,
            tree_read_started_at: None,
            finished_at: summary.finished_at,
            scan_warnings: imported_warnings,
            is_complete: summary.is_complete,
            scan_options: summary.scan_options.clone(),
            volume_capacity: summary.volume_capacity,
            source: ScanSnapshotSource::Imported(ImportedSnapshotContext {
                source_path: source.to_string_lossy().into_owned(),
                imported_at: snapshot::now(),
                path_mode: summary.path_mode,
                live_action_capability: match summary.path_mode {
                    ScanArchivePathMode::Absolute => ImportedSnapshotLiveActionCapability::PathValidation,
                },
            }),
            incremental_checkpoint: None,
            preserving_expansions_from: None,
        });
        op.finish_profile(
            ScanArchiveImportProfilePhase::FinishSnapshot,
            finalization_started_at,
        );

        Ok(ScanArchiveImportResult {
            archive_path: source.to_path_buf(),
            snapshot,
            manifest,
        })
    }
}

fn create_temporary_archive_directory(destination: &Path) -> Result<PathBuf, ScanArchiveError> {
    let parent = destination.parent().unwrap_or_else(|| Path::new("/"));
    let name = destination
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = parent.join(format!(
        ".{name}.{}.tmp",
        json::uuid_string(snapshot::new_snapshot_id())
    ));
    fs::create_dir(&temporary).map_err(|error| ScanArchiveError::io(&error))?;
    Ok(temporary)
}

/// The `stem (n).radixscan` sibling used by keep-both installs.
#[must_use]
pub fn keep_both_candidate(destination: &Path, suffix: u64) -> PathBuf {
    let stem = destination
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let parent = destination.parent().unwrap_or_else(|| Path::new("/"));
    parent.join(format!("{stem} ({suffix}).{FILE_EXTENSION}"))
}

fn install_archive(
    temporary: &Path,
    destination: &Path,
    keep_both: bool,
) -> Result<PathBuf, ScanArchiveError> {
    if !keep_both && destination.symlink_metadata().is_ok() {
        fs_ops::replace_item(destination, temporary).map_err(|error| ScanArchiveError::io(&error))?;
        return Ok(destination.to_path_buf());
    }
    let mut candidate = destination.to_path_buf();
    let mut suffix = 1;
    loop {
        match fs_ops::move_item(temporary, &candidate) {
            Ok(()) => return Ok(candidate),
            // A competing package can appear between the existence check and the rename.
            Err(error) if keep_both && fs_ops::is_occupied(&error) => {
                suffix += 1;
                candidate = keep_both_candidate(destination, suffix);
            }
            Err(error) => return Err(ScanArchiveError::io(&error)),
        }
    }
}

/// `Name yyyy-MM-dd HH.mm.ss`: the target's sanitized display name and the
/// finish time (or `now`), formatted at `utc_offset_seconds` from UTC (the
/// local offset at that time; Swift's `DateFormatter` uses the current time
/// zone).
#[must_use]
pub fn default_export_file_name(snapshot: &ScanSnapshot, now: Timestamp, utc_offset_seconds: i64) -> String {
    let date = snapshot.finished_at.unwrap_or(now);
    let [year, month, day, hour, minute, second] =
        json::calendar_fields(json::unix_seconds(date), utc_offset_seconds);
    let target_name = sanitized_file_name(&snapshot.target.display_name);
    format!("{target_name} {year:04}-{month:02}-{day:02} {hour:02}.{minute:02}.{second:02}")
}

/// The autosave destination: `folder/<default name>.radixscan`, exported
/// with `keep_both` so earlier autosaves are kept.
#[must_use]
pub fn autosave_destination(
    folder: &Path,
    snapshot: &ScanSnapshot,
    now: Timestamp,
    utc_offset_seconds: i64,
) -> PathBuf {
    folder.join(format!(
        "{}.{FILE_EXTENSION}",
        default_export_file_name(snapshot, now, utc_offset_seconds)
    ))
}

/// `CharacterSet.controlCharacters` (Unicode Cc and Cf) and `.newlines`.
const fn is_control_or_newline(scalar: char) -> bool {
    matches!(scalar,
        '\u{0}'..='\u{1F}' | '\u{7F}'..='\u{9F}' // Cc (includes \n \r U+0085)
        | '\u{AD}' | '\u{600}'..='\u{605}' | '\u{61C}' | '\u{6DD}' | '\u{70F}' | '\u{890}'..='\u{891}'
        | '\u{8E2}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}'
        | '\u{110BD}' | '\u{110CD}' | '\u{13430}'..='\u{1343F}' | '\u{1BCA0}'..='\u{1BCA3}'
        | '\u{1D173}'..='\u{1D17A}' | '\u{E0001}' | '\u{E0020}'..='\u{E007F}' // Cf
        | '\u{2028}' | '\u{2029}' // newlines beyond Cc
    )
}

/// Swift `sanitizedFileName`: `/`, `:`, newlines and control characters
/// become `-`, surrounding whitespace is trimmed, empty or over-long
/// (> 175 UTF-8 bytes) names become "Radix Scan", and a leading `.` gets a
/// "Radix " prefix.
#[must_use]
pub fn sanitized_file_name(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|scalar| {
            if scalar == '/' || scalar == ':' || is_control_or_newline(scalar) {
                '-'
            } else {
                scalar
            }
        })
        .collect();
    let trimmed = replaced.trim_matches(char::is_whitespace);
    if trimmed.is_empty() || trimmed.len() > 175 {
        return "Radix Scan".to_owned();
    }
    if trimmed.starts_with('.') {
        format!("Radix {trimmed}")
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_sizes_saturate() {
        assert_eq!(maximum_topology_size(0), 64 * 1_024);
        assert_eq!(maximum_topology_size(10), 64 * 1_024 + 960);
        assert_eq!(maximum_topology_size(i64::MAX), 512 * 1_024 * 1_024);
        assert_eq!(maximum_warnings_size(1), 128 * 1_024);
    }

    #[test]
    fn file_names_are_sanitized_like_swift() {
        assert_eq!(sanitized_file_name("  Macintosh HD  "), "Macintosh HD");
        assert_eq!(sanitized_file_name("a/b:c\nd"), "a-b-c-d");
        assert_eq!(sanitized_file_name(".hidden"), "Radix .hidden");
        assert_eq!(sanitized_file_name("   "), "Radix Scan");
        assert_eq!(sanitized_file_name(&"x".repeat(176)), "Radix Scan");
        assert_eq!(sanitized_file_name("a\u{200B}b"), "a-b");
    }

    #[test]
    fn keep_both_candidates_use_the_stem() {
        assert_eq!(
            keep_both_candidate(Path::new("/x/Export.radixscan"), 2),
            PathBuf::from("/x/Export (2).radixscan")
        );
    }
}
