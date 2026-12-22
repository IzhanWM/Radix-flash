//! The FSEvents provider against the real journal (ports of the
//! `DarwinFileSystemEventHistoryProvider` tests in
//! `IncrementalScanServiceTests.swift`).
#![cfg(target_os = "macos")]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use radix_core::Cancelled;
use radix_core::snapshot::{ScanIncrementalCheckpoint, ScanOptions, ScanTarget, ScanTargetKind};
use radix_fs::macos::MacFileSystem;
use radix_platform::FsEventHistoryProvider;
use radix_scan::engine::{ScanDirectoryMaterialization, ScanEngine};
use radix_scan::incremental::{
    FileSystemEventFlags, FileSystemEventHistory, FileSystemEventHistoryError,
    FileSystemEventHistoryProvider, IncrementalScanService,
};
use radix_scan::summary::SharedCancellationCheck;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = PathBuf::from(format!(
            "/tmp/radix-history-{}-{}",
            std::process::id(),
            radix_core::snapshot::new_snapshot_id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// Swift `incrementalHistoryContaining`: the journal lags behind the
/// change, so read until it has every path.
fn history_containing(
    paths: &[&Path],
    root: &Path,
    since: &ScanIncrementalCheckpoint,
) -> FileSystemEventHistory {
    let provider = FsEventHistoryProvider::default();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let through = provider.current_checkpoint(text(root)).unwrap();
        let history = provider.history(text(root), since, &through, &|| Ok(())).unwrap();
        if paths
            .iter()
            .all(|path| history.events.iter().any(|event| event.path == text(path)))
        {
            return history;
        }
        assert!(Instant::now() < deadline, "missing {paths:?} in {history:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn history_includes_a_file_created_after_the_checkpoint() {
    let fixture = Fixture::new();
    let since = FsEventHistoryProvider::default()
        .current_checkpoint(text(&fixture.0))
        .unwrap();
    assert!(since.event_id > 0);
    assert_eq!(since.volume_uuid.len(), 36);

    let created = fixture.0.join("created.dat");
    fs::write(&created, [1]).unwrap();
    let history = history_containing(&[&created], &fixture.0, &since);
    assert!(history.events.iter().any(|event| {
        event.path == text(&created)
            && event
                .flags
                .contains(FileSystemEventFlags::ITEM_CREATED | FileSystemEventFlags::ITEM_IS_FILE)
    }));
}

#[test]
fn renames_keep_both_ends_in_every_spelling_of_the_folder() {
    for parent in [
        "/tmp",
        "/private/tmp",
        "/System/Volumes/Data/private/tmp",
        "symlink",
    ] {
        let fixture = Fixture::new();
        let root = if parent == "symlink" {
            let physical = fixture.0.join("physical");
            fs::create_dir(&physical).unwrap();
            let alias = fixture.0.join("alias");
            std::os::unix::fs::symlink(&physical, &alias).unwrap();
            alias
        } else {
            Path::new(parent).join(fixture.0.file_name().unwrap())
        };
        let (source, destination) = (root.join("before.dat"), root.join("after.dat"));
        fs::write(&source, [1]).unwrap();
        // Let the creation reach the journal before the checkpoint.
        std::thread::sleep(Duration::from_secs(1));
        let since = FsEventHistoryProvider::default()
            .current_checkpoint(text(&root))
            .unwrap();
        fs::rename(&source, &destination).unwrap();
        let history = history_containing(&[&source, &destination], &root, &since);
        for path in [&source, &destination] {
            assert!(
                history.events.iter().any(|event| event.path == text(path)
                    && event.flags.contains(FileSystemEventFlags::ITEM_RENAMED)),
                "{parent}: {path:?}"
            );
        }
    }
}

#[test]
fn unusable_targets_and_ranges_are_refused() {
    let fixture = Fixture::new();
    let provider = FsEventHistoryProvider::default();
    let file = fixture.0.join("file");
    fs::write(&file, [1]).unwrap();
    assert!(matches!(
        provider.current_checkpoint(text(&file)),
        Err(FileSystemEventHistoryError::TargetIsNotDirectory(_))
    ));
    assert!(matches!(
        provider.current_checkpoint(text(&fixture.0.join("missing"))),
        Err(FileSystemEventHistoryError::TargetUnavailable(_))
    ));

    let root = text(&fixture.0);
    let through = provider.current_checkpoint(root).unwrap();
    let at = |event_id| ScanIncrementalCheckpoint {
        event_id,
        ..through.clone()
    };
    let read = |since: &ScanIncrementalCheckpoint| provider.history(root, since, &through, &|| Ok(()));
    assert!(read(&through).unwrap().events.is_empty());
    assert_eq!(
        read(&at(through.event_id + 1)),
        Err(FileSystemEventHistoryError::EventIdRolledBack)
    );
    assert_eq!(
        read(&at(0)),
        Err(FileSystemEventHistoryError::InvalidCheckpointRange)
    );
    let elsewhere = ScanIncrementalCheckpoint {
        volume_uuid: "other".to_owned(),
        ..through.clone()
    };
    assert_eq!(read(&elsewhere), Err(FileSystemEventHistoryError::VolumeChanged));
    assert_eq!(
        provider.history(root, &at(1), &through, &|| Err(Cancelled)),
        Err(FileSystemEventHistoryError::Cancelled)
    );
}

/// A scan records a checkpoint, and a rescan from it sees a file's growth.
#[test]
fn rescan_from_a_recorded_checkpoint_sees_file_growth() {
    let fixture = Fixture::new();
    let folder = fixture.0.join("folder");
    fs::create_dir(&folder).unwrap();
    let file = folder.join("growing.dat");
    fs::write(&file, vec![1; 4096]).unwrap();
    std::thread::sleep(Duration::from_secs(1));

    let service = IncrementalScanService::new(
        ScanEngine::new(Arc::new(MacFileSystem)).with_metadata_loader(radix_platform::scan_metadata_loader()),
        radix_platform::event_history_provider(),
    );
    let check: SharedCancellationCheck = Arc::new(|| Ok(()));
    let target = ScanTarget::from_path(text(&fixture.0), Some(ScanTargetKind::Folder), None);
    let options = ScanOptions::default();
    let baseline = service
        .scan(
            &target,
            &options,
            ScanDirectoryMaterialization::Automatic,
            &mut |_| {},
            &check,
        )
        .unwrap();
    let since = baseline.incremental_checkpoint.clone().unwrap();

    fs::write(&file, vec![2; 1024 * 1024]).unwrap();
    history_containing(&[&file], &fixture.0, &since);
    let no_relists: &[&str] = &[];
    let updated = service
        .rescan(&target, &options, &baseline, no_relists, &mut |_| {}, &check)
        .unwrap();
    let node = updated.tree_store.node_by_id(text(&file)).unwrap();
    assert_eq!(node.logical_size, 1024 * 1024);
    assert!(updated.incremental_checkpoint.unwrap().event_id > since.event_id);
}
