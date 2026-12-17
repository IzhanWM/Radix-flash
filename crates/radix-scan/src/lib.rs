//! Support layer for the Radix Flash scan engine.
//!
//! These modules port the pieces of the Swift scanner that the engine
//! (`ScanEngine.swift`) builds on, programmed against the
//! [`radix_fs::FileSystem`] and [`radix_fs::Directory`] traits:
//!
//! - [`metadata`] — `NodeMetadata`, `ScanMetadataLoader` and the volume
//!   capability caches;
//! - [`package`] — `PackageClassifier`;
//! - [`entry`] — `DirectoryEntry` and the probe listing;
//! - [`filter`] — `ScanDirectoryEntryFilter`;
//! - [`descriptor_pool`] — `ScanDirectoryDescriptorPool`;
//! - [`path_index`] and [`path_resolver`] — `ScanPathIndex`,
//!   `ScanPathResolver` and `DirectoryNamespaceResolver`;
//! - [`warnings`] — `ScanWarningFactory`;
//! - [`diagnostics`] — `ScanDiagnostics`;
//! - [`policy`] — scan behavior, volume boundaries, worker limits and the
//!   engine's pure static helpers;
//! - [`summary`] — the auto-summary gate and probe, the package and
//!   auto-summary summarizer, and the scan-scoped summary worker pool;
//! - [`engine`] — `ScanEngine` itself: the parallel scheduler, traversal,
//!   leaf batching, bottom-up assembly and snapshot construction;
//! - [`incremental`] — `IncrementalScanService` and
//!   `IncrementalRescanPlanner`: rescans that relist changed directories and
//!   reuse unchanged folders, falling back to full scans.
//!
//! Foundation-only inputs (`isPackage`, `fileResourceIdentifier`,
//! `volumeAvailableCapacityForImportantUsage`, the hardware and power state)
//! are injectable providers. Their defaults work everywhere; the macOS
//! implementations arrive with the objc2 platform layer.

use std::fmt;
use std::io;

use radix_core::Cancelled;

pub mod descriptor_pool;
pub mod diagnostics;
pub mod engine;
pub mod entry;
pub mod filter;
pub mod incremental;
pub mod metadata;
pub mod package;
pub mod path_index;
pub mod path_resolver;
pub mod policy;
pub mod summary;
pub mod warnings;

/// A cancellation check, as in `radix-core`.
pub type CancellationCheck<'a> = dyn FnMut() -> Result<(), Cancelled> + 'a;

/// A scan operation stopped by cancellation or a file-system error.
///
/// Swift throws `CancellationError`, an `NSError` in the POSIX domain, or
/// one of `ScanEngine`'s own errors; this is the Rust form of them.
#[derive(Debug)]
pub enum ScanError {
    Cancelled,
    Io(io::Error),
    /// Swift `ScanEngineError.cloudOnlyRoot`: the scan root is a dataless
    /// cloud placeholder.
    CloudOnlyRoot,
    /// Swift `ScanEngineError.missingRootNode`: the scan produced no root,
    /// or the shallow-listing directory cannot be traversed.
    MissingRootNode,
}

impl ScanError {
    /// The POSIX error code, if this is a file-system error with one.
    #[must_use]
    pub fn raw_os_error(&self) -> Option<i32> {
        match self {
            Self::Io(error) => error.raw_os_error(),
            Self::Cancelled | Self::CloudOnlyRoot | Self::MissingRootNode => None,
        }
    }

    /// The error as an [`io::Error`]: the file-system error itself, `ECANCELED`
    /// for a cancellation, and [`io::ErrorKind::Other`] with the message for
    /// the engine's own errors.
    #[must_use]
    pub fn into_io_error(self) -> io::Error {
        match self {
            Self::Io(error) => error,
            Self::Cancelled => io::Error::from_raw_os_error(libc::ECANCELED),
            other @ (Self::CloudOnlyRoot | Self::MissingRootNode) => io::Error::other(other.to_string()),
        }
    }

    /// Whether this is a cancellation.
    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    /// A file-system error with a POSIX code.
    #[must_use]
    pub fn from_errno(code: i32) -> Self {
        Self::Io(io::Error::from_raw_os_error(code))
    }
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => Cancelled.fmt(f),
            Self::Io(error) => error.fmt(f),
            Self::CloudOnlyRoot => f.write_str(
                "The selected item is stored only in cloud storage and has no on-disk data to scan.",
            ),
            Self::MissingRootNode => f.write_str("The scan could not assemble a root node."),
        }
    }
}

impl std::error::Error for ScanError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Cancelled | Self::CloudOnlyRoot | Self::MissingRootNode => None,
        }
    }
}

impl From<Cancelled> for ScanError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl From<io::Error> for ScanError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Swift `url.path` of `name` inside `parent_path`: `/name` under the root,
/// `parent/name` elsewhere.
#[must_use]
pub fn child_path(parent_path: &str, name: &str) -> String {
    let mut path = String::with_capacity(parent_path.len() + name.len() + 1);
    path.push_str(parent_path);
    if !parent_path.ends_with('/') {
        path.push('/');
    }
    path.push_str(name);
    path
}

/// Swift `url.lastPathComponent` of an absolute path string: the last
/// non-empty component, `/` for the root, and the input itself when it has
/// no slash.
#[must_use]
pub fn last_path_component(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return if path.is_empty() { "" } else { "/" };
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

/// Swift `url.deletingLastPathComponent().path` of an absolute path string.
#[must_use]
pub fn parent_path(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/",
        Some(index) => &trimmed[..index],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_types_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<metadata::ScanMetadataLoader>();
        assert_send_sync::<metadata::LinkCountCapabilityCache>();
        assert_send_sync::<metadata::CloneMappingCapabilityCache>();
        assert_send_sync::<descriptor_pool::ScanDirectoryDescriptorPool<radix_fs::posix::PosixDirectory>>();
        assert_send_sync::<descriptor_pool::Lease<radix_fs::posix::PosixDirectory>>();
        assert_send_sync::<path_resolver::DirectoryNamespaceResolver>();
        assert_send_sync::<diagnostics::ScanDiagnostics>();
        assert_send_sync::<entry::DirectoryEntry>();
        assert_send_sync::<policy::FirmlinkRoots>();
    }

    #[test]
    fn path_helpers_match_url_semantics() {
        assert_eq!(child_path("/", "a"), "/a");
        assert_eq!(child_path("/a", "b"), "/a/b");
        assert_eq!(last_path_component("/a/b"), "b");
        assert_eq!(last_path_component("/a/b/"), "b");
        assert_eq!(last_path_component("/"), "/");
        assert_eq!(last_path_component(""), "");
        assert_eq!(parent_path("/a/b"), "/a");
        assert_eq!(parent_path("/a"), "/");
        assert_eq!(parent_path("/"), "/");
    }
}
