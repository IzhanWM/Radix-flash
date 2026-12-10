//! `DirectoryEntry` and `AtomicDirectoryProbeListing` (Swift
//! `AtomicDirectorySummaryModels.swift`), adapted to [`ChildName`] and path
//! strings.
//!
//! Enumeration prefetches metadata, so an entry carries its decoded
//! [`NodeMetadata`] forward instead of asking the file system again when the
//! child is scanned.
//!
//! Listing protocol for the engine: a [`radix_fs::Directory::read_batch`]
//! error of kind [`std::io::ErrorKind::Unsupported`] means the backend's
//! fast path gave up mid-listing; drop every entry built from that
//! directory's earlier batches and keep reading, which relists from the
//! start (Swift discarding uncommitted bulk batches before the Foundation
//! fallback).

use radix_fs::{ChildName, DirEntry};

use crate::child_path;
use crate::metadata::NodeMetadata;

/// A child discovered during directory enumeration.
#[derive(Clone, Debug)]
pub struct DirectoryEntry {
    path: String,
    name_start: usize,
    /// Decoded metadata, `None` when reading it failed.
    pub metadata: Option<NodeMetadata>,
    /// The POSIX error that prevented reading the metadata (Swift
    /// `localizedEnumerationError`).
    pub enumeration_error: Option<i32>,
    /// Whether the listing reported a directory (Swift `isDirectoryHint`).
    pub is_directory_hint: Option<bool>,
}

impl DirectoryEntry {
    /// An entry named `name` inside `parent_path`.
    #[must_use]
    pub fn new(
        parent_path: &str,
        name: &ChildName,
        metadata: Option<NodeMetadata>,
        enumeration_error: Option<i32>,
        is_directory_hint: Option<bool>,
    ) -> Self {
        let path = child_path(parent_path, name.as_str());
        let name_start = path.len() - name.as_str().len();
        Self {
            path,
            name_start,
            metadata,
            enumeration_error,
            is_directory_hint,
        }
    }

    /// An entry whose full path is already built (`child_path(parent,
    /// name)`), so no second path is allocated. `name_len` is the byte
    /// length of the last component.
    ///
    /// # Panics
    /// If `name_len` exceeds the path length or does not fall on a
    /// character boundary.
    #[must_use]
    pub fn from_child_path(
        path: String,
        name_len: usize,
        metadata: Option<NodeMetadata>,
        enumeration_error: Option<i32>,
        is_directory_hint: Option<bool>,
    ) -> Self {
        let name_start = path.len() - name_len;
        assert!(path.is_char_boundary(name_start));
        Self {
            path,
            name_start,
            metadata,
            enumeration_error,
            is_directory_hint,
        }
    }

    /// An entry for a listed child: `metadata` is its classified metadata
    /// when the listing read it, and a failed read keeps the error and the
    /// listing's directory hint (Swift `materializedEntry`).
    #[must_use]
    pub fn from_dir_entry(parent_path: &str, entry: &DirEntry, metadata: Option<NodeMetadata>) -> Self {
        match (&entry.metadata, metadata) {
            (Err(code), _) => Self::new(
                parent_path,
                &entry.name,
                None,
                Some(*code),
                entry.hints.is_directory,
            ),
            (Ok(_), metadata) => Self::new(parent_path, &entry.name, metadata, None, None),
        }
    }

    /// The full path (Swift `url.path`), also the node ID.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The last path component.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.path[self.name_start..]
    }

    /// The validated name for descriptor-relative opens (Swift `nativeName`).
    #[must_use]
    pub fn child_name(&self) -> Option<ChildName> {
        ChildName::from_bytes(self.name().as_bytes())
    }

    /// Consumes the entry, returning its path.
    #[must_use]
    pub fn into_path(self) -> String {
        self.path
    }

    /// The best directory classification: metadata, then the listing hint.
    #[must_use]
    pub fn is_directory(&self) -> bool {
        self.metadata
            .as_ref()
            .map(|metadata| metadata.is_directory)
            .or(self.is_directory_hint)
            .unwrap_or(false)
    }
}

/// A listing kept from a rejected auto-summary probe so traversal can reuse it.
#[derive(Clone, Debug, Default)]
pub struct AtomicDirectoryProbeListing {
    pub entries: Vec<DirectoryEntry>,
    pub enumerated_item_count: usize,
}

impl AtomicDirectoryProbeListing {
    /// Entries retained across all reusable listings of one probe.
    pub const RETAINED_ENTRY_LIMIT: usize = 65_536;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_paths_and_names() {
        let name = ChildName::from_bytes("café".as_bytes()).unwrap();
        let entry = DirectoryEntry::new("/", &name, None, Some(libc::EACCES), Some(true));
        assert_eq!(entry.path(), "/café");
        assert_eq!(entry.name(), "café");
        assert_eq!(entry.child_name(), Some(name.clone()));
        assert!(entry.is_directory());
        let nested = DirectoryEntry::new("/a/b", &name, None, None, None);
        assert_eq!(nested.path(), "/a/b/café");
        assert!(!nested.is_directory());
    }
}
