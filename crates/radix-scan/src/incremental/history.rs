//! File-system event history for incremental rescans (Swift
//! `ScanIncrementalModels.swift` and the `FileSystemEventHistoryProviding`
//! protocol of `FileSystemEventHistory.swift`).
//!
//! The FSEvents-backed provider (Swift `DarwinFileSystemEventHistoryProvider`)
//! belongs in the macOS platform layer and is not ported yet. Until it is,
//! [`NoEventHistory`] makes every incremental rescan fall back to a full
//! scan, exactly as Swift does when a volume has no FSEvents journal.

use std::fmt;
use std::ops::BitOr;

use radix_core::Cancelled;
use radix_core::snapshot::ScanIncrementalCheckpoint;

/// FSEvents flags in Radix's own stable encoding (Swift
/// `FileSystemEventFlags`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FileSystemEventFlags(pub u32);

impl FileSystemEventFlags {
    pub const MUST_SCAN_SUBDIRECTORIES: Self = Self(1 << 0);
    pub const USER_DROPPED: Self = Self(1 << 1);
    pub const KERNEL_DROPPED: Self = Self(1 << 2);
    pub const EVENT_IDS_WRAPPED: Self = Self(1 << 3);
    pub const ROOT_CHANGED: Self = Self(1 << 4);
    pub const VOLUME_MOUNTED: Self = Self(1 << 5);
    pub const VOLUME_UNMOUNTED: Self = Self(1 << 6);

    pub const ITEM_CREATED: Self = Self(1 << 7);
    pub const ITEM_REMOVED: Self = Self(1 << 8);
    pub const ITEM_RENAMED: Self = Self(1 << 9);
    pub const ITEM_MODIFIED: Self = Self(1 << 10);
    pub const ITEM_METADATA_MODIFIED: Self = Self(1 << 11);
    pub const ITEM_IS_FILE: Self = Self(1 << 12);
    pub const ITEM_IS_DIRECTORY: Self = Self(1 << 13);
    pub const ITEM_IS_SYMBOLIC_LINK: Self = Self(1 << 14);
    pub const ITEM_CLONED: Self = Self(1 << 15);
    pub const ITEM_IS_HARD_LINK: Self = Self(1 << 16);
    pub const ITEM_IS_LAST_HARD_LINK: Self = Self(1 << 17);

    /// No flags.
    pub const EMPTY: Self = Self(0);

    /// Whether every flag of `other` is set (Swift `contains`).
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether any flag of `other` is set (Swift
    /// `!intersection(other).isEmpty`).
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

impl BitOr for FileSystemEventFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// One file-system event (Swift `FileSystemEventRecord`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileSystemEventRecord {
    /// The event's path, projected into the scan's namespace.
    pub path: String,
    pub event_id: u64,
    pub flags: FileSystemEventFlags,
}

impl FileSystemEventRecord {
    #[must_use]
    pub fn new(path: impl Into<String>, event_id: u64, flags: FileSystemEventFlags) -> Self {
        Self {
            path: path.into(),
            event_id,
            flags,
        }
    }
}

/// The events between two checkpoints (Swift `FileSystemEventHistory`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSystemEventHistory {
    pub since: ScanIncrementalCheckpoint,
    pub through: ScanIncrementalCheckpoint,
    pub events: Vec<FileSystemEventRecord>,
}

/// Why event history is unavailable (Swift `FileSystemEventHistoryError`,
/// plus cancellation, which Swift throws as `CancellationError`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileSystemEventHistoryError {
    TargetUnavailable(String),
    TargetIsNotDirectory(String),
    NonLocalVolume(String),
    VolumeUuidUnavailable(String),
    EventIdUnavailable(String),
    VolumeChanged,
    EventIdRolledBack,
    InvalidCheckpointRange,
    StreamCreationFailed,
    StreamStartFailed,
    /// The history read was cancelled; the rescan stops without a fallback.
    Cancelled,
}

impl fmt::Display for FileSystemEventHistoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TargetUnavailable(path) => {
                write!(f, "The incremental scan target is unavailable: {path}.")
            }
            Self::TargetIsNotDirectory(path) => {
                write!(f, "The incremental scan target is not a directory: {path}.")
            }
            Self::NonLocalVolume(path) => write!(
                f,
                "Incremental scans are unavailable for the non-local volume containing {path}."
            ),
            Self::VolumeUuidUnavailable(path) => {
                write!(
                    f,
                    "The volume containing {path} does not expose an FSEvents UUID."
                )
            }
            Self::EventIdUnavailable(path) => {
                write!(
                    f,
                    "The volume containing {path} does not expose an FSEvents checkpoint."
                )
            }
            Self::VolumeChanged => f.write_str("The scan target is now on a different volume."),
            Self::EventIdRolledBack => f.write_str("The FSEvents checkpoint moved backward."),
            Self::InvalidCheckpointRange => f.write_str("The FSEvents checkpoint range is invalid."),
            Self::StreamCreationFailed => f.write_str("The FSEvents history stream could not be created."),
            Self::StreamStartFailed => f.write_str("The FSEvents history stream could not be started."),
            Self::Cancelled => Cancelled.fmt(f),
        }
    }
}

impl std::error::Error for FileSystemEventHistoryError {}

impl From<Cancelled> for FileSystemEventHistoryError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

/// Swift `FileSystemEventHistoryProviding`.
pub trait FileSystemEventHistoryProvider: Send + Sync {
    /// Captures a boundary before scanning begins. A snapshot built after
    /// this call can safely replay changes after the returned event ID.
    ///
    /// # Errors
    /// When the target's volume has no usable event journal.
    fn current_checkpoint(
        &self,
        target_path: &str,
    ) -> Result<ScanIncrementalCheckpoint, FileSystemEventHistoryError>;

    /// The events in `(since.event_id, through.event_id]`, and any
    /// notifications that invalidate the history whatever their event ID.
    /// `check` is polled while waiting; it returning [`Cancelled`] ends the
    /// read with [`FileSystemEventHistoryError::Cancelled`].
    ///
    /// # Errors
    /// When the history cannot be read, or on cancellation.
    fn history(
        &self,
        target_path: &str,
        since: &ScanIncrementalCheckpoint,
        through: &ScanIncrementalCheckpoint,
        check: &(dyn Fn() -> Result<(), Cancelled> + Send + Sync),
    ) -> Result<FileSystemEventHistory, FileSystemEventHistoryError>;
}

/// A provider for systems without an event journal (and for macOS until
/// the FSEvents provider is ported): no checkpoint is ever available, so
/// snapshots carry none and rescans fall back to full scans.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoEventHistory;

impl FileSystemEventHistoryProvider for NoEventHistory {
    fn current_checkpoint(
        &self,
        target_path: &str,
    ) -> Result<ScanIncrementalCheckpoint, FileSystemEventHistoryError> {
        Err(FileSystemEventHistoryError::EventIdUnavailable(
            target_path.to_owned(),
        ))
    }

    fn history(
        &self,
        target_path: &str,
        _since: &ScanIncrementalCheckpoint,
        _through: &ScanIncrementalCheckpoint,
        _check: &(dyn Fn() -> Result<(), Cancelled> + Send + Sync),
    ) -> Result<FileSystemEventHistory, FileSystemEventHistoryError> {
        Err(FileSystemEventHistoryError::EventIdUnavailable(
            target_path.to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_combine_and_test_like_an_option_set() {
        let flags = FileSystemEventFlags::ITEM_CREATED | FileSystemEventFlags::ITEM_IS_FILE;
        assert!(flags.contains(FileSystemEventFlags::ITEM_CREATED));
        assert!(!flags.contains(FileSystemEventFlags::ITEM_CREATED | FileSystemEventFlags::ITEM_REMOVED));
        assert!(flags.intersects(FileSystemEventFlags::ITEM_REMOVED | FileSystemEventFlags::ITEM_IS_FILE));
        assert!(!flags.intersects(FileSystemEventFlags::ITEM_IS_DIRECTORY));
        assert!(FileSystemEventFlags::EMPTY.contains(FileSystemEventFlags::EMPTY));
    }

    #[test]
    fn no_event_history_never_provides_a_checkpoint() {
        assert_eq!(
            NoEventHistory.current_checkpoint("/scan"),
            Err(FileSystemEventHistoryError::EventIdUnavailable(
                "/scan".to_owned()
            ))
        );
    }
}
