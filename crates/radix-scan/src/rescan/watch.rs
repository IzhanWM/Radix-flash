//! What a folder that is watched live reports (the event handling of Swift
//! `FileSystemChangeWatcher.swift`).

use super::FileSystemEventFlags as Flags;
use super::history::RAW_HISTORY_DONE;

const DATA_VOLUME_PATH: &str = "/System/Volumes/Data";
/// More events than this at once are reported as one that covers the folder.
const EVENT_LIMIT: usize = 4_096;

/// Swift `FileSystemEventRecord`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchedEvent {
    pub path: String,
    pub event_id: u64,
    pub flags: Flags,
}

/// A folder that is watched.
#[derive(Clone, Debug)]
pub struct WatchedFolder {
    /// The folder as the app names it.
    pub path: String,
    /// The same without links.
    pub resolved_path: String,
    /// The last event that is already accounted for.
    pub since: u64,
}

impl WatchedFolder {
    /// The startup disk's visible hierarchy crosses the sealed System and the
    /// firmlinked Data volumes.
    #[must_use]
    pub fn paths_to_watch(&self) -> Vec<&str> {
        if self.path == "/" {
            vec!["/", DATA_VOLUME_PATH]
        } else {
            vec![&self.path]
        }
    }

    /// The events of one batch of `(path, raw flags, event ID)` that concern
    /// the folder.
    #[must_use]
    pub fn events(&self, batch: impl IntoIterator<Item = (String, u32, u64)>) -> Vec<WatchedEvent> {
        let mut events = Vec::new();
        let mut last_id = 0;
        let mut overflows = false;
        for (path, raw_flags, event_id) in batch {
            let Some(event) = self.event(path, raw_flags, event_id) else {
                continue;
            };
            last_id = last_id.max(event.event_id);
            if events.len() < EVENT_LIMIT {
                events.push(event);
            } else {
                overflows = true;
            }
        }
        if overflows {
            events = vec![WatchedEvent {
                path: self.path.clone(),
                event_id: last_id,
                flags: Flags::MUST_SCAN_SUBDIRECTORIES | Flags::USER_DROPPED,
            }];
        }
        events
    }

    fn event(&self, path: String, raw_flags: u32, event_id: u64) -> Option<WatchedEvent> {
        // It marks the transition to live events, not the end.
        if raw_flags & RAW_HISTORY_DONE != 0 {
            return None;
        }
        let flags = Flags::from_fsevents(raw_flags);
        let is_uncertain = flags.invalidates_history() || flags.contains(Flags::MUST_SCAN_SUBDIRECTORIES);
        if event_id <= self.since && !is_uncertain {
            return None;
        }

        let mut path = path;
        if !is_at_or_below(&self.path, DATA_VOLUME_PATH) && is_at_or_below(&path, DATA_VOLUME_PATH) {
            let visible_path = match &path[DATA_VOLUME_PATH.len()..] {
                "" => "/",
                rest => rest,
            };
            if is_at_or_below(visible_path, &self.path) || is_at_or_below(visible_path, &self.resolved_path) {
                path = visible_path.to_owned();
            }
        }
        if self.path != self.resolved_path && is_at_or_below(&path, &self.resolved_path) {
            path = format!("{}{}", self.path, &path[self.resolved_path.len()..]);
        }
        if !is_at_or_below(&path, &self.path) {
            // A notification about dropped events can name a folder above the
            // watched one, which it then covers entirely.
            if !is_uncertain {
                return None;
            }
            path.clone_from(&self.path);
        }
        Some(WatchedEvent {
            path,
            event_id,
            flags,
        })
    }
}

fn is_at_or_below(path: &str, root: &str) -> bool {
    root == "/"
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREATED: u32 = 0x100;
    const MODIFIED: u32 = 0x1000;

    fn folder(path: &str, resolved_path: &str) -> WatchedFolder {
        WatchedFolder {
            path: path.to_owned(),
            resolved_path: resolved_path.to_owned(),
            since: 10,
        }
    }

    fn event(folder: &WatchedFolder, path: &str, flags: u32, id: u64) -> Option<(String, Flags)> {
        folder
            .events([(path.to_owned(), flags, id)])
            .pop()
            .map(|event| (event.path, event.flags))
    }

    #[test]
    fn paths_stay_in_the_folder_as_the_app_names_it() {
        let data = "/System/Volumes/Data/Users/test/Downloads/new.zip";
        for (path, resolved, found, expected) in [
            ("/", "/", data, Some("/Users/test/Downloads/new.zip")),
            (
                "/Users/test/Downloads",
                "/Users/test/Downloads",
                data,
                Some("/Users/test/Downloads/new.zip"),
            ),
            (
                "/alias",
                "/private/folder",
                "/private/folder/new",
                Some("/alias/new"),
            ),
            ("/private", "/private", "/private/tmp/x", Some("/private/tmp/x")),
            (
                "/tmp/scan",
                "/private/tmp/scan",
                "/private/tmp/scan/x",
                Some("/tmp/scan/x"),
            ),
            // A slash and a combining mark look like one character.
            (
                "/Users/a",
                "/Users/a",
                "/Users/a/\u{301}b",
                Some("/Users/a/\u{301}b"),
            ),
            ("/Users/a", "/Users/a", "/Users/ab/x", None),
        ] {
            let found = event(&folder(path, resolved), found, CREATED, 11);
            assert_eq!(found.map(|(path, _)| path).as_deref(), expected);
        }
        assert_eq!(folder("/", "/").paths_to_watch(), ["/", DATA_VOLUME_PATH]);
        assert_eq!(folder("/a", "/a").paths_to_watch(), ["/a"]);
    }

    #[test]
    fn old_events_are_dropped_unless_they_stand_for_others() {
        let folder = folder("/scan", "/scan");
        assert_eq!(event(&folder, "/scan/a", MODIFIED, 10), None);
        assert_eq!(event(&folder, "/scan", RAW_HISTORY_DONE, 11), None);
        assert_eq!(
            event(&folder, "/scan", 0x20, 0),
            Some(("/scan".to_owned(), Flags::ROOT_CHANGED))
        );
        assert_eq!(
            event(&folder, "/", 0x4 | 0x1, 11),
            Some((
                "/scan".to_owned(),
                Flags::KERNEL_DROPPED | Flags::MUST_SCAN_SUBDIRECTORIES
            ))
        );
    }

    #[test]
    fn too_many_events_become_one() {
        let folder = folder("/scan", "/scan");
        let batch = |count: u64| (0..count).map(|index| (format!("/scan/{index}"), MODIFIED, 11 + index));
        assert_eq!(folder.events(batch(4_096)).len(), 4_096);
        assert_eq!(
            folder.events(batch(4_097)),
            [WatchedEvent {
                path: "/scan".to_owned(),
                event_id: 11 + 4_096,
                flags: Flags::MUST_SCAN_SUBDIRECTORIES | Flags::USER_DROPPED,
            }]
        );
    }
}
