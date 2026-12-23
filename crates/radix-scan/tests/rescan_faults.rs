//! Quick rescans while folders fail, vanish or get swapped, and with links
//! between folders (the fault cases of `IncrementalScanServiceTests.swift`).

mod common;
mod hook_support;

use std::fs;
use std::io::Write as _;

use common::TempDir;
use hook_support::{
    Cancellation, HookFs, assert_same_tree, engine, healthy_scan, node, options, os_error, write,
};
use radix_core::Cancelled;
use radix_core::record::Timestamp;
use radix_core::snapshot::{ScanOptions, ScanSnapshot, now};
use radix_core::store::FileTreeStore;
use radix_fs::FileSystem;
use radix_fs::posix::PosixFileSystem;
use radix_scan::rescan::{
    Changes, FileSystemEventFlags as Flags, FileSystemEventRecord, IncrementalRescan,
    IncrementalRescanFallbackReason as Reason, Outcome,
};

/// Late enough that no file counts as recently written: the events alone tell.
fn changes(root: &TempDir, events: &[(&str, Flags)], relisted_folders: &[&str]) -> Changes {
    Changes {
        since: Timestamp::from_reference_seconds(now().since_reference_date + 1e6),
        events: events
            .iter()
            .map(|&(path, flags)| FileSystemEventRecord {
                path: root.join(path),
                flags,
                file_id: None,
            })
            .collect(),
        relisted_folders: relisted_folders.iter().map(|path| root.join(path)).collect(),
        files_open_for_writing: Vec::new(),
    }
}

fn rescan<F: FileSystem + 'static>(
    fs: F,
    baseline: &ScanSnapshot,
    options: &ScanOptions,
    changes: &Changes,
    cancellation: &Cancellation,
) -> Result<Outcome, Cancelled> {
    let engine = engine(fs);
    IncrementalRescan::new(
        &engine,
        baseline,
        options,
        std::sync::Arc::new(cancellation.check()),
    )?
    .run(changes, &mut |_| {})
}

fn healthy_rescan(baseline: &ScanSnapshot, options: &ScanOptions, changes: &Changes) -> Outcome {
    rescan(
        PosixFileSystem,
        baseline,
        options,
        changes,
        &Cancellation::default(),
    )
    .unwrap()
}

fn updated(outcome: Outcome) -> (FileTreeStore, Vec<radix_core::ScanWarning>) {
    match outcome {
        Outcome::Updated { tree, warnings } => (tree, warnings),
        other => panic!("expected a new tree, not {other:?}"),
    }
}

const MODIFIED: Flags = Flags::ITEM_MODIFIED;
const CREATED: Flags = Flags::ITEM_CREATED;

#[test]
fn an_unreadable_entry_is_read_again_without_a_full_scan() {
    let root = TempDir::new("rescan-metadata");
    for folder in ["Changed", "OtherChanged", "Untouched"] {
        write(&root, &format!("{folder}/payload.dat"), 1);
    }
    write(&root, "Changed/removed.dat", 1);
    write(&root, "Changed/excluded.dat", 1);
    let mut options = options();
    options.exclusion_patterns = vec!["Changed/excluded.dat".to_owned()];
    let baseline = healthy_scan(&root, &options);
    write(&root, "Changed/payload.dat", 8_192);
    write(&root, "OtherChanged/payload.dat", 4_096);
    fs::remove_file(root.join("Changed/removed.dat")).unwrap();

    let changed = root.join("Changed");
    let fs = HookFs::on_read(move |path, visit, _, batch| {
        if path == changed
            && visit == 1
            && let Some(batch) = batch
        {
            for entry in &mut batch.entries {
                entry.metadata = Err(libc::EIO);
            }
        }
        Ok(())
    });
    let changes = changes(
        &root,
        &[
            ("Changed/payload.dat", MODIFIED),
            ("OtherChanged/payload.dat", MODIFIED),
        ],
        &[],
    );
    let outcome = rescan(
        fs.clone(),
        &baseline,
        &options,
        &changes,
        &Cancellation::default(),
    );
    let (tree, warnings) = updated(outcome.unwrap());
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(fs.visits(&root.join("Changed")), 2);
    assert_eq!(fs.visits(&root.join("Untouched")), 0);
    assert_eq!(fs.visits(root.str()), 0);
    assert!(tree.node_by_id(&root.join("Changed/excluded.dat")).is_none());
    assert_same_tree(&tree, &healthy_scan(&root, &options).tree_store);
}

#[test]
fn a_failing_folder_keeps_what_could_be_read() {
    let root = TempDir::new("rescan-partial");
    for index in 0..3 {
        write(&root, &format!("Changed/payload-{index}.dat"), 1);
    }
    write(&root, "Untouched/payload.dat", 1);
    let baseline = healthy_scan(&root, &options());
    write(&root, "Changed/payload-0.dat", 8_192);
    let fs = HookFs::on_read(|_, _, batch_count, _| {
        if batch_count == 0 {
            Ok(())
        } else {
            Err(os_error(libc::EIO))
        }
    });
    let changes = changes(&root, &[("Changed/payload-0.dat", MODIFIED)], &[]);
    let outcome = rescan(fs, &baseline, &options(), &changes, &Cancellation::default());
    let (tree, warnings) = updated(outcome.unwrap());
    let changed = node(&tree, &root.join("Changed"));
    assert_eq!(changed.descendant_file_count, 3);
    assert!(!changed.is_self_accessible);
    assert_eq!(
        node(&tree, &root.join("Changed/payload-0.dat")).logical_size,
        8_192
    );
    assert_eq!(
        node(&tree, &root.join("Untouched/payload.dat")),
        node(&baseline.tree_store, &root.join("Untouched/payload.dat"))
    );
    assert!(!warnings.is_empty());
    assert!(
        warnings
            .iter()
            .all(|warning| warning.path == root.join("Changed"))
    );
}

#[test]
fn cancelling_during_a_failed_read_is_not_a_full_scan() {
    for cancel_on_visit in [1, 2] {
        let root = TempDir::new("rescan-cancel");
        write(&root, "Changed/payload.dat", 1);
        let baseline = healthy_scan(&root, &options());
        write(&root, "Changed/payload.dat", 2);
        let cancellation = Cancellation::default();
        let trigger = cancellation.clone();
        let fs = HookFs::on_read(move |_, visit, _, batch| {
            if visit == cancel_on_visit {
                trigger.cancel();
            }
            if let Some(batch) = batch {
                for entry in &mut batch.entries {
                    entry.metadata = Err(libc::EIO);
                }
            }
            Ok(())
        });
        let changes = changes(&root, &[("Changed/payload.dat", MODIFIED)], &[]);
        let outcome = rescan(fs.clone(), &baseline, &options(), &changes, &cancellation);
        assert!(matches!(outcome, Err(Cancelled)), "{outcome:?}");
        assert_eq!(fs.visits(&root.join("Changed")), cancel_on_visit);
        assert_eq!(fs.open_count(), 0);
    }
}

#[test]
fn a_folder_replaced_while_it_is_read_is_read_again() {
    let root = TempDir::new("rescan-replaced");
    write(&root, "Changed/old.dat", 1);
    let baseline = healthy_scan(&root, &options());
    let (changed, retired) = (root.join("Changed"), root.join("Retired"));
    let fs = HookFs::on_read(move |path, visit, batch_count, batch| {
        if path == changed && visit == 1 && batch_count == 0 {
            fs::rename(path, &retired).unwrap();
            fs::create_dir(path).unwrap();
            fs::write(format!("{path}/new.dat"), "x").unwrap();
            for entry in &mut batch.unwrap().entries {
                entry.metadata = Err(libc::EIO);
            }
        }
        Ok(())
    });
    let changes = changes(&root, &[("Changed/old.dat", MODIFIED)], &[]);
    let outcome = rescan(fs, &baseline, &options(), &changes, &Cancellation::default());
    let (tree, _) = updated(outcome.unwrap());
    assert!(tree.node_by_id(&root.join("Changed/old.dat")).is_none());
    assert_eq!(node(&tree, &root.join("Changed/new.dat")).logical_size, 1);
    assert_ne!(
        node(&tree, &root.join("Changed")).file_identity,
        node(&baseline.tree_store, &root.join("Changed")).file_identity
    );
}

#[test]
fn a_folder_that_vanished_is_left_out() {
    let root = TempDir::new("rescan-vanished");
    write(&root, "Changed/payload.dat", 1);
    write(&root, "Kept/payload.dat", 1);
    let baseline = healthy_scan(&root, &options());
    fs::remove_dir_all(root.join("Changed")).unwrap();
    let changes = changes(&root, &[("Changed", MODIFIED | Flags::ITEM_IS_DIRECTORY)], &[]);
    let (tree, _) = updated(healthy_rescan(&baseline, &options(), &changes));
    assert!(tree.node_by_id(&root.join("Changed")).is_none());
    node(&tree, &root.join("Kept/payload.dat"));
}

#[test]
fn a_folder_that_grew_is_grouped_only_by_the_next_full_scan() {
    let root = TempDir::new("rescan-grown");
    write(&root, "Parent/Candidate/before.dat", 1);
    let mut options = options();
    options.auto_summarize_min_file_count = Some(2);
    options.auto_summarize_max_average_file_size = Some(1_000_000);
    options.auto_summarize_min_depth_for_summarization = Some(2);
    let baseline = healthy_scan(&root, &options);
    let candidate = root.join("Parent/Candidate");
    assert!(!node(&baseline.tree_store, &candidate).is_auto_summarized);
    write(&root, "Parent/Candidate/after.dat", 1);
    let changes = changes(&root, &[("Parent/Candidate/after.dat", CREATED)], &[]);
    let (tree, _) = updated(healthy_rescan(&baseline, &options, &changes));
    let full = healthy_scan(&root, &options).tree_store;
    node(&tree, &root.join("Parent/Candidate/after.dat"));
    assert!(!node(&tree, &candidate).is_auto_summarized);
    assert!(node(&full, &candidate).is_auto_summarized);
    assert_eq!(tree.root().allocated_size, full.root().allocated_size);
}

#[test]
fn links_between_folders_count_once() {
    for (owner, changed) in [("", ""), (".app", ""), ("", ".app"), (".app", ".app")] {
        let root = TempDir::new("rescan-links");
        let (owner, changed) = (format!("A-Owner{owner}"), format!("Z-Changed{changed}"));
        write(&root, &format!("{owner}/shared.dat"), 16_384);
        fs::create_dir(root.join(&changed)).unwrap();
        fs::hard_link(
            root.join(&format!("{owner}/shared.dat")),
            root.join(&format!("{changed}/shared.dat")),
        )
        .unwrap();
        let baseline = healthy_scan(&root, &options());
        let new = format!("{changed}/new.dat");
        write(&root, &new, 1);
        let changes = changes(&root, &[(new.as_str(), CREATED)], &[]);
        let (tree, _) = updated(healthy_rescan(&baseline, &options(), &changes));
        assert_same_tree(&tree, &healthy_scan(&root, &options()).tree_store);
    }
}

#[test]
fn links_in_unrelated_packages_are_no_obstacle() {
    let root = TempDir::new("rescan-unrelated");
    for folder in ["Ordinary", "Opaque.app"] {
        write(&root, &format!("{folder}/first.dat"), 1);
        fs::hard_link(
            root.join(&format!("{folder}/first.dat")),
            root.join(&format!("{folder}/second.dat")),
        )
        .unwrap();
    }
    let baseline = healthy_scan(&root, &options());
    fs::File::open(root.join("Ordinary"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(100))
        .unwrap();
    let flags = Flags::ITEM_IS_DIRECTORY | Flags::ITEM_METADATA_MODIFIED;
    let changes = changes(&root, &[("Ordinary", flags)], &[]);
    let (tree, _) = updated(healthy_rescan(&baseline, &options(), &changes));
    assert_same_tree(&tree, &healthy_scan(&root, &options()).tree_store);
}

/// The rescan may give up, but must never show wrong sizes.
#[test]
fn links_into_packages_are_never_wrong() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Change {
        WriteHidden,
        CreateHidden,
        CreateVisible,
    }
    for change in [Change::WriteHidden, Change::CreateHidden, Change::CreateVisible] {
        let root = TempDir::new("rescan-package-links");
        fs::create_dir(root.join("Z.app")).unwrap();
        let (original, alias) = if change == Change::CreateVisible {
            ("Z.app/shared.dat", "A.dat")
        } else {
            ("A.dat", "Z.app/shared.dat")
        };
        let link = || fs::hard_link(root.join(original), root.join(alias)).unwrap();
        if change == Change::WriteHidden {
            write(&root, original, 0);
            link();
        } else {
            write(&root, original, 4_096);
        }
        let baseline = healthy_scan(&root, &options());
        let flags = if change == Change::WriteHidden {
            let mut file = fs::OpenOptions::new().write(true).open(root.join(alias)).unwrap();
            file.write_all(&[2; 32_768]).unwrap();
            MODIFIED
        } else {
            link();
            CREATED
        };
        let changes = changes(&root, &[(alias, flags)], &[]);
        match healthy_rescan(&baseline, &options(), &changes) {
            Outcome::Updated { tree, .. } => {
                assert_same_tree(&tree, &healthy_scan(&root, &options()).tree_store);
            }
            Outcome::NeedsFullScan(required) => {
                assert_eq!(
                    required.reason,
                    Reason::SharedAllocationTopologyChanged,
                    "{change:?}"
                );
            }
            Outcome::Unchanged => panic!("{change:?} was missed"),
        }
    }
}

#[test]
fn a_relisted_folder_shows_what_left_it() {
    let root = TempDir::new("rescan-moved");
    let outside = TempDir::new("rescan-moved-outside");
    write(&root, "Source/moved.dat", 16_384);
    write(&root, "Stable/stable.dat", 1);
    let baseline = healthy_scan(&root, &options());
    fs::rename(root.join("Source/moved.dat"), outside.join("moved.dat")).unwrap();
    let changes = changes(&root, &[], &["Source"]);
    let (tree, _) = updated(healthy_rescan(&baseline, &options(), &changes));
    assert_eq!(tree.root().descendant_file_count, 1);
    assert_same_tree(&tree, &healthy_scan(&root, &options()).tree_store);
}

#[test]
fn a_replaced_folder_is_relisted_as_the_new_one() {
    let root = TempDir::new("rescan-parent");
    let outside = TempDir::new("rescan-parent-outside");
    write(&root, "Source/old.dat", 1);
    let baseline = healthy_scan(&root, &options());
    fs::rename(root.join("Source"), outside.join("Source")).unwrap();
    write(&root, "Source/new.dat", 1);
    let changes = changes(&root, &[], &["Source"]);
    let (tree, _) = updated(healthy_rescan(&baseline, &options(), &changes));
    assert!(tree.node_by_id(&root.join("Source/old.dat")).is_none());
    node(&tree, &root.join("Source/new.dat"));
}

#[test]
fn a_link_that_leaves_the_scan_needs_a_full_one() {
    let root = TempDir::new("rescan-link-leaves");
    let outside = TempDir::new("rescan-link-outside");
    write(&root, "Source/shared.dat", 16_384);
    fs::create_dir(root.join("Other")).unwrap();
    fs::hard_link(root.join("Source/shared.dat"), root.join("Other/shared.dat")).unwrap();
    let baseline = healthy_scan(&root, &options());
    fs::rename(root.join("Source/shared.dat"), outside.join("shared.dat")).unwrap();
    let changes = changes(&root, &[], &["Source"]);
    match healthy_rescan(&baseline, &options(), &changes) {
        Outcome::NeedsFullScan(required) => {
            assert_eq!(required.reason, Reason::SharedAllocationTopologyChanged);
        }
        other => panic!("expected a full scan, not {other:?}"),
    }
}

#[test]
fn a_new_link_is_followed_without_events() {
    let root = TempDir::new("rescan-new-link");
    write(&root, "Other/shared.dat", 16_384);
    fs::create_dir(root.join("Source")).unwrap();
    let baseline = healthy_scan(&root, &options());
    fs::hard_link(root.join("Other/shared.dat"), root.join("Source/shared.dat")).unwrap();
    let changes = changes(&root, &[], &["Source"]);
    let (tree, _) = updated(healthy_rescan(&baseline, &options(), &changes));
    assert_same_tree(&tree, &healthy_scan(&root, &options()).tree_store);
}
