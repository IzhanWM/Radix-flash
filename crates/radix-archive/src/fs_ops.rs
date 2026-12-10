//! Package installation: the `FileManager.replaceItem` and `moveItem`
//! semantics the exporter relies on, using atomic renames where the system
//! offers them.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

#[derive(Clone, Copy)]
enum RenameMode {
    /// Fail with `EEXIST` when the destination exists.
    NoReplace,
    /// Atomically swap two existing items.
    Exchange,
}

/// `renamex_np` / `renameat2` with the given mode; `None` when the system or
/// file system does not support it.
#[cfg(target_os = "macos")]
fn native_rename(from: &Path, to: &Path, mode: RenameMode) -> Option<io::Result<()>> {
    let (from, to) = match (c_path(from), c_path(to)) {
        (Ok(from), Ok(to)) => (from, to),
        (Err(error), _) | (_, Err(error)) => return Some(Err(error)),
    };
    let flags = match mode {
        RenameMode::NoReplace => libc::RENAME_EXCL,
        RenameMode::Exchange => libc::RENAME_SWAP,
    };
    // SAFETY: both arguments are valid NUL-terminated paths that live until
    // the call returns.
    let status = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), flags) };
    if status == 0 {
        return Some(Ok(()));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENOTSUP | libc::EINVAL) => None,
        _ => Some(Err(error)),
    }
}

#[cfg(target_os = "linux")]
fn native_rename(from: &Path, to: &Path, mode: RenameMode) -> Option<io::Result<()>> {
    let (from, to) = match (c_path(from), c_path(to)) {
        (Ok(from), Ok(to)) => (from, to),
        (Err(error), _) | (_, Err(error)) => return Some(Err(error)),
    };
    let flags = match mode {
        RenameMode::NoReplace => libc::RENAME_NOREPLACE,
        RenameMode::Exchange => libc::RENAME_EXCHANGE,
    };
    // SAFETY: both arguments are valid NUL-terminated paths that live until
    // the call returns; `AT_FDCWD` resolves them like `rename(2)`.
    let status =
        unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), flags) };
    if status == 0 {
        return Some(Ok(()));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENOSYS | libc::EINVAL | libc::ENOTSUP) => None,
        _ => Some(Err(error)),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn native_rename(_from: &Path, _to: &Path, _mode: RenameMode) -> Option<io::Result<()>> {
    let _ = c_path;
    None
}

/// `FileManager.moveItem(at:to:)`: fails when `to` exists.
pub(crate) fn move_item(from: &Path, to: &Path) -> io::Result<()> {
    if let Some(result) = native_rename(from, to, RenameMode::NoReplace) {
        return result;
    }
    if to.symlink_metadata().is_ok() {
        return Err(io::Error::from_raw_os_error(libc::EEXIST));
    }
    std::fs::rename(from, to)
}

/// Whether a move failed because the destination is occupied.
pub(crate) fn is_occupied(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::AlreadyExists || error.raw_os_error() == Some(libc::ENOTEMPTY)
}

/// `FileManager.replaceItem(at: destination, withItemAt: replacement)`:
/// `replacement` takes the place of `destination`, whose old contents are
/// removed.
pub(crate) fn replace_item(destination: &Path, replacement: &Path) -> io::Result<()> {
    match native_rename(replacement, destination, RenameMode::Exchange) {
        Some(Ok(())) => {
            // `replacement` now holds the old item.
            remove_item(replacement)
        }
        Some(Err(error)) => Err(error),
        None => {
            let backup = replacement.with_extension("old");
            std::fs::rename(destination, &backup)?;
            if let Err(error) = std::fs::rename(replacement, destination) {
                let _ = std::fs::rename(&backup, destination);
                return Err(error);
            }
            remove_item(&backup)
        }
    }
}

/// Removes a file or a directory tree.
pub(crate) fn remove_item(path: &Path) -> io::Result<()> {
    let metadata = path.symlink_metadata()?;
    if metadata.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}
