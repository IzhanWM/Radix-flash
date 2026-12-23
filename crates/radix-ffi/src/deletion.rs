//! Permanent deletion of confirmed items; see [`radix_platform::deletion`].
//! The app checks what may be deleted at all between these calls.
//!
//! Results are 0 for success, a positive `errno`, or one of the negative codes
//! below. Paths are a folder's and an item's name in the file system's bytes.

use std::ffi::{CString, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};

use radix_core::Cancelled;
use radix_platform::deletion::{
    ConfirmedItem, DeletionError, IncompleteDeletion, OwnChanges, Status, StatusTime, inspect,
};

use crate::handle::{CancelledCallback, OutputCallback, bytes};

pub const CANCELLED: i32 = -1;
pub const ENTRY_CHANGED: i32 = -2;
pub const CONTENTS_CHANGED: i32 = -3;
pub const OTHER_VOLUME: i32 = -4;
/// A fault in the engine or its caller.
pub const INTERNAL: i32 = -5;

fn code(error: DeletionError) -> i32 {
    match error {
        DeletionError::Cancelled => CANCELLED,
        DeletionError::EntryChanged => ENTRY_CHANGED,
        DeletionError::ContentsChanged => CONTENTS_CHANGED,
        DeletionError::OtherVolume => OTHER_VOLUME,
        DeletionError::Os(code) if code > 0 => code,
        DeletionError::Os(_) => INTERNAL,
    }
}

/// Runs `body` and returns its code. A panic must not unwind into Swift.
fn guarded(body: impl FnOnce() -> Result<(), DeletionError>) -> i32 {
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(Ok(())) => 0,
        Ok(Err(error)) => code(error),
        Err(_) => INTERNAL,
    }
}

/// An item's identity, for the app to compare with the scan's.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ItemIdentity {
    pub device: u64,
    pub inode: u64,
    pub birth_seconds: i64,
    pub birth_nanoseconds: i64,
}

impl From<&Status> for ItemIdentity {
    fn from(status: &Status) -> Self {
        let birth = status.birth_time();
        Self {
            device: status.device(),
            inode: status.inode(),
            birth_seconds: birth.seconds,
            birth_nanoseconds: birth.nanoseconds,
        }
    }
}

/// What the confirmation read; see [`radix_platform::deletion::Inspection`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ItemInspection {
    pub newest_seconds: i64,
    pub newest_nanoseconds: i64,
    /// 1 or 0, like the next. Swift would leave out padding after a `bool`.
    pub uses_local_clock: i64,
    pub moved_while_read: i64,
}

/// # Safety
/// Both point at as many readable bytes as given.
unsafe fn names(
    folder: *const u8,
    folder_length: usize,
    name: *const u8,
    name_length: usize,
) -> Result<(CString, CString), DeletionError> {
    // SAFETY: readable, as the caller promises.
    let (folder, name) = unsafe { (bytes(folder, folder_length), bytes(name, name_length)) };
    let string = |bytes| CString::new(bytes).map_err(|_| DeletionError::EntryChanged);
    Ok((string(folder)?, string(name)?))
}

fn check(is_cancelled: CancelledCallback, context: *mut c_void) -> impl FnMut() -> Result<(), Cancelled> {
    move || {
        if is_cancelled(context) {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Reads the newest status change at or below an item.
///
/// # Safety
/// The paths point at as many readable bytes as given, `inspection` is
/// writable, and `is_cancelled` accepts `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_deletion_inspect(
    folder: *const u8,
    folder_length: usize,
    name: *const u8,
    name_length: usize,
    context: *mut c_void,
    is_cancelled: CancelledCallback,
    inspection: *mut ItemInspection,
) -> i32 {
    guarded(|| {
        // SAFETY: readable, as the caller promises.
        let (folder, name) = unsafe { names(folder, folder_length, name, name_length) }?;
        let found = inspect(&folder, &name, &mut check(is_cancelled, context))?;
        let result = ItemInspection {
            newest_seconds: found.newest_change.seconds,
            newest_nanoseconds: found.newest_change.nanoseconds,
            uses_local_clock: found.uses_local_clock.into(),
            moved_while_read: found.moved_while_read.into(),
        };
        // SAFETY: writable, as the caller promises.
        unsafe { inspection.write(result) };
        Ok(())
    })
}

/// Opens an item's folder and finds the item there. On success, `item` is one
/// to free with [`radix_deletion_close`].
///
/// # Safety
/// The paths point at as many readable bytes as given, and `item` and
/// `identity` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_deletion_open(
    folder: *const u8,
    folder_length: usize,
    name: *const u8,
    name_length: usize,
    item: *mut *mut ConfirmedItem,
    identity: *mut ItemIdentity,
) -> i32 {
    guarded(|| {
        // SAFETY: readable, as the caller promises.
        let (folder, name) = unsafe { names(folder, folder_length, name, name_length) }?;
        let found = ConfirmedItem::open(&folder, &name)?;
        // SAFETY: writable, as the caller promises.
        unsafe {
            identity.write(found.status().into());
            item.write(Box::into_raw(Box::new(found)));
        }
        Ok(())
    })
}

/// # Safety
/// `item` came from [`radix_deletion_open`] and is not used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_deletion_close(item: *mut ConfirmedItem) {
    if !item.is_null() {
        // SAFETY: it came from `Box::into_raw` and is freed once.
        drop(unsafe { Box::from_raw(item) });
    }
}

/// Sends the bytes of the path where the item's folder really is.
/// [`OTHER_VOLUME`] when the item is a mount point.
///
/// # Safety
/// `item` is live, and `output` accepts `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_deletion_folder(
    item: *const ConfirmedItem,
    context: *mut c_void,
    output: OutputCallback,
) -> i32 {
    // SAFETY: live, as the caller promises.
    let item = unsafe { &*item };
    guarded(|| {
        let path = item.folder_path()?;
        output(context, false, path.as_bytes().as_ptr(), path.as_bytes().len());
        if item.is_on_volume_of_folder() {
            Ok(())
        } else {
            Err(DeletionError::OtherVolume)
        }
    })
}

/// Finds what is at a path inside the item, itself if the path is empty.
///
/// # Safety
/// `item` is live, `path` points at `length` readable bytes, and `identity` is
/// writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_deletion_find(
    item: *const ConfirmedItem,
    path: *const u8,
    length: usize,
    identity: *mut ItemIdentity,
) -> bool {
    // SAFETY: live and readable, as the caller promises.
    let (item, path) = unsafe { (&*item, bytes(path, length)) };
    let found = catch_unwind(AssertUnwindSafe(|| item.status_inside(path)));
    let Ok(Some(status)) = found else {
        return false;
    };
    // SAFETY: writable, as the caller promises.
    unsafe { identity.write((&status).into()) };
    true
}

/// What one batch of deletions changed itself. Free it with
/// [`radix_deletion_changes_free`].
#[unsafe(no_mangle)]
pub extern "C" fn radix_deletion_changes_new() -> *mut OwnChanges {
    Box::into_raw(Box::default())
}

/// # Safety
/// `changes` came from [`radix_deletion_changes_new`] and is not used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_deletion_changes_free(changes: *mut OwnChanges) {
    if !changes.is_null() {
        // SAFETY: it came from `Box::into_raw` and is freed once.
        drop(unsafe { Box::from_raw(changes) });
    }
}

/// Whether nothing in the item changed after the given time, apart from what
/// the batch did: 0, or [`CONTENTS_CHANGED`].
///
/// # Safety
/// `item` and `changes` are live, and `is_cancelled` accepts `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_deletion_check(
    item: *const ConfirmedItem,
    changes: *const OwnChanges,
    seconds: i64,
    nanoseconds: i64,
    context: *mut c_void,
    is_cancelled: CancelledCallback,
) -> i32 {
    // SAFETY: live, as the caller promises.
    let (item, changes) = unsafe { (&*item, &*changes) };
    let limit = StatusTime { seconds, nanoseconds };
    guarded(|| {
        if item.is_unchanged(limit, changes, &mut check(is_cancelled, context))? {
            Ok(())
        } else {
            Err(DeletionError::ContentsChanged)
        }
    })
}

/// Deletes the item for good. If it fails, `removed_contents` tells whether
/// some of it is gone.
///
/// # Safety
/// `item` is live, `changes` is live and used by no other call, `is_cancelled`
/// accepts `context`, and `removed_contents` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_deletion_delete(
    item: *const ConfirmedItem,
    changes: *mut OwnChanges,
    seconds: i64,
    nanoseconds: i64,
    context: *mut c_void,
    is_cancelled: CancelledCallback,
    removed_contents: *mut bool,
) -> i32 {
    // SAFETY: live and not shared, as the caller promises.
    let (item, changes) = unsafe { (&*item, &mut *changes) };
    // Unless told otherwise, as after a panic, assume that something is gone.
    // SAFETY: writable, as the caller promises.
    unsafe { removed_contents.write(true) };
    let limit = StatusTime { seconds, nanoseconds };
    guarded(|| {
        let result = item.delete(limit, changes, &mut check(is_cancelled, context));
        let has_removed_contents = !matches!(
            result,
            Err(IncompleteDeletion {
                removed_contents: false,
                ..
            })
        );
        // SAFETY: as above.
        unsafe { removed_contents.write(has_removed_contents) };
        result.map_err(|incomplete| incomplete.error)
    })
}
