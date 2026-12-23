//! The parts of reading the change log that need no system calls (Swift
//! `VolumeContext` and `FSEventHistoryCollector`). `radix-platform` reads the
//! log itself.

use std::fmt;
use std::ops::RangeInclusive;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use radix_core::Cancelled;
use radix_core::firmlinks;

use super::{FileSystemEventFlags as Flags, FileSystemEventRecord};

/// A position in one volume's change log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    pub volume_uuid: String,
    pub event_id: u64,
}

/// Why the history is unavailable (Swift `FileSystemEventHistoryError`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryError {
    TargetUnavailable,
    NonLocalVolume,
    VolumeUuidUnavailable,
    EventIdUnavailable,
    VolumeChanged,
    EventIdRolledBack,
    InvalidCheckpointRange,
    StreamCreationFailed,
    StreamStartFailed,
    /// The replay did not finish in time.
    TimedOut,
    Cancelled,
}

impl fmt::Display for HistoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

impl std::error::Error for HistoryError {}

impl From<Cancelled> for HistoryError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

/// Turns the log's paths, which start at the volume's root, into the scan's,
/// so that a scan of `/tmp/x` sees `/tmp/x/file` and not
/// `/System/Volumes/Data/private/tmp/x/file`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventPaths {
    /// The volume root's physical path.
    pub root_path: String,
    /// The target relative to the volume root; empty at the root.
    pub relative_target_path: String,
    /// The target as the scan names it.
    pub scan_target_path: String,
    /// A scan of `/` shows two volumes as one.
    pub shows_data_volume_through_firmlinks: bool,
}

impl EventPaths {
    /// `None` when the scan never reaches the path.
    fn scan_path(&self, relative_path: &str) -> Option<String> {
        if self.shows_data_volume_through_firmlinks {
            return firmlinks::startup_volume_path(relative_path);
        }
        if relative_path == self.relative_target_path {
            return Some(self.scan_target_path.clone());
        }
        let below_target = if self.relative_target_path.is_empty() {
            Some(relative_path)
        } else {
            relative_path
                .strip_prefix(self.relative_target_path.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
        };
        Some(match below_target {
            Some(suffix) => join(&self.scan_target_path, suffix),
            None if relative_path.is_empty() => self.root_path.clone(),
            None => join(&self.root_path, relative_path),
        })
    }

    /// The path to report a change at. An event outside the scan still matters
    /// if it covers a part of the scan, or names a file that can have another
    /// path in it.
    fn event_path(&self, relative_path: &str, flags: Flags) -> Option<String> {
        if let Some(path) = self.scan_path(relative_path) {
            return Some(path);
        }
        let covers_scan = flags.contains(Flags::MUST_SCAN_SUBDIRECTORIES)
            && firmlinks::contains_firmlink_target(relative_path);
        if covers_scan || flags.invalidates_history() {
            return Some(self.scan_target_path.clone());
        }
        flags
            .concerns_linked_file()
            .then(|| join(&self.root_path, relative_path))
    }
}

fn join(folder: &str, suffix: &str) -> String {
    if folder == "/" {
        format!("/{suffix}")
    } else {
        format!("{folder}/{suffix}")
    }
}

/// `kFSEventStreamEventFlagHistoryDone`: the end of the replayed events.
pub(super) const RAW_HISTORY_DONE: u32 = 0x10;

/// Gathers replayed events until their end marker. The first of success,
/// timeout and cancellation wins; later events change nothing.
#[derive(Debug)]
pub struct EventCollector {
    /// The last event before the wanted ones, up to the last wanted one.
    range: RangeInclusive<u64>,
    paths: EventPaths,
    state: Mutex<State>,
    completed: Condvar,
}

#[derive(Debug, Default)]
struct State {
    events: Vec<FileSystemEventRecord>,
    is_complete: bool,
}

impl EventCollector {
    /// How often a waiting reader polls for cancellation.
    const CHECK_INTERVAL: Duration = Duration::from_millis(25);

    #[must_use]
    pub fn new(range: RangeInclusive<u64>, paths: EventPaths) -> Self {
        Self {
            range,
            paths,
            state: Mutex::default(),
            completed: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes one batch of `(volume-relative path, file ID, raw flags, event
    /// ID)`. Events outside the range are dropped unless they invalidate the
    /// history.
    pub fn receive(&self, batch: impl IntoIterator<Item = (String, Option<u64>, u32, u64)>) {
        let mut is_complete = false;
        let mut received = Vec::new();
        for (path, file_id, raw_flags, event_id) in batch {
            if raw_flags & RAW_HISTORY_DONE != 0 {
                is_complete = true;
                continue;
            }
            let flags = Flags::from_fsevents(raw_flags);
            let is_wanted = self.range.contains(&event_id) && event_id != *self.range.start();
            if (is_wanted || flags.invalidates_history())
                && let Some(path) = self.paths.event_path(&path, flags)
            {
                received.push(FileSystemEventRecord { path, flags, file_id });
            }
        }
        let mut state = self.state();
        if state.is_complete {
            return;
        }
        state.events.append(&mut received);
        state.is_complete = is_complete;
        drop(state);
        if is_complete {
            self.completed.notify_all();
        }
    }

    /// Waits for the end marker, polling `check`.
    ///
    /// # Errors
    /// [`HistoryError::TimedOut`] after `timeout`, or
    /// [`HistoryError::Cancelled`].
    pub fn wait(
        &self,
        timeout: Duration,
        check: &dyn Fn() -> Result<(), Cancelled>,
    ) -> Result<Vec<FileSystemEventRecord>, HistoryError> {
        let started_at = Instant::now();
        let mut state = self.state();
        loop {
            if state.is_complete {
                return Ok(std::mem::take(&mut state.events));
            }
            check()?;
            let remaining = timeout.saturating_sub(started_at.elapsed());
            if remaining.is_zero() {
                return Err(HistoryError::TimedOut);
            }
            state = self
                .completed
                .wait_timeout(state, remaining.min(Self::CHECK_INTERVAL))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(root: &str, relative: &str, target: &str) -> EventPaths {
        EventPaths {
            root_path: root.to_owned(),
            relative_target_path: relative.to_owned(),
            scan_target_path: target.to_owned(),
            shows_data_volume_through_firmlinks: false,
        }
    }

    #[test]
    fn paths_are_those_of_the_scan() {
        let volume = paths("/System/Volumes/Data", "private/tmp/x", "/tmp/x");
        for (relative, expected) in [
            ("private/tmp/x", "/tmp/x"),
            ("private/tmp/x/é.dat", "/tmp/x/é.dat"),
            ("private/tmp/x-other", "/System/Volumes/Data/private/tmp/x-other"),
            ("", "/System/Volumes/Data"),
        ] {
            assert_eq!(volume.scan_path(relative).as_deref(), Some(expected));
        }
        let root = paths("/", "", "/");
        assert_eq!(root.scan_path("folder/file").as_deref(), Some("/folder/file"));
    }

    #[test]
    fn the_startup_disk_is_seen_through_firmlinks() {
        let mut volume = paths("/System/Volumes/Data", "", "/");
        volume.shows_data_volume_through_firmlinks = true;
        let path = |relative, flags| volume.event_path(relative, flags);
        assert_eq!(path("Users/a", Flags::ITEM_CREATED).as_deref(), Some("/Users/a"));
        assert_eq!(path(".Spotlight-V100/a", Flags::ITEM_CREATED), None);
        assert_eq!(
            path(".Spotlight-V100/a", Flags::ITEM_IS_HARD_LINK).as_deref(),
            Some("/System/Volumes/Data/.Spotlight-V100/a")
        );
        assert_eq!(path("", Flags::MUST_SCAN_SUBDIRECTORIES).as_deref(), Some("/"));
        assert_eq!(path("elsewhere", Flags::USER_DROPPED).as_deref(), Some("/"));
    }

    fn collector() -> EventCollector {
        EventCollector::new(10..=20, paths("/System/Volumes/Data", "private/tmp/x", "/tmp/x"))
    }

    fn event(path: &str, flags: u32, id: u64) -> (String, Option<u64>, u32, u64) {
        (path.to_owned(), Some(7), flags, id)
    }

    #[test]
    fn events_outside_the_range_only_count_when_they_drop_others() {
        let collector = collector();
        collector.receive([
            event("private/tmp/x/before", 0x1000, 10),
            event("private/tmp/x/renamed", 0x800, 11),
            event("private/tmp/x/later", 0x100, 21),
            event("private/tmp/x", 0x4, 0),
            event("", RAW_HISTORY_DONE, 20),
            event("private/tmp/x/also", 0x1000, 20),
        ]);
        let events = collector.wait(Duration::ZERO, &|| Ok(())).unwrap();
        let found: Vec<(&str, Flags)> = events
            .iter()
            .map(|event| (event.path.as_str(), event.flags))
            .collect();
        assert_eq!(
            found,
            [
                ("/tmp/x/renamed", Flags::ITEM_RENAMED),
                ("/tmp/x", Flags::KERNEL_DROPPED),
                ("/tmp/x/also", Flags::ITEM_MODIFIED),
            ]
        );
        assert_eq!(events[0].file_id, Some(7));
    }

    #[test]
    fn waiting_ends_without_the_marker() {
        let collector = collector();
        assert_eq!(
            collector.wait(Duration::from_millis(5), &|| Ok(())),
            Err(HistoryError::TimedOut)
        );
        assert_eq!(
            collector.wait(Duration::from_secs(60), &|| Err(Cancelled)),
            Err(HistoryError::Cancelled)
        );
    }
}
