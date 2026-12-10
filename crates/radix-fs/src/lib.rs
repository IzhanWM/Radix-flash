//! File-system access for the scanner.
//!
//! The scanner reads each directory through a descriptor it opened without
//! following symlinks, and resolves children relative to it, so a path
//! swapped for a symlink mid-scan cannot redirect the walk. Entries come in
//! batches with the metadata the scan needs, which on macOS one
//! `getattrlistbulk(2)` call returns (M2 macOS backend) and elsewhere
//! `readdir` plus `fstatat` provide ([`posix`]).

use std::io;

use radix_core::record::{CloneIdentity, FileIdentity, Timestamp};

pub mod posix;

/// A validated child name: non-empty, not `.` or `..`, no `/` or NUL, and
/// valid UTF-8 whose encoding is exactly the file-system bytes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChildName(String);

impl ChildName {
    /// Validates file-system bytes; `None` for names the scanner cannot
    /// represent exactly (Swift `NativeName.validatedDecodedName`).
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&0) || bytes.contains(&b'/')
        {
            return None;
        }
        std::str::from_utf8(bytes).ok().map(|name| Self(name.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the name is a dot file.
    #[must_use]
    pub fn is_dot_file(&self) -> bool {
        self.0.starts_with('.')
    }
}

/// Metadata of one entry, the backend-neutral form of Swift `NodeMetadata`
/// (package classification is the scanner's job).
#[derive(Clone, Debug, PartialEq)]
pub struct EntryMetadata {
    pub is_directory: bool,
    pub is_symbolic_link: bool,
    /// Content not materialized locally (File Provider placeholder).
    pub is_dataless: bool,
    /// Hidden by flag or name.
    pub is_hidden: bool,
    pub logical_size: i64,
    /// All forks, saturating.
    pub allocated_size: i64,
    /// The data fork, clamped to `0..=allocated_size`.
    pub data_allocated_size: i64,
    pub last_modified: Option<Timestamp>,
    pub is_readable: bool,
    pub file_identity: Option<FileIdentity>,
    /// The entry is the root of another mounted file system.
    pub is_mount_point: bool,
    pub link_count: u64,
    pub clone_identity: Option<CloneIdentity>,
    pub may_share_data_blocks: bool,
    /// The Finder "bundle" bit, when the backend can read it.
    pub finder_package_flag: Option<bool>,
}

/// One enumerated child.
#[derive(Clone, Debug)]
pub struct DirEntry {
    pub name: ChildName,
    /// The metadata, or the error that prevented reading it.
    pub metadata: Result<EntryMetadata, i32>,
}

/// One batch from [`Directory::read_batch`].
#[derive(Clone, Debug, Default)]
pub struct Batch {
    pub entries: Vec<DirEntry>,
    /// Every entry the kernel returned, including skipped ones.
    pub enumerated_item_count: usize,
    /// Entries skipped because their names are not representable.
    pub invalid_name_count: usize,
}

/// An open directory.
pub trait Directory: Send + Sized {
    /// The directory's device and inode.
    ///
    /// # Errors
    /// The `fstat` error.
    fn identity(&self) -> io::Result<FileIdentity>;

    /// The device the directory lives on.
    ///
    /// # Errors
    /// The `fstat` error.
    fn device(&self) -> io::Result<u64>;

    /// Opens a child directory without following symlinks. With
    /// `expected_identity`, fails with `ESTALE` when the child is now a
    /// different directory.
    ///
    /// # Errors
    /// The open error, `ENOTDIR`, `ELOOP` for symlinks, or `ESTALE`.
    fn open_child(&self, name: &ChildName, expected_identity: Option<&FileIdentity>) -> io::Result<Self>;

    /// Reads the next batch, or `None` at the end.
    ///
    /// # Errors
    /// The read error.
    fn read_batch(&mut self) -> io::Result<Option<Batch>>;

    /// Metadata of one child, without following symlinks.
    ///
    /// # Errors
    /// The `fstatat` error.
    fn child_metadata(&self, name: &ChildName) -> io::Result<EntryMetadata>;
}

/// Volume capacity in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeCapacity {
    pub total: i64,
    pub available: i64,
    /// Available including purgeable space (macOS "important usage").
    pub available_for_important_usage: Option<i64>,
}

/// A file system the scanner can walk.
pub trait FileSystem: Send + Sync {
    type Dir: Directory;

    /// Opens a directory by absolute path without following a final symlink.
    ///
    /// # Errors
    /// The open error.
    fn open_directory(&self, path: &str) -> io::Result<Self::Dir>;

    /// Metadata of a path, without following a final symlink.
    ///
    /// # Errors
    /// The `lstat` error.
    fn metadata(&self, path: &str) -> io::Result<EntryMetadata>;

    /// The capacity of the volume holding `path`.
    ///
    /// # Errors
    /// The `statfs` error.
    fn volume_capacity(&self, path: &str) -> io::Result<VolumeCapacity>;
}
