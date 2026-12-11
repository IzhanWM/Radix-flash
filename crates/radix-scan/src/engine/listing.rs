//! One directory's children for the scheduler (Swift
//! `ScanEngine.directoryEntries(of:...)`, `classifiedDirectoryEntries` and
//! the bulk cursor the engine drives).
//!
//! The native path opens the directory through the scan's descriptor pool
//! (relative to its parent's lease when possible, so a path swapped for a
//! symlink cannot redirect the walk) and reads it in batches. Entries are
//! filtered while parsing: dataless and (optionally) hidden entries first,
//! then the startup-volume namespace and user exclusions by child name.
//!
//! When the backend reports that its fast listing cannot describe the
//! directory ([`io::ErrorKind::Unsupported`], Swift's
//! `StreamError.unavailable`), every entry read so far is dropped and the
//! directory is listed again by path with Foundation semantics: identity
//! bookends around the listing, per-child metadata through the Foundation
//! rules of [`ScanMetadataLoader::prefetched_metadata`], and parallel
//! classification of wide listings in index-ordered chunks.

use std::io;
use std::sync::Arc;

use radix_core::Cancelled;
use radix_core::exclusion::ScanExclusionMatcher;
use radix_core::record::FileIdentity;
use radix_fs::{Batch, ChildName, Directory, FileSystem};

use crate::descriptor_pool::{Lease, ScanDirectoryDescriptorPool};
use crate::entry::{AtomicDirectoryProbeListing, DirectoryEntry};
use crate::filter::{
    DirectoryEnumerationFailure, entries_for_localized_failures, filtered_entries, includes,
    includes_listed_entry,
};
use crate::metadata::{NodeMetadata, ScanMetadataLoader};
use crate::policy::{ScanBehavior, ScanConcurrencyPolicy};
use crate::summary::SharedCancellationCheck;
use crate::summary::listing::{FoundationChild, foundation_directory_contents};
use crate::{ScanError, child_path, last_path_component};

/// Swift `DirectoryContentsScanResult`.
#[derive(Debug)]
pub(crate) struct DirectoryContents<D: Directory> {
    pub entries: Vec<DirectoryEntry>,
    /// The open directory, kept so children can be opened relative to it.
    pub directory_lease: Option<Lease<D>>,
    pub reused_probe_listing: bool,
    /// Set when enumeration failed after some entries were read; `entries`
    /// holds only those entries.
    pub incomplete_listing_error: Option<io::Error>,
}

/// Everything a listing needs from the scan.
pub(crate) struct ListingContext<'a, F: FileSystem> {
    pub fs: &'a Arc<F>,
    pub loader: &'a ScanMetadataLoader,
    pub descriptor_pool: &'a ScanDirectoryDescriptorPool<F::Dir>,
    pub behavior: ScanBehavior,
    pub exclusion_matcher: &'a ScanExclusionMatcher,
    pub include_hidden_files: bool,
    pub classification_worker_limit: usize,
    pub check: &'a SharedCancellationCheck,
}

/// Where a directory is opened from.
pub(crate) struct OpenRequest<'a, D: Directory> {
    pub path: &'a str,
    /// The parent's lease and this directory's validated name, for a
    /// descriptor-relative open.
    pub parent: Option<(&'a Lease<D>, &'a ChildName)>,
    pub expected_identity: Option<&'a FileIdentity>,
}

/// Why the native listing stopped.
enum NativeStop {
    /// Swift `StreamError.unavailable`: relist through Foundation.
    Unavailable,
    Failed(ScanError),
}

impl From<Cancelled> for NativeStop {
    fn from(_: Cancelled) -> Self {
        Self::Failed(ScanError::Cancelled)
    }
}

/// The descriptor a native listing reads.
enum Source<D: Directory> {
    /// Borrowed from a pool lease the caller keeps.
    Leased(Lease<D>),
    /// Opened by path for this listing only.
    Owned(D),
}

impl<D: Directory> Source<D> {
    fn read_batch(&mut self) -> Result<Option<Batch>, NativeStop> {
        let result = match self {
            Self::Leased(lease) => lease
                .with_directory(Directory::read_batch)
                .ok_or(NativeStop::Unavailable)?,
            Self::Owned(directory) => directory.read_batch(),
        };
        match result {
            Ok(batch) => Ok(batch),
            Err(error) if error.kind() == io::ErrorKind::Unsupported => Err(NativeStop::Unavailable),
            Err(error) => Err(NativeStop::Failed(ScanError::Io(error))),
        }
    }
}

/// Swift `directoryEntries(of:...)` with bulk enumeration.
///
/// # Errors
/// [`ScanError::Cancelled`] on cancellation; the open, identity or read
/// error otherwise (a read error after entries were read is reported
/// through [`DirectoryContents::incomplete_listing_error`] instead).
pub(crate) fn directory_entries<F: FileSystem>(
    ctx: &ListingContext<'_, F>,
    request: &OpenRequest<'_, F::Dir>,
    preloaded_listing: Option<AtomicDirectoryProbeListing>,
) -> Result<DirectoryContents<F::Dir>, ScanError> {
    let shared = ctx.check;
    let mut check = || shared();
    check()?;
    let path = request.path;

    let opened = match request.parent {
        Some((parent, name)) => {
            ctx.descriptor_pool
                .open_child(name, parent, request.expected_identity, &mut check)?
        }
        None => {
            ctx.descriptor_pool
                .open_root(ctx.fs.as_ref(), path, request.expected_identity, &mut check)?
        }
    };
    let directory_lease = opened.into_lease();

    if let Some(preloaded) = preloaded_listing
        && directory_lease.is_some()
    {
        let entries = filtered_entries(
            preloaded.entries,
            path,
            ctx.behavior,
            ctx.exclusion_matcher,
            &mut check,
        )?;
        return Ok(DirectoryContents {
            entries,
            directory_lease,
            reused_probe_listing: true,
            incomplete_listing_error: None,
        });
    }

    let source = match &directory_lease {
        Some(lease) => {
            check()?;
            if lease.is_open() {
                Some(Source::Leased(lease.clone()))
            } else {
                None
            }
        }
        None => {
            check()?;
            let directory = ctx.fs.open_directory(path)?;
            if let Some(expected) = request
                .expected_identity
                .filter(|identity| identity.is_file_system_identity())
                && directory.identity()? != *expected
            {
                return Err(ScanError::from_errno(libc::ESTALE));
            }
            Some(Source::Owned(directory))
        }
    };

    if let Some(source) = source {
        match native_listing(ctx, path, source, &mut check) {
            Ok((entries, incomplete_listing_error)) => {
                return Ok(DirectoryContents {
                    entries,
                    directory_lease,
                    reused_probe_listing: false,
                    incomplete_listing_error,
                });
            }
            Err(NativeStop::Failed(error)) => {
                if let Some(lease) = &directory_lease {
                    lease.close();
                }
                return Err(error);
            }
            Err(NativeStop::Unavailable) => {}
        }
    }
    // Discard the uncommitted native batches and use the Foundation path.
    if let Some(lease) = &directory_lease {
        lease.close();
    }
    foundation_directory_entries(ctx, path, request.expected_identity)
}

type NativeListing = (Vec<DirectoryEntry>, Option<io::Error>);

/// Reads every native batch. A POSIX read error after at least one entry
/// was enumerated ends the listing early instead of failing it.
fn native_listing<F: FileSystem>(
    ctx: &ListingContext<'_, F>,
    path: &str,
    mut source: Source<F::Dir>,
    check: &mut dyn FnMut() -> Result<(), Cancelled>,
) -> Result<NativeListing, NativeStop> {
    let filters_by_name =
        !ctx.exclusion_matcher.is_empty() || ctx.behavior.filters_startup_volume_internals(path);
    let mut entries: Vec<DirectoryEntry> = Vec::new();
    let mut enumerated_item_count = 0usize;
    loop {
        check()?;
        let batch = match source.read_batch() {
            Ok(Some(batch)) => batch,
            Ok(None) => {
                check()?;
                return Ok((entries, None));
            }
            Err(NativeStop::Failed(ScanError::Io(error)))
                if error.raw_os_error().is_some() && enumerated_item_count > 0 =>
            {
                return Ok((entries, Some(error)));
            }
            Err(stop) => return Err(stop),
        };
        enumerated_item_count += batch.enumerated_item_count;
        entries.reserve(batch.entries.len());
        for (index, listed) in batch.entries.into_iter().enumerate() {
            if index.is_multiple_of(64) {
                check()?;
            }
            if !includes_listed_entry(&listed.hints, ctx.include_hidden_files) {
                continue;
            }
            let name = listed.name.as_str();
            if filters_by_name {
                let is_directory = listed
                    .metadata
                    .as_ref()
                    .map(|metadata| metadata.is_directory)
                    .ok()
                    .or(listed.hints.is_directory)
                    .unwrap_or(false);
                if !includes(name, path, ctx.behavior)
                    || ctx
                        .exclusion_matcher
                        .excludes_known_normalized_child(name, path, is_directory)
                {
                    continue;
                }
            }
            let child = child_path(path, name);
            let entry = match &listed.metadata {
                Ok(metadata) => {
                    let metadata = ctx
                        .loader
                        .entry_metadata(ctx.fs.as_ref(), &child, name, metadata, true);
                    DirectoryEntry::from_child_path(child, name.len(), Some(metadata), None, None)
                }
                Err(code) => DirectoryEntry::from_child_path(
                    child,
                    name.len(),
                    None,
                    Some(*code),
                    listed.hints.is_directory,
                ),
            };
            entries.push(entry);
        }
        check()?;
    }
}

/// The Foundation half of Swift `directoryEntries(of:...)`: a path-based
/// listing bookended by identity checks, then classification.
fn foundation_directory_entries<F: FileSystem>(
    ctx: &ListingContext<'_, F>,
    path: &str,
    expected_identity: Option<&FileIdentity>,
) -> Result<DirectoryContents<F::Dir>, ScanError> {
    let shared = ctx.check;
    let mut check = || shared();
    ctx.loader
        .validate_file_system_identity(ctx.fs.as_ref(), expected_identity, path)?;
    let listing = foundation_directory_contents(ctx.fs.as_ref(), path, ctx.include_hidden_files, &mut check)?;
    // The listing is path-based; discard it if the directory was replaced
    // while it ran.
    ctx.loader
        .validate_file_system_identity(ctx.fs.as_ref(), expected_identity, path)?;
    check()?;

    let failures: Vec<DirectoryEnumerationFailure> = listing
        .localized_failures
        .iter()
        .filter_map(|failure| {
            Some(DirectoryEnumerationFailure {
                name: ChildName::from_bytes(last_path_component(&failure.path).as_bytes())?,
                error: failure.error,
                is_directory_hint: Some(true),
            })
        })
        .collect();
    let mut entries = classified_entries(ctx, path, listing.children)?;
    entries.extend(entries_for_localized_failures(
        &failures,
        path,
        ctx.behavior,
        ctx.exclusion_matcher,
    ));
    check()?;
    Ok(DirectoryContents {
        entries,
        directory_lease: None,
        reused_probe_listing: false,
        incomplete_listing_error: None,
    })
}

/// Swift `classifiedDirectoryEntries(_:under:...)`: wide listings are
/// classified in parallel chunks of at least 128 children, reassembled in
/// listing order.
fn classified_entries<F: FileSystem>(
    ctx: &ListingContext<'_, F>,
    parent_path: &str,
    children: Vec<FoundationChild>,
) -> Result<Vec<DirectoryEntry>, ScanError> {
    let threshold = ScanConcurrencyPolicy::DIRECTORY_CLASSIFICATION_PARALLEL_THRESHOLD;
    if ctx.classification_worker_limit <= 1 || children.len() < threshold {
        return Ok(classify_chunk(ctx, parent_path, children)?);
    }
    let worker_count = ctx.classification_worker_limit.max(1).min(children.len());
    let chunk_size = threshold.max(children.len().div_ceil(worker_count));
    let mut chunks: Vec<Vec<FoundationChild>> = Vec::new();
    let mut remaining = children.into_iter();
    loop {
        let chunk: Vec<FoundationChild> = remaining.by_ref().take(chunk_size).collect();
        if chunk.is_empty() {
            break;
        }
        chunks.push(chunk);
    }
    let results: Vec<Result<Vec<DirectoryEntry>, Cancelled>> = std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|chunk| scope.spawn(move || classify_chunk(ctx, parent_path, chunk)))
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });
    let mut entries = Vec::new();
    for chunk in results {
        entries.extend(chunk?);
    }
    Ok(entries)
}

/// Classifies one chunk: namespace filter, Foundation metadata (`None` when
/// it cannot be read), dataless skip, then exclusions.
fn classify_chunk<F: FileSystem>(
    ctx: &ListingContext<'_, F>,
    parent_path: &str,
    children: Vec<FoundationChild>,
) -> Result<Vec<DirectoryEntry>, Cancelled> {
    let shared = ctx.check;
    let mut entries = Vec::with_capacity(children.len());
    for (index, child) in children.into_iter().enumerate() {
        if index.is_multiple_of(64) {
            shared()?;
        }
        let name = last_path_component(&child.path);
        if !includes(name, parent_path, ctx.behavior) {
            continue;
        }
        let metadata: Option<NodeMetadata> = match &child.metadata {
            Some(Ok(entry)) => {
                Some(
                    ctx.loader
                        .prefetched_metadata(ctx.fs.as_ref(), &child.path, entry, false, true),
                )
            }
            Some(Err(_)) => None,
            None => ctx.loader.metadata(ctx.fs.as_ref(), &child.path, false).ok(),
        };
        if metadata.as_ref().is_some_and(|metadata| metadata.is_dataless) {
            continue;
        }
        let is_directory = metadata
            .as_ref()
            .map_or(child.is_directory_hint, |metadata| metadata.is_directory);
        if ctx
            .exclusion_matcher
            .excludes_known_normalized_path(&child.path, is_directory)
        {
            continue;
        }
        // Without metadata, the URL's directory hint classifies the entry.
        let hint = metadata.is_none().then_some(child.is_directory_hint);
        let name_len = name.len();
        entries.push(DirectoryEntry::from_child_path(
            child.path, name_len, metadata, None, hint,
        ));
    }
    shared()?;
    Ok(entries)
}
