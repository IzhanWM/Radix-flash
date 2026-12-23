//! Import and export of `.radixscan` scan snapshot packages (format
//! versions 3–6 are read, version 6 is written), ported from the Swift
//! `ScanArchive*` services at the pinned reference.
//!
//! A package is a directory holding `manifest.json`, `warnings.json`,
//! `stats.json` and the tree. Version 6 stores the tree in one binary section
//! (`tree.bin`, see `tree_layout`). Older ones use compact node records
//! (`nodes.jsonl[.lzfse]`) and the ordinal topology (`topology.json[.lzfse]`),
//! which version 5 compresses with LZFSE. From version 5 on, the manifest
//! holds SHA-256 checksums and byte counts of every section.

mod codec;
pub mod error;
mod fs_ops;
mod json;
pub mod models;
mod node_io;
pub mod section;
pub mod service;
mod tree_io;
mod tree_layout;

pub use error::ScanArchiveError;
pub use models::{
    FORMAT_IDENTIFIER, ScanArchiveCloneIdentity, ScanArchiveCompactNode, ScanArchiveCreatedBy,
    ScanArchiveDocument, ScanArchiveFileIdentity, ScanArchiveFileIdentityKind, ScanArchiveHeader,
    ScanArchiveIntegrity, ScanArchiveIntegrityDomain, ScanArchiveNode, ScanArchiveSectionByteCounts,
    ScanArchiveSectionEncoding, ScanArchiveSectionEncodings, ScanArchiveSections, ScanArchiveSnapshotSummary,
    ScanArchiveStats, ScanArchiveTarget, ScanArchiveTopology, ScanArchiveWarning, scan_options_fingerprint,
};
pub use section::{ScanArchiveSectionReader, ScanArchiveSectionWriter, SectionStreamError};
pub use service::{
    CURRENT_FORMAT_VERSION, FILE_EXTENSION, ImportProfileReporter, ProgressCallback,
    ScanArchiveExportOptions, ScanArchiveExportResult, ScanArchiveImportProfilePhase,
    ScanArchiveImportResult, ScanArchivePreview, ScanArchiveProgress, ScanArchiveProgressPhase,
    ScanArchiveService, autosave_destination, default_export_file_name, keep_both_candidate,
    sanitized_file_name,
};
