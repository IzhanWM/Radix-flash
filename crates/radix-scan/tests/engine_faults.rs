//! Whole scans while folders fail, vanish, get swapped or the scan is
//! cancelled (the fault cases of `ScanEngineTests.swift` and
//! `ScanEngineWorkerCompletenessTests.swift`).

mod common;
mod hook_support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use common::TempDir;
use hook_support::{
    Cancellation, HookFs, Moment, assert_same_tree, engine, healthy_scan, node, options, os_error, scan,
    target, write,
};
use radix_core::record::WarningCategory;
use radix_fs::posix::PosixFileSystem;
use radix_scan::ScanError;
use radix_scan::engine::{ScanProgressEvent, ShallowListingError};
use radix_scan::summary::AtomicSummaryWorkerObserver;

fn warned_paths(warnings: &[radix_core::ScanWarning]) -> BTreeSet<&str> {
    warnings.iter().map(|warning| warning.path.as_str()).collect()
}

/// Every folder returns its first entries and then fails.
fn failing_listings() -> HookFs {
    HookFs::on_read(|_, _, batch_count, _| {
        if batch_count == 0 {
            Ok(())
        } else {
            Err(os_error(libc::EIO))
        }
    })
}

#[test]
fn a_failed_listing_keeps_the_entries_already_read() {
    let root = TempDir::new("partial");
    for index in 0..3 {
        write(&root, &format!("Child/payload-{index}.bin"), 1_000);
    }
    let snapshot = scan(&engine(failing_listings()), &root, &options());
    let child = node(&snapshot.tree_store, &root.join("Child"));
    assert_eq!(child.descendant_file_count, 3);
    assert!(!child.is_self_accessible && !child.is_accessible);
    for index in 0..3 {
        node(
            &snapshot.tree_store,
            &root.join(&format!("Child/payload-{index}.bin")),
        );
    }
    assert_eq!(
        warned_paths(&snapshot.scan_warnings),
        BTreeSet::from([root.str(), &root.join("Child")])
    );
}

#[test]
fn a_shallow_listing_rejects_a_partial_one() {
    let root = TempDir::new("shallow");
    write(&root, "payload.bin", 1);
    let result = engine(failing_listings()).shallow_directory_listing(
        root.str(),
        &target(&root),
        &options(),
        None,
        || Ok(()),
    );
    assert!(
        matches!(result, Err(ShallowListingError::Incomplete)),
        "{result:?}"
    );
}

#[test]
fn an_unreadable_child_keeps_its_siblings() {
    let root = TempDir::new("child-metadata");
    write(&root, "Readable/nested.txt", 6);
    write(&root, "visible.txt", 7);
    fs::create_dir(root.join("Locked")).unwrap();
    let root_path = root.str().to_owned();
    let fs = HookFs::on_read(move |path, _, _, batch| {
        if path == root_path
            && let Some(batch) = batch
        {
            for entry in &mut batch.entries {
                if entry.name.as_str() == "Locked" {
                    entry.metadata = Err(libc::EACCES);
                }
            }
        }
        Ok(())
    });
    let snapshot = scan(&engine(fs), &root, &options());
    let tree = &snapshot.tree_store;
    assert_eq!(tree.child_count(None), 3);
    assert_eq!(tree.root().descendant_file_count, 2);
    node(tree, &root.join("Readable/nested.txt"));
    assert!(node(tree, &root.join("visible.txt")).is_accessible);
    let locked = node(tree, &root.join("Locked"));
    assert!(locked.is_directory && !locked.is_accessible);
    assert!(!tree.contains_children(Some(&locked.id)));
    let warning = snapshot
        .scan_warnings
        .iter()
        .find(|warning| warning.path == locked.id)
        .unwrap();
    assert_eq!(warning.category, WarningCategory::PermissionDenied);
}

#[test]
fn a_package_with_an_unreadable_folder_says_so() {
    let root = TempDir::new("package");
    write(&root, "Locked.app/Contents/MacOS/Binary", 6);
    write(&root, "Locked.app/Contents/Private/Secret.dat", 6);
    write(&root, "other", 1);
    let fs = HookFs::on_open(|path, _| {
        if path.ends_with("/Private") {
            Err(os_error(libc::EACCES))
        } else {
            Ok(())
        }
    });
    let snapshot = scan(&engine(fs), &root, &options());
    let package = node(&snapshot.tree_store, &root.join("Locked.app"));
    assert!(package.is_package && !package.is_accessible);
    assert_eq!(package.descendant_file_count, 1);
    assert_eq!(
        warned_paths(&snapshot.scan_warnings),
        BTreeSet::from([root.join("Locked.app/Contents/Private").as_str()])
    );
    assert_eq!(snapshot.aggregate_stats().file_count, 2);
}

/// Replaces `child` once, just before a scan opens it.
fn swapping(child: String, swap: impl Fn(&Path) + Send + Sync + 'static) -> HookFs {
    let is_swapped = Mutex::new(false);
    HookFs::on_open(move |path, _| {
        let mut is_swapped = is_swapped.lock().unwrap();
        if path == child && !*is_swapped {
            *is_swapped = true;
            swap(Path::new(path));
        }
        Ok(())
    })
}

#[test]
fn a_folder_swapped_for_a_link_is_not_followed() {
    let root = TempDir::new("swap-link");
    let outside = TempDir::new("swap-outside");
    fs::create_dir(root.join("Child")).unwrap();
    write(&outside, "outside.bin", 1);
    write(&root, "sibling", 1);
    let destination = outside.str().to_owned();
    let fs = swapping(root.join("Child"), move |child| {
        fs::remove_dir(child).unwrap();
        symlink(&destination, child).unwrap();
    });
    let snapshot = scan(&engine(fs.clone()), &root, &options());
    let tree = &snapshot.tree_store;
    assert!(!node(tree, &root.join("Child")).is_accessible);
    assert!(tree.node_by_id(&root.join("Child/outside.bin")).is_none());
    assert!(tree.node_by_id(&outside.join("outside.bin")).is_none());
    node(tree, &root.join("sibling"));
    assert!(warned_paths(&snapshot.scan_warnings).contains(root.join("Child").as_str()));
    assert_eq!(fs.open_count(), 0);
}

#[test]
fn a_folder_swapped_for_another_is_not_read() {
    // Opening it by path, after running out of descriptors, must notice, too.
    for runs_out in [false, true] {
        let root = TempDir::new("swap-folder");
        let spare = TempDir::new("swap-spare");
        write(&root, "Child/original.bin", 1);
        let (child, retired) = (root.join("Child"), spare.join("Retired"));
        let is_swapped = Mutex::new(false);
        let fs = HookFs::on_open(move |path, moment| {
            if path != child {
                return Ok(());
            }
            let mut is_swapped = is_swapped.lock().unwrap();
            if !*is_swapped {
                *is_swapped = true;
                fs::rename(path, &retired).unwrap();
                fs::create_dir(path).unwrap();
                fs::write(format!("{path}/intruder.bin"), "x").unwrap();
            }
            if runs_out && moment == Moment::OpenChild {
                return Err(os_error(libc::EMFILE));
            }
            Ok(())
        });
        let snapshot = scan(&engine(fs), &root, &options());
        let tree = &snapshot.tree_store;
        assert!(Path::new(&root.join("Child/intruder.bin")).exists());
        assert!(!node(tree, &root.join("Child")).is_accessible);
        assert!(tree.node_by_id(&root.join("Child/intruder.bin")).is_none());
        assert!(warned_paths(&snapshot.scan_warnings).contains(root.join("Child").as_str()));
    }
}

#[test]
fn a_folder_that_vanishes_keeps_its_siblings() {
    let root = TempDir::new("vanish");
    write(&root, "Child/file", 1);
    write(&root, "Sibling/file", 1);
    let fs = swapping(root.join("Child"), |child| fs::remove_dir_all(child).unwrap());
    let snapshot = scan(&engine(fs), &root, &options());
    let tree = &snapshot.tree_store;
    assert!(snapshot.is_complete);
    node(tree, &root.join("Sibling/file"));
    assert!(tree.node_by_id(&root.join("Child/file")).is_none());
    assert_eq!(tree.root().descendant_file_count, 1);
    assert_eq!(
        warned_paths(&snapshot.scan_warnings),
        BTreeSet::from([root.join("Child").as_str()])
    );
}

#[test]
fn few_descriptors_give_the_same_scan() {
    let root = TempDir::new("budget");
    for branch in 0..8 {
        write(
            &root,
            &format!("Branch-{branch}/Nested/Deep/payload.bin"),
            branch + 1,
        );
    }
    let mut options = options();
    options.auto_summarize_directories = false;
    options.directory_traversal_worker_limit = Some(4);
    let expected = healthy_scan(&root, &options);
    for budget in [1, 2] {
        let fs = HookFs::on_open(|_, _| Ok(()));
        let engine = engine(fs.clone()).with_max_open_descriptor_count(budget);
        let snapshot = scan(&engine, &root, &options);
        assert_same_tree(&snapshot.tree_store, &expected.tree_store);
        // The budget holds for folders that stay open; `descriptor_pool.rs` tests it.
        // Without a place there, each worker opens the folder it reads by path.
        assert!(
            (1..=budget + 4).contains(&fs.peak_count()),
            "{} open at once",
            fs.peak_count()
        );
        assert_eq!(fs.open_count(), 0);
    }
}

#[test]
fn single_entry_batches_keep_siblings_and_links() {
    let root = TempDir::new("batches");
    write(&root, "First/café.dat", 4_096);
    write(&root, "Second/ordinary.dat", 128);
    fs::hard_link(root.join("First/café.dat"), root.join("Second/hard-link.dat")).unwrap();
    symlink(root.join("First/café.dat"), root.join("First/alias.dat")).unwrap();
    let mut options = options();
    options.auto_summarize_directories = false;
    options.directory_traversal_worker_limit = Some(4);
    let snapshot = scan(&engine(PosixFileSystem).with_leaf_batch_limit(1), &root, &options);
    let tree = &snapshot.tree_store;
    assert_eq!(tree.child_count(Some(&root.join("First"))), 2);
    assert_eq!(tree.child_count(Some(&root.join("Second"))), 2);
    let (owner, link) = (
        node(tree, &root.join("First/café.dat")),
        node(tree, &root.join("Second/hard-link.dat")),
    );
    assert!(owner.allocated_size > 0 && link.allocated_size == 0);
    assert_eq!((owner.logical_size, link.logical_size), (4_096, 4_096));
    assert!(node(tree, &root.join("First/alias.dat")).is_symbolic_link);
    assert!(snapshot.scan_warnings.is_empty());
}

#[test]
fn cancelling_closes_every_folder() {
    let root = TempDir::new("cancel-open");
    write(&root, "Child/payload.bin", 1);
    write(&root, "Other/payload.bin", 1);
    let cancellation = Cancellation::default();
    let trigger = cancellation.clone();
    let fs = HookFs::on_open(move |_, moment| {
        if moment == Moment::OpenChild {
            trigger.cancel();
        }
        Ok(())
    });
    let result = engine(fs.clone()).scan(&target(&root), &options(), |_| {}, cancellation.check());
    assert!(matches!(result, Err(ScanError::Cancelled)), "{result:?}");
    assert!(fs.peak_count() >= 1);
    assert_eq!(fs.open_count(), 0);
}

#[test]
fn cancelling_while_a_folder_is_read_does_not_spoil_the_next_scan() {
    let root = TempDir::new("cancel-read");
    for index in 0..32 {
        write(&root, &format!("payload-{index}"), 1);
    }
    let cancellation = Cancellation::default();
    let trigger = cancellation.clone();
    let engine = engine(HookFs::on_read(move |_, visit, _, _| {
        if visit == 1 {
            trigger.cancel();
        }
        Ok(())
    }));
    let result = engine.scan(&target(&root), &options(), |_| {}, cancellation.check());
    assert!(matches!(result, Err(ScanError::Cancelled)), "{result:?}");
    assert_eq!(scan(&engine, &root, &options()).aggregate_stats().file_count, 32);
}

#[test]
fn cancelling_stops_the_reading_of_packages() {
    let root = TempDir::new("cancel-package");
    for index in 0..32 {
        write(
            &root,
            &format!("Large.app/Contents/{}/payload-{index}", index % 4),
            1,
        );
    }
    let cancellation = Cancellation::default();
    let (trigger, active, started) = (
        cancellation.clone(),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );
    let (starting, finishing, count) = (Arc::clone(&active), Arc::clone(&active), Arc::clone(&started));
    let observer = AtomicSummaryWorkerObserver::new(
        move |_, _| {
            starting.fetch_add(1, Ordering::SeqCst);
            count.fetch_add(1, Ordering::SeqCst);
            trigger.cancel();
        },
        move |_, _| {
            finishing.fetch_sub(1, Ordering::SeqCst);
        },
    );
    let engine = engine(PosixFileSystem).with_summary_worker_observer(Some(observer));
    let result = engine.scan(&target(&root), &options(), |_| {}, cancellation.check());
    assert!(matches!(result, Err(ScanError::Cancelled)), "{result:?}");
    assert!(started.load(Ordering::SeqCst) > 0);
    assert_eq!(active.load(Ordering::SeqCst), 0);
    let snapshot = scan(&engine, &root, &options());
    assert_eq!(snapshot.aggregate_stats().file_count, 32);
}

/// Cancels from a progress report while another worker is held up.
#[test]
fn cancelling_from_a_progress_report_does_not_deadlock() {
    let root = TempDir::new("cancel-progress");
    write(&root, "Sample.app/First/payload.dat", 1);
    write(&root, "Sample.app/Second/payload.dat", 1);
    let cancellation = Cancellation::default();
    let (release, released) = mpsc::channel::<()>();
    let (released, held) = (Mutex::new(released), AtomicUsize::new(0));
    let observer = AtomicSummaryWorkerObserver::new(
        move |_, path| {
            // Hold the first subfolder until the other one was reported.
            if !path.ends_with(".app") && held.fetch_add(1, Ordering::SeqCst) == 0 {
                let _ = released.lock().unwrap().recv_timeout(Duration::from_secs(10));
            }
        },
        |_, _| {},
    );
    let engine = engine(PosixFileSystem)
        .with_summary_worker_observer(Some(observer))
        .with_summary_progress_emission_interval(Duration::ZERO);
    let mut options = options();
    options.atomic_summary_worker_limit = Some(2);
    let (done, finished) = mpsc::channel();
    let (target, trigger, check) = (target(&root), cancellation.clone(), cancellation.check());
    std::thread::spawn(move || {
        let mut release = Some(release);
        let result = engine.scan(
            &target,
            &options,
            |event| {
                if let ScanProgressEvent::Progress(metrics) = event
                    && metrics.current_path.ends_with("/payload.dat")
                {
                    trigger.cancel();
                    release = None;
                }
            },
            check,
        );
        let _ = done.send(result.map(|_| ()));
    });
    let result = finished
        .recv_timeout(Duration::from_secs(8))
        .expect("the scan must end");
    assert!(matches!(result, Err(ScanError::Cancelled)), "{result:?}");
}

#[test]
fn a_scan_finishes_while_a_cancelled_one_is_still_blocked() {
    let blocked_root = TempDir::new("blocked");
    let root = TempDir::new("follow-up");
    write(&blocked_root, "file", 1);
    write(&root, "file", 1);
    let (entered_sender, entered) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let (entered_sender, released) = (Mutex::new(entered_sender), Mutex::new(released));
    let blocked_path = blocked_root.str().to_owned();
    let engine = engine(HookFs::on_read(move |path, _, batch_count, _| {
        if path == blocked_path && batch_count == 0 {
            entered_sender.lock().unwrap().send(()).unwrap();
            let _ = released.lock().unwrap().recv_timeout(Duration::from_secs(10));
        }
        Ok(())
    }));
    let cancellation = Cancellation::default();
    std::thread::scope(|scope| {
        let blocked =
            scope.spawn(|| engine.scan(&target(&blocked_root), &options(), |_| {}, cancellation.check()));
        entered.recv_timeout(Duration::from_secs(10)).unwrap();
        cancellation.cancel();
        assert_eq!(scan(&engine, &root, &options()).aggregate_stats().file_count, 1);
        drop(release);
        let result = blocked.join().unwrap();
        assert!(matches!(result, Err(ScanError::Cancelled)), "{result:?}");
    });
}

/// Compares scans with what the file system itself says, item by item.
#[test]
fn any_number_of_workers_finds_everything() {
    let root = TempDir::new("workers");
    for branch in 0..24 {
        fs::create_dir_all(root.join(&format!("branch-{branch:02}/nested/empty"))).unwrap();
        for file in 0..4 {
            write(
                &root,
                &format!("branch-{branch:02}/file-{file}.bin"),
                32 + branch * 5 + file,
            );
        }
        write(
            &root,
            &format!("branch-{branch:02}/nested/payload.bin"),
            40 + branch,
        );
    }
    for file in 0..2_113 {
        write(&root, &format!("wide/leaf-{file:04}.bin"), 32 + file % 113);
    }
    for name in [".hidden.bin", "percent%20literal.bin", "文件-🙂 space.bin"] {
        write(&root, name, 50);
    }
    fn walk(folder: &Path, found: &mut BTreeMap<String, (bool, i64, i64, u64)>) {
        let status = fs::symlink_metadata(folder).unwrap();
        found.insert(
            folder.to_str().unwrap().to_owned(),
            (
                status.is_dir(),
                i64::try_from(status.len()).unwrap(),
                i64::try_from(status.blocks()).unwrap() * 512,
                status.ino(),
            ),
        );
        if status.is_dir() {
            for entry in fs::read_dir(folder).unwrap() {
                walk(&entry.unwrap().path(), found);
            }
        }
    }
    let mut expected = BTreeMap::new();
    walk(root.path(), &mut expected);

    let mut first: Option<radix_core::snapshot::ScanSnapshot> = None;
    for workers in [1, 5, 12, 16, 16, 12, 5] {
        let mut options = options();
        options.treat_packages_as_directories = true;
        options.auto_summarize_directories = false;
        options.atomic_summary_worker_limit = Some(1);
        options.directory_classification_worker_limit = Some(1);
        options.directory_traversal_worker_limit = Some(workers);
        let snapshot = healthy_scan(&root, &options);
        let tree = &snapshot.tree_store;
        assert!(snapshot.is_complete && snapshot.scan_warnings.is_empty());
        assert_eq!(tree.node_count(), expected.len());
        let (mut logical_size, mut allocated_size) = (0, 0);
        for (path, &(is_directory, size, allocated, inode)) in &expected {
            let found = node(tree, path);
            assert_eq!(found.is_directory, is_directory, "{path}");
            assert!(
                matches!(
                    &found.file_identity,
                    Some(radix_core::FileIdentity::FileSystem { inode: found, .. }) if *found == inode
                ),
                "{path}"
            );
            if !is_directory {
                assert_eq!(
                    (found.logical_size, found.allocated_size),
                    (size, allocated),
                    "{path}"
                );
                logical_size += size;
                allocated_size += allocated;
            }
            if path != root.str() {
                let parent = Path::new(path).parent().unwrap().to_str();
                assert_eq!(tree.parent_id(path), parent, "{path}");
            }
        }
        let stats = snapshot.aggregate_stats();
        assert_eq!(
            (stats.total_logical_size, stats.total_allocated_size),
            (logical_size, allocated_size)
        );
        assert_eq!(stats.inaccessible_item_count, 0);
        match &first {
            Some(first) => assert_same_tree(tree, &first.tree_store),
            None => first = Some(snapshot),
        }
    }
}
