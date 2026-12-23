//! POSIX backend: `openat`, `readdir` and `fstatat`.
//!
//! This backend runs on Linux (development, CI and the parity harness's
//! fixture trees) and on macOS as a reference. It does not read resource
//! forks, clone IDs, Finder flags or birth times, so the macOS backend
//! replaces it in the shipped app.

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr::NonNull;

use radix_core::record::{FileIdentity, Timestamp};

use crate::{Batch, ChildName, DirEntry, Directory, EntryHints, EntryMetadata, FileSystem, VolumeCapacity};

/// Entries per batch (one `readdir` pass reads until this many or the end).
const BATCH_SIZE: usize = 512;

/// The POSIX file system.
#[derive(Clone, Copy, Debug, Default)]
pub struct PosixFileSystem;

/// An open directory and its lazily created `DIR` stream.
#[derive(Debug)]
pub struct PosixDirectory {
    fd: OwnedFd,
    stream: Option<DirStream>,
    device: u64,
    finished: bool,
}

/// An owned `DIR*`, closed on drop.
#[derive(Debug)]
pub(crate) struct DirStream(pub(crate) NonNull<libc::DIR>);

// SAFETY: the stream is owned by exactly one `PosixDirectory` and only used
// through `&mut self`, so it is never accessed from two threads at once.
unsafe impl Send for DirStream {}

// SAFETY: as above, the stream is only dereferenced through `&mut self`; no
// `&self` method of `PosixDirectory` or `MacDirectory` touches it, so shared
// references (sibling opens under a read lock) never reach the `DIR*`.
unsafe impl Sync for DirStream {}

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: the pointer came from `fdopendir` and is closed exactly once.
        unsafe {
            libc::closedir(self.0.as_ptr());
        }
    }
}

pub(crate) fn c_string(value: &str) -> io::Result<CString> {
    CString::new(value).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

pub(crate) fn stat_at(dir_fd: libc::c_int, name: &CStr) -> io::Result<libc::stat> {
    let mut status = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `name` is NUL-terminated and `status` is a valid out pointer.
    let result = unsafe {
        libc::fstatat(
            dir_fd,
            name.as_ptr(),
            status.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstatat` succeeded and filled the struct.
    Ok(unsafe { status.assume_init() })
}

pub(crate) fn stat_fd(fd: libc::c_int) -> io::Result<libc::stat> {
    let mut status = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is open and `status` is a valid out pointer.
    let result = unsafe { libc::fstat(fd, status.as_mut_ptr()) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded and filled the struct.
    Ok(unsafe { status.assume_init() })
}

#[allow(clippy::unnecessary_cast)]
fn identity_of(status: &libc::stat) -> FileIdentity {
    FileIdentity::file_system(status.st_dev as u64, status.st_ino as u64)
}

#[allow(clippy::unnecessary_cast)]
pub(crate) fn is_directory(status: &libc::stat) -> bool {
    status.st_mode & libc::S_IFMT == libc::S_IFDIR
}

#[allow(clippy::unnecessary_cast)]
pub(crate) fn is_symlink(status: &libc::stat) -> bool {
    status.st_mode & libc::S_IFMT == libc::S_IFLNK
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn file_flags(status: &libc::stat) -> u32 {
    status.st_flags
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
const fn file_flags(_status: &libc::stat) -> u32 {
    0
}

const UF_HIDDEN: u32 = 0x8000;
const SF_DATALESS: u32 = 0x4000_0000;

/// Builds metadata from `lstat` fields. `parent_device` marks mount points.
#[allow(clippy::unnecessary_cast)]
fn metadata_from_stat(
    status: &libc::stat,
    name: Option<&str>,
    parent_device: Option<u64>,
    is_readable: bool,
) -> EntryMetadata {
    let directory = is_directory(status);
    let symlink = is_symlink(status);
    let flags = file_flags(status);
    let (logical_size, allocated_size) = if directory {
        (0, 0)
    } else {
        let blocks = (status.st_blocks as i64).max(0);
        (
            (status.st_size as i64).max(0),
            blocks.checked_mul(512).unwrap_or(i64::MAX),
        )
    };
    EntryMetadata {
        is_directory: directory,
        is_symbolic_link: symlink,
        is_dataless: flags & SF_DATALESS != 0,
        is_hidden: flags & UF_HIDDEN != 0 || name.is_some_and(|name| name.starts_with('.')),
        logical_size,
        allocated_size,
        data_allocated_size: allocated_size,
        last_modified: Some(Timestamp::from_timespec(
            status.st_mtime as i64,
            status.st_mtime_nsec as i64,
        )),
        is_readable,
        file_identity: Some(identity_of(status)),
        is_mount_point: directory && parent_device.is_some_and(|device| device != status.st_dev as u64),
        // Folders have no other links; macOS listings don't count theirs, either.
        link_count: if directory {
            1
        } else {
            (status.st_nlink as u64).max(1)
        },
        clone_identity: None,
        may_share_data_blocks: false,
        finder_package_flag: None,
    }
}

pub(crate) fn readable_at(dir_fd: libc::c_int, name: &CStr, symlink: bool) -> bool {
    if symlink {
        return true;
    }
    // SAFETY: `name` is NUL-terminated; `faccessat` only reads it.
    unsafe { libc::faccessat(dir_fd, name.as_ptr(), libc::R_OK, libc::AT_EACCESS) == 0 }
}

pub(crate) fn open_directory_at(dir_fd: libc::c_int, name: &CStr) -> io::Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
    // SAFETY: `name` is NUL-terminated; the returned descriptor is owned below.
    let fd = unsafe { libc::openat(dir_fd, name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

impl PosixDirectory {
    fn new(fd: OwnedFd) -> io::Result<Self> {
        #[allow(clippy::unnecessary_cast)]
        let device = stat_fd(fd.as_raw_fd())?.st_dev as u64;
        Ok(Self {
            fd,
            stream: None,
            device,
            finished: false,
        })
    }

    fn stream(&mut self) -> io::Result<&mut DirStream> {
        let stream = match self.stream.take() {
            Some(stream) => stream,
            None => DirStream::open(self.fd.as_raw_fd())?,
        };
        Ok(self.stream.insert(stream))
    }
}

impl DirStream {
    /// Opens a stream over a duplicate of `fd`, positioned at the first
    /// entry. `fdopendir` takes ownership of its descriptor, so the caller
    /// keeps `fd` for descriptor-relative calls.
    pub(crate) fn open(fd: libc::c_int) -> io::Result<Self> {
        // SAFETY: `fd` is an open descriptor; `fcntl` only duplicates it.
        let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if duplicate < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `duplicate` is a fresh directory descriptor; on success the
        // stream owns it, on failure we close it.
        let pointer = unsafe { libc::fdopendir(duplicate) };
        let Some(pointer) = NonNull::new(pointer) else {
            let error = io::Error::last_os_error();
            // SAFETY: `fdopendir` failed, so `duplicate` is still ours.
            unsafe {
                libc::close(duplicate);
            }
            return Err(error);
        };
        // The duplicate shares the file offset, which an earlier reader of
        // `fd` (such as `getattrlistbulk`) may have advanced.
        // SAFETY: `pointer` is the live stream just opened.
        unsafe { libc::rewinddir(pointer.as_ptr()) };
        Ok(Self(pointer))
    }

    /// Reads the next entry other than `.` and `..`: its name and whether
    /// `d_type` says it is a directory. `Ok(None)` at the end.
    pub(crate) fn next_entry(&mut self) -> io::Result<Option<(std::ffi::CString, Option<bool>)>> {
        loop {
            // `readdir` reports errors only through `errno`.
            set_errno(0);
            // SAFETY: `self.0` is a live `DIR*` owned by this stream.
            let entry = unsafe { libc::readdir(self.0.as_ptr()) };
            if entry.is_null() {
                let code = io::Error::last_os_error().raw_os_error().unwrap_or(0);
                return if code == 0 {
                    Ok(None)
                } else {
                    Err(io::Error::from_raw_os_error(code))
                };
            }
            // SAFETY: `entry` points to a valid `dirent` until the next
            // `readdir`; `d_name` is NUL-terminated. The name is copied out.
            let (name, kind) = unsafe {
                (
                    CStr::from_ptr((*entry).d_name.as_ptr()).to_owned(),
                    (*entry).d_type,
                )
            };
            if name.as_bytes() == b"." || name.as_bytes() == b".." {
                continue;
            }
            let is_directory = match kind {
                libc::DT_UNKNOWN => None,
                libc::DT_DIR => Some(true),
                _ => Some(false),
            };
            return Ok(Some((name, is_directory)));
        }
    }
}

/// One readdir entry with `fstatat` metadata.
fn entry_at(
    dir_fd: libc::c_int,
    raw_name: &CStr,
    name: ChildName,
    is_directory_hint: Option<bool>,
    device: u64,
) -> DirEntry {
    match stat_at(dir_fd, raw_name) {
        Ok(status) => {
            let readable = readable_at(dir_fd, raw_name, is_symlink(&status));
            let metadata = metadata_from_stat(&status, Some(name.as_str()), Some(device), readable);
            DirEntry {
                name,
                hints: EntryHints::from_metadata(&metadata),
                metadata: Ok(metadata),
            }
        }
        Err(error) => DirEntry {
            hints: EntryHints {
                is_directory: is_directory_hint,
                is_hidden: name.is_dot_file(),
                is_dataless: false,
            },
            name,
            metadata: Err(error.raw_os_error().unwrap_or(libc::EIO)),
        },
    }
}

impl Directory for PosixDirectory {
    fn identity(&self) -> io::Result<FileIdentity> {
        stat_fd(self.fd.as_raw_fd()).map(|status| identity_of(&status))
    }

    fn device(&self) -> io::Result<u64> {
        Ok(self.device)
    }

    fn open_child(&self, name: &ChildName, expected_identity: Option<&FileIdentity>) -> io::Result<Self> {
        let fd = open_directory_at(self.fd.as_raw_fd(), &c_string(name.as_str())?)?;
        let directory = Self::new(fd)?;
        if let Some(expected) = expected_identity
            && expected.is_file_system_identity()
            && directory.identity()? != *expected
        {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        Ok(directory)
    }

    fn read_batch(&mut self) -> io::Result<Option<Batch>> {
        if self.finished {
            return Ok(None);
        }
        let dir_fd = self.fd.as_raw_fd();
        let device = self.device;
        let mut batch = Batch::default();
        while batch.enumerated_item_count < BATCH_SIZE {
            let (raw_name, is_directory_hint) = match self.stream()?.next_entry() {
                Ok(Some(entry)) => entry,
                Ok(None) => {
                    self.finished = true;
                    break;
                }
                Err(error) => {
                    self.finished = true;
                    return Err(error);
                }
            };
            batch.enumerated_item_count += 1;
            let Some(name) = ChildName::from_bytes(raw_name.as_bytes()) else {
                batch.invalid_name_count += 1;
                continue;
            };
            batch
                .entries
                .push(entry_at(dir_fd, &raw_name, name, is_directory_hint, device));
        }
        if batch.enumerated_item_count == 0 && self.finished {
            return Ok(None);
        }
        Ok(Some(batch))
    }

    fn child_metadata(&self, name: &ChildName) -> io::Result<EntryMetadata> {
        let raw_name = c_string(name.as_str())?;
        let status = stat_at(self.fd.as_raw_fd(), &raw_name)?;
        let readable = readable_at(self.fd.as_raw_fd(), &raw_name, is_symlink(&status));
        Ok(metadata_from_stat(
            &status,
            Some(name.as_str()),
            Some(self.device),
            readable,
        ))
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn set_errno(value: libc::c_int) {
    // SAFETY: `__errno_location` returns this thread's errno slot.
    unsafe {
        *libc::__errno_location() = value;
    }
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
pub(crate) fn set_errno(value: libc::c_int) {
    // SAFETY: `__error` returns this thread's errno slot.
    unsafe {
        *libc::__error() = value;
    }
}

impl FileSystem for PosixFileSystem {
    type Dir = PosixDirectory;

    fn open_directory(&self, path: &str) -> io::Result<PosixDirectory> {
        let fd = open_directory_at(libc::AT_FDCWD, &c_string(path)?)?;
        PosixDirectory::new(fd)
    }

    fn metadata(&self, path: &str) -> io::Result<EntryMetadata> {
        let raw = c_string(path)?;
        let status = stat_at(libc::AT_FDCWD, &raw)?;
        let readable = readable_at(libc::AT_FDCWD, &raw, is_symlink(&status));
        let name = path.rsplit('/').next().filter(|name| !name.is_empty());
        Ok(metadata_from_stat(&status, name, None, readable))
    }

    #[allow(clippy::unnecessary_cast)]
    fn volume_capacity(&self, path: &str) -> io::Result<VolumeCapacity> {
        let raw = c_string(path)?;
        let mut status = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: `raw` is NUL-terminated and `status` is a valid out pointer.
        if unsafe { libc::statvfs(raw.as_ptr(), status.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `statvfs` succeeded and filled the struct.
        let status = unsafe { status.assume_init() };
        let fragment = (status.f_frsize as u64).max(1);
        let bytes = |blocks: u64| i64::try_from(blocks.saturating_mul(fragment)).unwrap_or(i64::MAX);
        Ok(VolumeCapacity {
            total: bytes(status.f_blocks as u64),
            available: bytes(status.f_bavail as u64),
            available_for_important_usage: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("radix-fs-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read_all(dir: &mut PosixDirectory) -> Vec<DirEntry> {
        let mut entries = Vec::new();
        while let Some(batch) = dir.read_batch().unwrap() {
            entries.extend(batch.entries);
        }
        entries.sort_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
        entries
    }

    #[test]
    fn reads_entries_with_metadata_and_does_not_follow_symlinks() {
        let root = scratch("read");
        fs::write(root.join("file.txt"), vec![7u8; 5000]).unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join(".hidden"), b"x").unwrap();
        symlink(root.join("sub"), root.join("link")).unwrap();

        let fs_ = PosixFileSystem;
        let mut dir = fs_.open_directory(root.to_str().unwrap()).unwrap();
        let entries = read_all(&mut dir);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, [".hidden", "file.txt", "link", "sub"]);
        let file = entries[1].metadata.as_ref().unwrap();
        assert_eq!(file.logical_size, 5000);
        assert!(file.allocated_size >= 4096 || file.allocated_size == 0);
        assert!(!file.is_directory && file.is_readable && file.file_identity.is_some());
        assert!(entries[0].metadata.as_ref().unwrap().is_hidden);
        let link = entries[2].metadata.as_ref().unwrap();
        assert!(link.is_symbolic_link && !link.is_directory);
        assert!(entries[3].metadata.as_ref().unwrap().is_directory);

        let link_name = ChildName::from_bytes(b"link").unwrap();
        // Linux reports ENOTDIR for O_DIRECTORY|O_NOFOLLOW on a symlink; macOS reports ELOOP.
        let refused = dir.open_child(&link_name, None).unwrap_err().raw_os_error();
        assert!(
            matches!(refused, Some(libc::ELOOP | libc::ENOTDIR)),
            "{refused:?}"
        );
        let sub_name = ChildName::from_bytes(b"sub").unwrap();
        let sub = dir.open_child(&sub_name, None).unwrap();
        let expected = entries[3]
            .metadata
            .as_ref()
            .unwrap()
            .file_identity
            .clone()
            .unwrap();
        assert_eq!(sub.identity().unwrap(), expected);
        let wrong = FileIdentity::file_system(0, 1);
        assert_eq!(
            dir.open_child(&sub_name, Some(&wrong))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ESTALE)
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn hard_links_share_identity_and_count() {
        let root = scratch("links");
        fs::write(root.join("a"), b"data").unwrap();
        fs::hard_link(root.join("a"), root.join("b")).unwrap();
        let mut dir = PosixFileSystem.open_directory(root.to_str().unwrap()).unwrap();
        let entries = read_all(&mut dir);
        let (a, b) = (
            entries[0].metadata.as_ref().unwrap(),
            entries[1].metadata.as_ref().unwrap(),
        );
        assert_eq!(a.file_identity, b.file_identity);
        assert_eq!((a.link_count, b.link_count), (2, 2));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn names_are_validated() {
        assert!(ChildName::from_bytes(b"ok").is_some());
        assert!(ChildName::from_bytes(b"..").is_none());
        assert!(ChildName::from_bytes(b"a/b").is_none());
        assert!(ChildName::from_bytes(&[0xff, 0xfe]).is_none());
        assert!(ChildName::from_bytes(b"").is_none());
    }

    #[test]
    fn volume_capacity_is_reported() {
        let capacity = PosixFileSystem.volume_capacity("/").unwrap();
        assert!(capacity.total > 0 && capacity.available >= 0);
    }
}
