//! Port of `RadixCoreTests/FileTreeStoreTests.swift` from line 820 to the end
//! of the test struct, plus the tree-store tests of
//! `SharedAllocationDeduplicatorTests.swift` (prefixed `dedup_`).

use std::collections::{HashMap, HashSet};

use radix_core::store::*;
use radix_core::*;

// MARK: - Helpers

fn never() -> Result<(), Cancelled> {
    radix_core::cancel::never()
}

fn last_component(id: &str) -> String {
    id.rsplit('/').next().unwrap_or(id).to_string()
}

fn make_file_node(id: &str, name: &str, size: i64) -> FileNodeRecord {
    make_file_node_accessible(id, name, size, true)
}

fn make_file_node_accessible(id: &str, name: &str, size: i64, is_accessible: bool) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_string(),
        path: id.to_string(),
        name: name.to_string(),
        allocated_size: size,
        logical_size: size,
        descendant_file_count: 1,
        is_accessible,
        is_self_accessible: is_accessible,
        ..RecordSpec::default()
    })
}

#[derive(Default)]
struct Shared {
    unduplicated_allocated_size: Option<i64>,
    data_allocated_size: Option<i64>,
    link_count: Option<u64>,
    clone_identity: Option<CloneIdentity>,
}

fn shared_file_node(
    id: &str,
    allocated_size: i64,
    file_identity: FileIdentity,
    extra: Shared,
) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_string(),
        path: id.to_string(),
        name: last_component(id),
        allocated_size,
        unduplicated_allocated_size: extra.unduplicated_allocated_size,
        data_allocated_size: extra.data_allocated_size,
        logical_size: extra.unduplicated_allocated_size.unwrap_or(allocated_size),
        descendant_file_count: 1,
        file_identity: Some(file_identity),
        link_count: extra.link_count.unwrap_or(1),
        clone_identity: extra.clone_identity,
        ..RecordSpec::default()
    })
}

fn make_directory_node(id: &str, name: &str, children: &[FileNodeRecord]) -> FileNodeRecord {
    make_directory_node_with(id, name, children, true, None)
}

fn make_directory_node_with(
    id: &str,
    name: &str,
    children: &[FileNodeRecord],
    is_accessible: bool,
    is_self_accessible: Option<bool>,
) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_string(),
        path: id.to_string(),
        name: name.to_string(),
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

/// `TestFixtures.swift` `makeTestDirectoryNode` (via `FileNodeRecord.directory`).
fn make_test_directory_node(
    id: &str,
    name: &str,
    children: &[FileNodeRecord],
    link_count: u64,
) -> FileNodeRecord {
    FileNodeRecord::directory(
        DirectorySpec {
            id: id.to_string(),
            path: id.to_string(),
            name: name.to_string(),
            last_modified: None,
            file_identity: None,
            link_count,
            is_package: false,
            is_accessible: true,
        },
        children,
    )
}

fn children_map(entries: &[(&str, &[FileNodeRecord])]) -> HashMap<String, Vec<FileNodeRecord>> {
    entries
        .iter()
        .map(|(id, children)| ((*id).to_string(), children.to_vec()))
        .collect()
}

fn indexed_node_ids(store: &FileTreeStore) -> Vec<String> {
    store
        .indexed_node_indices()
        .iter()
        .filter_map(|&index| store.node(index).map(|node| node.id.clone()))
        .collect()
}

fn logical_scope(store: &FileTreeStore, id: &str) -> Option<FileTreeStore> {
    store.logical_scope(id, never).ok().flatten()
}

fn subtree(store: &FileTreeStore, id: &str) -> Option<FileTreeStore> {
    store.subtree(id, never).ok().flatten()
}

fn child_ids(store: &FileTreeStore, id: &str) -> Vec<String> {
    store
        .child_ids(Some(id))
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn ids(nodes: &[&FileNodeRecord]) -> Vec<String> {
    nodes.iter().map(|node| node.id.clone()).collect()
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

fn replacements(entries: Vec<(&str, FileTreeStore)>) -> HashMap<String, FileTreeStore> {
    entries
        .into_iter()
        .map(|(id, store)| (id.to_string(), store))
        .collect()
}

fn assert_equivalent(actual: &FileTreeStore, expected: &FileTreeStore) {
    let expected_ids = indexed_node_ids(expected);
    assert_eq!(indexed_node_ids(actual), expected_ids);
    assert_eq!(actual.nodes_by_id(), expected.nodes_by_id());
    assert_eq!(actual.child_ids_by_id(), expected.child_ids_by_id());
    for id in &expected_ids {
        assert_eq!(actual.parent_id(id), expected.parent_id(id));
    }
    let a = actual.aggregate_stats();
    let e = expected.aggregate_stats();
    assert_eq!(a.total_allocated_size, e.total_allocated_size);
    assert_eq!(a.total_logical_size, e.total_logical_size);
    assert_eq!(a.file_count, e.file_count);
    assert_eq!(a.directory_count, e.directory_count);
    assert_eq!(a.accessible_item_count, e.accessible_item_count);
    assert_eq!(a.inaccessible_item_count, e.inaccessible_item_count);
}

// MARK: - FileTreeStoreTests (line 820 onward)

#[test]
fn logical_scope_reowns_hard_link_and_clone_allocation_and_repairs_order() {
    let hard_link_identity = FileIdentity::file_system(9, 1);
    let clone_identity = CloneIdentity {
        device: 9,
        clone_id: 2,
    };
    let outside_hard_link = shared_file_node(
        "/root/A/hard.bin",
        100,
        hard_link_identity.clone(),
        Shared {
            link_count: Some(2),
            ..Shared::default()
        },
    );
    let visible_hard_link = shared_file_node(
        "/root/Home/z-hard.bin",
        0,
        hard_link_identity,
        Shared {
            unduplicated_allocated_size: Some(100),
            link_count: Some(2),
            ..Shared::default()
        },
    );
    let outside_clone = shared_file_node(
        "/root/A/clone.bin",
        100,
        FileIdentity::file_system(9, 2),
        Shared {
            data_allocated_size: Some(80),
            clone_identity: Some(clone_identity),
            ..Shared::default()
        },
    );
    let visible_clone = shared_file_node(
        "/root/Home/z-clone.bin",
        20,
        FileIdentity::file_system(9, 3),
        Shared {
            unduplicated_allocated_size: Some(100),
            data_allocated_size: Some(80),
            clone_identity: Some(clone_identity),
            ..Shared::default()
        },
    );
    let regular = make_file_node("/root/Home/regular.bin", "regular.bin", 50);
    let outside = make_directory_node(
        "/root/A",
        "A",
        &[outside_hard_link.clone(), outside_clone.clone()],
    );
    let home = make_directory_node(
        "/root/Home",
        "Home",
        &[visible_hard_link.clone(), visible_clone.clone(), regular.clone()],
    );
    let root = make_directory_node("/root", "root", &[outside.clone(), home.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root.id, &[outside.clone(), home.clone()]),
            (&outside.id, &[outside_hard_link.clone(), outside_clone.clone()]),
            (
                &home.id,
                &[visible_hard_link.clone(), visible_clone.clone(), regular.clone()],
            ),
        ]),
    );

    assert_eq!(
        child_ids(&store, &home.id),
        strings(&[&regular.id, &visible_clone.id, &visible_hard_link.id])
    );

    let scope = logical_scope(&store, &home.id).expect("scope");

    assert_eq!(scope.root().allocated_size, 250);
    assert_eq!(scope.aggregate_stats().total_allocated_size, 250);
    assert_eq!(
        scope.node_by_id(&visible_hard_link.id).map(|n| n.allocated_size),
        Some(100)
    );
    assert_eq!(
        scope.node_by_id(&visible_clone.id).map(|n| n.allocated_size),
        Some(100)
    );
    assert_eq!(
        child_ids(&scope, &home.id),
        strings(&[&visible_clone.id, &visible_hard_link.id, &regular.id])
    );
    assert_eq!(
        indexed_node_ids(&scope),
        strings(&[&home.id, &visible_clone.id, &visible_hard_link.id, &regular.id])
    );
    assert!(scope.node_by_id(&outside_hard_link.id).is_none());
    assert!(scope.node_by_id(&outside_clone.id).is_none());

    let materialized_scope = scope.materialized(never).unwrap();
    let expected_filtered = materialized_scope
        .removing_subtrees(&[regular.id.as_str()], never)
        .unwrap();
    let filtered = scope.removing_subtrees(&[regular.id.as_str()], never).unwrap();
    assert_equivalent(&filtered, &expected_filtered);
    assert_eq!(filtered.root().allocated_size, 200);
    assert_eq!(filtered.node_count(), 3);
    assert!(filtered.node_by_id(&regular.id).is_none());
    assert!(filtered.node_by_id(&outside_hard_link.id).is_none());
    assert_eq!(
        filtered
            .node_by_id(&visible_hard_link.id)
            .map(|n| n.allocated_size),
        Some(100)
    );
    assert_eq!(
        filtered.node_by_id(&visible_clone.id).map(|n| n.allocated_size),
        Some(100)
    );

    let batch_removal_ids = [regular.id.as_str(), visible_clone.id.as_str()];
    let expected_batch = materialized_scope
        .removing_subtrees(&batch_removal_ids, never)
        .unwrap();
    let filtered_batch = scope.removing_subtrees(&batch_removal_ids, never).unwrap();
    assert_equivalent(&filtered_batch, &expected_batch);

    let rescanned_regular = make_file_node(&regular.id, &regular.name, 75);
    let replaced = scope
        .replacing_subtrees(
            &replacements(vec![(&regular.id, FileTreeStore::with_root(rescanned_regular))]),
            never,
        )
        .unwrap()
        .expect("replaced");
    assert_eq!(replaced.root().allocated_size, 275);
    assert_eq!(
        replaced.node_by_id(&regular.id).map(|n| n.allocated_size),
        Some(75)
    );
    assert!(replaced.node_by_id(&outside_hard_link.id).is_none());
}

#[test]
fn wide_tree_child_map_does_not_reserve_one_entry_per_child() {
    let children: Vec<FileNodeRecord> = (0..1_024)
        .map(|index| {
            make_file_node(
                &format!("/root/item-{index}.txt"),
                &format!("item-{index}.txt"),
                1,
            )
        })
        .collect();
    let root = make_directory_node("/root", "root", &children);
    let store = FileTreeStore::from_children(root.clone(), &children_map(&[(&root.id, &children)]));

    let child_map = store.child_ids_by_id();

    assert_eq!(
        child_map.get(&root.id),
        Some(&children.iter().map(|c| c.id.clone()).collect::<Vec<_>>())
    );
    assert_eq!(child_map.len(), 1);
    assert!(child_map.capacity() < children.len());
}

#[test]
fn empty_store_falls_back_to_root_path() {
    let root = make_directory_node("/root", "root", &[]);
    let store = FileTreeStore::with_root(root.clone());

    assert_eq!(ids(&store.path_to(None)), vec![root.id.clone()]);
    assert_eq!(store.children(None).len(), 0);
}

#[test]
fn unknown_node_falls_back_to_root_path() {
    let child = make_file_node("/root/child.txt", "child.txt", 12);
    let root = make_directory_node("/root", "root", std::slice::from_ref(&child));
    let store = FileTreeStore::from_children(root.clone(), &children_map(&[(&root.id, &[child])]));

    assert_eq!(ids(&store.path_to(Some("/root/missing"))), vec![root.id.clone()]);
    assert!(store.node_by_id("/root/missing").is_none());
    assert!(store.parent("/root/missing").is_none());
}

#[test]
fn children_prefix_preserves_order_and_limit() {
    let children: Vec<FileNodeRecord> = (0..6)
        .map(|index| {
            make_file_node(
                &format!("/root/item-{index}.txt"),
                &format!("item-{index}.txt"),
                10 - index,
            )
        })
        .collect();
    let root = make_directory_node("/root", "root", &children);
    let store = FileTreeStore::from_children(root.clone(), &children_map(&[(&root.id, &children)]));

    assert_eq!(
        ids(&store.children_prefix(Some(&root.id), 3)),
        children.iter().take(3).map(|c| c.id.clone()).collect::<Vec<_>>()
    );
    assert_eq!(store.children_prefix(Some(&root.id), 99).len(), children.len());
    assert!(store.children_prefix(Some(&root.id), 0).is_empty());
}

#[test]
fn children_by_id_initializer_drops_later_duplicate_node_ids() {
    let kept = make_file_node("/root/duplicate.txt", "kept.txt", 5);
    let dropped = make_file_node(&kept.id, "dropped.txt", 50);
    let root = make_directory_node("/root", "root", &[kept.clone(), dropped.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[(&root.id, &[kept.clone(), dropped])]),
    );

    assert_eq!(
        store
            .children(Some(&root.id))
            .iter()
            .map(|c| c.name.clone())
            .collect::<Vec<_>>(),
        vec!["kept.txt".to_string()]
    );
    assert_eq!(
        store.node_by_id(&kept.id).map(|n| n.name.as_str()),
        Some("kept.txt")
    );
    assert_eq!(
        store.parent(&kept.id).map(|n| n.id.as_str()),
        Some(root.id.as_str())
    );
    assert_eq!(indexed_node_ids(&store), strings(&[&root.id, &kept.id]));
    assert_eq!(store.root().allocated_size, kept.allocated_size);
    assert_eq!(store.root().logical_size, kept.logical_size);
    assert_eq!(store.root().descendant_file_count, 1);
    assert_eq!(store.aggregate_stats().total_allocated_size, kept.allocated_size);
    assert_eq!(store.aggregate_stats().file_count, 1);
}

#[test]
fn children_by_id_initializer_repairs_nested_duplicate_totals() {
    let shared = make_file_node("/root/shared.txt", "shared.txt", 12);
    let folder = make_directory_node("/root/folder", "folder", std::slice::from_ref(&shared));
    let root = make_directory_node("/root", "root", &[shared.clone(), folder.clone()]);

    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root.id, &[shared.clone(), folder.clone()]),
            (&folder.id, std::slice::from_ref(&shared)),
        ]),
    );

    assert_eq!(
        store
            .children(Some(&root.id))
            .iter()
            .map(|c| c.id.clone())
            .collect::<HashSet<_>>(),
        HashSet::from([shared.id.clone(), folder.id.clone()])
    );
    assert!(store.children(Some(&folder.id)).is_empty());
    let stored_folder = store.node_by_id(&folder.id).unwrap();
    assert_eq!(stored_folder.allocated_size, 0);
    assert_eq!(stored_folder.logical_size, 0);
    assert_eq!(stored_folder.descendant_file_count, 0);
    assert_eq!(store.root().allocated_size, shared.allocated_size);
    assert_eq!(store.root().logical_size, shared.logical_size);
    assert_eq!(store.root().descendant_file_count, 1);
    assert_eq!(
        store.aggregate_stats().total_allocated_size,
        shared.allocated_size
    );
    assert_eq!(store.aggregate_stats().file_count, 1);
}

#[test]
fn children_by_id_initializer_repairs_accessibility_after_dropping_duplicates() {
    let kept = make_file_node("/root/duplicate.txt", "kept.txt", 5);
    let dropped = make_file_node_accessible(&kept.id, "dropped.txt", 50, false);
    let root = make_directory_node_with(
        "/root",
        "root",
        &[kept.clone(), dropped.clone()],
        false,
        Some(true),
    );

    let store = FileTreeStore::from_children(root.clone(), &children_map(&[(&root.id, &[kept, dropped])]));

    assert!(store.root().is_accessible);
    assert_eq!(store.aggregate_stats().accessible_item_count, 2);
    assert_eq!(store.aggregate_stats().inaccessible_item_count, 0);
}

#[test]
fn children_by_id_initializer_preserves_self_inaccessible_directory_after_dropping_duplicates() {
    let kept = make_file_node("/root/duplicate.txt", "kept.txt", 5);
    let dropped = make_file_node_accessible(&kept.id, "dropped.txt", 50, false);
    let root = make_directory_node_with("/root", "root", &[kept.clone(), dropped.clone()], false, None);

    let store = FileTreeStore::from_children(root.clone(), &children_map(&[(&root.id, &[kept, dropped])]));

    assert!(!store.root().is_accessible);
    assert_eq!(store.aggregate_stats().accessible_item_count, 1);
    assert_eq!(store.aggregate_stats().inaccessible_item_count, 1);
}

#[test]
fn children_by_id_initializer_orders_by_kept_children_when_duplicate_is_larger() {
    let kept = make_file_node("/root/a.txt", "a.txt", 1);
    let sibling = make_file_node("/root/b.txt", "b.txt", 50);
    let dropped = make_file_node(&kept.id, "dropped-a.txt", 100);
    let root = make_directory_node("/root", "root", &[kept.clone(), sibling.clone(), dropped.clone()]);

    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[(&root.id, &[kept.clone(), sibling.clone(), dropped])]),
    );

    assert_eq!(
        ids(&store.children(Some(&root.id))),
        strings(&[&sibling.id, &kept.id])
    );
    assert_eq!(
        store.root().allocated_size,
        sibling.allocated_size + kept.allocated_size
    );
}

#[test]
fn flat_initializer_drops_duplicate_child_references() {
    let shared = make_file_node("/root/shared.txt", "shared.txt", 12);
    let folder = make_directory_node("/root/folder", "folder", std::slice::from_ref(&shared));
    let root = make_directory_node("/root", "root", &[shared.clone(), folder.clone()]);
    let store = FileTreeStore::from_maps(
        &root.id,
        HashMap::from([
            (root.id.clone(), root.clone()),
            (shared.id.clone(), shared.clone()),
            (folder.id.clone(), folder.clone()),
        ]),
        &HashMap::from([
            (root.id.clone(), strings(&[&shared.id, &folder.id, &shared.id])),
            (folder.id.clone(), strings(&[&shared.id])),
        ]),
        None,
    );

    assert_eq!(
        ids(&store.children(Some(&root.id))),
        strings(&[&shared.id, &folder.id])
    );
    assert!(store.children(Some(&folder.id)).is_empty());
    assert_eq!(
        store.parent(&shared.id).map(|n| n.id.as_str()),
        Some(root.id.as_str())
    );
    assert_eq!(
        indexed_node_ids(&store),
        strings(&[&root.id, &shared.id, &folder.id])
    );
    let stored_folder = store.node_by_id(&folder.id).unwrap();
    assert_eq!(stored_folder.allocated_size, 0);
    assert_eq!(stored_folder.logical_size, 0);
    assert_eq!(stored_folder.descendant_file_count, 0);
    assert_eq!(store.root().allocated_size, shared.allocated_size);
    assert_eq!(store.root().logical_size, shared.logical_size);
    assert_eq!(store.root().descendant_file_count, 1);
    assert_eq!(
        store.aggregate_stats().total_allocated_size,
        shared.allocated_size
    );
    assert_eq!(store.aggregate_stats().file_count, 1);
}

#[test]
fn flat_initializer_preserves_precomputed_stats_for_empty_child_arrays() {
    let root = make_directory_node("/root", "root", &[]);
    let precomputed = AggregateStats {
        total_allocated_size: 99,
        total_logical_size: 101,
        file_count: 42,
        directory_count: 7,
        accessible_item_count: 6,
        inaccessible_item_count: 1,
    };

    let store = FileTreeStore::from_maps(
        &root.id,
        HashMap::from([(root.id.clone(), root.clone())]),
        &HashMap::from([(root.id.clone(), Vec::new())]),
        Some(precomputed),
    );

    let stats = store.aggregate_stats();
    assert_eq!(stats.total_allocated_size, precomputed.total_allocated_size);
    assert_eq!(stats.total_logical_size, precomputed.total_logical_size);
    assert_eq!(stats.file_count, precomputed.file_count);
    assert_eq!(stats.directory_count, precomputed.directory_count);
    assert_eq!(stats.accessible_item_count, precomputed.accessible_item_count);
    assert_eq!(stats.inaccessible_item_count, precomputed.inaccessible_item_count);
}

#[test]
fn flat_initializer_preserves_inaccessible_empty_materialized_directory() {
    let root = make_directory_node_with("/root", "root", &[], false, None);

    let store = FileTreeStore::from_maps(
        &root.id,
        HashMap::from([(root.id.clone(), root.clone())]),
        &HashMap::from([(root.id.clone(), Vec::new())]),
        None,
    );

    assert!(!store.root().is_accessible);
    assert_eq!(store.aggregate_stats().accessible_item_count, 0);
    assert_eq!(store.aggregate_stats().inaccessible_item_count, 1);
}

#[test]
fn replacing_subtree_rejects_replacement_ids_outside_old_subtree() {
    let target_child = make_file_node("/root/target/old.txt", "old.txt", 4);
    let target = make_directory_node("/root/target", "target", std::slice::from_ref(&target_child));
    let sibling = make_file_node("/root/sibling.txt", "sibling.txt", 8);
    let root = make_directory_node("/root", "root", &[target.clone(), sibling.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root.id, &[target.clone(), sibling.clone()]),
            (&target.id, &[target_child]),
        ]),
    );
    let colliding = make_file_node(&sibling.id, "collision.txt", 99);
    let replacement_root = make_directory_node(&target.id, "target", std::slice::from_ref(&colliding));
    let replacement_store = FileTreeStore::from_children(
        replacement_root.clone(),
        &children_map(&[(&replacement_root.id, &[colliding])]),
    );

    let error = store
        .replacing_subtrees(&replacements(vec![(&target.id, replacement_store)]), never)
        .expect_err("collision must be rejected");
    let message = error.to_string();
    assert!(message.contains("reuses an existing node ID"), "{message}");
    assert!(message.contains(&sibling.id), "{message}");
    assert_eq!(
        store.node_by_id(&sibling.id).map(|n| n.name.as_str()),
        Some(sibling.name.as_str())
    );
}

#[test]
fn shared_allocation_metadata_ignores_directory_link_counts() {
    let ordinary_file = make_file_node("/root/ordinary.dat", "ordinary.dat", 4);
    let root = make_test_directory_node("/root", "root", std::slice::from_ref(&ordinary_file), 42);
    let store = FileTreeStore::from_children(root.clone(), &children_map(&[(&root.id, &[ordinary_file])]));

    assert!(
        !store
            .subtree_contains_shared_allocation_metadata(&root.id, None, &HashSet::new(), never)
            .unwrap()
    );
}

#[test]
fn subtree_node_count_stops_at_limit() {
    let files: Vec<FileNodeRecord> = (0..10)
        .map(|index| {
            make_file_node(
                &format!("/root/file-{index}.dat"),
                &format!("file-{index}.dat"),
                1,
            )
        })
        .collect();
    let root = make_directory_node("/root", "root", &files);
    let store = FileTreeStore::from_children(root.clone(), &children_map(&[(&root.id, &files)]));

    assert_eq!(store.subtree_node_count(&root.id, 4), 4);
    assert_eq!(store.subtree_node_count(&root.id, 0), 0);
    assert_eq!(store.subtree_node_count("/missing", 4), 0);
    assert_eq!(store.subtree_node_count(&root.id, usize::MAX), files.len() + 1);

    let nested_folder = make_directory_node("/root/nested", "nested", &files);
    let nested_root = make_directory_node("/root", "root", std::slice::from_ref(&nested_folder));
    let nested_store = FileTreeStore::from_children(
        nested_root.clone(),
        &children_map(&[
            (&nested_root.id, std::slice::from_ref(&nested_folder)),
            (&nested_folder.id, &files),
        ]),
    );

    assert_eq!(nested_store.subtree_node_count(&nested_root.id, 5), 5);
    assert_eq!(nested_store.subtree_node_count(&nested_folder.id, 7), 7);
}

#[test]
fn replacing_disjoint_subtrees_rebuilds_shared_ancestors() {
    let old_a_file = make_file_node("/root/A/old.txt", "old.txt", 5);
    let old_b_file = make_file_node("/root/B/old.txt", "old.txt", 7);
    let old_a = make_directory_node("/root/A", "A", std::slice::from_ref(&old_a_file));
    let old_b = make_directory_node("/root/B", "B", std::slice::from_ref(&old_b_file));
    let sibling = make_file_node("/root/sibling.txt", "sibling.txt", 3);
    let root = make_directory_node("/root", "root", &[old_a.clone(), old_b.clone(), sibling.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root.id, &[old_a.clone(), old_b.clone(), sibling.clone()]),
            (&old_a.id, std::slice::from_ref(&old_a_file)),
            (&old_b.id, std::slice::from_ref(&old_b_file)),
        ]),
    );

    let new_a_file = make_file_node("/root/A/new.txt", "new.txt", 20);
    let new_a = make_directory_node(&old_a.id, "A", std::slice::from_ref(&new_a_file));
    let new_b_file = make_file_node("/root/B/new.txt", "new.txt", 10);
    let new_b_extra = make_file_node("/root/B/extra.txt", "extra.txt", 2);
    let new_b = make_directory_node(&old_b.id, "B", &[new_b_file.clone(), new_b_extra.clone()]);

    let updated = store
        .replacing_subtrees(
            &replacements(vec![
                (
                    &old_a.id,
                    FileTreeStore::from_children(
                        new_a.clone(),
                        &children_map(&[(&new_a.id, std::slice::from_ref(&new_a_file))]),
                    ),
                ),
                (
                    &old_b.id,
                    FileTreeStore::from_children(
                        new_b.clone(),
                        &children_map(&[(&new_b.id, &[new_b_file.clone(), new_b_extra.clone()])]),
                    ),
                ),
            ]),
            never,
        )
        .unwrap()
        .expect("updated");

    assert!(updated.node_by_id(&old_a_file.id).is_none());
    assert!(updated.node_by_id(&old_b_file.id).is_none());
    assert_eq!(
        ids(&updated.children(Some(&root.id))),
        strings(&[&new_a.id, &new_b.id, &sibling.id])
    );
    assert_eq!(
        ids(&updated.children(Some(&new_a.id))),
        strings(&[&new_a_file.id])
    );
    assert_eq!(
        ids(&updated.children(Some(&new_b.id))),
        strings(&[&new_b_file.id, &new_b_extra.id])
    );
    assert_eq!(updated.root().allocated_size, 35);
    assert_eq!(updated.root().logical_size, 35);
    assert_eq!(updated.root().descendant_file_count, 4);
    assert_eq!(updated.aggregate_stats().file_count, 4);
    assert_eq!(updated.aggregate_stats().directory_count, 3);
}

#[test]
fn replacing_subtrees_can_change_root_id() {
    let old_child = make_file_node("/root/old.txt", "old.txt", 5);
    let root = make_directory_node("/root", "root", std::slice::from_ref(&old_child));
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[(&root.id, std::slice::from_ref(&old_child))]),
    );
    let new_child = make_file_node("/replacement/new.txt", "new.txt", 9);
    let replacement_root =
        make_directory_node("/replacement", "replacement", std::slice::from_ref(&new_child));

    let updated = store
        .replacing_subtrees(
            &replacements(vec![(
                &root.id,
                FileTreeStore::from_children(
                    replacement_root.clone(),
                    &children_map(&[(&replacement_root.id, std::slice::from_ref(&new_child))]),
                ),
            )]),
            never,
        )
        .unwrap()
        .expect("updated");

    assert_eq!(updated.root_id(), replacement_root.id);
    assert_eq!(updated.root().allocated_size, 9);
    assert_eq!(updated.children(Some(&replacement_root.id)), vec![&new_child]);
    assert!(updated.node_by_id(&root.id).is_none());
    assert!(updated.node_by_id(&old_child.id).is_none());
}

#[test]
fn replacing_subtrees_rejects_overlapping_targets() {
    let leaf = make_file_node("/root/folder/leaf.txt", "leaf.txt", 4);
    let folder = make_directory_node("/root/folder", "folder", std::slice::from_ref(&leaf));
    let root = make_directory_node("/root", "root", std::slice::from_ref(&folder));
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root.id, std::slice::from_ref(&folder)),
            (&folder.id, std::slice::from_ref(&leaf)),
        ]),
    );

    let error = store
        .replacing_subtrees(
            &replacements(vec![
                (
                    &folder.id,
                    FileTreeStore::from_children(
                        folder.clone(),
                        &children_map(&[(&folder.id, std::slice::from_ref(&leaf))]),
                    ),
                ),
                (&leaf.id, FileTreeStore::with_root(leaf.clone())),
            ]),
            never,
        )
        .expect_err("overlapping targets must be rejected");
    let message = error.to_string();
    assert!(message.contains("must be disjoint"), "{message}");
}

#[test]
fn replacing_subtrees_rejects_ids_shared_by_replacement_trees() {
    let old_a = make_file_node("/root/A", "A", 1);
    let old_b = make_file_node("/root/B", "B", 1);
    let root = make_directory_node("/root", "root", &[old_a.clone(), old_b.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[(&root.id, &[old_a.clone(), old_b.clone()])]),
    );
    let shared_id = "/root/shared.txt";
    let first_shared = make_file_node(shared_id, "shared.txt", 2);
    let second_shared = make_file_node(shared_id, "shared.txt", 3);

    let error = store
        .replacing_subtrees(
            &replacements(vec![
                (&old_a.id, FileTreeStore::with_root(first_shared)),
                (&old_b.id, FileTreeStore::with_root(second_shared)),
            ]),
            never,
        )
        .expect_err("shared replacement IDs must be rejected");
    let message = error.to_string();
    assert!(message.contains(shared_id), "{message}");
    assert_eq!(store.root().allocated_size, 2);
}

#[test]
fn replacing_subtrees_rejects_id_removed_by_another_target() {
    let old_a = make_file_node("/root/A", "A", 1);
    let old_b = make_file_node("/root/B", "B", 1);
    let root = make_directory_node("/root", "root", &[old_a.clone(), old_b.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[(&root.id, &[old_a.clone(), old_b.clone()])]),
    );
    let replacement_b = make_file_node("/root/replacement-B", "replacement-B", 2);

    let error = store
        .replacing_subtrees(
            &replacements(vec![
                (&old_a.id, FileTreeStore::with_root(old_b.clone())),
                (&old_b.id, FileTreeStore::with_root(replacement_b)),
            ]),
            never,
        )
        .expect_err("ID removed by another target must be rejected");
    let message = error.to_string();
    assert!(message.contains(&old_b.id), "{message}");
}

#[test]
fn replacing_subtrees_rebalances_hard_links_across_replacement_boundaries() {
    let old_a = make_file_node("/root/A", "A", 1);
    let old_b = make_file_node("/root/B", "B", 1);
    let root = make_directory_node("/root", "root", &[old_a.clone(), old_b.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[(&root.id, &[old_a.clone(), old_b.clone()])]),
    );
    let identity = FileIdentity::file_system(9, 42);
    let link = |id: &str| {
        FileNodeRecord::new(RecordSpec {
            id: id.to_string(),
            path: id.to_string(),
            name: "link.bin".to_string(),
            allocated_size: 4_096,
            logical_size: 4_096,
            descendant_file_count: 1,
            file_identity: Some(identity.clone()),
            link_count: 2,
            ..RecordSpec::default()
        })
    };
    let first_link = link("/root/A/link.bin");
    let second_link = link("/root/B/link.bin");

    let updated = store
        .replacing_subtrees(
            &replacements(vec![
                (&old_a.id, FileTreeStore::with_root(first_link.clone())),
                (&old_b.id, FileTreeStore::with_root(second_link.clone())),
            ]),
            never,
        )
        .unwrap()
        .expect("updated");

    assert_eq!(updated.root().allocated_size, 4_096);
    assert_eq!(updated.root().logical_size, 8_192);
    assert_eq!(
        updated.node_by_id(&first_link.id).map(|n| n.allocated_size),
        Some(4_096)
    );
    assert_eq!(
        updated.node_by_id(&second_link.id).map(|n| n.allocated_size),
        Some(0)
    );
}

#[test]
fn deep_tree_indexing_and_aggregate_stats_avoid_recursive_traversal() {
    let depth: usize = 5_000;
    let leaf_id = "/root/file.txt";
    let leaf = make_file_node(leaf_id, "file.txt", 12);
    let mut nodes_by_id = HashMap::from([(leaf.id.clone(), leaf.clone())]);
    let mut child_ids_by_id: HashMap<String, Vec<String>> = HashMap::new();
    let mut child_id = leaf.id.clone();

    for level in (1..=depth).rev() {
        let node_id = format!("/root/level-{level}");
        let directory = make_directory_node(
            &node_id,
            &format!("level-{level}"),
            std::slice::from_ref(&nodes_by_id[&child_id]),
        );
        nodes_by_id.insert(node_id.clone(), directory);
        child_ids_by_id.insert(node_id.clone(), vec![child_id.clone()]);
        child_id = node_id;
    }

    let root = make_directory_node("/root", "root", std::slice::from_ref(&nodes_by_id[&child_id]));
    nodes_by_id.insert(root.id.clone(), root.clone());
    child_ids_by_id.insert(root.id.clone(), vec![child_id]);

    let store = FileTreeStore::from_maps(&root.id, nodes_by_id, &child_ids_by_id, None);

    let depth_i64 = i64::try_from(depth).unwrap();
    assert_eq!(store.path_to(Some(leaf_id)).len(), depth + 2);
    assert_eq!(store.aggregate_stats().directory_count, depth_i64 + 1);
    assert_eq!(store.aggregate_stats().file_count, 1);

    let updated = store.removing_subtrees(&[leaf_id], never).unwrap();

    assert_eq!(updated.node_count(), depth + 1);
    assert_eq!(updated.root().allocated_size, 0);
    assert_eq!(updated.aggregate_stats().directory_count, depth_i64 + 1);
    assert_eq!(updated.aggregate_stats().file_count, 0);
}

// Not ported (no Rust API yet: `VolumeCapacityAccounting`, `ScanTarget`,
// `VolumeCapacitySnapshot`):
// - testVolumeReconciliationUpdatesAndReordersExistingRemainderWithoutChangingTopology
// - testVolumeReconciliationAddsAndRemovesRemainder

// MARK: - SharedAllocationDeduplicatorTests (tree-store tests)

fn dedup_make_node(
    id: &str,
    is_directory: bool,
    allocated_size: i64,
    unduplicated_allocated_size: Option<i64>,
    descendant_file_count: i64,
    identity: Option<FileIdentity>,
    link_count: u64,
) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_string(),
        path: id.to_string(),
        name: last_component(id),
        is_directory,
        allocated_size,
        unduplicated_allocated_size,
        logical_size: allocated_size,
        descendant_file_count,
        file_identity: identity,
        link_count,
        ..RecordSpec::default()
    })
}

fn dedup_make_summarized_directory(
    id: &str,
    allocated_size: i64,
    descendant_file_count: i64,
) -> FileNodeRecord {
    dedup_make_node(id, true, allocated_size, None, descendant_file_count, None, 1)
}

fn dedup_make_directory(id: &str, children: &[FileNodeRecord]) -> FileNodeRecord {
    FileNodeRecord::directory(
        DirectorySpec {
            id: id.to_string(),
            path: id.to_string(),
            name: last_component(id),
            last_modified: None,
            file_identity: None,
            link_count: 1,
            is_package: false,
            is_accessible: true,
        },
        children,
    )
}

/// Swift `makeFile(id:allocatedSize:unduplicatedAllocatedSize:identity:linkCount:)`
/// with its default `linkCount: 2`.
fn dedup_make_file(
    id: &str,
    allocated_size: i64,
    unduplicated_allocated_size: Option<i64>,
    identity: Option<FileIdentity>,
) -> FileNodeRecord {
    dedup_make_node(
        id,
        false,
        allocated_size,
        unduplicated_allocated_size,
        1,
        identity,
        2,
    )
}

fn dedup_make_unlinked_file(id: &str, allocated_size: i64) -> FileNodeRecord {
    dedup_make_node(id, false, allocated_size, None, 1, None, 1)
}

#[test]
fn dedup_removing_winning_owner_repairs_and_resorts_promoted_owner_ancestors() {
    let identity = FileIdentity::file_system(1, 43);
    let winner = dedup_make_file("/root/A/a.bin", 100, None, Some(identity.clone()));
    let promoted = dedup_make_file("/root/B/z.bin", 0, Some(100), Some(identity));
    let sibling = dedup_make_unlinked_file("/root/B/m.bin", 50);
    let first_directory = dedup_make_directory("/root/A", std::slice::from_ref(&winner));
    let second_directory = dedup_make_directory("/root/B", &[sibling.clone(), promoted.clone()]);
    let root = dedup_make_directory("/root", &[first_directory.clone(), second_directory.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root.id, &[first_directory.clone(), second_directory.clone()]),
            (&first_directory.id, std::slice::from_ref(&winner)),
            (&second_directory.id, &[sibling.clone(), promoted.clone()]),
        ]),
    );

    let updated = store
        .removing_subtrees(&[first_directory.id.as_str()], never)
        .unwrap();

    assert!(updated.node_by_id(&winner.id).is_none());
    assert_eq!(
        updated.node_by_id(&promoted.id).map(|n| n.allocated_size),
        Some(100)
    );
    assert_eq!(
        updated.node_by_id(&second_directory.id).map(|n| n.allocated_size),
        Some(150)
    );
    assert_eq!(
        child_ids(&updated, &second_directory.id),
        strings(&[&promoted.id, &sibling.id])
    );
    assert_eq!(updated.root().allocated_size, 150);
    assert_eq!(updated.aggregate_stats().total_allocated_size, 150);
}

#[test]
fn dedup_batch_removal_promotes_remaining_hard_link_owner_once() {
    let identity = FileIdentity::file_system(1, 142);
    let winner = dedup_make_file("/root/A/a.bin", 100, None, Some(identity.clone()));
    let loser = dedup_make_file("/root/B/z.bin", 0, Some(100), Some(identity));
    let unrelated = dedup_make_unlinked_file("/root/unrelated.bin", 25);
    let first_directory = dedup_make_directory("/root/A", std::slice::from_ref(&winner));
    let second_directory = dedup_make_directory("/root/B", std::slice::from_ref(&loser));
    let root = dedup_make_directory(
        "/root",
        &[
            first_directory.clone(),
            second_directory.clone(),
            unrelated.clone(),
        ],
    );
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (
                &root.id,
                &[
                    first_directory.clone(),
                    second_directory.clone(),
                    unrelated.clone(),
                ],
            ),
            (&first_directory.id, std::slice::from_ref(&winner)),
            (&second_directory.id, std::slice::from_ref(&loser)),
        ]),
    );

    let updated = store
        .removing_subtrees(&[first_directory.id.as_str(), unrelated.id.as_str()], never)
        .unwrap();

    assert!(updated.node_by_id(&first_directory.id).is_none());
    assert!(updated.node_by_id(&unrelated.id).is_none());
    assert_eq!(updated.node_by_id(&loser.id).map(|n| n.allocated_size), Some(100));
    assert_eq!(
        updated.node_by_id(&second_directory.id).map(|n| n.allocated_size),
        Some(100)
    );
    assert_eq!(updated.root().allocated_size, 100);
    assert_eq!(updated.aggregate_stats().total_allocated_size, 100);
    assert_eq!(updated.aggregate_stats().file_count, 1);
}

#[test]
fn dedup_root_replacement_keeps_already_balanced_content_identity() {
    let identity = FileIdentity::file_system(1, 99);
    let winner = dedup_make_file("/root/a.bin", 100, None, Some(identity.clone()));
    let loser = dedup_make_file("/root/z.bin", 0, Some(100), Some(identity));
    let root = dedup_make_directory("/root", &[winner.clone(), loser.clone()]);
    let store = FileTreeStore::from_children(root.clone(), &children_map(&[(&root.id, &[winner, loser])]));

    let rebalanced = FileTreeStore::with_root(root.clone())
        .replacing_subtrees(&replacements(vec![(&root.id, store.clone())]), never)
        .unwrap()
        .expect("rebalanced");

    assert_eq!(rebalanced.content_id(), store.content_id());
    assert_eq!(rebalanced.root(), store.root());
}

#[test]
fn dedup_scoping_to_hard_link_loser_restores_visible_claim_size() {
    let identity = FileIdentity::file_system(1, 43);
    let winner = dedup_make_file("/root/A/a.bin", 100, None, Some(identity.clone()));
    let loser = dedup_make_file("/root/Z/z.bin", 0, Some(100), Some(identity));
    let winner_directory = dedup_make_directory("/root/A", std::slice::from_ref(&winner));
    let loser_directory = dedup_make_directory("/root/Z", std::slice::from_ref(&loser));
    let root = dedup_make_directory("/root", &[winner_directory.clone(), loser_directory.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root.id, &[winner_directory.clone(), loser_directory.clone()]),
            (&winner_directory.id, std::slice::from_ref(&winner)),
            (&loser_directory.id, std::slice::from_ref(&loser)),
        ]),
    );

    let scoped = subtree(&store, &loser_directory.id).expect("scoped");

    assert_eq!(scoped.root().allocated_size, 100);
    assert_eq!(scoped.node_by_id(&loser.id).map(|n| n.allocated_size), Some(100));
    assert!(scoped.node_by_id(&winner.id).is_none());
}

#[test]
fn dedup_replacing_summarized_parent_rebalances_visible_hard_links() {
    let identity = FileIdentity::file_system(1, 44);
    let sibling_file = dedup_make_file("/root/sibling/a.bin", 100, None, Some(identity.clone()));
    let sibling = dedup_make_directory("/root/sibling", std::slice::from_ref(&sibling_file));
    let summarized = dedup_make_summarized_directory("/root/folder", 0, 1);
    let root = dedup_make_directory("/root", &[sibling.clone(), summarized.clone()]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &children_map(&[
            (&root.id, &[sibling.clone(), summarized.clone()]),
            (&sibling.id, std::slice::from_ref(&sibling_file)),
        ]),
    );

    let replacement_file = dedup_make_file("/root/folder/z.bin", 0, Some(100), Some(identity));
    let replacement_root = dedup_make_directory(&summarized.id, std::slice::from_ref(&replacement_file));
    let replacement_store = FileTreeStore::from_children(
        replacement_root.clone(),
        &children_map(&[(&replacement_root.id, std::slice::from_ref(&replacement_file))]),
    );

    let updated = store
        .replacing_subtrees(&replacements(vec![(&summarized.id, replacement_store)]), never)
        .unwrap()
        .expect("updated");

    assert_eq!(
        updated.node_by_id(&replacement_file.id).map(|n| n.allocated_size),
        Some(100)
    );
    assert_eq!(
        updated.node_by_id(&sibling_file.id).map(|n| n.allocated_size),
        Some(0)
    );
    assert_eq!(updated.root().allocated_size, 100);
    assert_eq!(updated.aggregate_stats().total_allocated_size, 100);
}
