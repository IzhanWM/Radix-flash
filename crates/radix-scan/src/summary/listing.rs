//! Directory listings for summaries.
//!
//! [`SummaryCursor`] is the Rust form of Swift's
//! `BulkDirectoryEnumerator.Cursor` (opened by path, as Swift's
//! `makeCursor(at:)`): it reads one directory in batches, drops dataless and
//! (optionally) hidden entries, applies an exclusion callback by child name,
//! and builds [`DirectoryEntry`] values with classified metadata. Dropping
//! or invalidating a partially read cursor closes its descriptor.
//!
//! [`foundation_directory_contents`] is the path-based listing Swift's
//! summarizer and probe fall back to (`FileManager` with
//! `.skipsSubdirectoryDescendants`). Foundation does not skip dataless
//! entries; the callers do.

use std::fmt;
use std::io;
use std::sync::Arc;

use radix_core::Cancelled;
use radix_core::exclusion::ScanExclusionMatcher;
use radix_core::record::FileIdentity;
use radix_fs::{Directory, EntryMetadata, FileSystem};

use crate::entry::DirectoryEntry;
use crate::filter::includes_listed_entry;
use crate::metadata::ScanMetadataLoader;
use crate::{CancellationCheck, ScanError, child_path};

/// Why a cursor stopped.
#[derive(Debug)]
pub enum ListingError {
    /// The native listing cannot describe this directory (Swift
    /// `BulkDirectoryEnumerator.StreamError.unavailable`; a Rust backend's
    /// [`io::ErrorKind::Unsupported`] batch error).
    Unavailable,
    /// The open or read failed.
    Failed(io::Error),
    /// The cancellation check stopped the listing.
    Cancelled,
}

impl ListingError {
    /// The error a warning reports. `Unavailable` reads as `ENOTSUP`.
    #[must_use]
    pub fn into_io_error(self) -> io::Error {
        match self {
            Self::Failed(error) => error,
            Self::Unavailable => io::Error::from_raw_os_error(libc::ENOTSUP),
            Self::Cancelled => io::Error::from_raw_os_error(libc::ECANCELED),
        }
    }
}

impl From<Cancelled> for ListingError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

/// One batch from a [`SummaryCursor`].
#[derive(Clone, Debug, Default)]
pub struct CursorBatch {
    pub entries: Vec<DirectoryEntry>,
    /// Every entry the backend returned, including skipped ones.
    pub enumerated_item_count: usize,
    /// `None` when no exclusion callback is installed. Otherwise, counts
    /// only entries the callback rejected, not hidden or dataless entries
    /// filtered before it runs.
    pub entry_inclusion_excluded_item_count: Option<usize>,
}

/// Options for [`SummaryCursor::open`].
#[derive(Clone, Debug)]
pub struct CursorOptions<'a> {
    pub expected_identity: Option<&'a FileIdentity>,
    pub include_hidden_files: bool,
    /// Classify child directories as packages (Swift `loadsPackageMetadata`).
    pub loads_package_metadata: bool,
    /// Skip children this matcher excludes by name, before building entries
    /// (Swift's `EntryInclusion` callback). `None` installs no callback.
    pub entry_inclusion: Option<Arc<ScanExclusionMatcher>>,
}

impl Default for CursorOptions<'_> {
    fn default() -> Self {
        Self {
            expected_identity: None,
            include_hidden_files: true,
            loads_package_metadata: true,
            entry_inclusion: None,
        }
    }
}

/// A single-consumer cursor over one directory's batches.
pub struct SummaryCursor<F: FileSystem> {
    fs: Arc<F>,
    loader: ScanMetadataLoader,
    path: String,
    directory: Option<F::Dir>,
    include_hidden_files: bool,
    loads_package_metadata: bool,
    entry_inclusion: Option<Arc<ScanExclusionMatcher>>,
}

impl<F: FileSystem> fmt::Debug for SummaryCursor<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SummaryCursor")
            .field("path", &self.path)
            .field("is_open", &self.directory.is_some())
            .field("include_hidden_files", &self.include_hidden_files)
            .field("loads_package_metadata", &self.loads_package_metadata)
            .field("has_entry_inclusion", &self.entry_inclusion.is_some())
            .finish_non_exhaustive()
    }
}

impl<F: FileSystem> SummaryCursor<F> {
    /// Opens `path` without following a final symlink (Swift
    /// `makeCursor(at:expectedIdentity:...)`). With a device/inode
    /// `expected_identity`, a different directory fails with `ESTALE`.
    ///
    /// # Errors
    /// [`ListingError::Cancelled`] when `check` cancels first, otherwise
    /// [`ListingError::Failed`] with the open or `fstat` error.
    pub fn open(
        fs: &Arc<F>,
        loader: &ScanMetadataLoader,
        path: &str,
        options: CursorOptions<'_>,
        check: &mut CancellationCheck<'_>,
    ) -> Result<Self, ListingError> {
        check()?;
        let start = loader
            .diagnostics()
            .map(crate::diagnostics::ScanDiagnostics::start);
        let directory = fs.open_directory(path).map_err(ListingError::Failed)?;
        if let Some(expected) = options.expected_identity
            && expected.is_file_system_identity()
        {
            match directory.identity() {
                Ok(identity) if identity == *expected => {}
                Ok(_) => return Err(ListingError::Failed(io::Error::from_raw_os_error(libc::ESTALE))),
                Err(error) => return Err(ListingError::Failed(error)),
            }
        }
        if let (Some(diagnostics), Some(start)) = (loader.diagnostics(), start) {
            diagnostics.record("bulk.cursor.open", path, start, None, None);
        }
        Ok(Self {
            fs: Arc::clone(fs),
            loader: loader.clone(),
            path: path.to_owned(),
            directory: Some(directory),
            include_hidden_files: options.include_hidden_files,
            loads_package_metadata: options.loads_package_metadata,
            entry_inclusion: options.entry_inclusion,
        })
    }

    /// The directory's path.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Whether the cursor still holds its descriptor.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.directory.is_some()
    }

    /// Closes the descriptor; later reads return `Ok(None)`.
    pub fn invalidate(&mut self) {
        self.directory = None;
    }

    /// Reads the next batch, or `None` at the end. Any error finishes the
    /// cursor and closes its descriptor, as Swift's cursor does.
    ///
    /// # Errors
    /// [`ListingError::Unavailable`] for an [`io::ErrorKind::Unsupported`]
    /// read, [`ListingError::Failed`] for other read errors, and
    /// [`ListingError::Cancelled`] when `check` cancels (before the read,
    /// every 64 entries, and after the batch).
    pub fn next_batch(
        &mut self,
        check: &mut CancellationCheck<'_>,
    ) -> Result<Option<CursorBatch>, ListingError> {
        let result = self.read_next_batch(check);
        if !matches!(result, Ok(Some(_))) {
            self.directory = None;
        }
        result
    }

    fn read_next_batch(
        &mut self,
        check: &mut CancellationCheck<'_>,
    ) -> Result<Option<CursorBatch>, ListingError> {
        let Some(directory) = &mut self.directory else {
            return Ok(None);
        };
        check()?;
        let batch = match directory.read_batch() {
            Ok(Some(batch)) => batch,
            Ok(None) => {
                check()?;
                return Ok(None);
            }
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                return Err(ListingError::Unavailable);
            }
            Err(error) => return Err(ListingError::Failed(error)),
        };
        let mut entries = Vec::with_capacity(batch.entries.len());
        let mut excluded = 0;
        for (index, listed) in batch.entries.iter().enumerate() {
            if index.is_multiple_of(64) {
                check()?;
            }
            if !includes_listed_entry(&listed.hints, self.include_hidden_files) {
                continue;
            }
            if let Some(matcher) = &self.entry_inclusion {
                let is_directory = listed
                    .metadata
                    .as_ref()
                    .map(|metadata| metadata.is_directory)
                    .ok()
                    .or(listed.hints.is_directory)
                    .unwrap_or(false);
                if matcher.excludes_known_normalized_child(listed.name.as_str(), &self.path, is_directory) {
                    excluded += 1;
                    continue;
                }
            }
            let metadata = listed.metadata.as_ref().ok().map(|metadata| {
                let path = child_path(&self.path, listed.name.as_str());
                self.loader.entry_metadata(
                    self.fs.as_ref(),
                    &path,
                    listed.name.as_str(),
                    metadata,
                    self.loads_package_metadata,
                )
            });
            entries.push(DirectoryEntry::from_dir_entry(&self.path, listed, metadata));
        }
        check()?;
        Ok(Some(CursorBatch {
            entries,
            enumerated_item_count: batch.enumerated_item_count,
            entry_inclusion_excluded_item_count: self.entry_inclusion.as_ref().map(|_| excluded),
        }))
    }
}

/// A whole listing read through a cursor (Swift
/// `BulkDirectoryEnumerator.Result`).
#[derive(Clone, Debug, Default)]
pub struct EagerListing {
    pub entries: Vec<DirectoryEntry>,
    pub enumerated_item_count: usize,
}

/// Swift `BulkDirectoryEnumerator.directoryEntries(at:...)`: reads all of
/// `path` and closes it. `Ok(None)` when the native listing is unavailable.
///
/// # Errors
/// The open or read error, or [`ListingError::Cancelled`]. Never
/// [`ListingError::Unavailable`].
pub fn directory_entries<F: FileSystem>(
    fs: &Arc<F>,
    loader: &ScanMetadataLoader,
    path: &str,
    options: CursorOptions<'_>,
    check: &mut CancellationCheck<'_>,
) -> Result<Option<EagerListing>, ListingError> {
    let mut cursor = SummaryCursor::open(fs, loader, path, options, check)?;
    let mut listing = EagerListing::default();
    loop {
        match cursor.next_batch(check) {
            Ok(Some(batch)) => {
                listing.entries.extend(batch.entries);
                listing.enumerated_item_count += batch.enumerated_item_count;
            }
            Ok(None) => return Ok(Some(listing)),
            Err(ListingError::Unavailable) => return Ok(None),
            Err(error) => return Err(error),
        }
    }
}

/// One child of a path-based listing.
#[derive(Clone, Debug)]
pub struct FoundationChild {
    pub path: String,
    /// Swift `URL.hasDirectoryPath` of the enumerated URL.
    pub is_directory_hint: bool,
    /// Metadata read with the listing (Swift's prefetched resource values);
    /// `None` makes the caller read it by path.
    pub metadata: Option<Result<EntryMetadata, i32>>,
    /// Content not materialized locally, per the listing.
    pub is_dataless_hint: bool,
}

/// A per-entry failure reported by a path-based listing.
#[derive(Clone, Debug)]
pub struct FoundationFailure {
    pub path: String,
    pub error: i32,
}

/// Swift `ScanEngine.DirectoryEnumerationResult`.
#[derive(Clone, Debug, Default)]
pub struct FoundationListing {
    pub children: Vec<FoundationChild>,
    pub localized_failures: Vec<FoundationFailure>,
}

/// The listing hook of [`crate::summary::parallel::process_foundation_work_item`]
/// (Swift `ScanEngine.DirectoryContentsProvider`): `(path,
/// include_hidden_files, check)`.
pub type DirectoryContentsProvider<'a> =
    dyn Fn(&str, bool, &mut CancellationCheck<'_>) -> Result<FoundationListing, ScanError> + 'a;

/// Swift `ScanEngine.defaultDirectoryContents` with
/// `.skipsSubdirectoryDescendants` (and `.skipsHiddenFiles` unless
/// `include_hidden_files`): the immediate children of `path`, read by path.
///
/// A batch error of kind [`io::ErrorKind::Unsupported`] discards the
/// children read so far and keeps reading, which relists from the start
/// (once; a second one is an error).
///
/// # Errors
/// [`ScanError::Cancelled`] when `check` cancels (before each batch), or the
/// open or read error.
pub fn foundation_directory_contents<F: FileSystem + ?Sized>(
    fs: &F,
    path: &str,
    include_hidden_files: bool,
    check: &mut CancellationCheck<'_>,
) -> Result<FoundationListing, ScanError> {
    check()?;
    let mut directory = fs.open_directory(path)?;
    let mut listing = FoundationListing::default();
    let mut has_relisted = false;
    loop {
        check()?;
        let batch = match directory.read_batch() {
            Ok(Some(batch)) => batch,
            Ok(None) => break,
            Err(error) if error.kind() == io::ErrorKind::Unsupported && !has_relisted => {
                has_relisted = true;
                listing.children.clear();
                continue;
            }
            Err(error) => return Err(ScanError::Io(error)),
        };
        for listed in batch.entries {
            if !include_hidden_files && listed.hints.is_hidden {
                continue;
            }
            let is_directory_hint = listed
                .metadata
                .as_ref()
                .map(|metadata| metadata.is_directory)
                .ok()
                .or(listed.hints.is_directory)
                .unwrap_or(false);
            listing.children.push(FoundationChild {
                path: child_path(path, listed.name.as_str()),
                is_directory_hint,
                is_dataless_hint: listed.hints.is_dataless,
                metadata: Some(listed.metadata),
            });
        }
    }
    Ok(listing)
}
