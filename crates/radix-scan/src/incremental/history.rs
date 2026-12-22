//! File-system event history for incremental rescans (Swift
//! `ScanIncrementalModels.swift` and the `FileSystemEventHistoryProviding`
//! protocol of `FileSystemEventHistory.swift`).
//!
//! The FSEvents-backed provider (Swift `DarwinFileSystemEventHistoryProvider`)
//! is `radix_platform::FsEventHistoryProvider`. The parts of it that need no
//! system calls live here: the flag mapping, [`EventPathProjection`] and
//! [`EventHistoryCollector`]. Elsewhere [`NoEventHistory`] makes every
//! incremental rescan fall back to a full scan, exactly as Swift does when a
//! volume has no FSEvents journal.

use std::fmt;
use std::ops::BitOr;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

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

    /// Flags that make the history unusable whatever the event's ID (Swift
    /// `invalidatesHistory`).
    pub const INVALIDATING: Self = Self(
        Self::USER_DROPPED.0 | Self::KERNEL_DROPPED.0 | Self::EVENT_IDS_WRAPPED.0 | Self::ROOT_CHANGED.0,
    );

    /// Maps raw `kFSEventStreamEventFlag…` bits (Swift
    /// `init(fseventRawValue:)`). Bits without a meaning here are dropped.
    #[must_use]
    pub fn from_fsevents(raw: u32) -> Self {
        RAW_FLAGS
            .iter()
            .filter(|(source, _)| raw & source != 0)
            .fold(Self::EMPTY, |flags, (_, flag)| flags | *flag)
    }
}

/// `kFSEventStreamEventFlagHistoryDone`: the end of the replayed events.
const RAW_HISTORY_DONE: u32 = 0x10;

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
    /// The replay did not finish in time (Swift `TimeoutError`).
    TimedOut,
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
            Self::TimedOut => f.write_str("The FSEvents history did not arrive in time."),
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

/// Maps volume-relative event paths into the scan's namespace (the paths of
/// Swift `VolumeContext`), so a scan of `/tmp/x` sees `/tmp/x/file` and not
/// `/System/Volumes/Data/private/tmp/x/file`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventPathProjection {
    /// The volume root's physical path.
    pub root_path: String,
    /// The target relative to the volume root; empty at the root.
    pub relative_target_path: String,
    /// The target as the scan names it.
    pub scan_target_path: String,
}

impl EventPathProjection {
    /// Swift `VolumeContext.scanPath(for:)`.
    #[must_use]
    pub fn scan_path(&self, relative_path: &str) -> String {
        if relative_path == self.relative_target_path {
            return self.scan_target_path.clone();
        }
        let below_target = if self.relative_target_path.is_empty() {
            Some(relative_path)
        } else {
            relative_path
                .strip_prefix(self.relative_target_path.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
        };
        match below_target {
            Some(suffix) => join(&self.scan_target_path, suffix),
            None if relative_path.is_empty() => self.root_path.clone(),
            None => join(&self.root_path, relative_path),
        }
    }
}

fn join(directory: &str, suffix: &str) -> String {
    if directory == "/" {
        format!("/{suffix}")
    } else {
        format!("{directory}/{suffix}")
    }
}

/// Gathers a replayed event stream until its end marker (Swift
/// `FSEventHistoryCollector`). The first of success, timeout and
/// cancellation wins; later events change nothing.
#[derive(Debug)]
pub struct EventHistoryCollector {
    since: ScanIncrementalCheckpoint,
    through: ScanIncrementalCheckpoint,
    projection: EventPathProjection,
    state: Mutex<CollectorState>,
    completed: Condvar,
}

#[derive(Debug, Default)]
struct CollectorState {
    events: Vec<FileSystemEventRecord>,
    completion: Option<Result<FileSystemEventHistory, FileSystemEventHistoryError>>,
}

impl EventHistoryCollector {
    /// How often a waiting reader polls for cancellation.
    const CHECK_INTERVAL: Duration = Duration::from_millis(25);

    #[must_use]
    pub fn new(
        since: ScanIncrementalCheckpoint,
        through: ScanIncrementalCheckpoint,
        projection: EventPathProjection,
    ) -> Self {
        Self {
            since,
            through,
            projection,
            state: Mutex::default(),
            completed: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, CollectorState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes one batch of `(volume-relative path, raw flags, event ID)`.
    /// Events outside `(since, through]` are dropped unless they invalidate
    /// the history.
    pub fn receive<P: AsRef<str>>(&self, batch: impl IntoIterator<Item = (P, u32, u64)>) {
        let mut history_done = false;
        let mut received = Vec::new();
        for (path, raw_flags, event_id) in batch {
            if raw_flags & RAW_HISTORY_DONE != 0 {
                history_done = true;
                continue;
            }
            let flags = FileSystemEventFlags::from_fsevents(raw_flags);
            let in_range = event_id > self.since.event_id && event_id <= self.through.event_id;
            if in_range || flags.intersects(FileSystemEventFlags::INVALIDATING) {
                let path = self.projection.scan_path(path.as_ref());
                received.push(FileSystemEventRecord::new(path, event_id, flags));
            }
        }

        let mut state = self.state();
        if state.completion.is_some() {
            return;
        }
        state.events.append(&mut received);
        if history_done {
            let events = std::mem::take(&mut state.events);
            state.completion = Some(Ok(FileSystemEventHistory {
                since: self.since.clone(),
                through: self.through.clone(),
                events,
            }));
            drop(state);
            self.completed.notify_all();
        }
    }

    /// Waits for the end marker, polling `check`.
    ///
    /// # Errors
    /// [`FileSystemEventHistoryError::TimedOut`] after `timeout`, without
    /// the partial events, or [`FileSystemEventHistoryError::Cancelled`].
    pub fn wait(
        &self,
        timeout: Duration,
        check: &(dyn Fn() -> Result<(), Cancelled> + Send + Sync),
    ) -> Result<FileSystemEventHistory, FileSystemEventHistoryError> {
        let started_at = Instant::now();
        let mut state = self.state();
        loop {
            if let Some(completion) = &state.completion {
                return completion.clone();
            }
            let remaining = timeout.saturating_sub(started_at.elapsed());
            let failure = if check().is_err() {
                Some(FileSystemEventHistoryError::Cancelled)
            } else if remaining.is_zero() {
                Some(FileSystemEventHistoryError::TimedOut)
            } else {
                None
            };
            if let Some(failure) = failure {
                state.events = Vec::new();
                state.completion = Some(Err(failure.clone()));
                return Err(failure);
            }
            state = self
                .completed
                .wait_timeout(state, remaining.min(Self::CHECK_INTERVAL))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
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

/// A provider for systems without an event journal: no checkpoint is ever available, so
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
    fn raw_flags_keep_clone_and_hard_link_events() {
        assert_eq!(
            FileSystemEventFlags::from_fsevents(0x100 | 0x1_0000 | 0x40_0000),
            FileSystemEventFlags::ITEM_CREATED
                | FileSystemEventFlags::ITEM_IS_FILE
                | FileSystemEventFlags::ITEM_CLONED
        );
        assert_eq!(
            FileSystemEventFlags::from_fsevents(0x100 | 0x1_0000 | 0x10_0000 | 0x20_0000),
            FileSystemEventFlags::ITEM_CREATED
                | FileSystemEventFlags::ITEM_IS_FILE
                | FileSystemEventFlags::ITEM_IS_HARD_LINK
                | FileSystemEventFlags::ITEM_IS_LAST_HARD_LINK
        );
        // `OwnEvent` has no counterpart.
        assert_eq!(
            FileSystemEventFlags::from_fsevents(0x8_0000),
            FileSystemEventFlags::EMPTY
        );
    }

    fn projection(root: &str, relative: &str, target: &str) -> EventPathProjection {
        EventPathProjection {
            root_path: root.to_owned(),
            relative_target_path: relative.to_owned(),
            scan_target_path: target.to_owned(),
        }
    }

    #[test]
    fn history_paths_project_into_the_scan_namespace() {
        for scan_path in [
            "/tmp/example",
            "/private/tmp/example",
            "/System/Volumes/Data/private/tmp/example",
            "/alias",
        ] {
            let volume = projection("/System/Volumes/Data", "private/tmp/example", scan_path);
            assert_eq!(volume.scan_path("private/tmp/example"), scan_path);
            assert_eq!(
                volume.scan_path("private/tmp/example/removed/é.dat"),
                format!("{scan_path}/removed/é.dat")
            );
            assert_eq!(
                volume.scan_path("private/tmp/example-other/file"),
                "/System/Volumes/Data/private/tmp/example-other/file"
            );
            assert_eq!(
                volume.scan_path("private/tmp"),
                "/System/Volumes/Data/private/tmp"
            );
            assert_eq!(volume.scan_path(""), "/System/Volumes/Data");
        }
    }

    #[test]
    fn volume_root_projection_preserves_the_scan_root() {
        let volume = projection("/System/Volumes/Data/Volumes/Recovery", "", "/Volumes/Recovery");
        assert_eq!(volume.scan_path(""), "/Volumes/Recovery");
        assert_eq!(
            volume.scan_path("folder/deleted"),
            "/Volumes/Recovery/folder/deleted"
        );
        let root = projection("/", "", "/");
        assert_eq!(root.scan_path(""), "/");
        assert_eq!(root.scan_path("folder/file"), "/folder/file");
    }

    fn collector() -> EventHistoryCollector {
        let checkpoint =
            |event_id| ScanIncrementalCheckpoint::new("volume", event_id, radix_core::snapshot::now());
        EventHistoryCollector::new(
            checkpoint(10),
            checkpoint(20),
            projection("/System/Volumes/Data", "private/tmp/example", "/tmp/example"),
        )
    }

    #[test]
    fn collector_keeps_uncertainty_and_unmatched_paths() {
        let collector = collector();
        collector.receive([
            ("private/tmp/example/before", 0x1000, 10),
            ("private/tmp/example/removed", 0x800, 11),
            ("private/tmp/example/later", 0x100, 21),
            ("private/tmp/example", 0x4, 0),
            ("private/tmp/example", 0x8, 1),
            ("private/tmp/example", 0x20, 0),
            ("private/tmp", 0x2, 12),
            ("private/tmp/example-other/file", 0x1000, 13),
            ("", RAW_HISTORY_DONE, 20),
        ]);
        let history = collector.wait(Duration::ZERO, &|| Ok(())).unwrap();
        let record = FileSystemEventRecord::new;
        assert_eq!(
            history.events,
            [
                record("/tmp/example/removed", 11, FileSystemEventFlags::ITEM_RENAMED),
                record("/tmp/example", 0, FileSystemEventFlags::KERNEL_DROPPED),
                record("/tmp/example", 1, FileSystemEventFlags::EVENT_IDS_WRAPPED),
                record("/tmp/example", 0, FileSystemEventFlags::ROOT_CHANGED),
                record(
                    "/System/Volumes/Data/private/tmp",
                    12,
                    FileSystemEventFlags::USER_DROPPED
                ),
                record(
                    "/System/Volumes/Data/private/tmp/example-other/file",
                    13,
                    FileSystemEventFlags::ITEM_MODIFIED
                ),
            ]
        );
    }

    #[test]
    fn collector_timeout_drops_partial_events_and_is_final() {
        let collector = collector();
        collector.receive([("private/tmp/example/created.dat", 0x100, 11)]);
        let timed_out = Err(FileSystemEventHistoryError::TimedOut);
        assert_eq!(collector.wait(Duration::from_millis(10), &|| Ok(())), timed_out);
        collector.receive([("", RAW_HISTORY_DONE, 20)]);
        assert_eq!(collector.wait(Duration::ZERO, &|| Err(Cancelled)), timed_out);
    }

    #[test]
    fn collector_cancellation_is_not_a_timeout() {
        let cancelled = Err(FileSystemEventHistoryError::Cancelled);
        assert_eq!(collector().wait(Duration::ZERO, &|| Err(Cancelled)), cancelled);
        assert_eq!(
            collector().wait(Duration::from_secs(60), &|| Err(Cancelled)),
            cancelled
        );
    }

    #[test]
    fn collector_wakes_a_waiting_reader() {
        let collector = collector();
        let history = std::thread::scope(|scope| {
            scope.spawn(|| collector.receive([("", RAW_HISTORY_DONE, 20)]));
            collector.wait(Duration::from_secs(30), &|| Ok(()))
        });
        assert!(history.unwrap().events.is_empty());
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
