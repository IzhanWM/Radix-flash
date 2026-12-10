//! Ports of the volume-reconciliation tests in `FileTreeStoreTests.swift`.

use std::collections::HashMap;

use radix_core::snapshot::{ScanTarget, ScanTargetKind};
use radix_core::store::FileTreeStore;
use radix_core::volume::{VolumeCapacitySnapshot, reconciled_store};
use radix_core::{FileNodeRecord, RecordSpec};

const MIB: i64 = 1_024 * 1_024;

fn file(id: &str, name: &str, size: i64) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: name.to_owned(),
        allocated_size: size,
        logical_size: size,
        descendant_file_count: 1,
        ..RecordSpec::default()
    })
}

fn directory(id: &str, name: &str, children: &[&FileNodeRecord]) -> FileNodeRecord {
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
        ..RecordSpec::default()
    })
}

fn capacity(total: i64) -> VolumeCapacitySnapshot {
    VolumeCapacitySnapshot {
        total_capacity: total,
        available_capacity: 0,
        available_capacity_for_important_usage: None,
    }
}

fn indexed_ids(store: &FileTreeStore) -> Vec<String> {
    store
        .indexed_node_indices()
        .iter()
        .filter_map(|&i| store.node(i))
        .map(|n| n.id.clone())
        .collect()
}

fn volume_target(id: &str) -> ScanTarget {
    ScanTarget::from_path(id, Some(ScanTargetKind::Volume), None)
}

#[test]
fn volume_reconciliation_updates_and_reorders_existing_remainder_without_changing_topology() {
    let nested = file("/root/folder/nested.bin", "nested.bin", 300 * MIB);
    let folder = directory("/root/folder", "folder", &[&nested]);
    let payload = file("/root/payload.bin", "payload.bin", 200 * MIB);
    let remainder = FileNodeRecord::new(RecordSpec {
        id: "/root#system-unattributed".to_owned(),
        path: "/root".to_owned(),
        name: "System & Unattributed".to_owned(),
        allocated_size: 32 * MIB,
        logical_size: 0,
        descendant_file_count: 0,
        is_synthetic: true,
        ..RecordSpec::default()
    });
    let root = directory("/root", "root", &[&folder, &payload, &remainder]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &HashMap::from([
            (
                root.id.clone(),
                vec![folder.clone(), payload.clone(), remainder.clone()],
            ),
            (folder.id.clone(), vec![nested.clone()]),
        ]),
    );
    let original = *store.aggregate_stats();
    let target = volume_target(&root.id);

    let grown = reconciled_store(&store, &target, Some(&capacity(1_200 * MIB)), false);
    let grown_remainder = grown.node_by_id(&remainder.id).expect("remainder");
    assert_ne!(grown.content_id(), store.content_id());
    assert_ne!(grown.backing_storage_id(), store.backing_storage_id());
    assert_eq!(grown.root().allocated_size, 1_200 * MIB);
    assert_eq!(grown_remainder.allocated_size, 700 * MIB);
    assert_eq!(grown_remainder.name, "System & Unattributed");
    assert!(grown_remainder.is_synthetic);
    assert!(grown_remainder.is_accessible);
    assert_eq!(grown_remainder.logical_size, 0);
    assert_eq!(
        grown.child_ids(Some(&root.id)),
        [remainder.id.as_str(), &folder.id, &payload.id]
    );
    assert_eq!(
        indexed_ids(&grown),
        [
            root.id.as_str(),
            &remainder.id,
            &folder.id,
            &nested.id,
            &payload.id
        ]
    );
    assert_eq!(grown.parent_id(&remainder.id), Some(root.id.as_str()));
    assert_eq!(grown.parent_id(&nested.id), Some(folder.id.as_str()));
    let stats = grown.aggregate_stats();
    assert_eq!(
        (
            stats.file_count,
            stats.directory_count,
            stats.accessible_item_count,
            stats.inaccessible_item_count
        ),
        (
            original.file_count,
            original.directory_count,
            original.accessible_item_count,
            original.inaccessible_item_count
        )
    );

    let shrunk = reconciled_store(&grown, &target, Some(&capacity(532 * MIB)), true);
    let shrunk_remainder = shrunk.node_by_id(&remainder.id).expect("remainder");
    assert_ne!(shrunk.content_id(), grown.content_id());
    assert_eq!(shrunk.root().allocated_size, 532 * MIB);
    assert_eq!(shrunk_remainder.allocated_size, 32 * MIB);
    assert_eq!(shrunk_remainder.name, "Excluded & Unattributed");
    assert_eq!(
        shrunk.child_ids(Some(&root.id)),
        [folder.id.as_str(), &payload.id, &remainder.id]
    );
    assert_eq!(
        indexed_ids(&shrunk),
        [
            root.id.as_str(),
            &folder.id,
            &nested.id,
            &payload.id,
            &remainder.id
        ]
    );
    let stats = shrunk.aggregate_stats();
    assert_eq!(
        (
            stats.file_count,
            stats.directory_count,
            stats.accessible_item_count,
            stats.inaccessible_item_count
        ),
        (
            original.file_count,
            original.directory_count,
            original.accessible_item_count,
            original.inaccessible_item_count
        )
    );
}

#[test]
fn volume_reconciliation_adds_and_removes_remainder() {
    let nested = file("/root/folder/nested.bin", "nested.bin", 100 * MIB);
    let folder = directory("/root/folder", "folder", &[&nested]);
    let payload = file("/root/payload.bin", "payload.bin", 100 * MIB);
    let root = directory("/root", "root", &[&folder, &payload]);
    let store = FileTreeStore::from_children(
        root.clone(),
        &HashMap::from([
            (root.id.clone(), vec![folder.clone(), payload.clone()]),
            (folder.id.clone(), vec![nested.clone()]),
        ]),
    );
    let original = *store.aggregate_stats();
    let target = volume_target(&root.id);

    let grown = reconciled_store(&store, &target, Some(&capacity(400 * MIB)), false);
    let remainder_id = grown
        .children(Some(&root.id))
        .into_iter()
        .find(|node| node.is_synthetic)
        .map(|node| node.id.clone())
        .expect("remainder added");
    assert_eq!(grown.node_count(), store.node_count() + 1);
    assert_eq!(
        grown.node_by_id(&remainder_id).map(|n| n.allocated_size),
        Some(200 * MIB)
    );
    assert_eq!(grown.parent_id(&nested.id), Some(folder.id.as_str()));
    assert_eq!(
        grown.aggregate_stats().accessible_item_count,
        original.accessible_item_count + 1
    );

    let restored = reconciled_store(&grown, &target, Some(&capacity(200 * MIB)), false);
    assert_eq!(restored.node_count(), store.node_count());
    assert!(restored.node_by_id(&remainder_id).is_none());
    assert_eq!(indexed_ids(&restored), indexed_ids(&store));
    assert_eq!(restored.parent_id(&nested.id), Some(folder.id.as_str()));
    assert_eq!(*restored.aggregate_stats(), original);
}
