//! Import and export of `.radixscan` scan snapshot packages (format
//! versions 3–5 are read, version 5 is written), ported from the Swift
//! `ScanArchive*` services at the pinned reference.
//!
//! A package is a directory holding `manifest.json` and four sections:
//! compact node records (`nodes.jsonl[.lzfse]`), the ordinal topology
//! (`topology.json[.lzfse]`), `warnings.json` and `stats.json`. Version 5
//! compresses the node and topology sections with LZFSE and records SHA-256
//! checksums of every decoded section plus stored byte counts.

mod codec;
pub mod error;
mod fs_ops;
mod json;
pub mod models;
mod node_io;
pub mod section;
pub mod service;
mod topology;

pub use error::ScanArchiveError;
pub use models::{
    FORMAT_IDENTIFIER, ScanArchiveCloneIdentity, ScanArchiveCompactNode, ScanArchiveCreatedBy,
    ScanArchiveDocument, ScanArchiveFileIdentity, ScanArchiveFileIdentityKind, ScanArchiveHeader,
    ScanArchiveIntegrity, ScanArchiveIntegrityDomain, ScanArchiveNode, ScanArchiveResolvedTopology,
    ScanArchiveSectionByteCounts, ScanArchiveSectionEncoding, ScanArchiveSectionEncodings,
    ScanArchiveSections, ScanArchiveSnapshotSummary, ScanArchiveStats, ScanArchiveTarget,
    ScanArchiveTopology, ScanArchiveWarning, scan_options_fingerprint,
};
pub use section::{ScanArchiveSectionReader, ScanArchiveSectionWriter, SectionStreamError};
pub use service::{
    CURRENT_FORMAT_VERSION, FILE_EXTENSION, ImportProfileReporter, ProgressCallback,
    ScanArchiveExportOptions, ScanArchiveExportResult, ScanArchiveImportProfilePhase,
    ScanArchiveImportResult, ScanArchivePreview, ScanArchiveProgress, ScanArchiveProgressPhase,
    ScanArchiveService, autosave_destination, default_export_file_name, keep_both_candidate,
    sanitized_file_name,
};
