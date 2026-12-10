//! Port of `ScanDirectoryEntryFilter.swift`: the scan namespace and
//! user-exclusion policy applied to enumerated entries, plus the hidden and
//! dataless filters Swift's bulk enumerator applies while parsing.
//!
//! Every enumeration path uses this policy, so a fallback cannot silently
//! change which entries a scan includes.

use radix_core::Cancelled;
use radix_core::exclusion::ScanExclusionMatcher;
use radix_fs::{ChildName, EntryHints};

use crate::entry::DirectoryEntry;
use crate::policy::ScanBehavior;

/// A per-entry failure from a listing (Swift
/// `ScanEngine.DirectoryEnumerationFailure`).
#[derive(Clone, Debug)]
pub struct DirectoryEnumerationFailure {
    pub name: ChildName,
    /// The POSIX error code.
    pub error: i32,
    pub is_directory_hint: Option<bool>,
}

/// Swift `BulkDirectoryEnumerator.parseBatch`: dataless entries are always
/// skipped, hidden ones unless `include_hidden_files`. These checks use the
/// listing's hints, so they also apply to entries whose metadata failed.
#[must_use]
pub const fn includes_listed_entry(hints: &EntryHints, include_hidden_files: bool) -> bool {
    !hints.is_dataless && (include_hidden_files || !hints.is_hidden)
}

/// Swift `filteredEntries(_:under:behavior:exclusionMatcher:cancellationCheck:)`:
/// keeps the entries inside the scan namespace that no rule excludes.
///
/// # Errors
/// [`Cancelled`] when `check` cancels (checked every 64 entries and at the end).
pub fn filtered_entries(
    entries: Vec<DirectoryEntry>,
    parent_path: &str,
    behavior: ScanBehavior,
    exclusion_matcher: &ScanExclusionMatcher,
    check: &mut dyn FnMut() -> Result<(), Cancelled>,
) -> Result<Vec<DirectoryEntry>, Cancelled> {
    let mut filtered = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        if index.is_multiple_of(64) {
            check()?;
        }
        if includes(entry.name(), parent_path, behavior)
            && !exclusion_matcher.excludes_known_normalized_path(entry.path(), entry.is_directory())
        {
            filtered.push(entry);
        }
    }
    check()?;
    Ok(filtered)
}

/// Swift `entriesForLocalizedFailures(_:under:behavior:exclusionMatcher:)`:
/// entries without metadata for the failures the policy includes.
#[must_use]
pub fn entries_for_localized_failures(
    failures: &[DirectoryEnumerationFailure],
    parent_path: &str,
    behavior: ScanBehavior,
    exclusion_matcher: &ScanExclusionMatcher,
) -> Vec<DirectoryEntry> {
    failures
        .iter()
        .filter_map(|failure| {
            let entry = DirectoryEntry::new(
                parent_path,
                &failure.name,
                None,
                Some(failure.error),
                Some(failure.is_directory_hint.unwrap_or(false)),
            );
            (includes(entry.name(), parent_path, behavior)
                && !exclusion_matcher.excludes_known_normalized_path(entry.path(), entry.is_directory()))
            .then_some(entry)
        })
        .collect()
}

/// Swift `includes(childName:parentPath:behavior:)`: `/.nofollow` and
/// `/.resolve` are never scanned; startup-volume internals (`/.file`,
/// `/.vol`, `/dev`, `/Volumes`, `/System/Volumes`) are skipped when the
/// behavior excludes them.
#[must_use]
pub fn includes(child_name: &str, parent_path: &str, behavior: ScanBehavior) -> bool {
    if parent_path == "/" {
        return match child_name {
            ".nofollow" | ".resolve" => false,
            ".file" | ".vol" | "dev" | "Volumes" => !behavior.excludes_startup_volume_internals,
            _ => true,
        };
    }
    !behavior.excludes_startup_volume_internals || parent_path != "/System" || child_name != "Volumes"
}
