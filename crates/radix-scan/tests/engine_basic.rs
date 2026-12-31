//! Ports of `ScanEngineTests.swift` scans that run on any POSIX system:
//! exclusions, symlinks, hard links, ordering, empty folders, unreadable
//! folders, and parallel traversal matching serial traversal.

use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use radix_core::Cancelled;
use radix_core::labels::ItemKind;
use radix_core::record::{FileIdentity, FileNodeRecord};
use radix_core::snapshot::{ScanOptions, ScanSnapshot, ScanTarget};
use radix_fs::posix::{PosixDirectory, PosixFileSystem};
use radix_fs::{Batch, ChildName, Directory, EntryMetadata, FileSystem, VolumeCapacity};
use radix_scan::engine::ScanEngine;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "radix-engine-{label}-{}-{}",
            std::process::id(),
            radix_core::snapshot::new_snapshot_id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, relative: &str, bytes: usize, fill: u8) -> PathBuf {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![fill; bytes]).unwrap();
        path
    }

    fn dir(&self, relative: &str) -> PathBuf {
        let path = self.0.join(relative);
        fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Restore permissions so cleanup can descend everywhere.
        let _ = std::process::Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&self.0)
            .status();
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn never() -> Result<(), Cancelled> {
    Ok(())
}

fn scan(root: &Path, options: &ScanOptions) -> ScanSnapshot {
    let engine = ScanEngine::new(Arc::new(PosixFileSystem));
    let target = ScanTarget::from_path(root.to_str().unwrap(), None, None);
    engine
        .scan(&target, options, |_| {}, never)
        .expect("scan succeeds")
}

fn root_children(snapshot: &ScanSnapshot) -> Vec<FileNodeRecord> {
    snapshot.tree_store.children(None).into_iter().cloned().collect()
}

fn children(snapshot: &ScanSnapshot, node: &FileNodeRecord) -> Vec<FileNodeRecord> {
    snapshot
        .tree_store
        .children(Some(&node.id))
        .into_iter()
        .cloned()
        .collect()
}

fn names(nodes: &[FileNodeRecord]) -> Vec<&str> {
    nodes.iter().map(|node| node.name.as_str()).collect()
}

fn child_named(nodes: &[FileNodeRecord], name: &str) -> FileNodeRecord {
    nodes
        .iter()
        .find(|node| node.name == name)
        .cloned()
        .unwrap_or_else(|| panic!("missing {name}"))
}

fn excluding(patterns: &[&str]) -> ScanOptions {
    let mut options = ScanOptions::default();
    options.exclusion_patterns = patterns.iter().map(|pattern| (*pattern).to_owned()).collect();
    options
}

#[test]
fn excludes_basename_directory_like_node_modules() {
    let root = TempDir::new("node-modules");
    root.write("visible.txt", 16, 1);
    root.write("node_modules/left-pad/index.js", 128, 2);
    let snapshot = scan(root.path(), &excluding(&["node_modules"]));
    assert_eq!(names(&root_children(&snapshot)), ["visible.txt"]);
    assert_eq!(snapshot.root().descendant_file_count, 1);
    assert_eq!(snapshot.root().logical_size, 16);
    assert_eq!(snapshot.aggregate_stats().file_count, 1);
}

#[test]
fn excludes_directory_only_patterns_without_excluding_same_named_files() {
    let root = TempDir::new("dir-only");
    root.write("nested/build/artifact.o", 256, 1);
    root.write("build", 32, 2);
    let snapshot = scan(root.path(), &excluding(&["build/"]));
    let top = root_children(&snapshot);
    assert_eq!(names(&top), ["build", "nested"]);
    assert!(children(&snapshot, &child_named(&top, "nested")).is_empty());
    assert_eq!(snapshot.root().descendant_file_count, 1);
    assert_eq!(snapshot.root().logical_size, 32);
}

#[test]
fn excludes_path_glob_patterns_relative_to_scan_root() {
    let root = TempDir::new("path-glob");
    root.write("Library/Caches/ignored.bin", 512, 1);
    root.write("Caches/kept.bin", 64, 2);
    let snapshot = scan(root.path(), &excluding(&["Library/Caches/**"]));
    let top = root_children(&snapshot);
    assert_eq!(
        names(&children(&snapshot, &child_named(&top, "Caches"))),
        ["kept.bin"]
    );
    assert!(children(&snapshot, &child_named(&top, "Library")).is_empty());
    assert_eq!(snapshot.root().descendant_file_count, 1);
    assert_eq!(snapshot.root().logical_size, 64);
}

#[test]
fn excludes_double_star_path_glob_patterns() {
    let root = TempDir::new("double-star");
    root.write("project/build/artifact.o", 512, 1);
    root.write("project/Sources/main.swift", 128, 2);
    let snapshot = scan(root.path(), &excluding(&["**/build/**"]));
    let project = child_named(&root_children(&snapshot), "project");
    assert_eq!(names(&children(&snapshot, &project)), ["Sources"]);
    assert_eq!(project.descendant_file_count, 1);
    assert_eq!(project.logical_size, 128);
}

#[test]
fn excludes_ds_store_even_when_hidden_files_are_included() {
    let root = TempDir::new("ds-store");
    root.write("visible.txt", 24, 1);
    root.write(".DS_Store", 512, 2);
    let mut options = excluding(&[".DS_Store"]);
    options.include_hidden_files = true;
    let snapshot = scan(root.path(), &options);
    assert_eq!(names(&root_children(&snapshot)), ["visible.txt"]);
    assert_eq!(snapshot.root().descendant_file_count, 1);
    assert_eq!(snapshot.root().logical_size, 24);
}

#[test]
fn hidden_files_are_skipped_unless_included() {
    let root = TempDir::new("hidden");
    root.write("visible.txt", 10, 1);
    root.write(".secret", 20, 2);
    assert_eq!(
        names(&root_children(&scan(root.path(), &ScanOptions::default()))),
        ["visible.txt"]
    );
    let mut options = ScanOptions::default();
    options.include_hidden_files = true;
    assert_eq!(
        names(&root_children(&scan(root.path(), &options))),
        [".secret", "visible.txt"]
    );
}

#[test]
fn excluded_files_do_not_contribute_to_parent_size_totals() {
    let root = TempDir::new("excluded-totals");
    root.write("folder/kept.txt", 40, 1);
    root.write("folder/dropped.log", 4_000, 2);
    let snapshot = scan(root.path(), &excluding(&["*.log"]));
    let folder = child_named(&root_children(&snapshot), "folder");
    assert_eq!(names(&children(&snapshot, &folder)), ["kept.txt"]);
    assert_eq!(folder.logical_size, 40);
    assert_eq!(folder.descendant_file_count, 1);
    assert_eq!(snapshot.root().logical_size, 40);
}

#[test]
fn symbolic_links_are_not_traversed() {
    let root = TempDir::new("symlink");
    let real = root.dir("Real");
    root.write("Real/payload.txt", 7, 1);
    symlink(&real, root.path().join("Alias")).unwrap();
    let snapshot = scan(root.path(), &ScanOptions::default());
    let alias = child_named(&root_children(&snapshot), "Alias");
    assert!(alias.is_symbolic_link);
    assert!(!snapshot.tree_store.contains_children(Some(&alias.id)));
    assert_eq!(ItemKind::of(&alias), ItemKind::Alias);
    assert_eq!(alias.descendant_file_count, 0);
    assert_eq!(snapshot.aggregate_stats().file_count, 1);
}

#[test]
fn hard_linked_files_only_count_allocated_storage_once() {
    let root = TempDir::new("hard-links");
    let original = root.write("original.bin", 4_096, 0xA5);
    fs::hard_link(&original, root.path().join("linked.bin")).unwrap();
    let snapshot = scan(root.path(), &ScanOptions::default());
    let top = root_children(&snapshot);
    assert_eq!(snapshot.aggregate_stats().file_count, 2);
    assert_eq!(top.iter().map(|node| node.logical_size).sum::<i64>(), 8_192);
    let allocated: Vec<i64> = top
        .iter()
        .map(|node| node.allocated_size)
        .filter(|size| *size > 0)
        .collect();
    assert_eq!(allocated.len(), 1, "{top:?}");
    // The lexicographically smallest path owns the storage.
    assert!(child_named(&top, "linked.bin").allocated_size > 0);
    assert_eq!(snapshot.root().allocated_size, allocated[0]);
}

#[test]
fn directory_children_are_ordered_deterministically() {
    let root = TempDir::new("ordering");
    for (index, name) in ["zeta.txt", "file-10.txt", "file-2.txt", "alpha.txt"]
        .into_iter()
        .enumerate()
    {
        root.write(name, 16, u8::try_from(index).unwrap());
    }
    root.write("large.bin", 16_384, 0x42);
    let snapshot = scan(root.path(), &ScanOptions::default());
    assert_eq!(
        names(&root_children(&snapshot)),
        ["large.bin", "alpha.txt", "file-2.txt", "file-10.txt", "zeta.txt"]
    );
}

#[test]
fn empty_directory_scan_produces_empty_root_node() {
    let root = TempDir::new("empty");
    let snapshot = scan(root.path(), &ScanOptions::default());
    assert!(snapshot.root().is_directory);
    assert_eq!(snapshot.root().path, root.path().to_str().unwrap());
    assert!(root_children(&snapshot).is_empty());
    assert_eq!(snapshot.aggregate_stats().directory_count, 1);
    assert_eq!(snapshot.aggregate_stats().file_count, 0);
}

#[test]
fn empty_subdirectory_is_retained_in_tree() {
    let root = TempDir::new("empty-sub");
    root.dir("Empty");
    root.write("payload.txt", 7, 1);
    let snapshot = scan(root.path(), &ScanOptions::default());
    let empty = child_named(&root_children(&snapshot), "Empty");
    assert!(empty.is_directory);
    assert!(children(&snapshot, &empty).is_empty());
    assert_eq!(empty.descendant_file_count, 0);
}

/// A POSIX file system that refuses to open directories named `Locked`
/// (Swift's injected `NSFileReadNoPermissionError`), so the test behaves the
/// same as root and as an ordinary user.
#[derive(Debug, Default)]
struct DenyLockedFs(PosixFileSystem);

#[derive(Debug)]
struct DenyLockedDir(PosixDirectory);

fn permission_denied() -> io::Error {
    io::Error::from_raw_os_error(libc::EACCES)
}

impl Directory for DenyLockedDir {
    fn identity(&self) -> io::Result<FileIdentity> {
        self.0.identity()
    }

    fn device(&self) -> io::Result<u64> {
        self.0.device()
    }

    fn open_child(&self, name: &ChildName, expected_identity: Option<&FileIdentity>) -> io::Result<Self> {
        if name.as_str() == "Locked" {
            return Err(permission_denied());
        }
        self.0.open_child(name, expected_identity).map(Self)
    }

    fn read_batch(&mut self) -> io::Result<Option<Batch>> {
        self.0.read_batch()
    }

    fn child_metadata(&self, name: &ChildName) -> io::Result<EntryMetadata> {
        self.0.child_metadata(name)
    }
}

impl FileSystem for DenyLockedFs {
    type Dir = DenyLockedDir;

    fn open_directory(&self, path: &str) -> io::Result<DenyLockedDir> {
        if path.rsplit('/').next() == Some("Locked") {
            return Err(permission_denied());
        }
        self.0.open_directory(path).map(DenyLockedDir)
    }

    fn metadata(&self, path: &str) -> io::Result<EntryMetadata> {
        self.0.metadata(path)
    }

    fn volume_capacity(&self, path: &str) -> io::Result<VolumeCapacity> {
        self.0.volume_capacity(path)
    }
}

#[test]
fn unreadable_ordinary_directory_produces_warning_and_continues_scan() {
    let root = TempDir::new("unreadable");
    root.write("visible.txt", 7, 1);
    root.write("Locked/secret.txt", 6, 2);
    let engine = ScanEngine::new(Arc::new(DenyLockedFs::default()));
    let target = ScanTarget::from_path(root.path().to_str().unwrap(), None, None);
    let snapshot = engine
        .scan(&target, &ScanOptions::default(), |_| {}, never)
        .expect("scan succeeds");
    let top = root_children(&snapshot);
    let locked = child_named(&top, "Locked");
    let visible = child_named(&top, "visible.txt");
    assert!(
        snapshot
            .scan_warnings
            .iter()
            .any(|warning| warning.path == locked.path),
        "{:?}",
        snapshot.scan_warnings
    );
    assert!(locked.is_directory);
    assert!(!locked.is_package);
    assert!(!locked.is_accessible);
    assert_eq!(locked.allocated_size, 0);
    assert_eq!(locked.logical_size, 0);
    assert_eq!(locked.descendant_file_count, 0);
    assert!(!snapshot.tree_store.contains_children(Some(&locked.id)));
    assert!(visible.is_accessible);
    assert_eq!(snapshot.aggregate_stats().file_count, 1);
}

fn serial_options() -> ScanOptions {
    let mut options = excluding(&["*.skip"]);
    options.auto_summarize_directories = false;
    options.directory_traversal_worker_limit = Some(1);
    options.directory_classification_worker_limit = Some(1);
    options.atomic_summary_worker_limit = Some(1);
    options
}

fn assert_same_tree(serial: &ScanSnapshot, parallel: &ScanSnapshot) {
    assert_eq!(names(&root_children(parallel)), names(&root_children(serial)));
    assert_eq!(
        parallel.root().descendant_file_count,
        serial.root().descendant_file_count
    );
    assert_eq!(parallel.root().logical_size, serial.root().logical_size);
    assert_eq!(parallel.root().allocated_size, serial.root().allocated_size);
    assert_eq!(parallel.aggregate_stats(), serial.aggregate_stats());
    assert!(
        !parallel
            .tree_store
            .nodes_by_id()
            .keys()
            .any(|id| id.ends_with("ignored.skip"))
    );
    for serial_child in root_children(serial) {
        let parallel_child = child_named(&root_children(parallel), &serial_child.name);
        assert_eq!(
            names(&children(parallel, &parallel_child)),
            names(&children(serial, &serial_child))
        );
        assert_eq!(parallel_child.is_accessible, serial_child.is_accessible);
        assert_eq!(parallel_child.is_self_accessible, serial_child.is_self_accessible);
    }
    assert_eq!(
        radix_core::fingerprint::tree_fingerprint(&parallel.tree_store),
        radix_core::fingerprint::tree_fingerprint(&serial.tree_store)
    );
}

#[test]
fn parallel_directory_classification_matches_serial_scan() {
    let root = TempDir::new("classification");
    for index in 0..180 {
        root.write(
            &format!("root-{index:03}.dat"),
            8 + index % 11,
            u8::try_from(index % 256).unwrap(),
        );
    }
    for directory in 0..8 {
        for file in 0..160 {
            root.write(
                &format!("group-{directory:02}/payload-{file:03}.bin"),
                4 + file % 5,
                u8::try_from((directory + file) % 256).unwrap(),
            );
        }
        root.write(&format!("group-{directory:02}/ignored.skip"), 32, 0xD);
    }
    let serial = scan(root.path(), &serial_options());
    for traversal_workers in [1, 4] {
        let mut parallel_options = serial_options();
        parallel_options.directory_traversal_worker_limit = Some(traversal_workers);
        parallel_options.directory_classification_worker_limit = Some(4);
        assert_same_tree(&serial, &scan(root.path(), &parallel_options));
    }
}

#[test]
fn parallel_directory_traversal_matches_serial_traversal() {
    let root = TempDir::new("traversal");
    for directory in 0..12usize {
        for file in 0..6usize {
            root.write(
                &format!("group-{directory:02}/direct-{file:02}.dat"),
                32 + directory + file,
                u8::try_from(directory + file).unwrap(),
            );
        }
        for nested in 0..4usize {
            for file in 0..3usize {
                root.write(
                    &format!("group-{directory:02}/nested-{nested:02}/payload-{file:02}.bin"),
                    17 + nested + file,
                    u8::try_from(nested + file).unwrap(),
                );
            }
        }
        root.write(&format!("group-{directory:02}/ignored.skip"), 128, 0xC);
    }
    let serial = scan(root.path(), &serial_options());
    let mut parallel_options = serial_options();
    parallel_options.directory_traversal_worker_limit = Some(4);
    assert_same_tree(&serial, &scan(root.path(), &parallel_options));
}

#[test]
fn parallel_traversal_assigns_hard_link_storage_deterministically() {
    let root = TempDir::new("parallel-links");
    let mut originals = Vec::new();
    for directory in 0..6 {
        originals.push(root.write(&format!("d{directory}/original.bin"), 8_192, 0x11));
    }
    for (index, original) in originals.iter().enumerate() {
        fs::hard_link(
            original,
            root.path().join(format!("d{}/link-{index}.bin", (index + 3) % 6)),
        )
        .unwrap();
    }
    let serial = scan(root.path(), &serial_options());
    for workers in [2, 8] {
        let mut options = serial_options();
        options.directory_traversal_worker_limit = Some(workers);
        let parallel = scan(root.path(), &options);
        assert_same_tree(&serial, &parallel);
    }
}

#[test]
fn cancellation_stops_the_scan() {
    let root = TempDir::new("cancel");
    for index in 0..50 {
        root.write(&format!("d{index}/f.bin"), 10, 1);
    }
    let engine = ScanEngine::new(Arc::new(PosixFileSystem));
    let target = ScanTarget::from_path(root.path().to_str().unwrap(), None, None);
    let result = engine.scan(&target, &ScanOptions::default(), |_| {}, || Err(Cancelled));
    assert!(
        matches!(result, Err(radix_scan::ScanError::Cancelled)),
        "{result:?}"
    );
    // A cancelled scan does not poison the next one.
    let snapshot = engine
        .scan(&target, &ScanOptions::default(), |_| {}, never)
        .unwrap();
    assert_eq!(snapshot.aggregate_stats().file_count, 50);
}
