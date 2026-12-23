//! Startup-volume firmlinks: the `/usr/share/firmlinks` entries that join
//! the sealed System volume's paths to the Data volume (Swift
//! `TrashSafetyPolicy`'s firmlink part). Used by the scan policy and by the
//! cloud-storage check.

use std::sync::OnceLock;

use crate::path::{remainder_below, standardized_path};

/// One line of `/usr/share/firmlinks` (Swift `TrashSafetyPolicy.FirmlinkEntry`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmlinkEntry {
    pub visible_path: String,
    pub data_relative_path: String,
}

pub const FIRMLINK_FILE_PATH: &str = "/usr/share/firmlinks";

const FALLBACK_FIRMLINKS: &[(&str, &str)] = &[
    ("/AppleInternal", "AppleInternal"),
    ("/Applications", "Applications"),
    ("/Library", "Library"),
    ("/System/Library/Caches", "System/Library/Caches"),
    ("/System/Library/Assets", "System/Library/Assets"),
    (
        "/System/Library/PreinstalledAssets",
        "System/Library/PreinstalledAssets",
    ),
    ("/System/Library/AssetsV2", "System/Library/AssetsV2"),
    (
        "/System/Library/PreinstalledAssetsV2",
        "System/Library/PreinstalledAssetsV2",
    ),
    (
        "/System/Library/CoreServices/CoreTypes.bundle/Contents/Library",
        "System/Library/CoreServices/CoreTypes.bundle/Contents/Library",
    ),
    ("/System/Library/Speech", "System/Library/Speech"),
    ("/Users", "Users"),
    ("/Volumes", "Volumes"),
    ("/cores", "cores"),
    ("/opt", "opt"),
    ("/pkg", "pkg"),
    ("/private", "private"),
    ("/usr/local", "usr/local"),
    ("/usr/libexec/cups", "usr/libexec/cups"),
    ("/usr/share/snmp", "usr/share/snmp"),
];

/// Swift's built-in list, used when `/usr/share/firmlinks` is missing or empty.
#[must_use]
pub fn fallback_entries() -> Vec<FirmlinkEntry> {
    FALLBACK_FIRMLINKS
        .iter()
        .map(|(visible, data)| FirmlinkEntry {
            visible_path: (*visible).to_owned(),
            data_relative_path: (*data).to_owned(),
        })
        .collect()
}

/// Swift `entriesFromFirmlinkFile(at:)` for `/usr/share/firmlinks`, read
/// once per process: the parsed entries, or the fallback list when the file
/// is missing or lists none.
pub fn system_entries() -> &'static [FirmlinkEntry] {
    static ENTRIES: OnceLock<Vec<FirmlinkEntry>> = OnceLock::new();
    ENTRIES.get_or_init(|| entries_from_file(std::path::Path::new(FIRMLINK_FILE_PATH)))
}

/// Swift `entriesFromFirmlinkFile(at:)`: the file's entries, or the fallback
/// list when it is missing, unreadable, not UTF-8 or lists none.
#[must_use]
pub fn entries_from_file(path: &std::path::Path) -> Vec<FirmlinkEntry> {
    let entries = std::fs::read_to_string(path)
        .map(|contents| parse_firmlink_entries(&contents))
        .unwrap_or_default();
    if entries.is_empty() {
        fallback_entries()
    } else {
        entries
    }
}

/// Swift `dataVolumePath(forRelativePath:)`, for the Trash policy.
#[must_use]
pub fn data_volume_path_for(relative_path: &str) -> Option<String> {
    data_volume_path(relative_path)
}

/// Swift `TrashSafetyPolicy.parseFirmlinkEntries(_:)`.
#[must_use]
pub fn parse_firmlink_entries(contents: &str) -> Vec<FirmlinkEntry> {
    contents
        .split(['\n', '\r', '\u{0B}', '\u{0C}', '\u{85}', '\u{2028}', '\u{2029}'])
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return None;
            }
            let mut parts = trimmed.split([' ', '\t']).filter(|part| !part.is_empty());
            let visible_path = parts.next()?;
            let data_relative_path = parts
                .next()
                .map_or_else(|| visible_path.trim_start_matches('/').to_owned(), str::to_owned);
            (!data_relative_path.is_empty()).then(|| FirmlinkEntry {
                visible_path: visible_path.to_owned(),
                data_relative_path,
            })
        })
        .collect()
}

/// Swift `dataVolumePath(forRelativePath:)`: where a firmlinked path lives
/// on the Data volume.
fn data_volume_path(relative_path: &str) -> Option<String> {
    let trimmed = relative_path.trim_matches('/');
    (!trimmed.is_empty()).then(|| standardized_path(&format!("/System/Volumes/Data/{trimmed}")))
}

/// Swift `startupVolumePathPairs`: each firmlink's visible path and its
/// Data-volume path.
fn startup_volume_path_pairs(entries: &[FirmlinkEntry]) -> Vec<(String, String)> {
    entries
        .iter()
        .filter_map(|entry| {
            data_volume_path(&entry.data_relative_path).map(|data| (entry.visible_path.clone(), data))
        })
        .collect()
}

/// Swift `TrashSafetyPolicy.isFirmlink(_:)`.
#[must_use]
pub fn is_firmlink(path: &str) -> bool {
    system_entries().iter().any(|entry| entry.visible_path == path)
}

/// Swift `startupVolumePath(forDataVolumePath:)`: where a scan of `/` shows
/// an item of the Data volume, or `None` for one it never reaches.
/// `relative_path` starts below the root of that volume.
#[must_use]
pub fn startup_volume_path(relative_path: &str) -> Option<String> {
    system_entries().iter().find_map(|entry| {
        if relative_path == entry.data_relative_path {
            return Some(entry.visible_path.clone());
        }
        remainder_below(relative_path, &entry.data_relative_path)
            .map(|remainder| format!("{}/{remainder}", entry.visible_path))
    })
}

/// Swift `containsFirmlinkTarget(dataVolumePath:)`: whether a folder of the
/// Data volume contains any that a scan of `/` shows.
#[must_use]
pub fn contains_firmlink_target(relative_path: &str) -> bool {
    relative_path.is_empty()
        || system_entries()
            .iter()
            .any(|entry| remainder_below(&entry.data_relative_path, relative_path).is_some())
}

/// Swift `TrashSafetyPolicy.alternateStartupVolumePath(for:)` with the
/// system's firmlinks: the same item's path through the other side of a
/// firmlink (`/Users/a` ↔ `/System/Volumes/Data/Users/a`), if any.
#[must_use]
pub fn alternate_startup_volume_path(path: &str) -> Option<String> {
    static PAIRS: OnceLock<Vec<(String, String)>> = OnceLock::new();
    alternate_path_with(
        PAIRS.get_or_init(|| startup_volume_path_pairs(system_entries())),
        path,
    )
}

/// [`alternate_startup_volume_path`] for the given entries.
#[must_use]
pub fn alternate_startup_volume_path_with(entries: &[FirmlinkEntry], path: &str) -> Option<String> {
    alternate_path_with(&startup_volume_path_pairs(entries), path)
}

fn alternate_path_with(pairs: &[(String, String)], path: &str) -> Option<String> {
    let below = |root: &str| {
        path.strip_prefix(root)
            .filter(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    pairs.iter().find_map(|(visible, data)| {
        below(visible)
            .map(|rest| format!("{data}{rest}"))
            .or_else(|| below(data).map(|rest| format!("{visible}{rest}")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alternate_paths_cross_firmlinks_both_ways() {
        let entries = fallback_entries();
        assert_eq!(
            alternate_startup_volume_path_with(&entries, "/Users/alex/Documents").as_deref(),
            Some("/System/Volumes/Data/Users/alex/Documents")
        );
        assert_eq!(
            alternate_startup_volume_path_with(&entries, "/System/Volumes/Data/Users/alex").as_deref(),
            Some("/Users/alex")
        );
        assert_eq!(
            alternate_startup_volume_path_with(&entries, "/Users").as_deref(),
            Some("/System/Volumes/Data/Users")
        );
        assert_eq!(
            alternate_startup_volume_path_with(&entries, "/UsersBackup/a"),
            None
        );
        assert_eq!(
            alternate_startup_volume_path_with(&entries, "/System/Library/Fonts"),
            None
        );
    }
}
