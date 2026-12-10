//! Port of `RadixCoreTests/FileTreeStoreTests.swift`, part 1 (Swift lines 1-819).

use std::cell::Cell;
use std::collections::HashMap;

use radix_core::cancel::never;
use radix_core::store::*;
use radix_core::*;

// MARK: - Helpers

fn make_file_node(id: &str, name: &str, size: i64) -> FileNodeRecord {
    make_file_node_accessible(id, name, size, true)
}

fn make_file_node_accessible(id: &str, name: &str, size: i64, is_accessible: bool) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: name.to_owned(),
        is_directory: false,
        allocated_size: size,
        logical_size: size,
        descendant_file_count: 1,
        is_accessible,
        is_self_accessible: is_accessible,
        ..RecordSpec::default()
    })
}

fn make_directory_node(id: &str, name: &str, children: &[FileNodeRecord]) -> FileNodeRecord {
    make_directory_node_accessible(id, name, children, true, None)
}

fn make_directory_node_accessible(
    id: &str,
    name: &str,
    children: &[FileNodeRecord],
    is_accessible: bool,
    is_self_accessible: Option<bool>,
) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: name.to_owned(),
        is_directory: true,
        allocated_size: children.iter().map(|c| c.allocated_size).sum(),
        logical_size: children.iter().map(|c| c.logical_size).sum(),
        descendant_file_count: children
            .iter()
            .map(|c| {
                if c.is_directory {
                    c.descendant_file_count
                } else {
                    1
                }
            })
            .sum(),
        is_accessible,
        is_self_accessible: is_self_accessible.unwrap_or(is_accessible),
        ..RecordSpec::default()
    })
}

fn make_test_summarized_directory_node(
    id: &str,
    name: &str,
    size: i64,
    descendant_file_count: i64,
) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: name.to_owned(),
        is_directory: true,
        allocated_size: size,
        logical_size: size,
        descendant_file_count,
        is_auto_summarized: true,
        ..RecordSpec::default()
    })
}

fn children_map(entries: &[(&FileNodeRecord, &[FileNodeRecord])]) -> HashMap<String, Vec<FileNodeRecord>> {
    entries
        .iter()
        .map(|(parent, children)| (parent.id.clone(), children.to_vec()))
        .collect()
}

fn ids(records: &[FileNodeRecord]) -> Vec<&str> {
    records.iter().map(|r| r.id.as_str()).collect()
}

fn indexed_node_ids(store: &FileTreeStore) -> Vec<String> {
    store
        .indexed_node_indices()
        .iter()
        .filter_map(|&index| store.node(index).map(|n| n.id.clone()))
        .collect()
}

fn logical_scope(store: &FileTreeStore, id: &str) -> Option<FileTreeStore> {
    store.logical_scope(id, never).ok().flatten()
}

fn subtree(store: &FileTreeStore, id: &str) -> Option<FileTreeStore> {
    store.subtree(id, never).ok().flatten()
}

#[track_caller]
fn assert_equivalent(actual: &FileTreeStore, expected: &FileTreeStore) {
    let expected_node_ids = indexed_node_ids(expected);
    assert_eq!(indexed_node_ids(actual), expected_node_ids);
    assert_eq!(actual.nodes_by_id(), expected.nodes_by_id());
    assert_eq!(actual.child_ids_by_id(), expected.child_ids_by_id());
    for id in &expected_node_ids {
        assert_eq!(actual.parent_id(id), expected.parent_id(id));
    }
    let (a, e) = (actual.aggregate_stats(), expected.aggregate_stats());
    assert_eq!(a.total_allocated_size, e.total_allocated_size);
    assert_eq!(a.total_logical_size, e.total_logical_size);
    assert_eq!(a.file_count, e.file_count);
    assert_eq!(a.directory_count, e.directory_count);
    assert_eq!(a.accessible_item_count, e.accessible_item_count);
    assert_eq!(a.inaccessible_item_count, e.inaccessible_item_count);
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

    fn check_count(&self) -> usize {
        self.checks.get()
    }

    fn check(&self) -> Result<(), Cancelled> {
        let checks = self.checks.get() + 1;
        self.checks.set(checks);
        if checks >= self.throw_on_check {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }
}

// MARK: - Tests

#[test]
fn test_combining_no_subtrees_preserves_root() {
    let root = make_directory_node_accessible("/combined", "combined", &[], false, None);
    let combined = FileTreeStore::combining(root.clone(), &[], never).unwrap();

    assert_eq!(combined.root(), &root);
    assert_eq!(combined.node_count(), 1);
    assert!(combined.child_ids(Some(&root.id)).is_empty());
    assert_eq!(combined.aggregate_stats().directory_count, 1);
    assert_eq!(combined.aggregate_stats().inaccessible_item_count, 1);
}

#[test]
fn test_combining_subtrees_reparents_only_requested_hierarchy_and_preserves_totals() {
    let first = make_file_node("/source/folder/first", "first", 13);
    let second = make_file_node("/source/folder/second", "second", 25);
    let folder = make_directory_node("/source/folder", "folder", &[first.clone(), second.clone()]);
    let outside = make_file_node("/source/outside", "outside", 101);
    let source_root = make_directory_node("/source", "source", &[folder.clone(), outside.clone()]);
    let source = FileTreeStore::from_children(
        source_root.clone(),
        &children_map(&[
            (&source_root, &[folder.clone(), outside.clone()]),
            (&folder, &[first.clone(), second.clone()]),
        ]),
    );
    let loose = make_file_node("/combined/loose", "loose", 7);
    let root = make_directory_node("/combined", "combined", &[loose.clone(), folder.clone()]);
    let subtree = SubtreeSource::from_store(&source, &folder.id).expect("subtree");

    let combined = FileTreeStore::combining(
        root.clone(),
        &[SubtreeSource::node(loose.clone()), subtree],
        never,
    )
    .unwrap();

    assert_eq!(combined.node_count(), 5);
    assert_eq!(
        combined.child_ids(Some(&root.id)),
        [loose.id.as_str(), folder.id.as_str()]
    );
    assert_eq!(
        combined.child_ids(Some(&folder.id)),
        [second.id.as_str(), first.id.as_str()]
    );
    assert_eq!(combined.parent_id(&folder.id), Some(root.id.as_str()));
    assert_eq!(combined.parent_id(&first.id), Some(folder.id.as_str()));
    assert_eq!(combined.node_by_id(&outside.id), None);
    assert_eq!(combined.node_by_id(&source_root.id), None);
    assert_eq!(combined.root().allocated_size, 45);
    assert_eq!(combined.root().logical_size, 45);
    assert_eq!(combined.root().descendant_file_count, 3);
    assert_eq!(combined.aggregate_stats().total_allocated_size, 45);
    assert_eq!(combined.aggregate_stats().file_count, 3);
    assert_eq!(combined.aggregate_stats().directory_count, 2);
    assert_eq!(source.parent_id(&folder.id), Some(source_root.id.as_str()));
    assert_eq!(source.root().allocated_size, 139);
}

#[test]
fn test_combining_rejects_node_id_collisions() {
    for collides_with_root in [false, true] {
        let root = make_directory_node("/combined", "combined", &[]);
        let collision_id = if collides_with_root {
            root.id.clone()
        } else {
            "/shared".to_owned()
        };
        let first = make_file_node(&collision_id, "first", 3);
        let mut subtrees = vec![SubtreeSource::node(first)];
        if !collides_with_root {
            subtrees.push(SubtreeSource::node(make_file_node(&collision_id, "second", 4)));
        }

        let error = FileTreeStore::combining(root, &subtrees, never).expect_err("collision");
        let description = error.to_string();
        assert!(
            description.contains("reuses an existing node ID"),
            "{description}"
        );
        assert!(description.contains(&collision_id), "{description}");
    }
}

#[test]
fn test_combining_honors_cancellation_without_changing_source() {
    let children: Vec<_> = (0..1_024)
        .map(|i| make_file_node(&format!("/source/{i}"), &i.to_string(), 1))
        .collect();
    let source_root = make_directory_node("/source", "source", &children);
    let source =
        FileTreeStore::from_children(source_root.clone(), &children_map(&[(&source_root, &children)]));
    let subtree = SubtreeSource::from_store(&source, &source_root.id).expect("subtree");
    let root = make_directory_node("/combined", "combined", &[]);

    let result = FileTreeStore::combining(root, &[subtree], || Err(Cancelled));
    assert!(matches!(result, Err(StoreError::Cancelled)));
    assert_eq!(source.node_count(), 1_025);
    assert_eq!(source.root().allocated_size, 1_024);
    assert_eq!(source.child_ids(Some(&source_root.id)).len(), 1_024);
}

#[test]
fn test_repairing_materialized_directory_totals_saturates_overflow() {
    let first = make_file_node("/root/first.bin", "first.bin", i64::MAX);
    let second = make_file_node("/root/second.bin", "second.bin", 1);
    let stale_root = make_directory_node("/root", "root", &[]);

    let store = FileTreeStore::from_maps(
        &stale_root.id,
        HashMap::from([
            (stale_root.id.clone(), stale_root.clone()),
            (first.id.clone(), first.clone()),
            (second.id.clone(), second.clone()),
        ]),
        &HashMap::from([(stale_root.id.clone(), vec![first.id.clone(), second.id.clone()])]),
        None,
    );

    assert_eq!(store.root().allocated_size, i64::MAX);
    assert_eq!(store.root().logical_size, i64::MAX);
    assert_eq!(store.root().descendant_file_count, 2);
}

#[test]
fn test_computed_aggregate_file_count_saturates_overflow() {
    let summarized = FileNodeRecord::new(RecordSpec {
        id: "/root/summarized".to_owned(),
        path: "/root/summarized".to_owned(),
        name: "summarized".to_owned(),
        is_directory: true,
        allocated_size: 0,
        logical_size: 0,
        descendant_file_count: i64::MAX,
        is_auto_summarized: true,
        ..RecordSpec::default()
    });
    let file = make_file_node("/root/file.bin", "file.bin", 1);
    let root = make_directory_node("/root", "root", &[]);
    let store = FileTreeStore::from_children(root.clone(), &children_map(&[(&root, &[summarized, file])]));

    assert_eq!(store.aggregate_stats().file_count, i64::MAX);
}

#[test]
fn test_computed_aggregate_counts_hybrid_package_summary_once() {
    let summarized_package = FileNodeRecord::new(RecordSpec {
        id: "/root/Hybrid.pkg".to_owned(),
        path: "/root/Hybrid.pkg".to_owned(),
        name: "Hybrid.pkg".to_owned(),
        is_directory: true,
        allocated_size: 100,
        logical_size: 100,
        descendant_file_count: 7,
        is_package: true,
        is_auto_summarized: true,
        ..RecordSpec::default()
    });

    let store = FileTreeStore::with_root(summarized_package.clone());

    assert_eq!(store.aggregate_stats().file_count, 7);
    assert_eq!(store.aggregate_stats().directory_count, 1);

    let file = make_file_node("/root/Hybrid.pkg/file.bin", "file.bin", 10);
    let expanded_store = FileTreeStore::from_children(
        summarized_package.clone(),
        &children_map(&[(&summarized_package, &[file])]),
    );

    assert!(expanded_store.root().is_package);
    assert!(expanded_store.root().is_auto_summarized);
    assert_eq!(expanded_store.aggregate_stats().file_count, 1);
    assert_eq!(expanded_store.aggregate_stats().directory_count, 1);
}

/// root -> [folder -> [leaf], sibling]
fn folder_sibling_store() -> (
    FileTreeStore,
    FileNodeRecord,
    FileNodeRecord,
    FileNodeRecord,
    FileNodeRecord,
) {
    let leaf = make_file_node("/root/folder/file.txt", "file.txt", 12);
    let folder = make_directory_node("/root/folder", "folder", std::slice::from_ref(&leaf));
    let sibling = make_file_node("/root/sibling.txt", "sibling.txt", 4);
    let root = make_directory_node("/root", "root", &[folder.clone(), sibling.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root, &[folder.clone(), sibling.clone()]),
            (&folder, std::slice::from_ref(&leaf)),
        ]),
    );
    (store, root, folder, sibling, leaf)
}

#[test]
fn test_path_and_ancestor_lookup() {
    let leaf = make_file_node("/root/folder/file.txt", "file.txt", 12);
    let folder = make_directory_node("/root/folder", "folder", std::slice::from_ref(&leaf));
    let root = make_directory_node("/root", "root", std::slice::from_ref(&folder));
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root, std::slice::from_ref(&folder)),
            (&folder, std::slice::from_ref(&leaf)),
        ]),
    );

    let names: Vec<&str> = store
        .path_to(Some(&leaf.id))
        .iter()
        .map(|n| n.name.as_str())
        .collect();
    assert_eq!(names, ["root", "folder", "file.txt"]);
    assert!(store.is_ancestor(&root.id, &leaf.id));
    assert!(store.is_ancestor(&folder.id, &leaf.id));
    assert!(!store.is_ancestor(&leaf.id, &folder.id));
    assert_eq!(
        store.parent(&leaf.id).map(|n| n.id.as_str()),
        Some(folder.id.as_str())
    );
}

#[test]
fn test_top_level_node_ids_drops_descendants_of_queued_parents() {
    let (store, _root, folder, sibling, leaf) = folder_sibling_store();

    assert_eq!(
        store.top_level_node_ids(&[&leaf.id, &folder.id, &sibling.id, &folder.id]),
        [folder.id.clone(), sibling.id.clone()]
    );
}

#[test]
fn test_prepared_node_set_preserves_missing_sibling_and_nested_semantics() {
    let (store, root, folder, sibling, leaf) = folder_sibling_store();

    let prepared = store.prepared_node_set([folder.id.as_str(), "/missing"]);

    assert!(store.is_node_or_descendant(&folder.id, &prepared));
    assert!(store.is_node_or_descendant(&leaf.id, &prepared));
    assert!(!store.is_node_or_descendant(&root.id, &prepared));
    assert!(!store.is_node_or_descendant(&sibling.id, &prepared));
    assert!(!store.is_node_or_descendant("/missing", &prepared));
}

#[test]
fn test_top_level_node_ids_handles_large_sibling_batch_without_dropping_nodes() {
    let siblings: Vec<_> = (0..10_000)
        .map(|index| {
            make_file_node(
                &format!("/root/file-{index}.txt"),
                &format!("file-{index}.txt"),
                index,
            )
        })
        .collect();
    let root = make_directory_node("/root", "root", &siblings);
    let store = FileTreeStore::from_children(root.clone(), &children_map(&[(&root, &siblings)]));

    let sibling_ids: Vec<String> = siblings.iter().map(|s| s.id.clone()).collect();
    let result = store.top_level_node_ids(&sibling_ids);

    assert_eq!(result, sibling_ids);
}

#[test]
fn test_removing_subtrees_removes_queued_parents_and_repairs_totals() {
    let (store, root, folder, sibling, leaf) = folder_sibling_store();

    let updated_store = store.removing_subtrees(&[&leaf.id, &folder.id], never).unwrap();

    assert_eq!(updated_store.node_by_id(&folder.id), None);
    assert_eq!(updated_store.node_by_id(&leaf.id), None);
    let child_ids: Vec<&str> = updated_store
        .children(Some(&root.id))
        .iter()
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(child_ids, [sibling.id.as_str()]);
    assert_eq!(updated_store.root().allocated_size, sibling.allocated_size);
    assert_eq!(updated_store.root().descendant_file_count, 1);
    assert_eq!(updated_store.aggregate_stats().file_count, 1);
    assert_eq!(updated_store.aggregate_stats().directory_count, 1);
}

#[test]
fn test_removing_subtrees_root_returns_empty_root_store() {
    let child = make_file_node("/root/child.txt", "child.txt", 12);
    let root = make_directory_node("/root", "root", std::slice::from_ref(&child));
    let store = FileTreeStore::from_children(root.clone(), &children_map(&[(&root, &[child])]));

    let updated_store = store.removing_subtrees(&[&root.id], never).unwrap();

    assert_eq!(updated_store.root().id, root.id);
    assert_eq!(updated_store.root().allocated_size, 0);
    assert_eq!(updated_store.root().descendant_file_count, 0);
    assert!(updated_store.children(Some(&root.id)).is_empty());
    assert_eq!(updated_store.aggregate_stats().file_count, 0);
}

#[test]
fn test_removing_subtrees_repairs_and_resorts_shared_ancestors() {
    let retained = make_file_node("/root/folder/retained.bin", "retained.bin", 1);
    let removed = make_file_node("/root/folder/removed.bin", "removed.bin", 99);
    let folder = make_directory_node("/root/folder", "folder", &[removed.clone(), retained.clone()]);
    let sibling = make_file_node("/root/sibling.bin", "sibling.bin", 50);
    let unrelated = make_file_node("/root/unrelated.bin", "unrelated.bin", 4);
    let root = make_directory_node(
        "/root",
        "root",
        &[folder.clone(), sibling.clone(), unrelated.clone()],
    );
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root, &[folder.clone(), sibling.clone(), unrelated.clone()]),
            (&folder, &[removed.clone(), retained.clone()]),
        ]),
    );

    let updated_store = store
        .removing_subtrees(&[&removed.id, &unrelated.id], never)
        .unwrap();

    let folder_children: Vec<&str> = updated_store
        .children(Some(&folder.id))
        .iter()
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(folder_children, [retained.id.as_str()]);
    let root_children: Vec<&str> = updated_store
        .children(Some(&root.id))
        .iter()
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(root_children, [sibling.id.as_str(), folder.id.as_str()]);
    assert_eq!(
        indexed_node_ids(&updated_store),
        [
            root.id.clone(),
            sibling.id.clone(),
            folder.id.clone(),
            retained.id.clone()
        ]
    );
    assert_eq!(
        updated_store.node_by_id(&folder.id).map(|n| n.allocated_size),
        Some(1)
    );
    assert_eq!(updated_store.root().allocated_size, 51);
    assert_eq!(updated_store.aggregate_stats().total_allocated_size, 51);
    assert_eq!(updated_store.aggregate_stats().file_count, 2);
}

#[test]
fn test_logical_scope_removal_repairs_order_and_traversal() {
    let retained = make_file_node("/root/folder/retained.bin", "retained.bin", 1);
    let removed = make_file_node("/root/folder/removed.bin", "removed.bin", 99);
    let folder = make_directory_node("/root/folder", "folder", &[removed.clone(), retained.clone()]);
    let sibling = make_file_node("/root/sibling.bin", "sibling.bin", 50);
    let root = make_directory_node("/root", "root", &[folder.clone(), sibling.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root, &[folder.clone(), sibling.clone()]),
            (&folder, &[removed.clone(), retained.clone()]),
        ]),
    );
    let scope = logical_scope(&store, &root.id).expect("scope");
    let materialized_scope = scope.materialized(never).unwrap();

    let expected = materialized_scope
        .removing_subtrees(&[&removed.id], never)
        .unwrap();
    let updated_store = scope.removing_subtrees(&[&removed.id], never).unwrap();

    assert_equivalent(&updated_store, &expected);
    assert_eq!(
        updated_store.child_ids(Some(&root.id)),
        [sibling.id.as_str(), folder.id.as_str()]
    );
    assert_eq!(
        indexed_node_ids(&updated_store),
        [
            root.id.clone(),
            sibling.id.clone(),
            folder.id.clone(),
            retained.id.clone()
        ]
    );
}

#[test]
fn test_removing_subtrees_resorts_multiple_changed_branches() {
    let first_retained = make_file_node("/root/first/retained.bin", "retained.bin", 10);
    let first_removed = make_file_node("/root/first/removed.bin", "removed.bin", 90);
    let second_retained = make_file_node("/root/second/retained.bin", "retained.bin", 80);
    let second_removed = make_file_node("/root/second/removed.bin", "removed.bin", 10);
    let first = make_directory_node(
        "/root/first",
        "first",
        &[first_removed.clone(), first_retained.clone()],
    );
    let second = make_directory_node(
        "/root/second",
        "second",
        &[second_retained.clone(), second_removed.clone()],
    );
    let sibling = make_file_node("/root/sibling.bin", "sibling.bin", 50);
    let root = make_directory_node("/root", "root", &[first.clone(), second.clone(), sibling.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root, &[first.clone(), second.clone(), sibling.clone()]),
            (&first, &[first_removed.clone(), first_retained]),
            (&second, &[second_retained, second_removed.clone()]),
        ]),
    );

    let updated_store = store
        .removing_subtrees(&[&first_removed.id, &second_removed.id], never)
        .unwrap();

    assert_eq!(
        updated_store.child_ids(Some(&root.id)),
        [second.id.as_str(), sibling.id.as_str(), first.id.as_str()]
    );
    assert_eq!(updated_store.root().allocated_size, 140);
    assert_eq!(updated_store.aggregate_stats().file_count, 3);
}

#[test]
fn test_replacing_allocated_sizes_resorts_many_changed_children() {
    let children: Vec<_> = (0..16)
        .map(|index| {
            make_file_node(
                &format!("/root/item-{index}.bin"),
                &format!("item-{index}.bin"),
                16 - index,
            )
        })
        .collect();
    let root = make_directory_node("/root", "root", &children);
    let store = FileTreeStore::from_children(root.clone(), &children_map(&[(&root, &children)]));
    let replacements: Vec<(NodeIndex, i64)> = children
        .iter()
        .zip(1..)
        .map(|(child, size)| (store.node_index(&child.id).expect("index"), size))
        .collect();

    let updated_store = store.replacing_allocated_sizes(&replacements, never).unwrap();

    let reversed: Vec<&str> = children.iter().rev().map(|c| c.id.as_str()).collect();
    assert_eq!(updated_store.child_ids(Some(&root.id)), reversed);
    assert_eq!(updated_store.root().allocated_size, store.root().allocated_size);
}

#[test]
fn test_replacing_one_allocated_size_reinserts_changed_child() {
    let first = make_file_node("/root/first.bin", "first.bin", 40);
    let second = make_file_node("/root/second.bin", "second.bin", 30);
    let third = make_file_node("/root/third.bin", "third.bin", 20);
    let fourth = make_file_node("/root/fourth.bin", "fourth.bin", 10);
    let children = [first.clone(), second.clone(), third.clone(), fourth.clone()];
    let root = make_directory_node("/root", "root", &children);
    let store = FileTreeStore::from_children(root.clone(), &children_map(&[(&root, &children)]));
    let second_index = store.node_index(&second.id).expect("second");
    let third_index = store.node_index(&third.id).expect("third");

    let moved_later = store
        .replacing_allocated_sizes(&[(second_index, 5)], never)
        .unwrap();
    let moved_earlier = store
        .replacing_allocated_sizes(&[(third_index, 50)], never)
        .unwrap();

    assert_eq!(
        moved_later.child_ids(Some(&root.id)),
        [
            first.id.as_str(),
            third.id.as_str(),
            fourth.id.as_str(),
            second.id.as_str()
        ]
    );
    assert_eq!(
        moved_earlier.child_ids(Some(&root.id)),
        [
            third.id.as_str(),
            first.id.as_str(),
            second.id.as_str(),
            fourth.id.as_str()
        ]
    );
}

#[test]
fn test_replacing_wide_allocated_sizes_honors_cancellation_without_changing_source() {
    let children: Vec<_> = (0..1_024)
        .map(|index| {
            make_file_node(
                &format!("/root/item-{index}.bin"),
                &format!("item-{index}.bin"),
                1_024 - index,
            )
        })
        .collect();
    let root = make_directory_node("/root", "root", &children);
    let store = FileTreeStore::from_children(root.clone(), &children_map(&[(&root, &children)]));
    let replacements: Vec<(NodeIndex, i64)> = children
        .iter()
        .zip(1..)
        .map(|(child, size)| (store.node_index(&child.id).expect("index"), size))
        .collect();
    let completed = CancellationProbe::new(usize::MAX);
    let replaced = store
        .replacing_allocated_sizes(&replacements, || completed.check())
        .unwrap();
    let reversed: Vec<&str> = children.iter().rev().map(|c| c.id.as_str()).collect();
    assert_eq!(replaced.child_ids(Some(&root.id)), reversed);
    for poll in [
        1,
        (completed.check_count() / 2).max(1),
        completed.check_count().max(1),
    ] {
        let cancelled = CancellationProbe::new(poll);
        let result = store.replacing_allocated_sizes(&replacements, || cancelled.check());
        assert!(matches!(result, Err(Cancelled)), "poll {poll}");
        assert_eq!(store.child_ids(Some(&root.id)), ids(&children));
        let sizes: Vec<i64> = store
            .children(Some(&root.id))
            .iter()
            .map(|n| n.allocated_size)
            .collect();
        let expected_sizes: Vec<i64> = children.iter().map(|c| c.allocated_size).collect();
        assert_eq!(sizes, expected_sizes);
        assert_eq!(store.root().allocated_size, root.allocated_size);
    }
}

#[test]
fn test_replacing_allocated_sizes_repairs_nested_ancestor_rollups() {
    let a1 = make_file_node("/root/a/a1.bin", "a1.bin", 40);
    let a2 = make_file_node("/root/a/a2.bin", "a2.bin", 30);
    let dir_a = make_directory_node("/root/a", "a", &[a1.clone(), a2.clone()]);
    let b1 = make_file_node("/root/b/b1.bin", "b1.bin", 10);
    let dir_b = make_directory_node("/root/b", "b", std::slice::from_ref(&b1));
    let root = make_directory_node("/root", "root", &[dir_a.clone(), dir_b.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root, &[dir_a.clone(), dir_b.clone()]),
            (&dir_a, &[a1.clone(), a2.clone()]),
            (&dir_b, std::slice::from_ref(&b1)),
        ]),
    );
    let a1_index = store.node_index(&a1.id).expect("a1");
    let b1_index = store.node_index(&b1.id).expect("b1");

    let updated_store = store
        .replacing_allocated_sizes(&[(a1_index, 5), (b1_index, 100)], never)
        .unwrap();

    assert_eq!(
        updated_store.node_by_id(&dir_a.id).map(|n| n.allocated_size),
        Some(35)
    );
    assert_eq!(
        updated_store
            .node_by_id(&dir_a.id)
            .map(|n| n.descendant_file_count),
        Some(2)
    );
    assert_eq!(
        updated_store.node_by_id(&dir_b.id).map(|n| n.allocated_size),
        Some(100)
    );
    assert_eq!(updated_store.root().allocated_size, 135);
    assert_eq!(updated_store.root().descendant_file_count, 3);
    assert_eq!(updated_store.aggregate_stats().file_count, 3);
    assert_eq!(updated_store.aggregate_stats().accessible_item_count, 6);
    assert_eq!(
        updated_store.child_ids(Some(&dir_a.id)),
        [a2.id.as_str(), a1.id.as_str()]
    );
    assert_eq!(
        updated_store.child_ids(Some(&root.id)),
        [dir_b.id.as_str(), dir_a.id.as_str()]
    );
}

#[test]
fn test_replacing_allocated_sizes_leaves_unaffected_branches_untouched() {
    let a1 = make_file_node("/root/a/a1.bin", "a1.bin", 20);
    let dir_a = make_directory_node("/root/a", "a", std::slice::from_ref(&a1));
    let c1 = make_file_node("/root/c/c1.bin", "c1.bin", 9);
    let c2 = make_file_node("/root/c/c2.bin", "c2.bin", 4);
    let dir_c = make_directory_node("/root/c", "c", &[c1.clone(), c2.clone()]);
    let root = make_directory_node("/root", "root", &[dir_a.clone(), dir_c.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root, &[dir_a.clone(), dir_c.clone()]),
            (&dir_a, std::slice::from_ref(&a1)),
            (&dir_c, &[c1.clone(), c2.clone()]),
        ]),
    );
    let a1_index = store.node_index(&a1.id).expect("a1");

    let updated_store = store.replacing_allocated_sizes(&[(a1_index, 50)], never).unwrap();

    assert_eq!(updated_store.node_by_id(&c1.id), Some(&c1));
    assert_eq!(updated_store.node_by_id(&c2.id), Some(&c2));
    assert_eq!(updated_store.node_by_id(&dir_c.id), Some(&dir_c));
    assert_eq!(
        updated_store.child_ids(Some(&dir_c.id)),
        [c1.id.as_str(), c2.id.as_str()]
    );
    assert_eq!(
        updated_store.child_ids(Some(&root.id)),
        [dir_a.id.as_str(), dir_c.id.as_str()]
    );
    assert_eq!(updated_store.root().allocated_size, 63);
}

#[test]
fn test_removing_subtree_saturates_ancestor_totals_and_repairs_accessibility() {
    let maximum = make_file_node("/root/maximum.bin", "maximum.bin", i64::MAX);
    let tiny = make_file_node("/root/tiny.bin", "tiny.bin", 1);
    let inaccessible = make_file_node_accessible("/root/inaccessible.bin", "inaccessible.bin", 10, false);
    let stale_root = make_directory_node("/root", "root", &[]);
    let store = FileTreeStore::from_maps(
        &stale_root.id,
        HashMap::from([
            (stale_root.id.clone(), stale_root.clone()),
            (maximum.id.clone(), maximum.clone()),
            (tiny.id.clone(), tiny.clone()),
            (inaccessible.id.clone(), inaccessible.clone()),
        ]),
        &HashMap::from([(
            stale_root.id.clone(),
            vec![maximum.id.clone(), inaccessible.id.clone(), tiny.id.clone()],
        )]),
        None,
    );

    let updated_store = store.removing_subtrees(&[&inaccessible.id], never).unwrap();

    assert_eq!(updated_store.root().allocated_size, i64::MAX);
    assert_eq!(updated_store.root().logical_size, i64::MAX);
    assert_eq!(updated_store.root().descendant_file_count, 2);
    assert!(updated_store.root().is_accessible);
    assert_eq!(updated_store.aggregate_stats().accessible_item_count, 3);
    assert_eq!(updated_store.aggregate_stats().inaccessible_item_count, 0);
}

#[test]
fn test_logical_scope_removal_repairs_aggregate_accessibility() {
    let accessible = make_file_node("/root/accessible.bin", "accessible.bin", 1);
    let inaccessible =
        make_file_node_accessible("/root/folder/inaccessible.bin", "inaccessible.bin", 1, false);
    let folder = make_directory_node_accessible(
        "/root/folder",
        "folder",
        std::slice::from_ref(&inaccessible),
        false,
        Some(true),
    );
    let root = make_directory_node_accessible(
        "/root",
        "root",
        &[folder.clone(), accessible.clone()],
        false,
        Some(true),
    );
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root, &[folder.clone(), accessible]),
            (&folder, std::slice::from_ref(&inaccessible)),
        ]),
    );
    let scope = logical_scope(&store, &root.id).expect("scope");
    let materialized_scope = scope.materialized(never).unwrap();

    let expected = materialized_scope
        .removing_subtrees(&[&inaccessible.id], never)
        .unwrap();
    let updated_store = scope.removing_subtrees(&[&inaccessible.id], never).unwrap();

    assert_equivalent(&updated_store, &expected);
    assert!(updated_store.root().is_accessible);
    assert!(
        updated_store
            .node_by_id(&folder.id)
            .expect("folder")
            .is_accessible
    );
    assert_eq!(updated_store.aggregate_stats().accessible_item_count, 3);
    assert_eq!(updated_store.aggregate_stats().inaccessible_item_count, 0);
    assert_eq!(
        updated_store.aggregate_stats().accessible_item_count
            + updated_store.aggregate_stats().inaccessible_item_count,
        i64::try_from(updated_store.node_count()).unwrap()
    );
}

#[derive(Clone, Copy, Debug)]
enum SubtreeOperation {
    Remove,
    Materialize,
    Scope,
}

#[test]
fn test_wide_subtree_work_remains_cancellable() {
    let folder_id = "/root/folder";
    let store = |child_count: usize| -> FileTreeStore {
        let children: Vec<_> = (0..child_count)
            .map(|index| {
                make_file_node(
                    &format!("{folder_id}/item-{index}.bin"),
                    &format!("item-{index}.bin"),
                    1,
                )
            })
            .collect();
        let folder = make_directory_node(folder_id, "folder", &children);
        let root = make_directory_node("/root", "root", std::slice::from_ref(&folder));
        FileTreeStore::from_children(
            root.clone(),
            &children_map(&[(&root, std::slice::from_ref(&folder)), (&folder, &children)]),
        )
    };
    for operation in [
        SubtreeOperation::Remove,
        SubtreeOperation::Materialize,
        SubtreeOperation::Scope,
    ] {
        let perform = |tree: &FileTreeStore,
                       probe: &CancellationProbe|
         -> Result<Option<FileTreeStore>, Cancelled> {
            match operation {
                SubtreeOperation::Remove => tree.removing_subtrees(&[folder_id], || probe.check()).map(Some),
                SubtreeOperation::Materialize => tree.subtree(folder_id, || probe.check()),
                SubtreeOperation::Scope => tree.logical_scope(folder_id, || probe.check()),
            }
        };

        let baseline = CancellationProbe::new(usize::MAX);
        perform(&store(1), &baseline).unwrap().expect("baseline result");
        let wide = store(1_024);
        let cancellation = CancellationProbe::new(baseline.check_count() + 1);
        let result = perform(&wide, &cancellation);
        assert!(matches!(result, Err(Cancelled)), "{operation:?}");
        assert_eq!(wide.child_ids(Some(folder_id)).len(), 1_024);
    }
}

#[test]
fn test_wide_removal_honors_cancellation_without_changing_source() {
    for scoped in [false, true] {
        let children: Vec<_> = (0..1_025)
            .map(|index| {
                make_file_node(
                    &format!("/root/item-{index}.bin"),
                    &format!("item-{index}.bin"),
                    1,
                )
            })
            .collect();
        let root = make_directory_node("/root", "root", &children);
        let store = FileTreeStore::from_children(root.clone(), &children_map(&[(&root, &children)]));
        let scope = if scoped {
            logical_scope(&store, &root.id).expect("scope")
        } else {
            store.clone()
        };
        let target = children[512].id.as_str();
        let completed = CancellationProbe::new(usize::MAX);
        let removed = scope.removing_subtrees(&[target], || completed.check()).unwrap();
        assert_eq!(removed.node_count(), children.len());
        let remaining: Vec<&str> = children
            .iter()
            .map(|c| c.id.as_str())
            .filter(|id| *id != target)
            .collect();
        assert_eq!(removed.child_ids(Some(&root.id)), remaining);
        for poll in [
            1,
            (completed.check_count() / 2).max(1),
            completed.check_count().max(1),
        ] {
            let cancelled = CancellationProbe::new(poll);
            let result = scope.removing_subtrees(&[target], || cancelled.check());
            assert!(matches!(result, Err(Cancelled)), "scoped {scoped} poll {poll}");
            assert_eq!(scope.child_ids(Some(&root.id)), ids(&children));
            assert_eq!(scope.node_count(), children.len() + 1);
            assert_eq!(scope.root().allocated_size, root.allocated_size);
            assert_eq!(store.child_ids(Some(&root.id)), ids(&children));
        }
    }
}

#[test]
fn test_compact_index_initializer_preserves_topology_and_compatibility_views() {
    let nested = make_file_node("/root/folder/nested.txt", "nested.txt", 4);
    let folder = make_directory_node("/root/folder", "folder", std::slice::from_ref(&nested));
    let sibling = make_file_node("/root/sibling.txt", "sibling.txt", 8);
    let root = make_directory_node("/root", "root", &[sibling.clone(), folder.clone()]);
    let nodes = vec![root.clone(), folder.clone(), nested.clone(), sibling.clone()];
    let root_index = NodeIndex::from_raw(0);
    let folder_index = NodeIndex::from_raw(1);
    let nested_index = NodeIndex::from_raw(2);
    let sibling_index = NodeIndex::from_raw(3);
    let stats = AggregateStats {
        total_allocated_size: 12,
        total_logical_size: 12,
        file_count: 2,
        directory_count: 2,
        accessible_item_count: 4,
        inaccessible_item_count: 0,
    };

    let store = FileTreeStore::from_verified_lists(
        root_index,
        nodes.clone(),
        &[
            vec![sibling_index, folder_index],
            vec![nested_index],
            vec![],
            vec![],
        ],
        &[None, Some(root_index), Some(folder_index), Some(root_index)],
        vec![root_index, sibling_index, folder_index, nested_index],
        stats,
    );

    assert_eq!(store.node_index(&folder.id), Some(folder_index));
    assert_eq!(
        store.node(nested_index).map(|n| n.id.as_str()),
        Some(nested.id.as_str())
    );
    assert_eq!(store.parent_index(nested_index), Some(folder_index));
    assert_eq!(store.child_indices(root_index), [sibling_index, folder_index]);
    assert_eq!(store.parent_id(&nested.id), Some(folder.id.as_str()));
    assert_eq!(
        store.child_ids(Some(&root.id)),
        [sibling.id.as_str(), folder.id.as_str()]
    );
    assert_eq!(
        indexed_node_ids(&store),
        [
            root.id.clone(),
            sibling.id.clone(),
            folder.id.clone(),
            nested.id.clone()
        ]
    );
    let path: Vec<&str> = store
        .path_to(Some(&nested.id))
        .iter()
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(path, [root.id.as_str(), folder.id.as_str(), nested.id.as_str()]);

    let expected_nodes: HashMap<String, FileNodeRecord> =
        nodes.iter().map(|n| (n.id.clone(), n.clone())).collect();
    assert_eq!(store.nodes_by_id(), expected_nodes);
    assert_eq!(
        store.child_ids_by_id(),
        HashMap::from([
            (root.id.clone(), vec![sibling.id.clone(), folder.id.clone()]),
            (folder.id.clone(), vec![nested.id.clone()]),
        ])
    );
    assert_eq!(
        store.aggregate_stats().total_allocated_size,
        stats.total_allocated_size
    );
    assert_eq!(
        store.aggregate_stats().total_logical_size,
        stats.total_logical_size
    );
    assert_eq!(store.aggregate_stats().file_count, stats.file_count);
    assert_eq!(store.aggregate_stats().directory_count, stats.directory_count);

    let scoped_store = subtree(&store, &folder.id).expect("subtree");

    assert_eq!(
        indexed_node_ids(&scoped_store),
        [folder.id.clone(), nested.id.clone()]
    );
    assert_eq!(scoped_store.child_ids(Some(&folder.id)), [nested.id.as_str()]);
    assert_eq!(scoped_store.parent_id(&nested.id), Some(folder.id.as_str()));
    assert_eq!(scoped_store.parent_id(&folder.id), None);
    assert_eq!(scoped_store.node_by_id(&sibling.id), None);
    assert_eq!(scoped_store.aggregate_stats().file_count, 1);
    assert_eq!(scoped_store.aggregate_stats().directory_count, 1);

    let logical = logical_scope(&store, &folder.id).expect("scope");

    assert_ne!(logical.content_id(), store.content_id());
    assert_eq!(logical.backing_storage_id(), store.backing_storage_id());
    assert_eq!(logical.backing_node_capacity(), store.node_count());
    assert_ne!(scoped_store.backing_storage_id(), store.backing_storage_id());
    assert_eq!(scoped_store.backing_node_capacity(), 2);
    assert_eq!(logical.root_id(), folder.id);
    assert_eq!(logical.root(), &folder);
    assert_eq!(logical.node_count(), 2);
    assert_eq!(logical.indexed_node_indices(), [folder_index, nested_index]);
    assert_eq!(indexed_node_ids(&logical), [folder.id.clone(), nested.id.clone()]);
    assert_eq!(
        logical.nodes_by_id(),
        HashMap::from([
            (folder.id.clone(), folder.clone()),
            (nested.id.clone(), nested.clone())
        ])
    );
    assert_eq!(
        logical.child_ids_by_id(),
        HashMap::from([(folder.id.clone(), vec![nested.id.clone()])])
    );
    assert_eq!(logical.child_indices(folder_index), [nested_index]);
    assert_eq!(logical.parent_index(nested_index), Some(folder_index));
    assert_eq!(logical.parent_index(folder_index), None);
    assert_eq!(logical.node_by_id(&root.id), None);
    assert_eq!(logical.node_by_id(&sibling.id), None);
    assert_eq!(logical.node(root_index), None);
    assert_eq!(logical.parent_id(&folder.id), None);
    let path: Vec<&str> = logical
        .path_to(Some(&nested.id))
        .iter()
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(path, [folder.id.as_str(), nested.id.as_str()]);
    assert!(logical.is_ancestor(&folder.id, &nested.id));
    assert!(!logical.is_ancestor(&root.id, &nested.id));
    assert_eq!(logical.aggregate_stats().file_count, 1);
    assert_eq!(logical.aggregate_stats().directory_count, 1);
}

#[test]
fn test_logical_scope_preserves_counts_accessibility_and_nested_scoping() {
    let summarized = make_test_summarized_directory_node("/root/Home/Summary", "Summary", 30, 7);
    let inaccessible = make_file_node_accessible("/root/Home/Private.bin", "Private.bin", 20, false);
    let home = make_directory_node("/root/Home", "Home", &[summarized.clone(), inaccessible.clone()]);
    let sibling = make_file_node("/root/System.bin", "System.bin", 100);
    let root = make_directory_node("/root", "root", &[home.clone(), sibling.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root, &[home.clone(), sibling]),
            (&home, &[summarized.clone(), inaccessible.clone()]),
        ]),
    );

    let home_scope = logical_scope(&store, &home.id).expect("home scope");

    assert_eq!(home_scope.root().allocated_size, 50);
    assert_eq!(home_scope.aggregate_stats().file_count, 8);
    assert_eq!(home_scope.aggregate_stats().directory_count, 2);
    assert_eq!(home_scope.aggregate_stats().accessible_item_count, 1);
    assert_eq!(home_scope.aggregate_stats().inaccessible_item_count, 2);
    assert_eq!(home_scope.subtree_node_count(&home.id, usize::MAX), 3);
    assert_eq!(home_scope.subtree_node_count(&root.id, usize::MAX), 0);

    let nested_scope = logical_scope(&home_scope, &summarized.id).expect("nested scope");

    assert_eq!(nested_scope.backing_storage_id(), store.backing_storage_id());
    assert_eq!(nested_scope.backing_node_capacity(), store.node_count());
    assert_eq!(nested_scope.root_id(), summarized.id);
    assert_eq!(nested_scope.node_count(), 1);
    assert_eq!(nested_scope.aggregate_stats().file_count, 7);
    assert_eq!(nested_scope.aggregate_stats().directory_count, 1);
    assert_eq!(nested_scope.node_by_id(&inaccessible.id), None);
    assert_eq!(nested_scope.parent(&summarized.id), None);
}
