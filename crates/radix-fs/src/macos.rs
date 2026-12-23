//! macOS backend: `getattrlistbulk(2)`, ported from
//! `BulkDirectoryEnumerator.swift`, with a `readdir` fallback standing in for
//! Swift's Foundation path.
//!
//! One `getattrlistbulk` call fills a 64 KiB buffer with entries and the
//! metadata the scan needs ([`crate::attr`] parses it). When the file system
//! cannot serve the request (`EINVAL`, `ENOTSUP`, `ENOSYS`), or a batch lacks
//! required attributes or holds an unrepresentable name, the directory
//! switches to `readdir` plus per-entry `fstatat` and `getattrlistat` (see
//! [`Directory::read_batch`] for how a switch mid-listing is reported).
//!
//! Left to the scanner layer, because they need Foundation or path policy:
//! - package classification (`isPackage`; entries carry the Finder bundle
//!   bit for `PackageClassifier`);
//! - `NSURLFileResourceIdentifierKey` evidence on identities, which the
//!   Foundation path attaches (`preservingResourceIdentity`);
//! - the startup-volume firmlink identity swap
//!   (`TrashSafetyPolicy.isStartupVolumeFirmlinkRoot`): it is path-based, so
//!   the scanner should replace such entries' identity with
//!   [`Directory::child_metadata`], which crosses the firmlink;
//! - `volumeAvailableCapacityForImportantUsage`.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};

use radix_core::record::{FileIdentity, Timestamp};

use crate::attr::{self, CloneProbe, FileSizes, sys};
use crate::posix::{
    DirStream, c_string, is_directory, is_symlink, open_directory_at, readable_at, stat_at, stat_fd,
};
use crate::{Batch, ChildName, DirEntry, Directory, EntryHints, EntryMetadata, FileSystem, VolumeCapacity};

/// Entries per fallback batch.
const FALLBACK_BATCH_SIZE: usize = 512;

/// Swift `unsupportedErrors`.
const UNSUPPORTED_ERRORS: [i32; 3] = [libc::EINVAL, libc::ENOTSUP, libc::ENOSYS];

/// The macOS file system.
#[derive(Clone, Copy, Debug, Default)]
pub struct MacFileSystem;

/// An open directory, read through `getattrlistbulk` until that fails over
/// to `readdir`.
#[derive(Debug)]
pub struct MacDirectory {
    fd: OwnedFd,
    device: u64,
    state: State,
    /// Allocated on the first bulk read and released when bulk reading ends.
    bulk_buffer: Option<Box<[u8]>>,
    bulk_batch_count: usize,
    forced_failure: Option<ForcedFailure>,
}

#[derive(Debug)]
enum State {
    Bulk,
    Fallback(Option<DirStream>),
    Finished,
}

/// Swift `BulkDirectoryEnumerator.ForcedFailure`.
#[derive(Clone, Copy, Debug)]
struct ForcedFailure {
    batch_count: usize,
    error_code: i32,
}

/// The error that sends a directory to the fallback (Swift
/// `StreamError.unavailable`).
fn unavailable() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "getattrlistbulk cannot describe this directory",
    )
}

fn bulk_error(code: i32) -> io::Error {
    if UNSUPPORTED_ERRORS.contains(&code) {
        unavailable()
    } else {
        io::Error::from_raw_os_error(code)
    }
}

/// `FileIdentity(fileSystemStatus:)`: device and inode with birth time.
fn identity_of(status: &libc::stat) -> FileIdentity {
    FileIdentity::FileSystem {
        device: attr::widen_device(status.st_dev),
        inode: status.st_ino,
        resource_evidence: None,
        birth_time: attr::birth_time(status.st_birthtime, status.st_birthtime_nsec),
    }
}

/// `getattrlistat(2)` into `buffer`.
fn getattrlist_at(
    dir_fd: libc::c_int,
    name: &CStr,
    common: sys::AttrGroup,
    file: sys::AttrGroup,
    fork: sys::AttrGroup,
    options: u32,
    buffer: &mut [u8],
) -> io::Result<()> {
    let mut list = libc::attrlist {
        bitmapcount: sys::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: common,
        volattr: 0,
        dirattr: 0,
        fileattr: file,
        forkattr: fork,
    };
    // SAFETY: `name` is NUL-terminated, `list` is a valid `attrlist`, and the
    // kernel writes at most `buffer.len()` bytes into `buffer`.
    let result = unsafe {
        libc::getattrlistat(
            dir_fd,
            name.as_ptr(),
            (&raw mut list).cast(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            libc::c_ulong::from(options),
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Swift `ScanMetadataLoader.defaultCloneProbe`, descriptor-relative.
fn clone_probe(dir_fd: libc::c_int, name: &CStr) -> CloneProbe {
    let mut buffer = [0u8; attr::CLONE_PROBE_BUFFER_SIZE];
    match getattrlist_at(
        dir_fd,
        name,
        attr::CLONE_PROBE_COMMON_ATTRIBUTES,
        0,
        attr::CLONE_PROBE_EXTENDED_ATTRIBUTES,
        attr::CLONE_PROBE_OPTIONS,
        &mut buffer,
    ) {
        Ok(()) => attr::parse_clone_probe(&buffer),
        Err(error) => CloneProbe::failed(matches!(
            error.raw_os_error(),
            Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EINVAL)
        )),
    }
}

/// Both-fork and data-fork sizes, as Foundation's file-size keys report them.
fn file_sizes(dir_fd: libc::c_int, name: &CStr) -> Option<FileSizes> {
    let mut buffer = [0u8; attr::FILE_SIZE_BUFFER_SIZE];
    getattrlist_at(
        dir_fd,
        name,
        sys::ATTR_CMN_RETURNED_ATTRS,
        attr::FILE_SIZE_ATTRIBUTES,
        0,
        sys::FSOPT_NOFOLLOW,
        &mut buffer,
    )
    .ok()?;
    attr::parse_file_sizes(&buffer)
}

/// Metadata of one entry without following symlinks, matching what
/// `ScanMetadataLoader.metadata(for:)` reports as far as it does not need
/// Foundation: `lstat` fields, Foundation's size precedence (both forks from
/// `getattrlist`, directories from `st_blocks`), the clone probe for regular
/// files, and `faccessat` readability. `parent_device` marks mount points.
fn stat_metadata(
    dir_fd: libc::c_int,
    raw_name: &CStr,
    name: Option<&str>,
    parent_device: Option<u64>,
) -> io::Result<EntryMetadata> {
    let status = stat_at(dir_fd, raw_name)?;
    let directory = is_directory(&status);
    let symlink = is_symlink(&status);
    let flags = status.st_flags;
    let lstat_allocated = status.st_blocks.max(0).checked_mul(512).unwrap_or(i64::MAX);
    let sizes = if directory {
        None
    } else {
        // Foundation always has a size for non-directories; use `lstat`'s
        // when the file system vends none through `getattrlist`.
        Some(file_sizes(dir_fd, raw_name).unwrap_or(FileSizes {
            total_size: Some(status.st_size.max(0)),
            ..FileSizes::default()
        }))
    };
    let (logical_size, allocated_size, data_allocated_size) = attr::foundation_sizes(sizes, lstat_allocated);
    let clone = if directory || symlink {
        CloneProbe::default()
    } else {
        clone_probe(dir_fd, raw_name)
    };
    let device = attr::widen_device(status.st_dev);
    Ok(EntryMetadata {
        is_directory: directory,
        is_symbolic_link: symlink,
        is_dataless: attr::is_dataless(flags),
        is_hidden: flags & sys::UF_HIDDEN != 0 || name.is_some_and(|name| name.starts_with('.')),
        logical_size: logical_size.max(0),
        allocated_size: allocated_size.max(0),
        data_allocated_size,
        last_modified: Some(Timestamp::from_timespec(status.st_mtime, status.st_mtime_nsec)),
        is_readable: readable_at(dir_fd, raw_name, symlink),
        file_identity: Some(identity_of(&status)),
        is_mount_point: directory && parent_device.is_some_and(|parent| parent != device),
        link_count: u64::from(status.st_nlink).max(1),
        clone_identity: clone.identity,
        may_share_data_blocks: clone.may_share_data_blocks,
        finder_package_flag: None,
    })
}

impl MacDirectory {
    fn new(fd: OwnedFd) -> io::Result<Self> {
        let device = attr::widen_device(stat_fd(fd.as_raw_fd())?.st_dev);
        Ok(Self {
            fd,
            device,
            state: State::Bulk,
            bulk_buffer: None,
            bulk_batch_count: 0,
            forced_failure: None,
        })
    }

    /// Test hook (Swift `BulkDirectoryEnumerator.ForcedFailure`): once
    /// `after_batches` bulk batches have been returned, the next
    /// `getattrlistbulk` call fails with `error_code`. An unsupported code
    /// (`ENOTSUP`) exercises the fallback.
    pub fn force_bulk_failure(&mut self, after_batches: usize, error_code: i32) {
        self.forced_failure = Some(ForcedFailure {
            batch_count: after_batches,
            error_code,
        });
    }

    /// Swift `Cursor.nextBatch`, minus filtering (the scanner's job).
    fn read_bulk_batch(&mut self) -> io::Result<Option<Batch>> {
        if let Some(forced) = self.forced_failure
            && forced.batch_count == self.bulk_batch_count
        {
            return Err(bulk_error(forced.error_code));
        }
        let dir_fd = self.fd.as_raw_fd();
        let buffer = self
            .bulk_buffer
            .get_or_insert_with(|| vec![0; attr::BULK_BUFFER_SIZE].into_boxed_slice());
        let mut list = libc::attrlist {
            bitmapcount: sys::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: attr::REQUESTED_COMMON_ATTRIBUTES,
            volattr: 0,
            dirattr: attr::REQUESTED_DIRECTORY_ATTRIBUTES,
            fileattr: attr::REQUIRED_FILE_ATTRIBUTES,
            forkattr: attr::REQUESTED_EXTENDED_COMMON_ATTRIBUTES,
        };
        // SAFETY: `dir_fd` is this directory's open descriptor, `list` is a
        // valid `attrlist`, and the kernel writes at most `buffer.len()`
        // bytes into `buffer`.
        let count = unsafe {
            libc::getattrlistbulk(
                dir_fd,
                (&raw mut list).cast(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                attr::BULK_OPTIONS,
            )
        };
        if count < 0 {
            let code = io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO);
            return Err(bulk_error(code));
        }
        let count = usize::try_from(count).unwrap_or(0);
        if count == 0 {
            return Ok(None);
        }
        let mut batch = attr::parse_bulk_batch(buffer, count).ok_or_else(unavailable)?;
        self.resolve_mount_points(&mut batch);
        self.bulk_batch_count += 1;
        Ok(Some(batch))
    }

    /// A mount point's entry describes the covered directory; opening the
    /// name reaches the mounted root, so identify that object (Swift
    /// `materializedEntry`'s `opensAnotherObject`; `nil` when `lstat` fails).
    fn resolve_mount_points(&self, batch: &mut Batch) {
        for entry in &mut batch.entries {
            let Ok(metadata) = &mut entry.metadata else {
                continue;
            };
            if !metadata.is_mount_point {
                continue;
            }
            metadata.file_identity = c_string(entry.name.as_str())
                .and_then(|raw| stat_at(self.fd.as_raw_fd(), &raw))
                .ok()
                .map(|status| identity_of(&status));
        }
    }

    /// `readdir` plus per-entry metadata, from the start of the directory.
    fn read_fallback_batch(&mut self) -> io::Result<Option<Batch>> {
        let dir_fd = self.fd.as_raw_fd();
        let device = self.device;
        let stream = match &mut self.state {
            State::Fallback(Some(stream)) => stream,
            State::Fallback(slot @ None) => slot.insert(DirStream::open(dir_fd)?),
            State::Bulk | State::Finished => return Ok(None),
        };
        let mut batch = Batch::default();
        let mut finished = false;
        while batch.enumerated_item_count < FALLBACK_BATCH_SIZE {
            let Some((raw_name, is_directory_hint)) = stream.next_entry()? else {
                finished = true;
                break;
            };
            batch.enumerated_item_count += 1;
            let Some(name) = ChildName::from_bytes(raw_name.as_bytes()) else {
                batch.invalid_name_count += 1;
                continue;
            };
            let entry = match stat_metadata(dir_fd, &raw_name, Some(name.as_str()), Some(device)) {
                Ok(metadata) => DirEntry {
                    hints: EntryHints::from_metadata(&metadata),
                    metadata: Ok(metadata),
                    name,
                },
                Err(error) => DirEntry {
                    hints: EntryHints {
                        is_directory: is_directory_hint,
                        is_hidden: name.is_dot_file(),
                        is_dataless: false,
                    },
                    metadata: Err(error.raw_os_error().unwrap_or(libc::EIO)),
                    name,
                },
            };
            batch.entries.push(entry);
        }
        if finished {
            self.state = State::Finished;
            if batch.enumerated_item_count == 0 {
                return Ok(None);
            }
        }
        Ok(Some(batch))
    }
}

impl Directory for MacDirectory {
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
        loop {
            match self.state {
                State::Finished => return Ok(None),
                State::Fallback(_) => {
                    return self
                        .read_fallback_batch()
                        .inspect_err(|_| self.state = State::Finished);
                }
                State::Bulk => match self.read_bulk_batch() {
                    Ok(Some(batch)) => return Ok(Some(batch)),
                    Ok(None) => {
                        self.bulk_buffer = None;
                        self.state = State::Finished;
                        return Ok(None);
                    }
                    Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                        self.bulk_buffer = None;
                        self.state = State::Fallback(None);
                        // Batches already returned must be discarded by the
                        // caller; say so. Otherwise switch silently.
                        if self.bulk_batch_count > 0 {
                            return Err(error);
                        }
                    }
                    Err(error) => {
                        self.bulk_buffer = None;
                        self.state = State::Finished;
                        return Err(error);
                    }
                },
            }
        }
    }

    fn child_metadata(&self, name: &ChildName) -> io::Result<EntryMetadata> {
        let raw = c_string(name.as_str())?;
        stat_metadata(self.fd.as_raw_fd(), &raw, Some(name.as_str()), Some(self.device))
    }
}

impl FileSystem for MacFileSystem {
    type Dir = MacDirectory;

    fn open_directory(&self, path: &str) -> io::Result<MacDirectory> {
        let fd = open_directory_at(libc::AT_FDCWD, &c_string(path)?)?;
        MacDirectory::new(fd)
    }

    fn metadata(&self, path: &str) -> io::Result<EntryMetadata> {
        let raw = c_string(path)?;
        let name = path.rsplit('/').next().filter(|name| !name.is_empty());
        stat_metadata(libc::AT_FDCWD, &raw, name, None)
    }

    /// `statfs` totals, as Foundation's `volumeTotalCapacity` and
    /// `volumeAvailableCapacity`. The important-usage figure includes
    /// purgeable space only Foundation can compute, so it is `None` and the
    /// app layer fills it in.
    fn volume_capacity(&self, path: &str) -> io::Result<VolumeCapacity> {
        let raw = c_string(path)?;
        let mut status = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: `raw` is NUL-terminated and `status` is a valid out pointer.
        if unsafe { libc::statfs(raw.as_ptr(), status.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `statfs` succeeded and filled the struct.
        let status = unsafe { status.assume_init() };
        let block_size = u64::from(status.f_bsize).max(1);
        let bytes = |blocks: u64| i64::try_from(blocks.saturating_mul(block_size)).unwrap_or(i64::MAX);
        Ok(VolumeCapacity {
            total: bytes(status.f_blocks),
            available: bytes(status.f_bavail),
            available_for_important_usage: None,
        })
    }

    /// `volumeSupportsCaseSensitiveNames`.
    fn is_case_sensitive(&self, path: &str) -> Option<bool> {
        let raw = c_string(path).ok()?;
        // SAFETY: `raw` is NUL-terminated.
        match unsafe { libc::pathconf(raw.as_ptr(), libc::_PC_CASE_SENSITIVE) } {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("radix-fs-mac-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read_all(dir: &mut MacDirectory) -> Vec<DirEntry> {
        let mut entries = Vec::new();
        loop {
            match dir.read_batch() {
                Ok(Some(batch)) => entries.extend(batch.entries),
                Ok(None) => break,
                Err(error) if error.kind() == io::ErrorKind::Unsupported => entries.clear(),
                Err(error) => panic!("{error}"),
            }
        }
        entries.sort_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
        entries
    }

    fn populate(root: &std::path::Path) {
        fs::write(root.join("file.txt"), vec![7u8; 5000]).unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join(".hidden"), b"x").unwrap();
        fs::hard_link(root.join("file.txt"), root.join("hard")).unwrap();
        symlink(root.join("sub"), root.join("link")).unwrap();
    }

    #[test]
    fn bulk_and_fallback_agree() {
        let root = scratch("agree");
        populate(&root);
        let path = root.to_str().unwrap();
        let mut bulk = MacFileSystem.open_directory(path).unwrap();
        let bulk_entries = read_all(&mut bulk);
        let mut fallback = MacFileSystem.open_directory(path).unwrap();
        fallback.force_bulk_failure(0, libc::ENOTSUP);
        let fallback_entries = read_all(&mut fallback);

        let names: Vec<&str> = bulk_entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, [".hidden", "file.txt", "hard", "link", "sub"]);
        assert_eq!(bulk_entries.len(), fallback_entries.len());
        for (b, f) in bulk_entries.iter().zip(&fallback_entries) {
            let (b, f) = (b.metadata.as_ref().unwrap(), f.metadata.as_ref().unwrap());
            assert_eq!(b.is_directory, f.is_directory);
            assert_eq!(b.is_symbolic_link, f.is_symbolic_link);
            assert_eq!(b.is_hidden, f.is_hidden);
            assert_eq!(b.file_identity, f.file_identity);
            if !b.is_directory {
                assert_eq!(b.link_count, f.link_count);
                assert_eq!(
                    (b.logical_size, b.allocated_size),
                    (f.logical_size, f.allocated_size)
                );
            }
        }
        let file = bulk_entries[1].metadata.as_ref().unwrap();
        assert_eq!(file.logical_size, 5000);
        assert_eq!(file.link_count, 2);
        assert!(file.file_identity.as_ref().unwrap().birth_time().is_some());
        let sub = bulk_entries[4].metadata.as_ref().unwrap();
        assert_eq!(sub.finder_package_flag, Some(false));
        let child = MacFileSystem
            .open_directory(path)
            .unwrap()
            .child_metadata(&ChildName::from_bytes(b"file.txt").unwrap())
            .unwrap();
        assert_eq!(child.file_identity, file.file_identity);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn mid_listing_failure_restarts_through_the_fallback() {
        let root = scratch("restart");
        // Enough long names to need several 64 KiB batches.
        for index in 0..3000 {
            fs::write(root.join(format!("{index:0>200}")), b"").unwrap();
        }
        let mut dir = MacFileSystem.open_directory(root.to_str().unwrap()).unwrap();
        dir.force_bulk_failure(1, libc::ENOTSUP);
        assert!(dir.read_batch().unwrap().is_some());
        let error = dir.read_batch().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        let mut total = 0;
        while let Some(batch) = dir.read_batch().unwrap() {
            total += batch.entries.len();
        }
        assert_eq!(total, 3000, "the fallback lists from the beginning");

        let mut failing = MacFileSystem.open_directory(root.to_str().unwrap()).unwrap();
        failing.force_bulk_failure(0, libc::EIO);
        assert_eq!(failing.read_batch().unwrap_err().raw_os_error(), Some(libc::EIO));
        assert!(failing.read_batch().unwrap().is_none());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn volume_capacity_is_reported() {
        let capacity = MacFileSystem.volume_capacity("/").unwrap();
        assert!(capacity.total > 0 && capacity.available >= 0);
        assert_eq!(capacity.available_for_important_usage, None);
    }

    #[test]
    fn case_sensitivity_matches_lookups() {
        let dir = scratch("case");
        fs::write(dir.join("name"), "").unwrap();
        let finds_other_case = dir.join("NAME").exists();
        assert_eq!(
            MacFileSystem.is_case_sensitive(dir.to_str().unwrap()),
            Some(!finds_other_case)
        );
        assert_eq!(MacFileSystem.is_case_sensitive("/missing/folder"), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
