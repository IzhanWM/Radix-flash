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
//!
//! - `radix_tree_*` — a finished scan's tree stays in Rust, and the app reads
//!   and changes it through a handle; see [`handle`].
//!
//! Small messages are JSON; larger results are packed binary.

pub mod handle;
pub mod message;
pub mod tree;

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use radix_core::Cancelled;
use radix_scan::ScanError;
use radix_scan::engine::{ScanDirectoryMaterialization, ScanEngine, ScanProgressEvent};

use crate::message::{Failure, Finished, Metrics, Request, Warning};

/// Bumped whenever a function, a message or the tree layout changes.
pub const ABI_VERSION: u32 = 2;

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
}

/// How [`radix_engine_scan`] ended.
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
/// thread, before the function returns.
///
/// # Safety
/// `request` points at `request_length` readable bytes, `cancellation` is
/// null or live for the call, and `event` accepts `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_engine_scan(
    request: *const u8,
    request_length: usize,
    cancellation: *const Cancellation,
    context: *mut c_void,
    event: EventCallback,
) -> i32 {
    let mut send = |kind: EventKind, bytes: &[u8]| event(context, kind as u32, bytes.as_ptr(), bytes.len());
    let request = if request.is_null() {
        &[]
    } else {
        // SAFETY: readable for `request_length` bytes, as the caller promises.
        unsafe { std::slice::from_raw_parts(request, request_length) }
    };
    // SAFETY: null or live, as the caller promises.
    let cancelled = unsafe { cancellation.as_ref() }.map_or_else(Arc::default, |flag| Arc::clone(&flag.0));

    // A panic must not unwind into Swift.
    let result = catch_unwind(AssertUnwindSafe(|| scan(request, &cancelled, &mut send)));
    let failure = match result {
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

/// Runs one scan and sends its events.
///
/// # Errors
/// Why the scan did not finish.
pub fn scan(
    request: &[u8],
    cancelled: &Arc<AtomicBool>,
    send: &mut dyn FnMut(EventKind, &[u8]),
) -> Result<(), Failure> {
    let request: Request = serde_json::from_slice(request).map_err(|error| Failure::Internal {
        message: format!("unreadable scan request: {error}"),
    })?;
    let (target, behavior_target, options) = request.into_parts();
    let check = {
        let cancelled = Arc::clone(cancelled);
        move || {
            if cancelled.load(Ordering::Relaxed) {
                Err(Cancelled)
            } else {
                Ok(())
            }
        }
    };
    let snapshot = platform_engine()
        .with_metadata_loader(radix_platform::scan_metadata_loader())
        .with_conditions(radix_platform::system_conditions())
        .scan_preserving(
            &target,
            &options,
            &behavior_target,
            ScanDirectoryMaterialization::Automatic,
            |event| match event {
                ScanProgressEvent::Progress(metrics) => {
                    send(EventKind::Progress, &json(&Metrics::from(&metrics)));
                }
                ScanProgressEvent::Warning(warning) => {
                    send(EventKind::Warning, &json(&Warning::from(&warning)));
                }
                ScanProgressEvent::ExecutionMode(_) | ScanProgressEvent::Finished(_) => {}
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
    let tree = handle::Tree::into_address(snapshot.tree_store.clone());
    send(EventKind::Tree, &tree.to_le_bytes());
    send(EventKind::Finished, &json(&Finished::from(&snapshot)));
    Ok(())
}

#[cfg(target_os = "macos")]
fn platform_engine() -> ScanEngine<radix_fs::macos::MacFileSystem> {
    ScanEngine::new(Arc::new(radix_fs::macos::MacFileSystem))
}

#[cfg(not(target_os = "macos"))]
fn platform_engine() -> ScanEngine<radix_fs::posix::PosixFileSystem> {
    ScanEngine::new(Arc::new(radix_fs::posix::PosixFileSystem))
}

/// Messages are plain structs with string keys, which always encode.
fn json(message: &impl serde::Serialize) -> Vec<u8> {
    serde_json::to_vec(message).unwrap_or_default()
}
