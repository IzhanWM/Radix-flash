//! A rescan must give the same tree as a new scan.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use radix_core::record::Timestamp;
use radix_core::snapshot::{ScanOptions, ScanSnapshot, ScanTarget, ScanTargetKind, new_snapshot_id, now};
use radix_core::store::FileTreeStore;
use radix_fs::posix::PosixFileSystem;
use radix_scan::engine::ScanEngine;
use radix_scan::rescan::{
    Changes, FileSystemEventFlags as Flags, FileSystemEventRecord, IncrementalRescan,
    IncrementalRescanFallbackReason as Reason, Outcome,
};
use radix_scan::summary::never_cancelled;

struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "radix-rescan-{}-{}",
            std::process::id(),
            new_snapshot_id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(fs::canonicalize(&path).unwrap())
    }

    fn path(&self, path: &str) -> String {
        format!("{}/{path}", self.0.display())
    }

    fn write(&self, path: &str, size: usize) {
        let path = PathBuf::from(self.path(path));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![1; size]).unwrap();
    }

    fn event(&self, path: &str, flags: Flags) -> FileSystemEventRecord {
        FileSystemEventRecord {
            path: self.path(path),
            flags,
            file_id: None,
        }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn engine() -> ScanEngine<PosixFileSystem> {
    ScanEngine::new(Arc::new(PosixFileSystem))
}

fn options() -> ScanOptions {
    let mut options = ScanOptions::default();
    options.include_hidden_files = true;
    options
}

fn scan(folder: &Folder) -> ScanSnapshot {
    let path = folder.0.to_str().unwrap();
    let target = ScanTarget::new(path, path, "root", ScanTargetKind::Folder);
    engine().scan(&target, &options(), |_| {}, || Ok(())).unwrap()
}

/// Late enough that no file counts as recently written: the events alone tell.
fn changes(events: Vec<FileSystemEventRecord>) -> Changes {
    Changes {
        since: Timestamp::from_reference_seconds(now().since_reference_date + 1e6),
        events,
        relisted_folders: Vec::new(),
        files_open_for_writing: Vec::new(),
    }
}

fn rescan(baseline: &ScanSnapshot, changes: &Changes) -> Outcome {
    let engine = engine();
    IncrementalRescan::new(&engine, baseline, &options(), never_cancelled())
        .unwrap()
        .run(changes, &mut |_| {})
        .unwrap()
}

fn updated(outcome: Outcome) -> FileTreeStore {
    match outcome {
        Outcome::Updated { tree, .. } => tree,
        other => panic!("expected a new tree, not {other:?}"),
    }
}

fn reason(outcome: Outcome) -> Reason {
    match outcome {
        Outcome::NeedsFullScan(required) => required.reason,
        other => panic!("expected a full scan, not {other:?}"),
    }
}

fn describe(tree: &FileTreeStore) -> Vec<String> {
    tree.indexed_node_indices()
        .iter()
        .filter_map(|&index| tree.node(index))
        .map(|node| {
            format!(
                "{} {} {} {} {} {:?} {:?}",
                node.id,
                node.allocated_size,
                node.unduplicated_allocated_size,
                node.logical_size,
                node.descendant_file_count,
                node.last_modified,
                node.file_identity
            )
        })
        .collect()
}

fn assert_same_as_new_scan(tree: &FileTreeStore, folder: &Folder) {
    let expected = scan(folder).tree_store;
    assert_eq!(describe(tree), describe(&expected));
    assert_eq!(tree.aggregate_stats(), expected.aggregate_stats());
}

#[test]
fn changed_folders_are_read_again() {
    let folder = Folder::new();
    folder.write("kept/file", 50_000);
    folder.write("a/b/old", 10_000);
    folder.write("a/b/edited", 20_000);
    folder.write("gone/file", 30_000);
    let baseline = scan(&folder);

    fs::remove_file(folder.path("a/b/old")).unwrap();
    folder.write("a/b/edited", 90_000);
    folder.write("a/new/deep/file", 70_000);
    fs::remove_dir_all(folder.path("gone")).unwrap();
    let tree = updated(rescan(
        &baseline,
        &changes(vec![
            folder.event("a/b/old", Flags::ITEM_REMOVED),
            folder.event("a/b/edited", Flags::ITEM_MODIFIED),
            folder.event("a/new", Flags::ITEM_CREATED | Flags::ITEM_IS_DIRECTORY),
            folder.event("gone/file", Flags::ITEM_REMOVED),
        ]),
    ));
    assert_same_as_new_scan(&tree, &folder);
}

#[test]
fn renamed_folders_are_scanned_with_their_contents() {
    let folder = Folder::new();
    folder.write("kept/file", 1);
    folder.write("before/inner/file", 40_000);
    let baseline = scan(&folder);
    fs::rename(folder.path("before"), folder.path("after")).unwrap();
    folder.write("after/inner/file", 80_000);
    let flags = Flags::ITEM_RENAMED | Flags::ITEM_IS_DIRECTORY;
    let tree = updated(rescan(
        &baseline,
        &changes(vec![folder.event("before", flags), folder.event("after", flags)]),
    ));
    assert_same_as_new_scan(&tree, &folder);
}

#[test]
fn every_path_of_a_linked_file_is_updated() {
    use std::os::unix::fs::MetadataExt;
    let folder = Folder::new();
    folder.write("a/file", 40_000);
    fs::create_dir(folder.path("b")).unwrap();
    fs::hard_link(folder.path("a/file"), folder.path("b/link")).unwrap();
    let baseline = scan(&folder);
    folder.write("a/file", 120_000);
    let mut event = folder.event("a/file", Flags::ITEM_MODIFIED | Flags::ITEM_IS_HARD_LINK);
    assert_eq!(
        reason(rescan(&baseline, &changes(vec![event.clone()]))),
        Reason::SharedAllocationTopologyChanged
    );
    event.file_id = Some(fs::metadata(folder.path("a/file")).unwrap().ino());
    let tree = updated(rescan(&baseline, &changes(vec![event])));
    assert_same_as_new_scan(&tree, &folder);
}

#[test]
fn a_link_with_an_unknown_path_needs_a_full_scan() {
    use std::os::unix::fs::MetadataExt;
    let folder = Folder::new();
    folder.write("a/file", 40_000);
    let baseline = scan(&folder);
    let outside = Folder::new();
    fs::hard_link(folder.path("a/file"), outside.path("link")).unwrap();
    let mut event = folder.event("a/file", Flags::ITEM_MODIFIED | Flags::ITEM_IS_HARD_LINK);
    event.file_id = Some(fs::metadata(folder.path("a/file")).unwrap().ino());
    assert_eq!(
        reason(rescan(&baseline, &changes(vec![event]))),
        Reason::SharedAllocationTopologyChanged
    );
}

#[test]
fn changes_without_events_are_found() {
    let folder = Folder::new();
    folder.write("a/log", 10_000);
    folder.write("b/relisted", 10_000);
    let baseline = scan(&folder);
    assert!(matches!(
        rescan(&baseline, &changes(Vec::new())),
        Outcome::Unchanged
    ));
    folder.write("a/log", 60_000);
    folder.write("b/relisted", 60_000);
    let mut changes = changes(Vec::new());
    changes.files_open_for_writing.push(folder.path("a/log"));
    changes.relisted_folders.push(folder.path("b"));
    assert_same_as_new_scan(&updated(rescan(&baseline, &changes)), &folder);
}

#[test]
fn doubtful_histories_need_a_full_scan() {
    let folder = Folder::new();
    folder.write("a/file", 10);
    let baseline = scan(&folder);
    let root = folder.0.to_str().unwrap();
    for (path, flags, expected) in [
        (root, Flags::USER_DROPPED, Reason::UserDroppedEvents),
        (
            root,
            Flags::MUST_SCAN_SUBDIRECTORIES,
            Reason::EventHistoryUnavailable,
        ),
        (root, Flags::ITEM_RENAMED, Reason::ChangedScanRoot),
        ("/elsewhere/file", Flags::ITEM_CREATED, Reason::EventOutsideTarget),
    ] {
        let event = FileSystemEventRecord {
            path: path.to_owned(),
            flags,
            file_id: None,
        };
        assert_eq!(reason(rescan(&baseline, &changes(vec![event]))), expected);
    }
}

#[test]
fn a_new_scan_of_one_folder_takes_its_place() {
    let folder = Folder::new();
    folder.write("a/file", 40_000);
    fs::create_dir(folder.path("b")).unwrap();
    fs::hard_link(folder.path("a/file"), folder.path("b/link")).unwrap();
    let baseline = scan(&folder);
    // The other path of the file is outside the folder that is replaced.
    folder.write("a/file", 90_000);
    let contents = scan(&folder)
        .tree_store
        .subtree(&folder.path("a"), || Ok(()))
        .unwrap()
        .unwrap();
    let engine = engine();
    let rescan = IncrementalRescan::new(&engine, &baseline, &options(), never_cancelled()).unwrap();
    let outcome = rescan
        .replace_folder(&folder.path("a"), contents.clone(), Vec::new(), &mut |_| {})
        .unwrap()
        .unwrap();
    assert_same_as_new_scan(&updated(outcome), &folder);
    assert!(
        rescan
            .replace_folder(&folder.path("missing"), contents, Vec::new(), &mut |_| {})
            .unwrap()
            .is_none()
    );
}
