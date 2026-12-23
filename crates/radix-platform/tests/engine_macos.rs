//! macOS-only ports of `ScanEngineTests.swift`: APFS clones, resource
//! forks and startup-volume firmlinks. The engine runs as the app runs it,
//! on the `getattrlistbulk` backend with the Foundation providers.
#![cfg(target_os = "macos")]

use std::ffi::CString;
use std::fs;
use std::io::{self, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use radix_core::Cancelled;
use radix_core::record::{FileIdentity, FileNodeRecord, RecordSpec, Timestamp};
use radix_core::snapshot::{ScanOptions, ScanSnapshot, ScanTarget, ScanTargetKind, now};
use radix_core::store::{FileTreeStore, SubtreeSource};
use radix_fs::macos::{MacDirectory, MacFileSystem};
use radix_fs::{Batch, ChildName, Directory, EntryMetadata, FileSystem, VolumeCapacity};
use radix_scan::engine::ScanEngine;
use radix_scan::metadata::NodeMetadata;
use radix_scan::rescan::{Changes, FileSystemEventFlags, FileSystemEventRecord, IncrementalRescan, Progress};
use radix_scan::summary::never_cancelled;

const MIB: usize = 1024 * 1024;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "radix-macos-{label}-{}-{}",
            std::process::id(),
            radix_core::snapshot::new_snapshot_id()
        ));
        fs::create_dir_all(&path).unwrap();
        // `/var` is a symlink to `/private/var`; scans report real paths.
        Self(fs::canonicalize(&path).unwrap())
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn dir(&self, relative: &str) -> PathBuf {
        let path = self.0.join(relative);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn write(&self, relative: &str, bytes: usize, fill: u8) -> PathBuf {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![fill; bytes]).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn c_path(path: &Path) -> CString {
    CString::new(path.as_os_str().as_bytes()).unwrap()
}

fn clone_file(source: &Path, destination: &Path) -> io::Result<()> {
    let (source, destination) = (c_path(source), c_path(destination));
    // SAFETY: both arguments are NUL-terminated paths that outlive the call.
    if unsafe { libc::clonefile(source.as_ptr(), destination.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn set_extended_attribute(path: &Path, name: &str, value: &[u8]) {
    let (path, name) = (c_path(path), CString::new(name).unwrap());
    // SAFETY: the path and name are NUL-terminated and `value` is a valid
    // buffer of `value.len()` bytes; all outlive the call.
    let result = unsafe {
        libc::setxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    assert_eq!(result, 0, "setxattr: {}", io::Error::last_os_error());
}

/// Swift `TestFileSystem.supportsCloning()`: whether the temporary
/// directory's volume clones files (APFS).
fn supports_cloning() -> bool {
    let root = TempDir::new("clone-probe");
    let source = root.write("source", 1, 0);
    let supported = clone_file(&source, &root.path().join("clone")).is_ok();
    if !supported {
        eprintln!("skipped: the temporary directory's volume does not clone files");
    }
    supported
}

fn never() -> Result<(), Cancelled> {
    Ok(())
}

fn metadata(path: &Path) -> NodeMetadata {
    radix_platform::scan_metadata_loader()
        .metadata(&MacFileSystem, path.to_str().unwrap(), false)
        .expect("metadata")
}

fn scan_with<F: FileSystem + 'static>(fs: F, root: &Path, options: &ScanOptions) -> ScanSnapshot {
    let engine = ScanEngine::new(Arc::new(fs))
        .with_metadata_loader(radix_platform::scan_metadata_loader())
        .with_conditions(radix_platform::system_conditions());
    let target = ScanTarget::from_path(root.to_str().unwrap(), None, None);
    engine
        .scan(&target, options, |_| {}, never)
        .expect("scan succeeds")
}

fn scan(root: &Path) -> ScanSnapshot {
    scan_with(MacFileSystem, root, &ScanOptions::default())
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

fn child_named(nodes: &[FileNodeRecord], name: &str) -> FileNodeRecord {
    nodes
        .iter()
        .find(|node| node.name == name)
        .unwrap_or_else(|| panic!("no child named {name}"))
        .clone()
}

fn id(path: &Path) -> String {
    path.to_str().unwrap().to_owned()
}

#[test]
fn apfs_cloned_files_only_count_allocated_storage_once() {
    if !supports_cloning() {
        return;
    }
    let root = TempDir::new("clones");
    let original = root.write("original.bin", 4 * MIB, 0xC3);
    let cloned = root.path().join("cloned.bin");
    clone_file(&original, &cloned).unwrap();

    let original_metadata = metadata(&original);
    let cloned_metadata = metadata(&cloned);
    assert_eq!(original_metadata.link_count, 1);
    assert_eq!(cloned_metadata.link_count, 1);
    assert_ne!(original_metadata.file_identity, cloned_metadata.file_identity);
    assert!(original_metadata.allocated_size > 0);
    assert_eq!(cloned_metadata.allocated_size, original_metadata.allocated_size);
    assert!(original_metadata.clone_identity.is_some());
    assert_eq!(cloned_metadata.clone_identity, original_metadata.clone_identity);
    assert!(original_metadata.may_share_data_blocks);
    assert!(cloned_metadata.may_share_data_blocks);

    let snapshot = scan(root.path());
    let children = root_children(&snapshot);
    let allocated: Vec<i64> = children.iter().map(|node| node.allocated_size).collect();
    assert_eq!(snapshot.aggregate_stats().file_count, 2);
    assert_eq!(
        children.iter().map(|node| node.logical_size).sum::<i64>(),
        i64::try_from(8 * MIB).unwrap()
    );
    assert_eq!(
        allocated.iter().filter(|&&size| size > 0).count(),
        1,
        "{allocated:?}"
    );
    assert_eq!(snapshot.root().allocated_size, original_metadata.allocated_size);
    assert_eq!(
        snapshot.aggregate_stats().total_allocated_size,
        snapshot.root().allocated_size
    );
    assert!(children.iter().all(|node| node.unduplicated_allocated_size > 0));

    // Removing the owner hands the clone its full allocation.
    let owner = children.iter().find(|node| node.allocated_size > 0).unwrap();
    let without_owner = snapshot
        .removing_nodes(&[owner.id.as_str()], never)
        .unwrap()
        .expect("the owner is removable");
    let remaining = root_children(&without_owner);
    assert_eq!(remaining.len(), 1);
    assert_eq!(
        remaining[0].allocated_size,
        remaining[0].unduplicated_allocated_size
    );
    assert_eq!(without_owner.root().allocated_size, remaining[0].allocated_size);
}

#[test]
fn apfs_clone_preserves_unique_resource_fork_allocation() {
    if !supports_cloning() {
        return;
    }
    let root = TempDir::new("clone-fork");
    let original = root.write("a-original.bin", 4 * MIB, 0xC3);
    let cloned = root.path().join("z-clone.bin");
    clone_file(&original, &cloned).unwrap();
    set_extended_attribute(&cloned, "com.apple.ResourceFork", &vec![0x5A; 256 * 1024]);

    let original_metadata = metadata(&original);
    let cloned_metadata = metadata(&cloned);
    assert_eq!(cloned_metadata.clone_identity, original_metadata.clone_identity);
    assert!(cloned_metadata.allocated_size > cloned_metadata.data_allocated_size);

    let snapshot = scan(root.path());
    let clone_node = child_named(&root_children(&snapshot), "z-clone.bin");
    let expected_clone = cloned_metadata.allocated_size - cloned_metadata.data_allocated_size;
    let expected_total = original_metadata.allocated_size + expected_clone;
    assert_eq!(clone_node.allocated_size, expected_clone);
    assert!(clone_node.allocated_size > 0);
    assert_eq!(snapshot.root().allocated_size, expected_total);
    assert_eq!(snapshot.aggregate_stats().total_allocated_size, expected_total);
}

#[test]
fn modified_apfs_clone_retains_allocated_storage() {
    if !supports_cloning() {
        return;
    }
    let root = TempDir::new("clone-modified");
    let original = root.write("original.bin", 4 * MIB, 0x5D);
    let cloned = root.path().join("cloned.bin");
    clone_file(&original, &cloned).unwrap();
    {
        let mut file = fs::OpenOptions::new().write(true).open(&cloned).unwrap();
        file.seek(SeekFrom::Start(2 * MIB as u64)).unwrap();
        file.write_all(&[0xA7; 4096]).unwrap();
        file.sync_all().unwrap();
    }

    let original_metadata = metadata(&original);
    let cloned_metadata = metadata(&cloned);
    assert_eq!(original_metadata.clone_identity, None);
    assert_eq!(cloned_metadata.clone_identity, None);
    assert!(original_metadata.may_share_data_blocks);
    assert!(cloned_metadata.may_share_data_blocks);

    let snapshot = scan(root.path());
    let children = root_children(&snapshot);
    assert_eq!(snapshot.aggregate_stats().file_count, 2);
    assert!(children.iter().all(|node| node.allocated_size > 0));
    assert!(children.iter().all(|node| node.may_share_data_blocks));
    assert_eq!(
        snapshot.root().allocated_size,
        children.iter().map(|node| node.allocated_size).sum::<i64>()
    );
}

/// [`MacFileSystem`] that lists any directory named `Alpha` late, so that a
/// parallel scan discovers `Beta`'s file first.
#[derive(Default)]
struct SlowAlphaFs(MacFileSystem);

#[derive(Debug)]
struct SlowAlphaDir(MacDirectory);

fn delay_if_alpha(name: &str) {
    if name == "Alpha" {
        std::thread::sleep(Duration::from_millis(40));
    }
}

impl Directory for SlowAlphaDir {
    fn identity(&self) -> io::Result<FileIdentity> {
        self.0.identity()
    }

    fn device(&self) -> io::Result<u64> {
        self.0.device()
    }

    fn open_child(&self, name: &ChildName, expected_identity: Option<&FileIdentity>) -> io::Result<Self> {
        delay_if_alpha(name.as_str());
        self.0.open_child(name, expected_identity).map(Self)
    }

    fn read_batch(&mut self) -> io::Result<Option<Batch>> {
        self.0.read_batch()
    }

    fn child_metadata(&self, name: &ChildName) -> io::Result<EntryMetadata> {
        self.0.child_metadata(name)
    }
}

impl FileSystem for SlowAlphaFs {
    type Dir = SlowAlphaDir;

    fn open_directory(&self, path: &str) -> io::Result<SlowAlphaDir> {
        delay_if_alpha(path.rsplit('/').next().unwrap_or(""));
        self.0.open_directory(path).map(SlowAlphaDir)
    }

    fn metadata(&self, path: &str) -> io::Result<EntryMetadata> {
        self.0.metadata(path)
    }

    fn volume_capacity(&self, path: &str) -> io::Result<VolumeCapacity> {
        self.0.volume_capacity(path)
    }
}

#[test]
fn parallel_traversal_assigns_apfs_clone_storage_deterministically() {
    if !supports_cloning() {
        return;
    }
    let root = TempDir::new("clone-parallel");
    let alpha = root.dir("Alpha");
    let beta = root.dir("Beta");
    let original = root.write("Beta/original.bin", 4 * MIB, 0x81);
    clone_file(&original, &alpha.join("cloned.bin")).unwrap();

    let mut options = ScanOptions::default();
    options.auto_summarize_directories = false;
    options.directory_traversal_worker_limit = Some(2);
    options.directory_classification_worker_limit = Some(1);
    let snapshot = scan_with(SlowAlphaFs::default(), root.path(), &options);

    let top = root_children(&snapshot);
    let alpha_node = child_named(&top, "Alpha");
    let beta_node = child_named(&top, "Beta");
    let alpha_file = children(&snapshot, &alpha_node).remove(0);
    let beta_file = children(&snapshot, &beta_node).remove(0);
    assert_eq!(alpha_node.id, id(&alpha));
    assert_eq!(beta_node.id, id(&beta));
    // The clone's storage goes to the first path in scan order, not to the
    // file discovered first.
    assert!(alpha_file.allocated_size > 0);
    assert_eq!(beta_file.allocated_size, 0);
    assert_eq!(alpha_node.allocated_size, alpha_file.allocated_size);
    assert_eq!(beta_node.allocated_size, 0);
    assert_eq!(snapshot.root().allocated_size, alpha_file.allocated_size);
    assert_eq!(
        snapshot.aggregate_stats().total_allocated_size,
        snapshot.root().allocated_size
    );
    assert_eq!(snapshot.aggregate_stats().file_count, 2);
}

#[test]
fn opaque_package_reowns_clone_data_and_keeps_resource_forks() {
    if !supports_cloning() {
        return;
    }
    let root = TempDir::new("clone-package");
    let owner = root.dir("A");
    let other = root.dir("Z");
    let package = root.dir("Z/Files.app");
    let original = root.write("A/original.bin", MIB, 0xAB);
    let mut fork_bytes = 0i64;
    for index in 1..=2usize {
        let clone = package.join(format!("clone-{index}.bin"));
        clone_file(&original, &clone).unwrap();
        set_extended_attribute(&clone, "com.apple.ResourceFork", &vec![0xCD; index * 65_536]);
        let clone_metadata = metadata(&clone);
        assert!(clone_metadata.clone_identity.is_some());
        assert_eq!(clone_metadata.clone_identity, metadata(&original).clone_identity);
        assert!(clone_metadata.allocated_size > clone_metadata.data_allocated_size);
        fork_bytes += clone_metadata.allocated_size - clone_metadata.data_allocated_size;
    }
    let original_metadata = metadata(&original);
    let package_bytes = original_metadata.data_allocated_size + fork_bytes;

    let owner_scan = scan(&owner);
    let other_scan = scan(&other);
    let combined_root = FileNodeRecord::new(RecordSpec {
        id: id(root.path()),
        path: id(root.path()),
        name: root.path().file_name().unwrap().to_str().unwrap().to_owned(),
        is_directory: true,
        ..RecordSpec::default()
    });
    let combined = FileTreeStore::combining(
        combined_root,
        &[
            SubtreeSource::from_store(&owner_scan.tree_store, &id(&owner)).unwrap(),
            SubtreeSource::from_store(&other_scan.tree_store, &id(&other)).unwrap(),
        ],
        never,
    )
    .unwrap();
    let package_id = id(&package);
    assert_eq!(
        combined.root().allocated_size,
        original_metadata.allocated_size + fork_bytes
    );
    assert_eq!(
        combined.node_by_id(&package_id).map(|node| node.allocated_size),
        Some(fork_bytes)
    );
    assert!(combined.child_ids(Some(&package_id)).is_empty());

    let scope = combined
        .logical_scope(&package_id, never)
        .unwrap()
        .expect("the package is in the tree");
    assert_eq!(scope.root().allocated_size, package_bytes);
    let remaining = combined.removing_subtrees(&[id(&owner)], never).unwrap();
    assert_eq!(remaining.root().allocated_size, package_bytes);
    assert_eq!(
        remaining.node_by_id(&package_id).map(|node| node.allocated_size),
        Some(package_bytes)
    );
}

/// Swift `requireCupsFirmlinkFixture`: `/usr/libexec/cups` is a startup
/// volume firmlink with at least one child. Recent macOS lists it; when it
/// does not, the test is skipped.
fn cups_firmlink_fixture() -> bool {
    let lists_cups = fs::read_to_string("/usr/share/firmlinks").is_ok_and(|text| {
        text.lines()
            .any(|line| line.split([' ', '\t']).next() == Some("/usr/libexec/cups"))
    });
    let has_children = fs::read_dir("/usr/libexec/cups").is_ok_and(|mut entries| entries.next().is_some());
    if !(lists_cups && has_children) {
        eprintln!("skipped: /usr/libexec/cups is not a readable firmlink with children");
    }
    lists_cups && has_children
}

#[test]
fn folder_scan_traverses_startup_volume_firmlink_children() {
    if !cups_firmlink_fixture() {
        return;
    }
    let engine = ScanEngine::new(Arc::new(MacFileSystem))
        .with_metadata_loader(radix_platform::scan_metadata_loader())
        .with_conditions(radix_platform::system_conditions());
    let target = ScanTarget::from_path("/usr/libexec", Some(ScanTargetKind::Folder), None);
    let snapshot = engine
        .scan(&target, &ScanOptions::default(), |_| {}, never)
        .expect("scan succeeds");
    let cups = child_named(&root_children(&snapshot), "cups");
    assert!(
        cups.is_self_accessible,
        "a folder scan must open the firmlink directory /usr/libexec/cups"
    );
    assert!(
        snapshot.tree_store.contains_children(Some(&cups.id)),
        "a folder scan must list the children of /usr/libexec/cups"
    );
    assert!(
        !snapshot
            .scan_warnings
            .iter()
            .any(|warning| warning.path == "/usr/libexec/cups"),
        "a folder scan must not warn that /usr/libexec/cups is inaccessible: {:?}",
        snapshot.scan_warnings
    );
}

/// A scan that excludes `node_modules/` and `*.log`, of a folder that spells
/// both in another case, and whether its volume ignores case.
fn scan_with_other_case(dir: &TempDir) -> (ScanEngine<MacFileSystem>, ScanOptions, ScanSnapshot, bool) {
    dir.write("Node_Modules/payload.bin", 1, 1);
    dir.write("DEBUG.LOG", 1, 1);
    dir.write("ReadMe.TXT", 1, 1);
    let mut options = ScanOptions::default();
    options.exclusion_patterns = vec!["node_modules/".to_owned(), "*.log".to_owned()];
    let path = dir.path().to_str().unwrap();
    let target = ScanTarget::new(path, path, "root", ScanTargetKind::Folder);
    let engine = ScanEngine::new(Arc::new(MacFileSystem));
    let snapshot = engine.scan(&target, &options, |_| {}, || Ok(())).unwrap();
    (engine, options, snapshot, dir.path().join("readme.txt").exists())
}

#[test]
fn scans_exclude_by_the_case_policy_of_the_volume() {
    let dir = TempDir::new("case-scan");
    let (_, _, snapshot, ignores_case) = scan_with_other_case(&dir);
    let contains = |name: &str| {
        let path = dir.path().join(name);
        snapshot.tree_store.node_by_id(path.to_str().unwrap()).is_some()
    };
    assert!(contains("ReadMe.TXT"));
    assert_eq!(contains("Node_Modules"), !ignores_case);
    assert_eq!(contains("DEBUG.LOG"), !ignores_case);
}

/// An edited file that is excluded gives a rescan nothing to read.
#[test]
fn rescans_exclude_by_the_case_policy_of_the_volume() {
    let dir = TempDir::new("case-rescan");
    let (engine, options, baseline, ignores_case) = scan_with_other_case(&dir);
    let folders_read = |name: &str| {
        let changes = Changes {
            // Late enough that no file counts as recently written.
            since: Timestamp::from_reference_seconds(now().since_reference_date + 1e6),
            events: vec![FileSystemEventRecord {
                path: dir.path().join(name).to_str().unwrap().to_owned(),
                flags: FileSystemEventFlags::ITEM_MODIFIED,
                file_id: None,
            }],
            relisted_folders: Vec::new(),
            files_open_for_writing: Vec::new(),
        };
        let mut count = 0;
        IncrementalRescan::new(&engine, &baseline, &options, never_cancelled())
            .unwrap()
            .run(&changes, &mut |progress| {
                count += usize::from(matches!(progress, Progress::Reading { .. }));
            })
            .unwrap();
        count
    };
    assert!(folders_read("ReadMe.TXT") > 0);
    assert_eq!(folders_read("DEBUG.LOG") == 0, ignores_case);
}
