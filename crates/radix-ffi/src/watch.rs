//! Watching a folder for changes.

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use radix_platform::FolderWatch;
use radix_scan::rescan::watch::{WatchedEvent, WatchedFolder};
use serde::{Deserialize, Serialize};

use crate::handle::bytes;

/// The folder to watch.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchRequest {
    pub path: String,
    /// Report events after this one.
    pub since: u64,
    /// In seconds.
    pub latency: f64,
}

/// Swift `FileSystemEventRecord`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub path: String,
    pub event_id: u64,
    pub flags: u32,
}

/// Receives a JSON array of [`Change`]s on any thread, one call at a time.
pub type ChangesCallback = extern "C" fn(context: *mut c_void, bytes: *const u8, length: usize);

/// The app's receiver, released after the last call.
struct Receiver {
    context: *mut c_void,
    changes: ChangesCallback,
    release: extern "C" fn(context: *mut c_void),
}

// SAFETY: the app promises that any thread may use and release the context.
unsafe impl Send for Receiver {}
// SAFETY: as above.
unsafe impl Sync for Receiver {}

impl Receiver {
    fn receive(&self, events: Vec<WatchedEvent>) {
        let changes: Vec<Change> = events
            .into_iter()
            .map(|event| Change {
                path: event.path,
                event_id: event.event_id,
                flags: event.flags.0,
            })
            .collect();
        let bytes = crate::json(&changes);
        (self.changes)(self.context, bytes.as_ptr(), bytes.len());
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        (self.release)(self.context);
    }
}

/// Starts to report changes as the JSON [`WatchRequest`] in `request` says, or
/// returns null. Stop with [`radix_watch_stop`]. Either way, `release` gets
/// `context` once, after the last call of `changes`.
///
/// # Safety
/// `request` points at `length` readable bytes, and both callbacks accept
/// `context` from any thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_watch_start(
    request: *const u8,
    length: usize,
    context: *mut c_void,
    changes: ChangesCallback,
    release: extern "C" fn(context: *mut c_void),
) -> *mut FolderWatch {
    let receiver = Receiver {
        context,
        changes,
        release,
    };
    // SAFETY: readable, as the caller promises.
    let request = unsafe { bytes(request, length) };
    // A panic must not unwind into Swift.
    let started = catch_unwind(AssertUnwindSafe(|| {
        let request: WatchRequest = serde_json::from_slice(request).ok()?;
        let folder = WatchedFolder {
            // Events name the folder without symbolic links: `/private/tmp` for `/tmp`.
            resolved_path: std::fs::canonicalize(&request.path)
                .ok()
                .and_then(|path| path.into_os_string().into_string().ok())
                .unwrap_or_else(|| request.path.clone()),
            path: request.path,
            since: request.since,
        };
        let latency = Duration::try_from_secs_f64(request.latency).ok()?;
        radix_platform::watch(folder, latency, Box::new(move |events| receiver.receive(events))).ok()
    }));
    started
        .ok()
        .flatten()
        .map_or(std::ptr::null_mut(), |watch| Box::into_raw(Box::new(watch)))
}

/// Stops reporting. A call that is under way may still finish.
///
/// # Safety
/// `watch` is null or came from [`radix_watch_start`] and is not used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_watch_stop(watch: *mut FolderWatch) {
    if !watch.is_null() {
        // SAFETY: it came from `Box::into_raw` and is freed once.
        drop(unsafe { Box::from_raw(watch) });
    }
}
