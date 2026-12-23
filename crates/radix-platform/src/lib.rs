//! Platform services for Radix Flash.
//!
//! On macOS this crate answers what only Foundation knows, through `objc2`:
//!
//! | Need | Foundation | Plugs into |
//! |---|---|---|
//! | Is this directory a package? | `NSURLIsPackageKey` | [`radix_scan::package::PackageClassifier`] |
//! | The file's resource identifier and creation date | `NSURLFileResourceIdentifierKey`, `NSURLCreationDateKey` | [`radix_scan::metadata::ResourceIdentityProvider`] |
//! | Available capacity including purgeable space | `NSURLVolumeAvailableCapacityForImportantUsageKey` | [`radix_scan::metadata::ImportantUsageCapacityProvider`] |
//! | The volume root of a path | `NSURLVolumeURLKey` | [`volume_root`] |
//! | Low Power Mode and thermal state | `NSProcessInfo` | [`radix_scan::policy::SystemConditions`] |
//! | What changed since a scan (`FSEvents`, not Foundation) | `FSEventStreamCreateRelativeToDevice` | [`history`] |
//! | Files open for writing (`libproc`, not Foundation) | `proc_pidfdinfo` | [`files_open_for_writing`] |
//! | Sizes, dates and percentages in the user's locale | `ByteCountFormatter`, `DateFormatter`, `NumberFormatter` | [`radix_core::format`] via [`install_formatting`] |
//!
//! Elsewhere every answer is "unknown", which the scanner treats exactly as
//! Swift treats a Foundation error, so [`scan_metadata_loader`] and
//! [`system_conditions`] can be called on every platform.

use std::sync::Arc;

#[cfg(not(target_os = "macos"))]
use std::collections::HashSet;

#[cfg(not(target_os = "macos"))]
use radix_core::Cancelled;
use radix_scan::metadata::ScanMetadataLoader;
use radix_scan::package::PackageClassifier;
use radix_scan::policy::SystemConditions;
#[cfg(not(target_os = "macos"))]
use radix_scan::rescan::{
    FileSystemEventRecord,
    history::{Checkpoint, HistoryError},
    watch::{WatchedEvent, WatchedFolder},
};

mod reveal;
mod trash;

pub use reveal::{exists, reveal};
pub use trash::move_to_trash;

pub mod deletion;
#[cfg(target_os = "macos")]
mod formatting;
#[cfg(target_os = "macos")]
mod foundation;

#[cfg(target_os = "macos")]
mod fsevents;
#[cfg(target_os = "macos")]
mod open_files;

#[cfg(target_os = "macos")]
pub use formatting::FoundationFormatting;
#[cfg(target_os = "macos")]
pub use fsevents::{FolderWatch, checkpoint, history, watch};
#[cfg(target_os = "macos")]
pub use open_files::files_open_for_writing;

/// Only macOS keeps a change log.
///
/// # Errors
/// Always.
#[cfg(not(target_os = "macos"))]
pub fn checkpoint(_target_path: &str) -> Result<Checkpoint, HistoryError> {
    Err(HistoryError::EventIdUnavailable)
}

/// Only macOS keeps a change log.
///
/// # Errors
/// Always.
#[cfg(not(target_os = "macos"))]
pub fn history(
    _target_path: &str,
    _since: &Checkpoint,
    _through: &Checkpoint,
    _check: &dyn Fn() -> Result<(), Cancelled>,
) -> Result<Vec<FileSystemEventRecord>, HistoryError> {
    Err(HistoryError::EventIdUnavailable)
}

/// Only macOS reports changes.
#[cfg(not(target_os = "macos"))]
#[derive(Debug)]
pub struct FolderWatch(std::convert::Infallible);

/// Only macOS reports changes.
///
/// # Errors
/// Always.
#[cfg(not(target_os = "macos"))]
pub fn watch(
    _folder: WatchedFolder,
    _latency: std::time::Duration,
    _listener: Box<dyn Fn(Vec<WatchedEvent>) + Send + Sync>,
) -> Result<FolderWatch, HistoryError> {
    Err(HistoryError::StreamCreationFailed)
}

/// Unknown here.
///
/// # Errors
/// None.
#[cfg(not(target_os = "macos"))]
pub fn files_open_for_writing(
    _check: &dyn Fn() -> Result<(), Cancelled>,
) -> Result<HashSet<String>, Cancelled> {
    Ok(HashSet::new())
}

/// Installs Foundation's formatting for [`radix_core::format`] on macOS
/// (elsewhere its English fallback stays). Call once at start-up, before
/// any text is formatted; `false` if formatting was already in use.
pub fn install_formatting() -> bool {
    #[cfg(target_os = "macos")]
    {
        radix_core::format::install(Box::new(FoundationFormatting))
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// A metadata loader wired to the platform's Foundation providers.
#[must_use]
pub fn scan_metadata_loader() -> ScanMetadataLoader {
    let loader = ScanMetadataLoader::new();
    #[cfg(target_os = "macos")]
    let loader = loader
        .with_package_classifier(PackageClassifier::new(Arc::new(foundation::is_package)))
        .with_resource_identity(Arc::new(foundation::resource_identity))
        .with_important_usage_capacity(Arc::new(foundation::important_usage_capacity));
    #[cfg(not(target_os = "macos"))]
    let loader = loader.with_package_classifier(PackageClassifier::new(Arc::new(|_: &str| None)));
    loader
}

/// The current system conditions, including Low Power Mode and the thermal
/// state on macOS.
#[must_use]
pub fn system_conditions() -> SystemConditions {
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut conditions = SystemConditions::current();
    #[cfg(target_os = "macos")]
    {
        let (low_power, thermal) = foundation::process_conditions();
        conditions.is_low_power_mode_enabled = low_power;
        conditions.thermal_state = thermal;
    }
    conditions
}

/// Foundation's `volumeURL` path for `path` (macOS), or `None`.
#[must_use]
pub fn volume_root(path: &str) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        foundation::volume_root(path)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn providers_are_callable_everywhere() {
        let conditions = system_conditions();
        assert!(conditions.active_processor_count >= 1);
        let _ = scan_metadata_loader();
        #[cfg(not(target_os = "macos"))]
        assert_eq!(volume_root("/"), None);
        #[cfg(target_os = "macos")]
        assert_eq!(volume_root("/").as_deref(), Some("/"));
    }
}
