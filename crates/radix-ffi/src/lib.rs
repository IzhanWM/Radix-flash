//! The Rust scan engine behind the SwiftUI app.
//!
//! The app's screens are Radix's own. It loads this library at run time
//! (`Radix/Services/RustScanEngine.swift`) and calls C functions:
//!
//! - [`radix_engine_abi_version`] — both sides must agree on [`ABI_VERSION`].
//! - [`radix_engine_cancellation_new`], [`radix_engine_cancellation_cancel`]
//!   and [`radix_engine_cancellation_free`] — a flag the app sets from any
//!   thread.
//! - [`radix_engine_scan`] — runs one scan on the calling thread, reporting
//!   through a callback on that same thread.
//! - [`radix_engine_rescan`] — brings a finished scan up to date in the same
//!   way.
//! - [`radix_engine_checkpoint`] — the current position in the change log.
//! - `radix_archive_*` — saves and opens scans; see [`archive`].
//! - `radix_deletion_*` — deletes confirmed items; see [`deletion`].
//! - `radix_watch_*` — reports changes in a folder; see [`mod@watch`].
//! - `radix_tree_*` — a finished scan's tree stays in Rust, and the app reads
//!   and changes it through a handle; see [`handle`].
//!
//! Small messages are JSON; larger results are packed binary.

pub mod archive;
pub mod comparison;
pub mod deletion;
pub mod handle;
pub mod message;
pub mod tree;
pub mod watch;

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use radix_core::Cancelled;
use radix_core::record::{ScanWarning, Timestamp};
use radix_core::snapshot::{ScanSnapshot, ScanTarget, SnapshotSpec};
use radix_core::store::FileTreeStore;
use radix_scan::ScanError;
use radix_scan::engine::{ScanDirectoryMaterialization, ScanEngine, ScanProgressEvent};
use radix_scan::rescan::history::HistoryError;
use radix_scan::rescan::{
    Changes, FullScanRequired, IncrementalRescan, IncrementalRescanFallbackReason, Outcome,
};
use serde::de::DeserializeOwned;

use crate::handle::Tree;
use crate::message::{
    ExpandedDirectories, Failure, Finished, History, Metrics, Request, RescanOutcome, RescanProgress,
    RescanRequest, Update, Warning, expanded_directories,
};

/// Bumped whenever a function, a message or the tree layout changes.
pub const ABI_VERSION: u32 = 5;

/// What an event callback carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum EventKind {
    /// JSON [`Metrics`].
    Progress = 1,
    /// JSON [`Warning`].
    Warning = 2,
    /// A new [`handle::Tree`]'s address in 8 bytes, which the receiver now
    /// owns; followed by [`Self::Finished`].
    Tree = 3,
    /// JSON [`Finished`].
    Finished = 4,
    /// JSON [`Failure`].
    Failure = 5,
    /// JSON [`RescanProgress`].
    RescanProgress = 6,
    /// JSON [`RescanOutcome`], after [`Self::Tree`] if there is a new one.
    RescanOutcome = 7,
    /// JSON [`message::ArchiveProgress`].
    ArchiveProgress = 8,
    /// A saved scan's manifest, as the archive stores it.
    ArchiveManifest = 9,
    /// JSON [`message::ArchiveContents`], after the tree.
    ArchiveContents = 10,
    /// JSON [`message::ArchivePreview`].
    ArchivePreview = 11,
    /// JSON [`message::ArchivePath`].
    ArchivePath = 12,
}

/// How a scan or rescan ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Status {
    Finished = 0,
    Cancelled = 1,
    /// A [`EventKind::Failure`] event said why.
    Failed = 2,
}

/// Receives `(context, kind, bytes, length)`; the bytes are only valid
/// during the call.
pub type EventCallback = extern "C" fn(context: *mut c_void, kind: u32, bytes: *const u8, length: usize);

/// A cancellation flag shared with a running scan.
#[derive(Debug, Default)]
pub struct Cancellation(Arc<AtomicBool>);

/// The version of this interface.
#[unsafe(no_mangle)]
pub extern "C" fn radix_engine_abi_version() -> u32 {
    ABI_VERSION
}

/// A new, unset flag. Free it with [`radix_engine_cancellation_free`].
#[unsafe(no_mangle)]
pub extern "C" fn radix_engine_cancellation_new() -> *mut Cancellation {
    Box::into_raw(Box::default())
}

/// Sets the flag; any thread may call this, any number of times.
///
/// # Safety
/// `cancellation` is null or a live flag from
/// [`radix_engine_cancellation_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_engine_cancellation_cancel(cancellation: *const Cancellation) {
    // SAFETY: null or live, as the caller promises.
    if let Some(cancellation) = unsafe { cancellation.as_ref() } {
        cancellation.0.store(true, Ordering::Relaxed);
    }
}

/// Frees the flag. A scan that is still running keeps its own reference.
///
/// # Safety
/// `cancellation` is null or a flag from [`radix_engine_cancellation_new`]
/// that has not been freed and that no other call is using.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_engine_cancellation_free(cancellation: *mut Cancellation) {
    if !cancellation.is_null() {
        // SAFETY: it came from `Box::into_raw` and is freed once.
        drop(unsafe { Box::from_raw(cancellation) });
    }
}

/// Runs the scan described by the JSON [`Request`] in `request` and returns
/// a [`Status`]. Blocks until the scan ends; `event` is only called on this
/// thread, before the function returns. `baseline` is the tree in which the
/// request's expanded folders were opened, or null if there are none.
///
/// # Safety
/// `request` points at `request_length` readable bytes, `baseline` and
/// `cancellation` are null or live for the call, and `event` accepts
/// `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_engine_scan(
    baseline: *const Tree,
    request: *const u8,
    request_length: usize,
    cancellation: *const Cancellation,
    context: *mut c_void,
    event: EventCallback,
) -> i32 {
    // SAFETY: null, live or readable, as the caller promises.
    let (baseline, request, cancelled) = unsafe {
        (
            baseline.as_ref(),
            handle::bytes(request, request_length),
            flag(cancellation),
        )
    };
    guarded(context, event, |send| {
        scan(baseline.map(Tree::store), request, &cancelled, send)
    })
}

/// Updates `baseline`, a finished scan's tree, as the JSON [`RescanRequest`]
/// in `request` says, and returns a [`Status`]. `contents` is the new tree
/// for [`Update::Folder`], otherwise null. Blocks and calls back like
/// [`radix_engine_scan`].
///
/// # Safety
/// `baseline` is live for the call, `request` points at `request_length`
/// readable bytes, `contents` and `cancellation` are null or live for the
/// call, and `event` accepts `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_engine_rescan(
    baseline: *const Tree,
    contents: *const Tree,
    request: *const u8,
    request_length: usize,
    cancellation: *const Cancellation,
    context: *mut c_void,
    event: EventCallback,
) -> i32 {
    // SAFETY: null, live or readable, as the caller promises.
    let (baseline, contents, request, cancelled) = unsafe {
        (
            &*baseline,
            contents.as_ref(),
            handle::bytes(request, request_length),
            flag(cancellation),
        )
    };
    guarded(context, event, |send| {
        rescan(
            baseline.store(),
            contents.map(Tree::store),
            request,
            &cancelled,
            send,
        )
    })
}

/// Sends the JSON [`message::Checkpoint`] for the volume that holds the folder
/// at the UTF-8 `path`, or text that says why there is none, and returns a
/// [`Status`].
///
/// # Safety
/// `path` points at `length` readable bytes, and `output` accepts `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_engine_checkpoint(
    path: *const u8,
    length: usize,
    context: *mut c_void,
    output: handle::OutputCallback,
) -> i32 {
    // SAFETY: readable, as the caller promises.
    let path = unsafe { handle::bytes(path, length) };
    // A panic must not unwind into Swift.
    let result = catch_unwind(|| {
        let path = std::str::from_utf8(path).map_err(|error| error.to_string())?;
        radix_platform::checkpoint(path).map_err(|error| error.to_string())
    });
    let (status, bytes) = match result.unwrap_or_else(|_| Err("the engine stopped unexpectedly".to_owned())) {
        Ok(checkpoint) => (
            Status::Finished,
            json(&message::Checkpoint {
                volume_uuid: checkpoint.volume_uuid,
                event_id: checkpoint.event_id,
            }),
        ),
        Err(message) => (Status::Failed, message.into_bytes()),
    };
    output(context, status == Status::Failed, bytes.as_ptr(), bytes.len());
    status as i32
}

/// # Safety
/// `cancellation` is null or live.
unsafe fn flag(cancellation: *const Cancellation) -> Arc<AtomicBool> {
    // SAFETY: null or live, as the caller promises.
    unsafe { cancellation.as_ref() }.map_or_else(Arc::default, |flag| Arc::clone(&flag.0))
}

type Events<'a> = &'a mut dyn FnMut(EventKind, &[u8]);

/// Runs `body` and reports how it ended. A panic must not unwind into Swift.
fn guarded(
    context: *mut c_void,
    event: EventCallback,
    body: impl FnOnce(Events<'_>) -> Result<(), Failure>,
) -> i32 {
    let mut send = |kind: EventKind, bytes: &[u8]| event(context, kind as u32, bytes.as_ptr(), bytes.len());
    let failure = match catch_unwind(AssertUnwindSafe(|| body(&mut send))) {
        Ok(Ok(())) => return Status::Finished as i32,
        Ok(Err(Failure::Cancelled)) => return Status::Cancelled as i32,
        Ok(Err(failure)) => failure,
        Err(_) => Failure::Internal {
            message: "the scan engine stopped unexpectedly".to_owned(),
        },
    };
    send(EventKind::Failure, &json(&failure));
    Status::Failed as i32
}

fn scan(
    baseline: Option<&FileTreeStore>,
    request: &[u8],
    cancelled: &Arc<AtomicBool>,
    send: Events<'_>,
) -> Result<(), Failure> {
    let request: Request = parse(request)?;
    let behavior_target = request.scan_target.into();
    let materialization = match baseline {
        _ if request.expands_fully => ScanDirectoryMaterialization::ExpandFully,
        Some(tree) => ScanDirectoryMaterialization::preserving(Some(&snapshot(
            &behavior_target,
            tree,
            Vec::new(),
            request.expanded_directories,
        ))),
        None => ScanDirectoryMaterialization::Automatic,
    };
    let check = check(cancelled);
    let snapshot = platform_engine()
        .scan_preserving(
            &request.target.into(),
            &request.options.into(),
            &behavior_target,
            materialization,
            |event| match event {
                ScanProgressEvent::Progress(metrics) => {
                    send(EventKind::Progress, &json(&Metrics::from(&metrics)));
                }
                ScanProgressEvent::Warning(warning) => {
                    send(EventKind::Warning, &json(&Warning::from(&warning)));
                }
                ScanProgressEvent::Finished(_) => {}
            },
            check.clone(),
        )
        .map_err(|error| match error {
            ScanError::Cancelled => Failure::Cancelled,
            ScanError::CloudOnlyRoot => Failure::CloudOnlyRoot,
            ScanError::MissingRootNode => Failure::MissingRootNode,
            ScanError::Io(error) => match error.raw_os_error() {
                Some(code) => Failure::Posix { code },
                None => Failure::Internal {
                    message: error.to_string(),
                },
            },
        })?;
    check().map_err(|Cancelled| Failure::Cancelled)?;
    send_tree(snapshot.tree_store.clone(), send);
    send(EventKind::Finished, &json(&Finished::from(&snapshot)));
    Ok(())
}

fn rescan(
    baseline: &FileTreeStore,
    contents: Option<&FileTreeStore>,
    request: &[u8],
    cancelled: &Arc<AtomicBool>,
    send: Events<'_>,
) -> Result<(), Failure> {
    let request: RescanRequest = parse(request)?;
    let baseline = snapshot(
        &request.target.into(),
        baseline,
        request.warnings.into_iter().map(ScanWarning::from).collect(),
        request.expanded_directories,
    );
    let (engine, options) = (platform_engine(), request.options.into());
    let check = check(cancelled);
    let mut report = |progress| send(EventKind::RescanProgress, &json(&RescanProgress::from(progress)));
    let rescan = IncrementalRescan::new(&engine, &baseline, &options, Arc::new(check.clone()));
    let outcome = rescan.and_then(|rescan| match request.update {
        Update::Changes {
            since,
            history,
            events,
            relisted_folders,
            files_open_for_writing,
        } => {
            let mut changes = Changes {
                since: Timestamp::from_reference_seconds(since),
                events: events.into_iter().map(Into::into).collect(),
                relisted_folders,
                files_open_for_writing,
            };
            if let Some(History { since, through }) = history {
                let path = &baseline.target.path;
                match radix_platform::history(path, &since.into(), &through.into(), &check) {
                    Ok(events) => changes.events = events,
                    Err(HistoryError::Cancelled) => return Err(Cancelled),
                    Err(error) => {
                        return Ok(Some(Outcome::NeedsFullScan(FullScanRequired {
                            reason: IncrementalRescanFallbackReason::EventHistoryUnavailable,
                            diagnostic: Some(error.to_string()),
                        })));
                    }
                }
                let open_files = radix_platform::files_open_for_writing(&check)?;
                changes.files_open_for_writing = open_files.into_iter().collect();
            }
            rescan.run(&changes, &mut report).map(Some)
        }
        Update::Folder { path, warnings } => match contents {
            Some(contents) => rescan.replace_folder(
                &path,
                contents.clone(),
                warnings.into_iter().map(ScanWarning::from).collect(),
                &mut report,
            ),
            None => Ok(None),
        },
    });
    let outcome = outcome.map_err(|Cancelled| Failure::Cancelled)?;
    check().map_err(|Cancelled| Failure::Cancelled)?;
    let outcome = match outcome {
        None => RescanOutcome::MissingFolder,
        Some(Outcome::Unchanged) => RescanOutcome::Unchanged,
        Some(Outcome::Updated { tree, warnings }) => {
            send_tree(tree, send);
            RescanOutcome::Updated {
                warnings: warnings.iter().map(Warning::from).collect(),
            }
        }
        Some(Outcome::NeedsFullScan(required)) => RescanOutcome::NeedsFullScan {
            reason: required.reason.raw_value(),
            diagnostic: required.diagnostic,
        },
    };
    send(EventKind::RescanOutcome, &json(&outcome));
    Ok(())
}

/// The parts of an earlier scan that a new one goes by.
pub(crate) fn snapshot(
    target: &ScanTarget,
    tree: &FileTreeStore,
    warnings: Vec<ScanWarning>,
    expansions: ExpandedDirectories,
) -> ScanSnapshot {
    let started_at = radix_core::snapshot::now();
    let mut snapshot = ScanSnapshot::new(SnapshotSpec::new(
        target.clone(),
        tree.clone(),
        started_at,
        Some(started_at),
        warnings,
        true,
    ));
    snapshot.expanded_directories = expanded_directories(expansions);
    snapshot
}

fn check(cancelled: &Arc<AtomicBool>) -> impl Fn() -> Result<(), Cancelled> + Clone + Send + Sync + 'static {
    let cancelled = Arc::clone(cancelled);
    move || {
        if cancelled.load(Ordering::Relaxed) {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }
}

fn send_tree(store: FileTreeStore, send: Events<'_>) {
    send(EventKind::Tree, &Tree::into_address(store).to_le_bytes());
}

fn parse<T: DeserializeOwned>(request: &[u8]) -> Result<T, Failure> {
    serde_json::from_slice(request).map_err(|error| Failure::Internal {
        message: format!("unreadable request: {error}"),
    })
}

#[cfg(target_os = "macos")]
fn platform_engine() -> ScanEngine<radix_fs::macos::MacFileSystem> {
    configured(ScanEngine::new(Arc::new(radix_fs::macos::MacFileSystem)))
}

#[cfg(not(target_os = "macos"))]
fn platform_engine() -> ScanEngine<radix_fs::posix::PosixFileSystem> {
    configured(ScanEngine::new(Arc::new(radix_fs::posix::PosixFileSystem)))
}

fn configured<F: radix_fs::FileSystem>(engine: ScanEngine<F>) -> ScanEngine<F> {
    engine
        .with_metadata_loader(radix_platform::scan_metadata_loader())
        .with_conditions(radix_platform::system_conditions())
}

/// Messages are plain structs with string keys, which always encode.
fn json(message: &impl serde::Serialize) -> Vec<u8> {
    serde_json::to_vec(message).unwrap_or_default()
}
