//! Archive errors (Swift `ScanArchiveError`, plus the Swift errors the
//! service lets through unchanged: cancellation, file-system and encoding
//! failures).

use std::fmt;
use std::io;

use radix_core::Cancelled;

use crate::section::SectionStreamError;

/// Why an archive operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanArchiveError {
    IncompleteSnapshot,
    InvalidArchivePackage(String),
    UnsupportedFormat(String),
    UnsupportedVersion(i64),
    Manifest(String),
    Nodes(String),
    Topology(String),
    Integrity(String),
    Stats(String),
    /// The cancellation check stopped the work (Swift `CancellationError`).
    Cancelled,
    /// A file-system failure outside the cases above (Swift `CocoaError`).
    Io {
        kind: io::ErrorKind,
        message: String,
    },
    /// The compressed transport failed while writing.
    SectionStream(SectionStreamError),
    /// A value could not be encoded (Swift `EncodingError`).
    Encoding(String),
}

impl ScanArchiveError {
    pub(crate) fn io(error: &io::Error) -> Self {
        Self::Io {
            kind: error.kind(),
            message: error.to_string(),
        }
    }
}

impl fmt::Display for ScanArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IncompleteSnapshot => f.write_str("Only complete scans can be exported."),
            Self::InvalidArchivePackage(detail) => {
                write!(f, "The Radix scan snapshot package is invalid: {detail}")
            }
            Self::UnsupportedFormat(format) => write!(f, "Unsupported Radix scan snapshot format: {format}."),
            Self::UnsupportedVersion(version) => {
                write!(f, "Unsupported Radix scan snapshot version: {version}.")
            }
            Self::Manifest(detail) => write!(f, "Radix could not read the scan snapshot manifest: {detail}"),
            Self::Nodes(detail) => write!(f, "Radix could not read the scan snapshot node payload: {detail}"),
            Self::Topology(detail) => write!(f, "Radix could not read the scan snapshot topology: {detail}"),
            Self::Integrity(detail) => write!(f, "Radix scan snapshot integrity check failed: {detail}"),
            Self::Stats(detail) => write!(f, "Radix could not read the scan snapshot stats: {detail}"),
            Self::Cancelled => Cancelled.fmt(f),
            Self::Io { message, .. } => f.write_str(message),
            Self::SectionStream(error) => error.fmt(f),
            Self::Encoding(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for ScanArchiveError {}

impl From<Cancelled> for ScanArchiveError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}
