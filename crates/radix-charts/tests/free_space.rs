//! Port of `RadixCoreTests/DiskMapFreeSpaceVisualizationTests.swift`.
//!
//! Swift's `freeSpaceDetail(for:)` formats the reclaimable estimate into a
//! localized string; the Rust port exposes the raw estimate through
//! `DiskMapTreeStore::free_space_reclaimable_estimate`, which these tests
//! check instead ("About 30 bytes reclaimable" -> `Some(Some(30))`, plain
//! "Free space at scan time" -> `Some(None)`).

mod common;

use std::f64::consts::PI;

use common::{DISTANT_PAST, make_store, make_test_directory_node, make_test_file_node, never};
use radix_charts::color::{ColorRole, sunburst_components};
use radix_charts::source::{DiskMapTreeReading, is_free_space_node_id, visualization_input};
use radix_charts::sunburst::{DEFAULT_MINIMUM_ANGLE, SunburstSegment, segments};
use radix_core::snapshot::{ScanSnapshot, ScanTarget, ScanTargetKind, SnapshotSpec};
use radix_core::store::FileTreeStore;
use radix_core::volume::VolumeCapacitySnapshot;

fn make_snapshot(
    store: FileTreeStore,
    capacity: Option<VolumeCapacitySnapshot>,
    kind: ScanTargetKind,
) -> ScanSnapshot {
    let target = ScanTarget::from_path(&store.root().path, Some(kind), None);
    let mut spec = SnapshotSpec::new(target, store, DISTANT_PAST, Some(DISTANT_PAST), Vec::new(), true);
    spec.volume_capacity = capacity;
    ScanSnapshot::new(spec)
}

const fn capacity(total: i64, available: i64, important: Option<i64>) -> VolumeCapacitySnapshot {
    VolumeCapacitySnapshot {
        total_capacity: total,
        available_capacity: available,
        available_capacity_for_important_usage: important,
    }
}

fn segment_fraction(segment: &SunburstSegment) -> f64 {
    (segment.end_angle - segment.start_angle) / (PI * 2.0)
}

fn layout(tree: &impl DiskMapTreeReading, root_id: &str) -> Vec<SunburstSegment> {
    segments(tree, root_id, 1, DEFAULT_MINIMUM_ANGLE, never).unwrap()
}

fn child_ids(tree: &impl DiskMapTreeReading, id: &str) -> Vec<String> {
    tree.children(id, &mut never)
        .unwrap()
        .into_iter()
        .map(|child| child.id)
        .collect()
}

#[test]
fn volume_root_adds_recorded_free_space_to_scanned_allocation() {
    let used = make_test_file_node("/volume/used.bin", "used.bin", 60);
    let root = make_test_directory_node("/volume", "Volume", &[&used]);
    let store = make_store(&root, &[(&root, std::slice::from_ref(&used))]);
    let snapshot = make_snapshot(
        store.clone(),
        Some(capacity(100, 40, Some(70))),
        ScanTargetKind::Volume,
    );
    let larger_free_space_snapshot =
        make_snapshot(store, Some(capacity(140, 80, None)), ScanTargetKind::Volume);

    let input = visualization_input(&snapshot, &root, true);
    let larger_free_space_input = visualization_input(&larger_free_space_snapshot, &root, true);
    let segments = layout(&input.tree_store, &input.root_node.id);
    let free_segment = segments
        .iter()
        .find(|s| is_free_space_node_id(s.node_id.as_deref()))
        .unwrap();
    let used_segment = segments
        .iter()
        .find(|s| s.node_id.as_deref() == Some(root.id.as_str()))
        .unwrap();
    let larger_free_space_used_segment = layout(
        &larger_free_space_input.tree_store,
        &larger_free_space_input.root_node.id,
    )
    .into_iter()
    .find(|s| s.node_id.as_deref() == Some(root.id.as_str()))
    .unwrap();

    assert_eq!(input.root_node.allocated_size, 100);
    assert_eq!(used_segment.total_size, 60);
    assert_eq!(used_segment.color_token.role, ColorRole::Normal);
    assert_eq!(used_segment.color_token.branch_index, 0);
    assert_eq!(
        sunburst_components(&used_segment.color_token),
        sunburst_components(&larger_free_space_used_segment.color_token)
    );
    assert_eq!(free_segment.label, "Free Space");
    let free_node_id = free_segment.node_id.as_deref().unwrap();
    assert_eq!(
        input.tree_store.free_space_reclaimable_estimate(free_node_id),
        Some(Some(30))
    );
    assert_eq!(
        larger_free_space_input
            .tree_store
            .free_space_reclaimable_estimate(free_node_id),
        Some(None)
    );
    assert_eq!(free_segment.total_size, 40);
    assert_eq!(free_segment.color_token.role, ColorRole::FreeSpace);
    assert!((segment_fraction(free_segment) - 0.4).abs() <= 0.0001);
    assert!(snapshot.tree_store.node_by_id(free_node_id).is_none());
}

#[test]
fn free_space_requires_setting_and_focused_volume_root() {
    let file = make_test_file_node("/folder/file.txt", "file.txt", 10);
    let folder_root = make_test_directory_node("/folder", "folder", &[&file]);
    let folder_store = make_store(&folder_root, &[(&folder_root, std::slice::from_ref(&file))]);
    let capacity = capacity(100, 90, None);
    let folder_snapshot = make_snapshot(folder_store, Some(capacity), ScanTargetKind::Folder);

    let folder_input = visualization_input(&folder_snapshot, &folder_root, true);

    assert_eq!(folder_input.root_node.id, folder_root.id);
    assert_eq!(folder_input.root_node.allocated_size, folder_root.allocated_size);

    let child = make_test_directory_node("/volume/child", "child", &[&file]);
    let volume_root = make_test_directory_node("/volume", "Volume", &[&child]);
    let volume_store = make_store(&volume_root, &[(&volume_root, std::slice::from_ref(&child))]);
    let volume_snapshot = make_snapshot(volume_store, Some(capacity), ScanTargetKind::Volume);
    let disabled_input = visualization_input(&volume_snapshot, &volume_root, false);
    assert_eq!(disabled_input.root_node.id, volume_root.id);

    let focused_child_input = visualization_input(&volume_snapshot, &child, true);

    assert_eq!(focused_child_input.root_node.id, child.id);
    assert!(
        !child_ids(&focused_child_input.tree_store, &focused_child_input.root_node.id)
            .iter()
            .any(|id| is_free_space_node_id(Some(id)))
    );
    assert!(!is_free_space_node_id(Some("/tmp/file#radix-free-space")));
}

#[test]
fn free_space_omitted_for_missing_or_zero_capacity_and_overlapping_allocations() {
    for capacity in [
        None,
        Some(capacity(500_000_000, 0, None)),
        Some(capacity(500_000_000, 400_000_000, None)),
    ] {
        let file = make_test_file_node("/volume/file.bin", "file.bin", 200_000_000);
        let root = make_test_directory_node("/volume", "Volume", &[&file]);
        let snapshot = make_snapshot(
            make_store(&root, &[(&root, std::slice::from_ref(&file))]),
            capacity,
            ScanTargetKind::Volume,
        );

        let input = visualization_input(&snapshot, &root, true);

        assert_eq!(input.root_node.id, root.id, "capacity {capacity:?}");
        assert_eq!(
            child_ids(&input.tree_store, &root.id),
            vec![file.id.clone()],
            "capacity {capacity:?}"
        );
    }
}
