//! What a rescan asks the file system about single files (Swift
//! `VolumeFiles`, `UnloggedFileChanges` and the `lstat` calls of
//! `IncrementalRescan`).

use std::fs::Metadata;
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

use radix_core::record::{FileIdentity, FileNodeRecord, Timestamp};
use radix_core::snapshot::ScanTarget;

use super::DATA_VOLUME_PATH;

/// `lstat`.
pub(super) fn status(path: &str) -> io::Result<Metadata> {
    std::fs::symlink_metadata(path)
}

pub(super) fn is_missing(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR))
}

pub(super) fn is_gone(path: &str) -> bool {
    status(path).is_err_and(|error| is_missing(&error))
}

pub(super) fn modification_date(status: &Metadata) -> Timestamp {
    Timestamp::from_timespec(status.mtime(), status.mtime_nsec())
}

/// Whether the item at `path` can be read, as far as a scan would.
pub(super) fn is_readable(path: &str) -> bool {
    let Ok(status) = status(path) else { return false };
    !status.is_dir()
        || std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .is_ok()
}

/// Whether a file's size or date on disk no longer matches its record.
pub(super) fn is_outdated(node: &FileNodeRecord) -> bool {
    let Ok(status) = status(&node.id) else { return true };
    let recorded = node
        .last_modified
        .unwrap_or_else(|| Timestamp::from_timespec(0, 0));
    status.size().cast_signed() != node.logical_size
        || status.blocks().cast_signed().saturating_mul(512) != node.unduplicated_allocated_size
        || (modification_date(&status).since_reference_date - recorded.since_reference_date).abs() > 0.001
}

/// Where a folder really is. `/tmp` leads to `/private/tmp`, for one.
#[cfg(target_os = "macos")]
pub(super) fn physical_path(path: &str) -> Option<String> {
    use std::os::fd::AsRawFd;
    let folder = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(path)
        .ok()?;
    path_from(|buffer| {
        // SAFETY: the descriptor is open and the buffer holds `MAXPATHLEN` bytes.
        unsafe { libc::fcntl(folder.as_raw_fd(), libc::F_GETPATH, buffer) == 0 }
    })
    .ok()
}

/// Where a folder really is.
#[cfg(not(target_os = "macos"))]
pub(super) fn physical_path(path: &str) -> Option<String> {
    std::fs::canonicalize(path)
        .ok()?
        .into_os_string()
        .into_string()
        .ok()
}

/// The path `fill` writes, or the error it left behind.
#[cfg(target_os = "macos")]
fn path_from(fill: impl FnOnce(*mut libc::c_char) -> bool) -> io::Result<String> {
    let mut buffer = [0_u8; libc::PATH_MAX as usize];
    if !fill(buffer.as_mut_ptr().cast()) {
        return Err(io::Error::last_os_error());
    }
    let path = std::ffi::CStr::from_bytes_until_nul(&buffer).map_err(io::Error::other)?;
    Ok(path.to_string_lossy().into_owned())
}

/// Finds files of the scanned volume by their inode number.
pub(super) struct VolumeFiles {
    device: u64,
    #[cfg(target_os = "macos")]
    file_system_id: libc::fsid_t,
}

impl VolumeFiles {
    pub(super) fn new(target: &ScanTarget) -> Option<Self> {
        let path = if target.id == "/" {
            DATA_VOLUME_PATH
        } else {
            &target.id
        };
        let device = std::fs::metadata(path).ok()?.dev();
        #[cfg(target_os = "macos")]
        {
            let path = std::ffi::CString::new(path).ok()?;
            let mut status = std::mem::MaybeUninit::<libc::statfs>::uninit();
            // SAFETY: the path is NUL-terminated and there is room for the result.
            if unsafe { libc::statfs(path.as_ptr(), status.as_mut_ptr()) } != 0 {
                return None;
            }
            // SAFETY: `statfs` succeeded and filled the struct.
            let file_system_id = unsafe { status.assume_init() }.f_fsid;
            Some(Self {
                device,
                file_system_id,
            })
        }
        #[cfg(not(target_os = "macos"))]
        Some(Self { device })
    }

    pub(super) const fn identity(&self, file_id: u64) -> FileIdentity {
        FileIdentity::file_system(self.device, file_id)
    }

    /// One of its paths, or an error when it no longer exists.
    #[cfg(target_os = "macos")]
    pub(super) fn path(&self, file_id: u64) -> io::Result<String> {
        unsafe extern "C" {
            fn fsgetpath(
                buffer: *mut libc::c_char,
                size: libc::size_t,
                file_system_id: *const libc::fsid_t,
                object_id: u64,
            ) -> libc::ssize_t;
        }
        path_from(|buffer| {
            // SAFETY: the buffer holds `PATH_MAX` bytes and the ID is live.
            unsafe {
                fsgetpath(
                    buffer,
                    libc::PATH_MAX as libc::size_t,
                    &raw const self.file_system_id,
                    file_id,
                ) > 0
            }
        })
    }

    /// Only macOS can look a file up by its number.
    #[cfg(not(target_os = "macos"))]
    #[allow(clippy::unused_self)]
    pub(super) fn path(&self, _file_id: u64) -> io::Result<String> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Whether an old file has more paths than the one that can be looked up.
    pub(super) fn may_have_other_paths(&self, file_id: u64, older_than: Timestamp) -> bool {
        let path = match self.path(file_id) {
            Ok(path) => path,
            Err(error) => return !matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESTALE)),
        };
        let Ok(status) = status(&path) else { return true };
        let is_old = status
            .created()
            .ok()
            .and_then(|created| created.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|age| i64::try_from(age.as_secs()).ok())
            .is_none_or(|seconds| Timestamp::from_timespec(seconds, 0) < older_than);
        status.is_file() && status.nlink() > 1 && is_old
    }
}

pub(super) fn link_count(path: &str) -> u64 {
    status(path).map_or(0, |status| status.nlink())
}
