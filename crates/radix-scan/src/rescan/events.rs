//! File system events, and why a rescan can need a full scan after all
//! (Swift `ScanIncrementalModels.swift`). The app reads the events; the flags
//! have the same bits there.

use std::ops::BitOr;

use radix_core::record::Timestamp;

/// Swift `FileSystemEventFlags`.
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

    /// Whether every flag of `other` is set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether any flag of `other` is set.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    /// Why the history can't account for every change, if so.
    #[must_use]
    pub fn history_fallback_reason(self) -> Option<IncrementalRescanFallbackReason> {
        use IncrementalRescanFallbackReason as Reason;
        [
            (Self::USER_DROPPED, Reason::UserDroppedEvents),
            (Self::KERNEL_DROPPED, Reason::KernelDroppedEvents),
            (Self::EVENT_IDS_WRAPPED, Reason::EventIdsWrapped),
            (Self::ROOT_CHANGED, Reason::WatchedRootChanged),
            (
                Self::VOLUME_MOUNTED | Self::VOLUME_UNMOUNTED,
                Reason::NestedVolumeChanged,
            ),
            // One event for many changes doesn't tell which linked files are among them.
            (Self::MUST_SCAN_SUBDIRECTORIES, Reason::EventHistoryUnavailable),
        ]
        .into_iter()
        .find_map(|(flags, reason)| self.intersects(flags).then_some(reason))
    }

    /// Whether the event stands for others that are missing.
    #[must_use]
    pub fn invalidates_history(self) -> bool {
        self.intersects(
            Self::USER_DROPPED | Self::KERNEL_DROPPED | Self::EVENT_IDS_WRAPPED | Self::ROOT_CHANGED,
        )
    }

    /// Maps raw `kFSEventStreamEventFlag…` bits. Those without a meaning here
    /// are dropped.
    #[must_use]
    pub fn from_fsevents(raw: u32) -> Self {
        RAW_FLAGS
            .iter()
            .filter(|(source, _)| raw & source != 0)
            .fold(Self::default(), |flags, (_, flag)| flags | *flag)
    }

    #[must_use]
    pub fn concerns_linked_file(self) -> bool {
        self.intersects(Self::ITEM_IS_HARD_LINK | Self::ITEM_IS_LAST_HARD_LINK | Self::ITEM_CLONED)
    }
}

/// `kFSEventStreamEventFlag…` values from `FSEvents.h`.
const RAW_FLAGS: [(u32, FileSystemEventFlags); 21] = [
    (0x0000_0001, FileSystemEventFlags::MUST_SCAN_SUBDIRECTORIES),
    (0x0000_0002, FileSystemEventFlags::USER_DROPPED),
    (0x0000_0004, FileSystemEventFlags::KERNEL_DROPPED),
    (0x0000_0008, FileSystemEventFlags::EVENT_IDS_WRAPPED),
    (0x0000_0020, FileSystemEventFlags::ROOT_CHANGED),
    (0x0000_0040, FileSystemEventFlags::VOLUME_MOUNTED),
    (0x0000_0080, FileSystemEventFlags::VOLUME_UNMOUNTED),
    (0x0000_0100, FileSystemEventFlags::ITEM_CREATED),
    (0x0000_0200, FileSystemEventFlags::ITEM_REMOVED),
    (0x0000_0400, FileSystemEventFlags::ITEM_METADATA_MODIFIED), // inode metadata
    (0x0000_0800, FileSystemEventFlags::ITEM_RENAMED),
    (0x0000_1000, FileSystemEventFlags::ITEM_MODIFIED),
    (0x0000_2000, FileSystemEventFlags::ITEM_METADATA_MODIFIED), // Finder info
    (0x0000_4000, FileSystemEventFlags::ITEM_METADATA_MODIFIED), // owner
    (0x0000_8000, FileSystemEventFlags::ITEM_METADATA_MODIFIED), // xattr
    (0x0001_0000, FileSystemEventFlags::ITEM_IS_FILE),
    (0x0002_0000, FileSystemEventFlags::ITEM_IS_DIRECTORY),
    (0x0004_0000, FileSystemEventFlags::ITEM_IS_SYMBOLIC_LINK),
    (0x0010_0000, FileSystemEventFlags::ITEM_IS_HARD_LINK),
    (0x0020_0000, FileSystemEventFlags::ITEM_IS_LAST_HARD_LINK),
    (0x0040_0000, FileSystemEventFlags::ITEM_CLONED),
];

impl BitOr for FileSystemEventFlags {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// Swift `FileSystemEventRecord`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSystemEventRecord {
    /// Absolute, in the scan's namespace.
    pub path: String,
    pub flags: FileSystemEventFlags,
    /// The inode number, which still identifies the file once this path is gone.
    pub file_id: Option<u64>,
}

/// What may have changed since the last scan.
#[derive(Clone, Debug)]
pub struct Changes {
    /// When the last scan took its position in the event log.
    pub since: Timestamp,
    pub events: Vec<FileSystemEventRecord>,
    /// Folders to read again whatever the log says.
    pub relisted_folders: Vec<String>,
    /// Files whose changes the log doesn't have yet, because a process still
    /// has them open.
    pub files_open_for_writing: Vec<String>,
}

/// Why only a full scan will do (the cases of Swift's
/// `IncrementalRescanFallbackReason` that come up while rescanning).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IncrementalRescanFallbackReason {
    TargetIdentityUnavailable,
    TargetIdentityChanged,
    EventHistoryUnavailable,
    UserDroppedEvents,
    KernelDroppedEvents,
    EventIdsWrapped,
    WatchedRootChanged,
    NestedVolumeChanged,
    ChangedScanRoot,
    EventOutsideTarget,
    IncrementalWorkTooBroad,
    SharedAllocationTopologyChanged,
    DirectoryRelistFailed,
    ChangedSubtreeUnavailable,
    SubtreeRescanFailed,
    TreeUpdateFailed,
}

impl IncrementalRescanFallbackReason {
    /// Swift `rawValue`.
    #[must_use]
    pub const fn raw_value(self) -> &'static str {
        match self {
            Self::TargetIdentityUnavailable => "targetIdentityUnavailable",
            Self::TargetIdentityChanged => "targetIdentityChanged",
            Self::EventHistoryUnavailable => "eventHistoryUnavailable",
            Self::UserDroppedEvents => "userDroppedEvents",
            Self::KernelDroppedEvents => "kernelDroppedEvents",
            Self::EventIdsWrapped => "eventIDsWrapped",
            Self::WatchedRootChanged => "watchedRootChanged",
            Self::NestedVolumeChanged => "nestedVolumeChanged",
            Self::ChangedScanRoot => "changedScanRoot",
            Self::EventOutsideTarget => "eventOutsideTarget",
            Self::IncrementalWorkTooBroad => "incrementalWorkTooBroad",
            Self::SharedAllocationTopologyChanged => "sharedAllocationTopologyChanged",
            Self::DirectoryRelistFailed => "directoryRelistFailed",
            Self::ChangedSubtreeUnavailable => "changedSubtreeUnavailable",
            Self::SubtreeRescanFailed => "subtreeRescanFailed",
            Self::TreeUpdateFailed => "treeUpdateFailed",
        }
    }
}
