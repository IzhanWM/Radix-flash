//! Port of `RadixCoreTests/ScanComparisonServiceTests.swift`, plus the parts of
//! `ScanComparisonBrowserModelTests.swift` that only exercise the comparison
//! query and projection types.
//!
//! Not ported:
//! - `testLegacyRenameMatchesCurrentScanAndArchive`: needs the scan engine,
//!   the metadata loader, archive export/import and a real file system.
//! - `ScanComparisonSetupTests.swift` (all tests): `ScanComparisonSetup` and
//!   `ScanComparisonCandidate` are app view-model types that are not ported.
//! - `ScanComparisonBrowserModelTests.swift`, except the two tests adapted at
//!   the end: they test `ScanComparisonBrowserModel` (refresh scheduling,
//!   debouncing, cancellation, selection), which is not ported.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use radix_core::cancel::never;
use radix_core::comparison::*;
use radix_core::snapshot::{ScanOptions, ScanSnapshot, ScanTarget, ScanTargetKind, SnapshotSpec, now};
use radix_core::store::FileTreeStore;
use radix_core::{
    CloneIdentity, DirectorySpec, FileIdentity, FileNodeRecord, RecordSpec, ResourceEvidence, ScanWarning,
    WarningCategory,
};

use ScanComparisonChangeKind::{Added, Grew, Moved, Removed, Shrank};

// MARK: - Fixtures (Swift `TestFixtures.swift`)

fn file_spec(id: &str, name: &str, size: i64) -> RecordSpec {
    RecordSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: name.to_owned(),
        is_directory: false,
        allocated_size: size,
        logical_size: size,
        descendant_file_count: 1,
        ..RecordSpec::default()
    }
}

fn file(id: &str, name: &str, size: i64) -> FileNodeRecord {
    FileNodeRecord::new(file_spec(id, name, size))
}

fn file_with_identity(id: &str, name: &str, size: i64, identity: FileIdentity) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        file_identity: Some(identity),
        ..file_spec(id, name, size)
    })
}

/// `makeTestFileNode` with the shared-allocation parameters.
#[allow(clippy::too_many_arguments)]
fn shared_file(
    id: &str,
    name: &str,
    size: i64,
    unduplicated: i64,
    data: Option<i64>,
    identity: FileIdentity,
    link_count: u64,
    clone: Option<CloneIdentity>,
) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        unduplicated_allocated_size: Some(unduplicated),
        data_allocated_size: data,
        file_identity: Some(identity),
        link_count,
        clone_identity: clone,
        ..file_spec(id, name, size)
    })
}

fn directory_spec(id: &str, name: &str) -> DirectorySpec {
    DirectorySpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: name.to_owned(),
        last_modified: None,
        file_identity: None,
        link_count: 1,
        is_package: false,
        is_accessible: true,
    }
}

fn directory(id: &str, name: &str, children: &[FileNodeRecord]) -> FileNodeRecord {
    FileNodeRecord::directory(directory_spec(id, name), children)
}

fn directory_with_identity(
    id: &str,
    name: &str,
    children: &[FileNodeRecord],
    identity: FileIdentity,
) -> FileNodeRecord {
    FileNodeRecord::directory(
        DirectorySpec {
            file_identity: Some(identity),
            ..directory_spec(id, name)
        },
        children,
    )
}

fn summarized_directory(id: &str, name: &str, size: i64) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: name.to_owned(),
        is_directory: true,
        allocated_size: size,
        logical_size: size,
        descendant_file_count: 100,
        is_auto_summarized: true,
        ..RecordSpec::default()
    })
}

/// A plain directory record with explicit totals (Swift `FileNodeRecord(...)`).
fn raw_directory(id: &str, name: &str, size: i64, descendant_file_count: i64) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: name.to_owned(),
        is_directory: true,
        allocated_size: size,
        logical_size: size,
        descendant_file_count,
        ..RecordSpec::default()
    })
}

fn store(root: &FileNodeRecord, children: &[(&str, &[FileNodeRecord])]) -> FileTreeStore {
    let children_by_id: HashMap<String, Vec<FileNodeRecord>> = children
        .iter()
        .map(|(id, children)| ((*id).to_owned(), children.to_vec()))
        .collect();
    FileTreeStore::from_children(root.clone(), &children_by_id)
}

fn snapshot_with(
    store: FileTreeStore,
    warnings: Vec<ScanWarning>,
    options: Option<ScanOptions>,
) -> ScanSnapshot {
    let target = ScanTarget::from_path(&store.root().path, None, None);
    ScanSnapshot::new(SnapshotSpec {
        scan_options: options,
        ..SnapshotSpec::new(target, store, now(), Some(now()), warnings, true)
    })
}

fn snapshot(store: FileTreeStore) -> ScanSnapshot {
    snapshot_with(store, Vec::new(), None)
}

/// A root directory holding `files` directly.
fn flat_snapshot(root_path: &str, files: &[FileNodeRecord], warnings: Vec<ScanWarning>) -> ScanSnapshot {
    let root = directory(
        root_path,
        root_path.rsplit('/').next().unwrap_or(root_path),
        files,
    );
    snapshot_with(store(&root, &[(root_path, files)]), warnings, None)
}

/// Swift `cloneSnapshot`.
fn clone_snapshot(files: &[FileNodeRecord]) -> ScanSnapshot {
    flat_snapshot("/root", files, Vec::new())
}

fn compare(before: &ScanSnapshot, after: &ScanSnapshot) -> ScanComparison {
    ScanComparisonService::new()
        .compare(before, after, never)
        .expect("not cancelled")
}

fn warning(path: &str) -> ScanWarning {
    ScanWarning::new(path, "Permission denied", WarningCategory::PermissionDenied)
}

fn kinds(kinds: &[ScanComparisonChangeKind]) -> HashSet<ScanComparisonChangeKind> {
    kinds.iter().copied().collect()
}

fn relative_paths(comparison: &ScanComparison) -> Vec<&str> {
    comparison
        .rows
        .iter()
        .map(|row| row.relative_path.as_str())
        .collect()
}

fn row_kinds(comparison: &ScanComparison) -> Vec<ScanComparisonChangeKind> {
    comparison.rows.iter().map(|row| row.kind).collect()
}

/// `FileIdentity(device:inode:volumeToken:)`.
fn native_identity(device: u64, inode: u64, volume_token: Option<u64>) -> FileIdentity {
    FileIdentity::FileSystem {
        device,
        inode,
        resource_evidence: volume_token.map(ResourceEvidence::VolumeToken),
        birth_time: None,
    }
}

/// Swift `resourceIdentity(fileID:volumeToken:)`: the 16-byte Darwin encoding.
fn resource_identity(file_id: u64, volume_token: u64) -> FileIdentity {
    let mut data = file_id.to_le_bytes().to_vec();
    data.extend_from_slice(&volume_token.to_le_bytes());
    FileIdentity::resource_identifier(data)
}

fn make_comparison_rows(count: usize) -> Vec<ScanComparisonRow> {
    (0..count)
        .map(|index| {
            let relative = format!("file-{index}.bin");
            let node = file(
                &format!("/after/{relative}"),
                &relative,
                i64::try_from(index).unwrap(),
            );
            ScanComparisonRow::new(relative, Added, None, Some(node))
        })
        .collect()
}

/// Swift `CancellationProbe`: cancels from the `throw_on_check`-th check on.
struct CancellationProbe {
    throw_on_check: usize,
    checks: Cell<usize>,
}

impl CancellationProbe {
    const fn new(throw_on_check: usize) -> Self {
        Self {
            throw_on_check,
            checks: Cell::new(0),
        }
    }

    fn check(&self) -> Result<(), radix_core::Cancelled> {
        self.checks.set(self.checks.get() + 1);
        if self.checks.get() >= self.throw_on_check {
            Err(radix_core::Cancelled)
        } else {
            Ok(())
        }
    }

    fn check_count(&self) -> usize {
        self.checks.get()
    }
}

// MARK: - Service

#[test]
fn logical_scope_compares_identically_to_materialized_subtree() {
    let visible = file("/root/Home/file.bin", "file.bin", 25);
    let home = directory("/root/Home", "Home", std::slice::from_ref(&visible));
    let outside = file("/root/System.bin", "System.bin", 100);
    let root = directory("/root", "root", &[home.clone(), outside.clone()]);
    let full = store(&root, &[("/root", &[home, outside]), ("/root/Home", &[visible])]);
    let logical_scope = full.logical_scope("/root/Home", never).unwrap().unwrap();
    let materialized_scope = full.subtree("/root/Home", never).unwrap().unwrap();

    let comparison = compare(&snapshot(logical_scope), &snapshot(materialized_scope));

    assert!(comparison.rows.is_empty());
    assert_eq!(comparison.summary.allocated_delta(), 0);
    assert_eq!(comparison.summary.file_count_delta(), 0);
}

#[test]
fn legacy_capacity_record_does_not_hide_a_real_file_in_comparison() {
    for other_root in ["/", "/Volumes/Test"] {
        let name = "#system-unattributed";
        let legacy_remainder = FileNodeRecord::new(RecordSpec {
            is_synthetic: true,
            ..file_spec(&format!("/{name}"), "System & Unattributed", 100)
        });
        let old_root = directory("/", "Volume", std::slice::from_ref(&legacy_remainder));
        let old = snapshot(store(&old_root, &[("/", &[legacy_remainder])]));
        let file_id = if other_root == "/" {
            format!("/{name}")
        } else {
            format!("{other_root}/{name}")
        };
        let real_file = file(&file_id, name, 25);
        let new_root = directory(other_root, "Volume", std::slice::from_ref(&real_file));
        let new = snapshot(store(&new_root, &[(other_root, &[real_file])]));

        let added = compare(&old, &new);
        assert_eq!(row_kinds(&added), [Added], "{other_root}");
        assert_eq!(relative_paths(&added), [name]);
        assert_eq!(added.summary.gross_increased_allocated_size, 25);
        assert_eq!(added.summary.gross_reclaimed_allocated_size, 0);
        assert_eq!(added.summary.allocated_delta(), -75);

        let removed = compare(&new, &old);
        assert_eq!(row_kinds(&removed), [Removed], "{other_root}");
        assert_eq!(relative_paths(&removed), [name]);
        assert_eq!(removed.summary.gross_reclaimed_allocated_size, 25);
        assert_eq!(removed.summary.gross_increased_allocated_size, 0);
    }
}

#[test]
fn compares_snapshots_by_relative_path_across_different_roots() {
    let before = flat_snapshot(
        "/before",
        &[file("/before/shared.bin", "shared.bin", 10)],
        Vec::new(),
    );
    let after = flat_snapshot(
        "/after",
        &[file("/after/shared.bin", "shared.bin", 25)],
        Vec::new(),
    );

    let comparison = compare(&before, &after);

    assert_eq!(comparison.rows.len(), 1);
    assert_eq!(comparison.rows[0].relative_path, "shared.bin");
    assert_eq!(comparison.rows[0].kind, Grew);
    assert_eq!(comparison.rows[0].allocated_delta(), 15);
    assert_eq!(comparison.summary.allocated_delta(), 15);
    assert_eq!(comparison.summary.grew_count, 1);
}

#[test]
fn added_and_removed_directories_suppress_descendant_rows() {
    let removed_child = file("/root/removed/child.bin", "child.bin", 30);
    let removed_folder = directory("/root/removed", "removed", std::slice::from_ref(&removed_child));
    let shared_before = file("/root/shared.bin", "shared.bin", 10);
    let before_root = directory("/root", "root", &[removed_folder.clone(), shared_before.clone()]);
    let before = snapshot(store(
        &before_root,
        &[
            ("/root", &[removed_folder, shared_before]),
            ("/root/removed", &[removed_child]),
        ],
    ));

    let added_child = file("/root/added/child.bin", "child.bin", 80);
    let added_folder = directory("/root/added", "added", std::slice::from_ref(&added_child));
    let shared_after = file("/root/shared.bin", "shared.bin", 45);
    let after_root = directory("/root", "root", &[added_folder.clone(), shared_after.clone()]);
    let after = snapshot(store(
        &after_root,
        &[
            ("/root", &[added_folder, shared_after]),
            ("/root/added", &[added_child]),
        ],
    ));

    let comparison = compare(&before, &after);

    let descriptions: Vec<String> = comparison
        .rows
        .iter()
        .map(|row| format!("{}:{}", row.kind.raw_value(), row.relative_path))
        .collect();
    assert_eq!(
        descriptions,
        ["added:added", "grew:shared.bin", "removed:removed"]
    );
    assert!(
        !comparison
            .rows
            .iter()
            .any(|row| row.relative_path.contains("child.bin"))
    );
    assert_eq!(comparison.summary.added_count, 1);
    assert_eq!(comparison.summary.removed_count, 1);
    assert_eq!(comparison.summary.grew_count, 1);
    assert_eq!(comparison.summary.changed_count(), 1);
}

#[test]
fn file_directory_replacements_keep_comparison_rows_non_overlapping() {
    let file_snapshot = flat_snapshot("/root", &[file("/root/item", "item", 100)], Vec::new());

    for root_path in ["/root", "/other-root"] {
        for size in [100i64, 200] {
            let child = file(&format!("{root_path}/item/child"), "child", size);
            let item_id = format!("{root_path}/item");
            let item = directory(&item_id, "item", std::slice::from_ref(&child));
            let root = directory(root_path, "root", std::slice::from_ref(&item));
            let directory_snapshot = snapshot(store(&root, &[(root_path, &[item]), (&item_id, &[child])]));
            for (before, after, delta) in [
                (&file_snapshot, &directory_snapshot, size - 100),
                (&directory_snapshot, &file_snapshot, 100 - size),
            ] {
                let comparison = compare(before, after);
                assert_eq!(comparison.summary.allocated_delta(), delta);
                let expected: &[&str] = if delta == 0 { &[] } else { &["item"] };
                assert_eq!(relative_paths(&comparison), expected);
                assert_eq!(comparison.summary.gross_increased_allocated_size, delta.max(0));
                assert_eq!(comparison.summary.gross_reclaimed_allocated_size, (-delta).max(0));
            }
        }
    }
}

#[test]
fn replacement_and_materialization_matrix_keeps_accounting_balanced() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Shape {
        Missing,
        EmptyFile,
        File,
        Symlink,
        EmptyDirectory,
        Flat,
        Nested,
        Summarized,
    }
    const SHAPES: [Shape; 8] = [
        Shape::Missing,
        Shape::EmptyFile,
        Shape::File,
        Shape::Symlink,
        Shape::EmptyDirectory,
        Shape::Flat,
        Shape::Nested,
        Shape::Summarized,
    ];

    fn make(root_path: &str, shape: Shape, moved_name: &str) -> ScanSnapshot {
        let item_path = format!("{root_path}/item");
        let mut children_by_id: HashMap<String, Vec<FileNodeRecord>> = HashMap::new();
        let item = match shape {
            Shape::Missing => None,
            Shape::EmptyFile | Shape::File | Shape::Symlink => Some(FileNodeRecord::new(RecordSpec {
                is_symbolic_link: shape == Shape::Symlink,
                ..file_spec(&item_path, "item", if shape == Shape::File { 100 } else { 0 })
            })),
            Shape::EmptyDirectory => Some(directory(&item_path, "item", &[])),
            Shape::Flat => {
                let child = file(&format!("{item_path}/child"), "child", 100);
                let item = directory(&item_path, "item", std::slice::from_ref(&child));
                children_by_id.insert(item_path.clone(), vec![child]);
                Some(item)
            }
            Shape::Nested => {
                let child = file(&format!("{item_path}/nested/child"), "child", 200);
                let nested_id = format!("{item_path}/nested");
                let nested = directory(&nested_id, "nested", std::slice::from_ref(&child));
                let item = directory(&item_path, "item", std::slice::from_ref(&nested));
                children_by_id.insert(item_path.clone(), vec![nested]);
                children_by_id.insert(nested_id, vec![child]);
                Some(item)
            }
            Shape::Summarized => Some(summarized_directory(&item_path, "item", 180)),
        };
        let moved = file_with_identity(
            &format!("{root_path}/{moved_name}"),
            moved_name,
            20,
            native_identity(1, 1000, None),
        );
        let children: Vec<FileNodeRecord> = item.into_iter().chain([moved]).collect();
        let root = directory(root_path, "root", &children);
        children_by_id.insert(root_path.to_owned(), children);
        snapshot(FileTreeStore::from_children(root, &children_by_id))
    }

    for before_shape in SHAPES {
        for after_shape in SHAPES {
            for after_root in ["/root", "/other-root"] {
                let before = make("/root", before_shape, "old");
                let after = make(after_root, after_shape, "new");
                let comparison = compare(&before, &after);
                let context = format!("{before_shape:?} -> {after_shape:?}, {after_root}");
                assert_eq!(
                    comparison.summary.gross_increased_allocated_size
                        - comparison.summary.gross_reclaimed_allocated_size,
                    after.root().allocated_size - before.root().allocated_size,
                    "{context}"
                );
                assert_eq!(comparison.summary.moved_count, 1, "{context}");
                for row in &comparison.rows {
                    let prefix = format!("{}/", row.relative_path);
                    assert!(
                        !comparison
                            .rows
                            .iter()
                            .any(|other| other.relative_path.starts_with(&prefix)),
                        "{context}"
                    );
                }
            }
        }
    }
}

#[test]
fn nested_file_growth_does_not_emit_ancestor_directory_rows() {
    let make = |size: i64| {
        let leaf = file("/root/a/b/file.bin", "file.bin", size);
        let inner = directory("/root/a/b", "b", std::slice::from_ref(&leaf));
        let outer = directory("/root/a", "a", std::slice::from_ref(&inner));
        let root = directory("/root", "root", std::slice::from_ref(&outer));
        snapshot(store(
            &root,
            &[("/root", &[outer]), ("/root/a", &[inner]), ("/root/a/b", &[leaf])],
        ))
    };

    let comparison = compare(&make(10), &make(100));

    assert_eq!(comparison.rows.len(), 1);
    assert_eq!(comparison.rows[0].relative_path, "a/b/file.bin");
    assert_eq!(comparison.rows[0].kind, Grew);
    assert_eq!(comparison.rows[0].allocated_delta(), 90);
    assert!(!comparison.rows.iter().any(|row| row.is_directory));
    assert_eq!(comparison.summary.file_count_delta(), 0);
    assert_eq!(comparison.summary.grew_count, 1);
    assert_eq!(comparison.summary.changed_count(), 1);
    assert_eq!(comparison.summary.allocated_delta(), 90);
}

#[test]
fn summarized_leaf_directory_growth_emits_row() {
    let before = flat_snapshot(
        "/before",
        &[summarized_directory("/before/cache", "cache", 100)],
        Vec::new(),
    );
    let after = flat_snapshot(
        "/after",
        &[summarized_directory("/after/cache", "cache", 500)],
        Vec::new(),
    );

    let comparison = compare(&before, &after);

    assert_eq!(comparison.rows.len(), 1);
    assert_eq!(comparison.rows[0].relative_path, "cache");
    assert_eq!(comparison.rows[0].kind, Grew);
    assert!(comparison.rows[0].is_directory);
    assert_eq!(comparison.rows[0].allocated_delta(), 400);
    assert_eq!(comparison.summary.grew_count, 1);
}

#[test]
fn expanded_version_of_summarized_directory_suppresses_materialized_descendants() {
    let before = flat_snapshot(
        "/root",
        &[summarized_directory("/root/cache", "cache", 100)],
        Vec::new(),
    );

    let after_leaf = file("/root/cache/file.bin", "file.bin", 100);
    let after_cache = directory("/root/cache", "cache", std::slice::from_ref(&after_leaf));
    let after_root = directory("/root", "root", std::slice::from_ref(&after_cache));
    let after = snapshot(store(
        &after_root,
        &[("/root", &[after_cache]), ("/root/cache", &[after_leaf])],
    ));

    let comparison = compare(&before, &after);

    assert!(comparison.rows.is_empty());
    assert_eq!(comparison.summary.allocated_delta(), 0);
    assert_eq!(comparison.summary.changed_count(), 0);
}

#[test]
fn materialization_boundary_discovery_checks_every_changed_path_ancestor() {
    let before_cache = summarized_directory("/before/a/cache", "cache", 100);
    let before_a = directory("/before/a", "a", std::slice::from_ref(&before_cache));
    let before_root = directory("/before", "before", std::slice::from_ref(&before_a));
    let before_store = store(
        &before_root,
        &[("/before", &[before_a]), ("/before/a", &[before_cache])],
    );

    let after_leaf = file("/after/a/cache/file.bin", "file.bin", 100);
    let after_cache = directory("/after/a/cache", "cache", std::slice::from_ref(&after_leaf));
    let after_a = directory("/after/a", "a", std::slice::from_ref(&after_cache));
    let after_root = directory("/after", "after", std::slice::from_ref(&after_a));
    let after_store = store(
        &after_root,
        &[
            ("/after", &[after_a]),
            ("/after/a", &[after_cache]),
            ("/after/a/cache", &[after_leaf]),
        ],
    );

    let comparison = compare(&snapshot(before_store), &snapshot(after_store));

    assert!(comparison.rows.is_empty());
    assert_eq!(comparison.summary.allocated_delta(), 0);
}

#[test]
fn expanded_version_of_summarized_directory_reports_only_boundary_delta() {
    let before = flat_snapshot(
        "/before",
        &[summarized_directory("/before/cache", "cache", 100)],
        Vec::new(),
    );

    let after_leaf = file("/after/cache/file.bin", "file.bin", 150);
    let after_cache = directory("/after/cache", "cache", std::slice::from_ref(&after_leaf));
    let after_root = directory("/after", "after", std::slice::from_ref(&after_cache));
    let after = snapshot(store(
        &after_root,
        &[("/after", &[after_cache]), ("/after/cache", &[after_leaf])],
    ));

    let comparison = compare(&before, &after);

    assert_eq!(comparison.rows.len(), 1);
    assert_eq!(comparison.rows[0].relative_path, "cache");
    assert_eq!(comparison.rows[0].kind, Grew);
    assert_eq!(comparison.rows[0].allocated_delta(), 50);
    assert_eq!(comparison.summary.allocated_delta(), 50);
}

#[test]
fn new_hard_link_does_not_move_allocated_size_from_shared_path() {
    let identity = native_identity(1, 42, None);
    let before = clone_snapshot(&[shared_file(
        "/root/z.bin",
        "z.bin",
        100,
        100,
        None,
        identity.clone(),
        1,
        None,
    )]);

    let after_new_link = shared_file(
        "/root/a/new.bin",
        "new.bin",
        100,
        100,
        None,
        identity.clone(),
        2,
        None,
    );
    let after_folder = directory("/root/a", "a", std::slice::from_ref(&after_new_link));
    let after_shared = shared_file("/root/z.bin", "z.bin", 0, 100, None, identity, 2, None);
    let after_root = directory("/root", "root", &[after_folder.clone(), after_shared.clone()]);
    let after = snapshot(store(
        &after_root,
        &[
            ("/root", &[after_folder, after_shared]),
            ("/root/a", &[after_new_link]),
        ],
    ));

    let comparison = compare(&before, &after);

    assert_eq!(comparison.rows.len(), 1);
    assert_eq!(comparison.rows[0].relative_path, "a");
    assert_eq!(comparison.rows[0].kind, Added);
    assert_eq!(comparison.rows[0].after_allocated_size, Some(0));
    assert_eq!(comparison.rows[0].allocated_delta(), 0);
    assert!(!comparison.rows.iter().any(|row| row.relative_path == "z.bin"));
    assert_eq!(comparison.summary.allocated_delta(), 0);
}

#[test]
fn new_clone_does_not_move_shared_allocation_from_existing_file() {
    let clone = CloneIdentity {
        device: 1,
        clone_id: 42,
    };
    let source_identity = native_identity(1, 100, None);
    let before_source = shared_file(
        "/root/z.bin",
        "z.bin",
        120,
        120,
        Some(100),
        source_identity.clone(),
        1,
        None,
    );
    let after_clone = shared_file(
        "/root/a.bin",
        "a.bin",
        110,
        110,
        Some(100),
        native_identity(1, 200, None),
        1,
        Some(clone),
    );
    let after_source = shared_file(
        "/root/z.bin",
        "z.bin",
        20,
        120,
        Some(100),
        source_identity,
        1,
        Some(clone),
    );

    let comparison = compare(
        &clone_snapshot(&[before_source]),
        &clone_snapshot(&[after_clone, after_source]),
    );

    assert_eq!(relative_paths(&comparison), ["a.bin"]);
    assert_eq!(comparison.rows[0].kind, Added);
    assert_eq!(comparison.rows[0].after_allocated_size, Some(10));
    assert_eq!(comparison.summary.allocated_delta(), 10);
    assert_eq!(comparison.summary.gross_increased_allocated_size, 10);
    assert_eq!(comparison.summary.gross_reclaimed_allocated_size, 0);
}

#[test]
fn new_clone_keeps_allocation_with_renamed_source() {
    let clone = CloneIdentity {
        device: 1,
        clone_id: 42,
    };
    let source_identity = native_identity(1, 100, None);
    let before_source = shared_file(
        "/root/z.bin",
        "z.bin",
        120,
        120,
        Some(100),
        source_identity.clone(),
        1,
        None,
    );
    let after_clone = shared_file(
        "/root/a.bin",
        "a.bin",
        110,
        110,
        Some(100),
        native_identity(1, 200, None),
        1,
        Some(clone),
    );
    let after_source = shared_file(
        "/root/y.bin",
        "y.bin",
        20,
        120,
        Some(100),
        source_identity,
        1,
        Some(clone),
    );

    let comparison = compare(
        &clone_snapshot(&[before_source]),
        &clone_snapshot(&[after_clone, after_source]),
    );

    let added = comparison
        .rows
        .iter()
        .find(|row| row.relative_path == "a.bin")
        .unwrap();
    let moved = comparison
        .rows
        .iter()
        .find(|row| row.relative_path == "y.bin")
        .unwrap();
    assert_eq!(added.after_allocated_size, Some(10));
    assert_eq!(moved.kind, Moved);
    assert_eq!(moved.before_allocated_size, Some(120));
    assert_eq!(moved.after_allocated_size, Some(120));
    assert_eq!(comparison.summary.allocated_delta(), 10);
    assert_eq!(comparison.summary.gross_increased_allocated_size, 10);
    assert_eq!(comparison.summary.gross_reclaimed_allocated_size, 0);
}

#[test]
fn removing_clone_owner_does_not_grow_remaining_file() {
    let clone = CloneIdentity {
        device: 1,
        clone_id: 42,
    };
    let remaining_identity = native_identity(1, 200, None);
    let before_owner = shared_file(
        "/root/a.bin",
        "a.bin",
        100,
        100,
        None,
        native_identity(1, 100, None),
        1,
        Some(clone),
    );
    let before_remaining = shared_file(
        "/root/z.bin",
        "z.bin",
        0,
        100,
        None,
        remaining_identity.clone(),
        1,
        Some(clone),
    );
    let after_remaining = shared_file(
        "/root/z.bin",
        "z.bin",
        100,
        100,
        None,
        remaining_identity,
        1,
        None,
    );

    let comparison = compare(
        &clone_snapshot(&[before_owner, before_remaining]),
        &clone_snapshot(&[after_remaining]),
    );

    assert_eq!(relative_paths(&comparison), ["a.bin"]);
    assert_eq!(comparison.rows[0].kind, Removed);
    assert_eq!(comparison.rows[0].before_allocated_size, Some(0));
    assert_eq!(comparison.summary.allocated_delta(), 0);
}

#[test]
fn removing_clone_owner_reports_only_its_unique_resource_fork_allocation() {
    let clone = CloneIdentity {
        device: 1,
        clone_id: 42,
    };
    let remaining_identity = native_identity(1, 200, None);
    let before_owner = shared_file(
        "/root/a.bin",
        "a.bin",
        110,
        110,
        Some(100),
        native_identity(1, 100, None),
        1,
        Some(clone),
    );
    let before_remaining = shared_file(
        "/root/z.bin",
        "z.bin",
        0,
        100,
        Some(100),
        remaining_identity.clone(),
        1,
        Some(clone),
    );
    let after_remaining = shared_file(
        "/root/z.bin",
        "z.bin",
        100,
        100,
        Some(100),
        remaining_identity,
        1,
        None,
    );

    let comparison = compare(
        &clone_snapshot(&[before_owner, before_remaining]),
        &clone_snapshot(&[after_remaining]),
    );

    assert_eq!(relative_paths(&comparison), ["a.bin"]);
    assert_eq!(comparison.rows[0].before_allocated_size, Some(10));
    assert_eq!(comparison.rows[0].allocated_delta(), -10);
    assert_eq!(comparison.summary.allocated_delta(), -10);
    assert_eq!(comparison.summary.gross_reclaimed_allocated_size, 10);
}

#[test]
fn incomplete_clone_group_does_not_invent_allocation_during_normalization() {
    let source_identity = native_identity(1, 100, None);
    let clone = CloneIdentity {
        device: 1,
        clone_id: 42,
    };
    let before_opaque_owner = summarized_directory("/root/a-cache", "a-cache", 0);
    let before_source = shared_file(
        "/root/z.bin",
        "z.bin",
        100,
        100,
        None,
        source_identity.clone(),
        1,
        None,
    );
    let after_opaque_owner = summarized_directory("/root/a-cache", "a-cache", 100);
    let after_source = shared_file(
        "/root/z.bin",
        "z.bin",
        0,
        100,
        None,
        source_identity,
        1,
        Some(clone),
    );

    let comparison = compare(
        &clone_snapshot(&[before_opaque_owner, before_source]),
        &clone_snapshot(&[after_opaque_owner, after_source]),
    );
    let allocated_delta_by_path: HashMap<&str, i64> = comparison
        .rows
        .iter()
        .map(|row| (row.relative_path.as_str(), row.allocated_delta()))
        .collect();

    assert_eq!(
        allocated_delta_by_path,
        HashMap::from([("a-cache", 100), ("z.bin", -100)])
    );
    assert_eq!(comparison.summary.allocated_delta(), 0);
    assert_eq!(comparison.summary.gross_increased_allocated_size, 100);
    assert_eq!(comparison.summary.gross_reclaimed_allocated_size, 100);
}

#[test]
fn diverged_clone_members_are_not_kept_as_full_clones() {
    let clone = CloneIdentity {
        device: 1,
        clone_id: 42,
    };
    let first_identity = native_identity(1, 100, None);
    let second_identity = native_identity(1, 200, None);
    let before_files = [
        shared_file(
            "/root/a.bin",
            "a.bin",
            100,
            100,
            None,
            first_identity.clone(),
            1,
            Some(clone),
        ),
        shared_file(
            "/root/z.bin",
            "z.bin",
            0,
            100,
            None,
            second_identity.clone(),
            1,
            Some(clone),
        ),
    ];
    let after_files = [
        shared_file("/root/a.bin", "a.bin", 100, 100, None, first_identity, 1, None),
        shared_file("/root/z.bin", "z.bin", 100, 100, None, second_identity, 1, None),
    ];

    let comparison = compare(&clone_snapshot(&before_files), &clone_snapshot(&after_files));

    assert_eq!(relative_paths(&comparison), ["z.bin"]);
    assert_eq!(comparison.rows[0].allocated_delta(), 100);
    assert_eq!(comparison.summary.allocated_delta(), 100);
}

#[test]
fn multiple_hard_link_groups_keep_sparse_ancestor_adjustments_balanced() {
    let first_identity = native_identity(1, 101, None);
    let second_identity = native_identity(1, 202, None);
    let hard_link = |name: &str, size: i64, unduplicated: i64, identity: &FileIdentity| {
        shared_file(
            &format!("/root/folder/{name}"),
            name,
            size,
            unduplicated,
            None,
            identity.clone(),
            2,
            None,
        )
    };
    let make = |files: &[FileNodeRecord]| {
        let folder = directory("/root/folder", "folder", files);
        let root = directory("/root", "root", std::slice::from_ref(&folder));
        snapshot(store(&root, &[("/root", &[folder]), ("/root/folder", files)]))
    };
    let before = make(&[
        hard_link("a-one", 0, 100, &first_identity),
        hard_link("z-one", 100, 100, &first_identity),
        hard_link("a-two", 0, 200, &second_identity),
        hard_link("z-two", 200, 200, &second_identity),
    ]);
    let after = make(&[
        hard_link("a-one", 100, 100, &first_identity),
        hard_link("z-one", 0, 100, &first_identity),
        hard_link("a-two", 200, 200, &second_identity),
        hard_link("z-two", 0, 200, &second_identity),
    ]);

    let comparison = compare(&before, &after);

    assert!(comparison.rows.is_empty());
    assert_eq!(comparison.summary.allocated_delta(), 0);
    assert_eq!(comparison.summary.gross_increased_allocated_size, 0);
    assert_eq!(comparison.summary.gross_reclaimed_allocated_size, 0);
}

#[test]
fn moved_files_with_arrows_in_their_names_remain_individually_searchable() {
    let snapshot = |names: &[&str]| {
        let files: Vec<FileNodeRecord> = names
            .iter()
            .enumerate()
            .map(|(index, name)| {
                file_with_identity(
                    &format!("/root/{name}"),
                    name,
                    64,
                    native_identity(1, u64::try_from(index).unwrap() + 1, None),
                )
            })
            .collect();
        clone_snapshot(&files)
    };
    let comparison = compare(&snapshot(&["a", "a->b"]), &snapshot(&["b->c", "c"]));
    let rows = &comparison.rows;
    assert_eq!(row_kinds(&comparison), [Moved, Moved]);
    assert_eq!(rows.iter().map(|row| &row.id).collect::<HashSet<_>>().len(), 2);
    let index = ScanComparisonSearchIndex::new(rows, never).unwrap();
    let results = ScanComparisonRowQuery::new("b->c", Vec::new())
        .applying(rows, Some(&index), never)
        .unwrap();
    assert_eq!(
        results
            .iter()
            .map(|row| row.relative_path.as_str())
            .collect::<Vec<_>>(),
        ["b->c"]
    );
}

#[test]
fn grouped_changes_inside_folder_named_root_have_distinct_selection() {
    let children: Vec<FileNodeRecord> = ["one", "two"]
        .iter()
        .map(|name| file(&format!("/root/root/{name}"), name, 64))
        .collect();
    let make = |files: &[FileNodeRecord], siblings: &[FileNodeRecord]| {
        let folder = directory("/root/root", "root", files);
        let mut top = vec![folder];
        top.extend_from_slice(siblings);
        let root = directory("/root", "root", &top);
        snapshot(store(&root, &[("/root", &top), ("/root/root", files)]))
    };
    let comparison = compare(
        &make(&[], &[]),
        &make(&children, &[file("/root/other", "other", 64)]),
    );
    let projection = comparison
        .change_tree
        .significant_projection_with(&kinds(&[Added]), 0.95, 1, never)
        .unwrap();
    let outer = projection.roots.iter().find(|node| node.is_remainder).unwrap();
    let inner = projection.roots[0]
        .children
        .iter()
        .flatten()
        .find(|node| node.is_remainder)
        .unwrap();
    assert_ne!(inner.id, outer.id);
    assert_eq!(
        projection
            .node_with_id(&outer.id)
            .map(|node| node.relative_path.as_str()),
        Some("")
    );
}

#[test]
fn unambiguous_file_identity_move_is_reported_at_destination() {
    let identity = native_identity(1, 900, None);
    let make = |name: &str| {
        let moved = file_with_identity(&format!("/scan/Documents/{name}"), name, 64, identity.clone());
        let documents = directory("/scan/Documents", "Documents", std::slice::from_ref(&moved));
        let root = directory("/scan", "scan", std::slice::from_ref(&documents));
        snapshot(store(
            &root,
            &[("/scan", &[documents]), ("/scan/Documents", &[moved])],
        ))
    };

    let comparison = compare(&make("old-name.bin"), &make("new-name.bin"));

    assert_eq!(comparison.rows.len(), 1);
    let row = &comparison.rows[0];
    assert_eq!(row.kind, Moved);
    assert_eq!(row.relative_path, "Documents/new-name.bin");
    assert_eq!(
        row.moved_from_relative_path.as_deref(),
        Some("Documents/old-name.bin")
    );
    assert_eq!(row.allocated_delta(), 0);
    assert_eq!(comparison.summary.added_count, 0);
    assert_eq!(comparison.summary.removed_count, 0);
    assert_eq!(comparison.summary.moved_count, 1);

    let location = &comparison.change_tree.nodes_by_path["Documents"];
    assert_eq!(location.moved_count, 1);
    assert_eq!(
        location.after_node.as_ref().map(|node| node.id.as_str()),
        Some("/scan/Documents")
    );

    let moved_projection = comparison
        .change_tree
        .significant_projection(&kinds(&[Moved]), never)
        .unwrap();
    let roots: Vec<&str> = moved_projection
        .roots
        .iter()
        .map(|node| node.relative_path.as_str())
        .collect();
    assert_eq!(roots, ["Documents"]);
    let all_activity_projection = comparison
        .change_tree
        .significant_projection(&ScanComparisonChangeKind::all(), never)
        .unwrap();
    let roots: Vec<&str> = all_activity_projection
        .roots
        .iter()
        .map(|node| node.relative_path.as_str())
        .collect();
    assert_eq!(roots, ["Documents"]);
}

fn identity_snapshot(
    root_path: &str,
    name: &str,
    file_identity: FileIdentity,
    root_identity: FileIdentity,
) -> ScanSnapshot {
    let moved = file_with_identity(&format!("{root_path}/{name}"), name, 64, file_identity);
    let root = directory_with_identity(root_path, "scan", std::slice::from_ref(&moved), root_identity);
    snapshot(store(&root, &[(root_path, &[moved])]))
}

#[test]
fn legacy_resource_identity_matches_bulk_identity_for_move_on_same_volume() {
    let volume_token = 0xA11CE;
    let file_id = 900;
    let before = identity_snapshot(
        "/scan",
        "old-name.bin",
        resource_identity(file_id, volume_token),
        resource_identity(1, volume_token),
    );
    let after = identity_snapshot(
        "/scan",
        "new-name.bin",
        native_identity(99, file_id, None),
        native_identity(99, 1, Some(volume_token)),
    );

    let comparison = compare(&before, &after);

    assert_eq!(row_kinds(&comparison), [Moved]);
    assert_eq!(
        comparison.rows[0].moved_from_relative_path.as_deref(),
        Some("old-name.bin")
    );
    assert_eq!(comparison.rows[0].relative_path, "new-name.bin");
}

#[test]
fn move_volume_identity_bridging_is_device_scoped_and_unambiguous() {
    struct Scenario {
        name: &'static str,
        before_file: FileIdentity,
        before_root: FileIdentity,
        after_file: FileIdentity,
        after_root: FileIdentity,
        expects_move: bool,
    }
    let native = native_identity(99, 900, None);
    let root_without_token = native_identity(99, 1, None);
    let root_with_token = native_identity(99, 1, Some(10));
    let scenarios = [
        Scenario {
            name: "Native archive uses same-device token from other scan",
            before_file: native.clone(),
            before_root: root_without_token.clone(),
            after_file: native.clone(),
            after_root: root_with_token.clone(),
            expects_move: true,
        },
        Scenario {
            name: "Root token cannot identify an equal inode on another device",
            before_file: resource_identity(900, 10),
            before_root: resource_identity(1, 10),
            after_file: native_identity(100, 900, None),
            after_root: root_with_token.clone(),
            expects_move: false,
        },
        Scenario {
            name: "Reused device with conflicting volume tokens is ambiguous",
            before_file: native.clone(),
            before_root: root_with_token.clone(),
            after_file: native.clone(),
            after_root: native_identity(99, 1, Some(20)),
            expects_move: false,
        },
        Scenario {
            name: "Other-device token cannot identify unknown native volume",
            before_file: native.clone(),
            before_root: native_identity(100, 1, Some(20)),
            after_file: resource_identity(900, 10),
            after_root: root_with_token.clone(),
            expects_move: false,
        },
        Scenario {
            name: "Device reuse elsewhere preserves a token known in the file's scan",
            before_file: resource_identity(900, 10),
            before_root: native_identity(99, 1, Some(20)),
            after_file: native.clone(),
            after_root: root_with_token.clone(),
            expects_move: true,
        },
        Scenario {
            name: "Volume token survives device reassignment",
            before_file: native.clone(),
            before_root: root_with_token.clone(),
            after_file: native_identity(100, 900, None),
            after_root: native_identity(100, 1, Some(10)),
            expects_move: true,
        },
        Scenario {
            name: "Matching inodes on different volume tokens do not identify moves",
            before_file: native.clone(),
            before_root: root_with_token.clone(),
            after_file: native_identity(100, 900, None),
            after_root: native_identity(100, 1, Some(20)),
            expects_move: false,
        },
        Scenario {
            name: "Different inodes on the same volume do not identify moves",
            before_file: native.clone(),
            before_root: root_with_token.clone(),
            after_file: native_identity(99, 901, None),
            after_root: root_with_token.clone(),
            expects_move: false,
        },
        Scenario {
            name: "Native archives without tokens retain exact identity matching",
            before_file: native.clone(),
            before_root: root_without_token.clone(),
            after_file: native,
            after_root: root_without_token,
            expects_move: true,
        },
    ];
    for scenario in &scenarios {
        for after_root_path in ["/scan", "/other-scan"] {
            let before = identity_snapshot(
                "/scan",
                "old",
                scenario.before_file.clone(),
                scenario.before_root.clone(),
            );
            let after = identity_snapshot(
                after_root_path,
                "new",
                scenario.after_file.clone(),
                scenario.after_root.clone(),
            );
            for (direction, earlier, later) in [("forward", &before, &after), ("reverse", &after, &before)] {
                let comparison = compare(earlier, later);
                let context = format!("{}, root {after_root_path}, {direction}", scenario.name);
                assert_eq!(
                    comparison.summary.moved_count,
                    usize::from(scenario.expects_move),
                    "{context}"
                );
                assert_eq!(
                    comparison.rows.len(),
                    if scenario.expects_move { 1 } else { 2 },
                    "{context}"
                );
            }
        }
    }
}

#[test]
fn moves_use_containing_volumes_when_device_numbers_swap() {
    fn make(root_path: &str, renamed: bool) -> ScanSnapshot {
        let mut folders = Vec::new();
        let mut children_by_id: HashMap<String, Vec<FileNodeRecord>> = HashMap::new();
        for (name, token, device) in [("a", 10u64, 100u64), ("b", 20, 200)] {
            let current_device = if renamed { 300 - device } else { device };
            let folder_path = format!("{root_path}/{name}");
            let file_name = if renamed { "new" } else { "old" };
            let moved = file_with_identity(
                &format!("{folder_path}/{file_name}"),
                file_name,
                64,
                native_identity(current_device, 900, None),
            );
            let folder = directory_with_identity(
                &folder_path,
                name,
                std::slice::from_ref(&moved),
                native_identity(current_device, 1, Some(token)),
            );
            folders.push(folder);
            children_by_id.insert(folder_path, vec![moved]);
        }
        let root = directory_with_identity(root_path, "scan", &folders, native_identity(1, 1, Some(1)));
        children_by_id.insert(root_path.to_owned(), folders);
        snapshot(FileTreeStore::from_children(root, &children_by_id))
    }
    for root_path in ["/scan", "/other-scan"] {
        let before = make("/scan", false);
        let after = make(root_path, true);
        for (earlier, later) in [(&before, &after), (&after, &before)] {
            let comparison = compare(earlier, later);
            assert_eq!(row_kinds(&comparison), [Moved, Moved]);
            assert_eq!(comparison.summary.gross_increased_allocated_size, 0);
            assert_eq!(comparison.summary.gross_reclaimed_allocated_size, 0);
            for row in &comparison.rows {
                assert_eq!(
                    row.moved_from_relative_path
                        .as_deref()
                        .and_then(|path| path.split('/').next()),
                    row.relative_path.split('/').next()
                );
            }
        }
    }
}

#[test]
fn ambiguous_file_identity_does_not_infer_move() {
    let identity = native_identity(1, 901, None);
    let make = |names: &[&str]| {
        let files: Vec<FileNodeRecord> = names
            .iter()
            .map(|name| file_with_identity(&format!("/scan/Documents/{name}"), name, 10, identity.clone()))
            .collect();
        let documents = directory("/scan/Documents", "Documents", &files);
        let root = directory("/scan", "scan", std::slice::from_ref(&documents));
        snapshot(store(
            &root,
            &[("/scan", &[documents]), ("/scan/Documents", &files)],
        ))
    };

    let comparison = compare(&make(&["first.bin", "second.bin"]), &make(&["renamed.bin"]));

    assert!(!comparison.rows.iter().any(|row| row.kind == Moved));
    assert_eq!(comparison.summary.added_count, 1);
    assert_eq!(comparison.summary.removed_count, 2);
    assert_eq!(comparison.summary.moved_count, 0);
}

/// `/scan` with one folder per entry; a `None` file leaves the folder empty.
fn folders_snapshot(folders: &[(&str, Option<FileNodeRecord>)]) -> ScanSnapshot {
    let mut children_by_id: HashMap<String, Vec<FileNodeRecord>> = HashMap::new();
    let mut folder_nodes = Vec::new();
    for (name, contents) in folders {
        let folder_id = format!("/scan/{name}");
        let children: Vec<FileNodeRecord> = contents.iter().cloned().collect();
        folder_nodes.push(directory(&folder_id, name, &children));
        children_by_id.insert(folder_id, children);
    }
    let root = directory("/scan", "scan", &folder_nodes);
    children_by_id.insert("/scan".to_owned(), folder_nodes);
    snapshot(FileTreeStore::from_children(root, &children_by_id))
}

#[test]
fn change_tree_roots_report_gross_space_changes() {
    let before = folders_snapshot(&[
        ("Library", Some(file("/scan/Library/cache.bin", "cache.bin", 10))),
        ("Downloads", Some(file("/scan/Downloads/old.bin", "old.bin", 20))),
        ("Work", None),
    ]);
    let after = folders_snapshot(&[
        ("Library", Some(file("/scan/Library/cache.bin", "cache.bin", 30))),
        ("Downloads", None),
        ("Work", Some(file("/scan/Work/new.bin", "new.bin", 40))),
    ]);

    let comparison = compare(&before, &after);

    assert_eq!(
        comparison.change_tree.root_paths,
        ["Work", "Downloads", "Library"]
    );
    let work = &comparison.change_tree.nodes_by_path["Work"];
    let downloads = &comparison.change_tree.nodes_by_path["Downloads"];
    let library = &comparison.change_tree.nodes_by_path["Library"];
    assert_eq!(work.allocated_delta(), 40);
    assert_eq!(work.added_count, 1);
    assert_eq!(work.affected_count(), 1);
    assert_eq!(downloads.allocated_delta(), -20);
    assert_eq!(downloads.removed_count, 1);
    assert_eq!(downloads.affected_count(), 1);
    assert_eq!(library.allocated_delta(), 20);
    assert_eq!(library.grew_count, 1);
    assert_eq!(library.affected_count(), 1);
    assert_eq!(comparison.summary.gross_increased_allocated_size, 60);
    assert_eq!(comparison.summary.gross_reclaimed_allocated_size, 20);
    assert_eq!(comparison.summary.allocated_delta(), 40);
}

#[test]
fn change_tree_orders_equal_gross_roots_by_path_before_net_delta() {
    let before = folders_snapshot(&[
        ("Alpha", Some(file("/scan/Alpha/old.bin", "old.bin", 10))),
        ("Beta", Some(file("/scan/Beta/old.bin", "old.bin", 3))),
    ]);
    let after = folders_snapshot(&[
        ("Alpha", Some(file("/scan/Alpha/new.bin", "new.bin", 10))),
        ("Beta", Some(file("/scan/Beta/new.bin", "new.bin", 17))),
    ]);

    let comparison = compare(&before, &after);

    assert_eq!(comparison.change_tree.root_paths, ["Alpha", "Beta"]);
    let alpha = &comparison.change_tree.nodes_by_path["Alpha"];
    let beta = &comparison.change_tree.nodes_by_path["Beta"];
    assert_eq!(alpha.gross_changed_allocated_size(), 20);
    assert_eq!(alpha.allocated_delta(), 0);
    assert_eq!(alpha.added_count, 1);
    assert_eq!(alpha.removed_count, 1);
    assert_eq!(beta.gross_changed_allocated_size(), 20);
    assert_eq!(beta.allocated_delta(), 14);
    assert_eq!(beta.added_count, 1);
    assert_eq!(beta.removed_count, 1);
}

#[test]
fn warnings_suppress_uncertain_added_and_removed_rows() {
    let before_private_file = file("/scan/Private/old.bin", "old.bin", 100);
    let before_private = directory(
        "/scan/Private",
        "Private",
        std::slice::from_ref(&before_private_file),
    );
    let before_root = directory("/scan", "scan", std::slice::from_ref(&before_private));
    let before = snapshot(store(
        &before_root,
        &[
            ("/scan", &[before_private]),
            ("/scan/Private", &[before_private_file]),
        ],
    ));

    let after_with_warning = flat_snapshot("/scan", &[], vec![warning("/scan/Private")]);
    let removal_comparison = compare(&before, &after_with_warning);

    assert!(removal_comparison.rows.is_empty());
    assert_eq!(removal_comparison.summary.removed_count, 0);
    assert_eq!(removal_comparison.summary.gross_reclaimed_allocated_size, 0);
    assert_eq!(removal_comparison.summary.allocated_delta(), -100);
    assert_eq!(removal_comparison.summary.gross_increased_allocated_size, 0);
    assert!(
        removal_comparison
            .coverage
            .issues
            .contains(&ScanComparisonCoverageIssue::AfterWarnings(1))
    );

    let before_with_warning = flat_snapshot("/scan", &[], vec![warning("/scan/Private")]);
    let addition_comparison = compare(&before_with_warning, &before);

    assert!(addition_comparison.rows.is_empty());
    assert_eq!(addition_comparison.summary.added_count, 0);
    assert_eq!(addition_comparison.summary.gross_increased_allocated_size, 0);
    assert_eq!(addition_comparison.summary.allocated_delta(), 100);
    assert_eq!(addition_comparison.summary.gross_reclaimed_allocated_size, 0);
    assert!(
        addition_comparison
            .coverage
            .issues
            .contains(&ScanComparisonCoverageIssue::BeforeWarnings(1))
    );
}

#[test]
fn access_changes_suppress_size_rows_but_keep_readable_sibling_changes() {
    fn make(root_path: &str, blocked: bool, warning_path: &str) -> ScanSnapshot {
        let child = file(&format!("{root_path}/private/child"), "child", 100);
        let children: Vec<FileNodeRecord> = if blocked { Vec::new() } else { vec![child] };
        let private_id = format!("{root_path}/private");
        let private = FileNodeRecord::directory(
            DirectorySpec {
                is_accessible: !blocked,
                ..directory_spec(&private_id, "private")
            },
            &children,
        );
        let sibling = file(
            &format!("{root_path}/privateer"),
            "privateer",
            if blocked { 20 } else { 10 },
        );
        let root = directory(root_path, "root", &[private.clone(), sibling.clone()]);
        let warnings = if blocked {
            let path = if warning_path.is_empty() {
                root_path.to_owned()
            } else {
                format!("{root_path}/{warning_path}")
            };
            vec![warning(&path)]
        } else {
            Vec::new()
        };
        snapshot_with(
            store(
                &root,
                &[(root_path, &[private, sibling]), (&private_id, &children)],
            ),
            warnings,
            None,
        )
    }

    for after_root in ["/root", "/other-root"] {
        let readable = make("/root", false, "private");
        for warning_path in ["private", "private/child", ""] {
            let blocked = make(after_root, true, warning_path);
            let expected_paths: &[&str] = if warning_path.is_empty() {
                &[]
            } else {
                &["privateer"]
            };
            let expected_delta: i64 = if warning_path.is_empty() { 0 } else { 10 };
            for (before, after, delta) in [
                (&readable, &blocked, expected_delta),
                (&blocked, &readable, -expected_delta),
            ] {
                let comparison = compare(before, after);
                let context = format!("{after_root}, warning {warning_path:?}, delta {delta}");
                assert_eq!(relative_paths(&comparison), expected_paths, "{context}");
                assert_eq!(
                    comparison.summary.gross_increased_allocated_size,
                    delta.max(0),
                    "{context}"
                );
                assert_eq!(
                    comparison.summary.gross_reclaimed_allocated_size,
                    (-delta).max(0),
                    "{context}"
                );
            }
        }
    }
}

#[test]
fn allocation_overlap_warning_keeps_comparison_rows() {
    // Swift `ScanWarningFactory.makeAllocationOverlapWarning`.
    let overlap = ScanWarning {
        affects_coverage: false,
        ..ScanWarning::new(
            "/scan",
            "File allocations overlap by 4096 bytes; APFS clones or files changed during the scan may share physical storage.",
            WarningCategory::FileSystem,
        )
    };

    let comparison = compare(
        &flat_snapshot("/scan", &[file("/scan/file", "file", 10)], Vec::new()),
        &flat_snapshot(
            "/scan",
            &[
                file("/scan/file", "file", 1_000),
                file("/scan/added", "added", 50),
            ],
            vec![overlap],
        ),
    );

    let ids: HashSet<&str> = comparison.rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, HashSet::from(["grew:file", "added:added"]));
    assert_eq!(comparison.summary.gross_increased_allocated_size, 1_040);
}

#[test]
fn warning_boundary_index_handles_ancestors_descendants_and_sibling_prefixes() {
    let before = flat_snapshot("/scan", &[], vec![warning("/scan/Private/blocked")]);

    let private_file = file("/scan/Private/new.bin", "new.bin", 100);
    let private_folder = directory("/scan/Private", "Private", std::slice::from_ref(&private_file));
    let sibling_prefix = file("/scan/Privateer.bin", "Privateer.bin", 50);
    let after_root = directory("/scan", "scan", &[private_folder.clone(), sibling_prefix.clone()]);
    let after = snapshot(store(
        &after_root,
        &[
            ("/scan", &[private_folder, sibling_prefix]),
            ("/scan/Private", &[private_file]),
        ],
    ));

    let descendant_comparison = compare(&before, &after);
    assert_eq!(relative_paths(&descendant_comparison), ["Privateer.bin"]);

    let before_public = directory("/scan/Public", "Public", &[]);
    let before_public_root = directory("/scan", "scan", std::slice::from_ref(&before_public));
    let before_with_ancestor_warning = snapshot_with(
        store(
            &before_public_root,
            &[("/scan", &[before_public]), ("/scan/Public", &[])],
        ),
        vec![warning("/scan/Public")],
        None,
    );
    let public_file = file("/scan/Public/new.bin", "new.bin", 100);
    let after_public = directory("/scan/Public", "Public", std::slice::from_ref(&public_file));
    let after_public_root = directory("/scan", "scan", std::slice::from_ref(&after_public));
    let after_public_snapshot = snapshot(store(
        &after_public_root,
        &[("/scan", &[after_public]), ("/scan/Public", &[public_file])],
    ));

    let ancestor_comparison = compare(&before_with_ancestor_warning, &after_public_snapshot);
    assert!(ancestor_comparison.rows.is_empty());
}

#[test]
fn coverage_is_high_for_complete_equivalent_snapshots_with_known_options() {
    let root = directory("/scan", "scan", &[]);
    let tree = store(&root, &[("/scan", &[])]);
    let target = ScanTarget::from_path("/scan", Some(ScanTargetKind::Folder), None);
    let make = || {
        ScanSnapshot::new(SnapshotSpec {
            scan_options: Some(ScanOptions::default()),
            ..SnapshotSpec::new(target.clone(), tree.clone(), now(), Some(now()), Vec::new(), true)
        })
    };

    let comparison = compare(&make(), &make());

    assert_eq!(comparison.coverage.confidence, ScanComparisonConfidence::High);
    assert!(comparison.coverage.issues.is_empty());
    assert!(comparison.coverage.targets_match);
    assert_eq!(comparison.coverage.scan_options_match, Some(true));
}

// MARK: - Row queries

fn names(rows: &[ScanComparisonRow]) -> Vec<&str> {
    rows.iter().map(|row| row.name.as_str()).collect()
}

fn paths_of(rows: &[ScanComparisonRow]) -> Vec<&str> {
    rows.iter().map(|row| row.relative_path.as_str()).collect()
}

fn added_row(relative_path: &str, id: &str, name: &str, size: i64) -> ScanComparisonRow {
    ScanComparisonRow::new(relative_path, Added, None, Some(file(id, name, size)))
}

#[test]
fn row_query_sorts_displayed_size_changes() {
    let rows: Vec<ScanComparisonRow> = [("A", -80i64), ("B", 10), ("C", -5), ("D", 40)]
        .into_iter()
        .map(|(name, delta)| {
            ScanComparisonRow::new(
                name,
                if delta > 0 { Grew } else { Shrank },
                Some(file(&format!("/before/{name}"), name, 100)),
                Some(file(&format!("/after/{name}"), name, 100 + delta)),
            )
        })
        .collect();
    let columns = [
        (ScanComparisonRowField::Increase, ["D", "B", "A", "C"]),
        (ScanComparisonRowField::Decrease, ["A", "C", "B", "D"]),
        (ScanComparisonRowField::AllocatedDelta, ["D", "B", "C", "A"]),
    ];
    for (field, expected) in columns {
        let query = ScanComparisonRowQuery::new(
            "",
            vec![ScanComparisonRowComparator::with_order(
                field,
                radix_core::browser::SortOrder::Reverse,
            )],
        );
        assert_eq!(
            names(&query.applying(&rows, None, never).unwrap()),
            expected,
            "{field:?}"
        );
    }
}

#[test]
fn row_query_uses_secondary_descriptor_before_deterministic_fallback() {
    let rows = [
        added_row("alpha.bin", "/after/alpha.bin", "alpha.bin", 10),
        added_row("zeta.bin", "/after/zeta.bin", "zeta.bin", 10),
    ];
    let query = ScanComparisonRowQuery::new(
        "",
        vec![
            ScanComparisonRowComparator::with_order(
                ScanComparisonRowField::AllocatedDelta,
                radix_core::browser::SortOrder::Reverse,
            ),
            ScanComparisonRowComparator::with_order(
                ScanComparisonRowField::RelativePath,
                radix_core::browser::SortOrder::Reverse,
            ),
        ],
    );

    assert_eq!(
        paths_of(&query.applying(&rows, None, never).unwrap()),
        ["zeta.bin", "alpha.bin"]
    );
}

#[test]
fn comparison_service_uses_deterministic_fallback_for_equal_impact_rows() {
    let before = folders_snapshot_at("/before", None);
    let after = folders_snapshot_at(
        "/after",
        Some(&[
            file("/after/Documents/alpha.bin", "alpha.bin", 10),
            file("/after/Documents/zeta.bin", "zeta.bin", 10),
        ]),
    );

    let comparison = compare(&before, &after);

    assert_eq!(
        relative_paths(&comparison),
        ["Documents/alpha.bin", "Documents/zeta.bin"]
    );
}

/// `{root}/Documents` holding `files` (an empty folder for `None`).
fn folders_snapshot_at(root_path: &str, files: Option<&[FileNodeRecord]>) -> ScanSnapshot {
    let files = files.unwrap_or(&[]);
    let documents_id = format!("{root_path}/Documents");
    let documents = directory(&documents_id, "Documents", files);
    let root = directory(
        root_path,
        root_path.trim_start_matches('/'),
        std::slice::from_ref(&documents),
    );
    snapshot(store(&root, &[(root_path, &[documents]), (&documents_id, files)]))
}

#[test]
fn row_query_filters_kind_and_normalized_path() {
    let rows = [
        added_row(
            "Library/Application Support/cache.bin",
            "/after/Library/Application Support/cache.bin",
            "cache.bin",
            10,
        ),
        ScanComparisonRow::new(
            "other.bin",
            Removed,
            Some(file("/before/other.bin", "other.bin", 20)),
            None,
        ),
    ];
    let query = ScanComparisonRowQuery {
        change_kinds: kinds(&[Added]),
        ..ScanComparisonRowQuery::new("application support", Vec::new())
    };

    let result = query.applying(&rows, None, never).unwrap();

    assert_eq!(paths_of(&result), ["Library/Application Support/cache.bin"]);
}

#[test]
fn row_query_search_index_preserves_case_diacritic_name_and_path_matching() {
    let row = added_row(
        "Library/Caf\u{e9}/cache.bin",
        "/after/Library/Caf\u{e9}/cache.bin",
        "r\u{e9}sum\u{e9}.bin",
        10,
    );
    let rows = [row.clone()];
    let index = ScanComparisonSearchIndex::new(&rows, never).unwrap();
    let ids = |text: &str| -> Vec<String> {
        ScanComparisonRowQuery::new(text, Vec::new())
            .applying(&rows, Some(&index), never)
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect()
    };

    assert_eq!(ids("RESUME"), std::slice::from_ref(&row.id));
    assert_eq!(ids("library/cafe"), std::slice::from_ref(&row.id));
    assert!(ids("resume\nlibrary").is_empty());
}

#[test]
fn row_query_filters_exact_location_prefix() {
    let rows = [
        added_row("Library/cache.bin", "/after/Library/cache.bin", "cache.bin", 10),
        added_row(
            "Library Support/cache.bin",
            "/after/Library Support/cache.bin",
            "cache.bin",
            20,
        ),
    ];
    let query = ScanComparisonRowQuery {
        path_prefix: Some("Library".to_owned()),
        ..ScanComparisonRowQuery::new("", Vec::new())
    };

    assert_eq!(
        paths_of(&query.applying(&rows, None, never).unwrap()),
        ["Library/cache.bin"]
    );
}

#[test]
fn unchanged_and_root_rows_are_excluded() {
    let before = flat_snapshot(
        "/before",
        &[file("/before/unchanged.bin", "unchanged.bin", 20)],
        Vec::new(),
    );
    let after = flat_snapshot(
        "/after",
        &[file("/after/unchanged.bin", "unchanged.bin", 20)],
        Vec::new(),
    );

    let comparison = compare(&before, &after);

    assert!(comparison.rows.is_empty());
    assert_eq!(comparison.summary.changed_count(), 0);
    assert_eq!(comparison.summary.allocated_delta(), 0);
}

#[test]
fn change_tree_rolls_evidence_into_every_ancestor_without_hiding_churn() {
    let make = |cache_size: i64, old: Option<FileNodeRecord>, app_size: i64| {
        let cache = file("/scan/Users/colin/Library/cache.bin", "cache.bin", cache_size);
        let app = file("/scan/Applications/app.bin", "app.bin", app_size);
        let downloads_children: Vec<FileNodeRecord> = old.into_iter().collect();
        let library = directory(
            "/scan/Users/colin/Library",
            "Library",
            std::slice::from_ref(&cache),
        );
        let downloads = directory("/scan/Users/colin/Downloads", "Downloads", &downloads_children);
        let colin = directory(
            "/scan/Users/colin",
            "colin",
            &[library.clone(), downloads.clone()],
        );
        let users = directory("/scan/Users", "Users", std::slice::from_ref(&colin));
        let applications = directory("/scan/Applications", "Applications", std::slice::from_ref(&app));
        let root = directory("/scan", "scan", &[users.clone(), applications.clone()]);
        snapshot(store(
            &root,
            &[
                ("/scan", &[users, applications]),
                ("/scan/Users", &[colin]),
                ("/scan/Users/colin", &[library, downloads]),
                ("/scan/Users/colin/Library", &[cache]),
                ("/scan/Users/colin/Downloads", &downloads_children),
                ("/scan/Applications", &[app]),
            ],
        ))
    };
    let before = make(
        10,
        Some(file("/scan/Users/colin/Downloads/old.bin", "old.bin", 60)),
        10,
    );
    let after = make(110, None, 50);

    let comparison = compare(&before, &after);

    let users = &comparison.change_tree.nodes_by_path["Users"];
    assert_eq!(users.increased_allocated_size, 100);
    assert_eq!(users.reclaimed_allocated_size, 60);
    assert_eq!(users.allocated_delta(), 40);
    assert_eq!(users.affected_count(), 2);
    assert_eq!(users.child_paths, ["Users/colin"]);

    let colin = &comparison.change_tree.nodes_by_path["Users/colin"];
    assert_eq!(colin.increased_allocated_size, 100);
    assert_eq!(colin.reclaimed_allocated_size, 60);
    assert_eq!(
        colin.child_paths,
        ["Users/colin/Library", "Users/colin/Downloads"]
    );
    assert_eq!(comparison.change_tree.root_paths, ["Users", "Applications"]);
    let root_changes: Vec<&ScanComparisonAggregateChange> = comparison
        .change_tree
        .root_paths
        .iter()
        .map(|path| &comparison.change_tree.nodes_by_path[path])
        .collect();
    assert_eq!(
        root_changes
            .iter()
            .map(|change| change.increased_allocated_size)
            .sum::<i64>(),
        comparison.summary.gross_increased_allocated_size
    );
    assert_eq!(
        root_changes
            .iter()
            .map(|change| change.reclaimed_allocated_size)
            .sum::<i64>(),
        comparison.summary.gross_reclaimed_allocated_size
    );
}

// MARK: - Significant projection

#[test]
fn significant_projection_covers_growth_and_reclamation_independently() {
    let before = flat_snapshot(
        "/scan",
        &[
            file("/scan/growth.bin", "growth.bin", 0),
            file("/scan/reclaimed.bin", "reclaimed.bin", 5),
            file("/scan/tail.bin", "tail.bin", 0),
        ],
        Vec::new(),
    );
    let after = flat_snapshot(
        "/scan",
        &[
            file("/scan/growth.bin", "growth.bin", 95),
            file("/scan/reclaimed.bin", "reclaimed.bin", 0),
            file("/scan/tail.bin", "tail.bin", 5),
        ],
        Vec::new(),
    );
    let comparison = compare(&before, &after);

    let projection = comparison
        .change_tree
        .significant_projection_with(&ScanComparisonChangeKind::all(), 0.95, 12, never)
        .unwrap();

    assert_eq!(projection.named_root_count, 2);
    assert_eq!(projection.hidden_root_count, 1);
    assert!(
        projection
            .roots
            .iter()
            .any(|node| node.relative_path == "growth.bin")
    );
    assert!(
        projection
            .roots
            .iter()
            .any(|node| node.relative_path == "reclaimed.bin")
    );
    assert!(projection.roots.iter().any(|node| node.is_remainder));
}

#[test]
fn significant_projection_honors_exact_change_kind_selection() {
    let before = flat_snapshot("/scan", &[file("/scan/grew.bin", "grew.bin", 10)], Vec::new());
    let after = flat_snapshot(
        "/scan",
        &[
            file("/scan/grew.bin", "grew.bin", 20),
            file("/scan/added.bin", "added.bin", 50),
        ],
        Vec::new(),
    );
    let comparison = compare(&before, &after);
    let project = |selected: &[ScanComparisonChangeKind]| {
        comparison
            .change_tree
            .significant_projection(&kinds(selected), never)
            .unwrap()
    };

    let added_projection = project(&[Added]);
    let grew_projection = project(&[Grew]);
    let combined_projection = project(&[Added, Grew]);

    let root_paths = |projection: &ScanComparisonChangeTreeProjection| -> Vec<String> {
        projection
            .roots
            .iter()
            .map(|node| node.relative_path.clone())
            .collect()
    };
    assert_eq!(root_paths(&added_projection), ["added.bin"]);
    assert_eq!(added_projection.roots[0].increased_allocated_size, 50);
    assert_eq!(added_projection.roots[0].direct_change_kind, Some(Added));
    assert_eq!(root_paths(&grew_projection), ["grew.bin"]);
    assert_eq!(grew_projection.roots[0].increased_allocated_size, 10);
    assert_eq!(grew_projection.roots[0].direct_change_kind, Some(Grew));
    let combined: HashSet<String> = root_paths(&combined_projection).into_iter().collect();
    assert_eq!(
        combined,
        HashSet::from(["added.bin".to_owned(), "grew.bin".to_owned()])
    );
}

#[test]
fn comparison_clamps_aggregate_storage_overflow() {
    let before_root = directory("/scan", "scan", &[]);
    let before = snapshot(FileTreeStore::with_root(before_root));
    let first = file("/scan/first.bin", "first.bin", i64::MAX);
    let second = file("/scan/second.bin", "second.bin", i64::MAX);
    let after_root = raw_directory("/scan", "scan", i64::MAX, 2);
    let after = snapshot(store(&after_root, &[("/scan", &[first, second])]));

    let comparison = compare(&before, &after);
    let projection = comparison
        .change_tree
        .significant_projection(&kinds(&[Added]), never)
        .unwrap();

    assert_eq!(comparison.rows.len(), 2);
    assert_eq!(comparison.summary.gross_increased_allocated_size, i64::MAX);
    assert_eq!(projection.total_impact, i64::MAX);
    assert_eq!(projection.represented_impact, i64::MAX);
}

#[test]
fn change_tree_clamps_large_reclamation_under_one_path() {
    let first = file("/scan/folder/first.bin", "first.bin", i64::MAX);
    let second = file("/scan/folder/second.bin", "second.bin", i64::MAX);
    let before_folder = raw_directory("/scan/folder", "folder", i64::MAX, 2);
    let before_root = raw_directory("/scan", "scan", i64::MAX, 2);
    let before = snapshot(store(
        &before_root,
        &[("/scan", &[before_folder]), ("/scan/folder", &[first, second])],
    ));
    let after_folder = directory("/scan/folder", "folder", &[]);
    let after_root = directory("/scan", "scan", std::slice::from_ref(&after_folder));
    let after = snapshot(store(&after_root, &[("/scan", &[after_folder])]));

    let comparison = compare(&before, &after);
    let location = &comparison.change_tree.nodes_by_path["folder"];

    assert_eq!(comparison.rows.len(), 2);
    assert_eq!(location.relative_path, "folder");
    assert_eq!(location.allocated_delta(), -i64::MAX);
    assert_eq!(location.reclaimed_allocated_size, i64::MAX);
}

#[test]
fn row_query_combines_selected_change_kinds() {
    let moved_and_grew = ScanComparisonRow::with_details(
        "new.bin",
        Moved,
        Some(file("/before/old.bin", "old.bin", 100)),
        Some(file("/after/new.bin", "new.bin", 150)),
        None,
        None,
        Some("old.bin".to_owned()),
    );
    let removed = ScanComparisonRow::new(
        "removed.bin",
        Removed,
        Some(file("/before/removed.bin", "removed.bin", 40)),
        None,
    );
    let rows = [moved_and_grew, removed];
    let apply = |selected: &[ScanComparisonChangeKind]| {
        ScanComparisonRowQuery {
            change_kinds: kinds(selected),
            ..ScanComparisonRowQuery::new("", Vec::new())
        }
        .applying(&rows, None, never)
        .unwrap()
    };

    assert_eq!(paths_of(&apply(&[Moved, Removed])), ["new.bin", "removed.bin"]);
    assert_eq!(paths_of(&apply(&[Removed])), ["removed.bin"]);
    assert_eq!(paths_of(&apply(&[Moved])), ["new.bin"]);
}

// MARK: - Cancellation

#[test]
fn search_index_stops_when_cancellation_is_requested() {
    let rows = make_comparison_rows(600);
    let probe = CancellationProbe::new(3);

    assert!(ScanComparisonSearchIndex::new(&rows, || probe.check()).is_err());
}

#[test]
fn row_query_stops_filtering_when_cancellation_is_requested() {
    let rows = make_comparison_rows(600);
    let probe = CancellationProbe::new(3);
    let query = ScanComparisonRowQuery::new("file", Vec::new());

    assert!(query.applying(&rows, None, || probe.check()).is_err());

    // With nothing to filter, the rows come back as they are, and a
    // cancelled check still stops the query.
    let unfiltered = ScanComparisonRowQuery::new("", Vec::new());
    assert_eq!(unfiltered.applying(&rows, None, never).unwrap(), rows);
    assert!(
        unfiltered
            .applying(&rows, None, || Err(radix_core::Cancelled))
            .is_err()
    );
}

#[test]
fn wide_row_query_honors_cancellation_at_early_middle_and_final_polls() {
    let rows = make_comparison_rows(20_000);
    let query = ScanComparisonRowQuery::new(
        "",
        vec![ScanComparisonRowComparator::with_order(
            ScanComparisonRowField::AfterAllocatedSize,
            radix_core::browser::SortOrder::Reverse,
        )],
    );
    let completed = CancellationProbe::new(usize::MAX);
    let sorted = query.applying(&rows, None, || completed.check()).unwrap();
    let sorted_ids: Vec<&str> = sorted.iter().map(|row| row.id.as_str()).collect();
    let expected_ids: Vec<&str> = rows.iter().rev().map(|row| row.id.as_str()).collect();
    assert_eq!(sorted_ids, expected_ids);
    let check_count = completed.check_count();
    for poll in [1, check_count / 2, check_count] {
        let cancelled = CancellationProbe::new(poll);
        assert!(
            query.applying(&rows, None, || cancelled.check()).is_err(),
            "poll {poll}"
        );
    }
}

#[test]
fn significant_projection_honors_cancellation_at_early_middle_and_final_polls() {
    let files: Vec<FileNodeRecord> = (0..600)
        .map(|index| {
            file(
                &format!("/root/file-{index}.bin"),
                &format!("file-{index}.bin"),
                index,
            )
        })
        .collect();
    let comparison = compare(&clone_snapshot(&[]), &clone_snapshot(&files));
    let mut checks = 0usize;
    comparison
        .change_tree
        .significant_projection(&kinds(&[Added]), || {
            checks += 1;
            Ok(())
        })
        .unwrap();
    for limit in [1, checks / 2, checks] {
        let probe = CancellationProbe::new(limit);
        assert!(
            comparison
                .change_tree
                .significant_projection(&kinds(&[Added]), || probe.check())
                .is_err(),
            "limit {limit}"
        );
    }
}

#[test]
fn service_compare_stops_when_cancellation_is_requested() {
    // Not in Swift: the service's own polls (`Task.checkCancellation()`).
    let before = clone_snapshot(&[file("/root/a.bin", "a.bin", 1)]);
    let after = clone_snapshot(&[file("/root/a.bin", "a.bin", 2)]);
    let result = ScanComparisonService::new().compare(&before, &after, || Err(radix_core::Cancelled));
    assert_eq!(result.err(), Some(radix_core::Cancelled));
}

#[test]
fn profile_reporter_receives_every_phase_once() {
    // Not in Swift: checks the profile hook wiring for both strategies.
    use std::sync::{Arc, Mutex};
    for after_root in ["/root", "/other"] {
        let phases = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&phases);
        let service = ScanComparisonService::with_profile_reporter(move |phase, _| {
            recorded.lock().unwrap().push(phase);
        });
        let before = clone_snapshot(&[file("/root/a.bin", "a.bin", 1)]);
        let after = flat_snapshot(
            after_root,
            &[file(&format!("{after_root}/a.bin"), "a.bin", 2)],
            Vec::new(),
        );
        service.compare(&before, &after, never).unwrap();
        let phases = phases.lock().unwrap();
        let expected: Vec<ScanComparisonProfilePhase> = if after_root == "/root" {
            ScanComparisonProfilePhase::ALL_CASES.to_vec()
        } else {
            ScanComparisonProfilePhase::ALL_CASES
                .into_iter()
                .filter(|phase| {
                    !matches!(
                        phase,
                        ScanComparisonProfilePhase::InspectSharedNodes
                            | ScanComparisonProfilePhase::HydrateAncestors
                    )
                })
                .collect()
        };
        assert_eq!(*phases, expected, "{after_root}");
    }
}

// MARK: - Adapted from ScanComparisonBrowserModelTests

fn browser_row(name: &str) -> ScanComparisonRow {
    let relative = format!("folder/{name}");
    added_row(&relative, &format!("/root/{relative}"), name, 1)
}

/// The browser model's default processor: build a search index when there is
/// search text, apply the query, and project the change tree.
fn process(
    rows: &[ScanComparisonRow],
    change_tree: &ScanComparisonChangeTree,
    query: &ScanComparisonRowQuery,
) -> (Vec<ScanComparisonRow>, ScanComparisonChangeTreeProjection) {
    let index = query
        .has_search_text()
        .then(|| ScanComparisonSearchIndex::new(rows, never).unwrap());
    let displayed = query.applying(rows, index.as_ref(), never).unwrap();
    let projection = change_tree
        .significant_projection(&query.change_kinds, never)
        .unwrap();
    (displayed, projection)
}

fn browser_query(
    search_text: &str,
    change_kinds: HashSet<ScanComparisonChangeKind>,
) -> ScanComparisonRowQuery {
    ScanComparisonRowQuery {
        change_kinds,
        ..ScanComparisonRowQuery::new(search_text, vec![ScanComparisonRowComparator::DEFAULT_ORDER])
    }
}

#[test]
fn default_processor_filters_rows_and_builds_projection() {
    let rows = [browser_row("first.txt"), browser_row("second.txt")];
    let (displayed, projection) = process(
        &rows,
        &ScanComparisonChangeTree::empty(),
        &browser_query("second", kinds(&[Added])),
    );

    assert_eq!(names(&displayed), ["second.txt"]);
    assert!(projection.roots.is_empty());
    assert_eq!(projection.change_kinds, kinds(&[Added]));
}

#[test]
fn projection_tracks_the_selected_kinds_and_current_comparison() {
    // Swift `makeComparisonSnapshot`.
    fn comparison_snapshot(root_path: &str, file_size: i64) -> ScanSnapshot {
        let shared = file(&format!("{root_path}/shared.bin"), "shared.bin", file_size);
        let root = directory(root_path, "scan", std::slice::from_ref(&shared));
        let target = ScanTarget::new(root_path, root_path, "scan", ScanTargetKind::Folder);
        ScanSnapshot::new(SnapshotSpec::new(
            target,
            store(&root, &[(root_path, &[shared])]),
            radix_core::Timestamp::from_reference_seconds(1.0),
            Some(radix_core::Timestamp::from_reference_seconds(2.0)),
            Vec::new(),
            true,
        ))
    }
    let before = comparison_snapshot("/scan", 10);
    let first = compare(&before, &comparison_snapshot("/scan", 20));
    let second = compare(&before, &comparison_snapshot("/scan", 40));

    for (comparison, kind, growth) in [(&first, Added, 0i64), (&first, Grew, 10), (&second, Grew, 30)] {
        let (_, projection) = process(
            &comparison.rows,
            &comparison.change_tree,
            &browser_query("", kinds(&[kind])),
        );
        assert_eq!(projection.change_kinds, kinds(&[kind]));
        assert_eq!(projection.total_impact, growth, "{kind:?}");
    }
}

#[test]
fn large_snapshots_prepare_both_sides_in_parallel_with_the_same_result() {
    // Not in Swift: 20,000 nodes is above the threshold for preparing both
    // sides on two threads, so this covers the threaded path of both strategies.
    let make = |root_path: &str, grown: i64| {
        let files: Vec<FileNodeRecord> = (0..20_000i64)
            .map(|index| {
                let size = if index % 1_000 == 0 { grown } else { 1 };
                file(
                    &format!("{root_path}/file-{index}.bin"),
                    &format!("file-{index}.bin"),
                    size,
                )
            })
            .collect();
        flat_snapshot(root_path, &files, Vec::new())
    };
    let before = make("/root", 1);
    for after_root in ["/root", "/other"] {
        let comparison = compare(&before, &make(after_root, 5));
        assert_eq!(comparison.rows.len(), 20, "{after_root}");
        assert!(
            comparison
                .rows
                .iter()
                .all(|row| row.kind == Grew && row.allocated_delta() == 4)
        );
        assert_eq!(comparison.rows[0].relative_path, "file-0.bin");
        assert_eq!(comparison.summary.gross_increased_allocated_size, 80);
    }
}
