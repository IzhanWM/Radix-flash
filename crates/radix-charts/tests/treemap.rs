//! Port of `RadixCoreTests/TreemapGeometryTests.swift`.

mod common;

use std::collections::HashMap;

use common::{
    ChartReadProbe, area, contains_rect, intersection, make_store, make_test_directory_node,
    make_test_file_node, never,
};
use radix_charts::geometry::{Rect, Size};
use radix_charts::treemap::{DEFAULT_MINIMUM_TILE_AREA, TreemapSegment, segments};
use radix_core::cancel::Cancelled;
use radix_core::store::FileTreeStore;

fn layout(
    store: &FileTreeStore,
    root_id: &str,
    depth_limit: usize,
    size: Size,
    minimum_tile_area: f64,
) -> Vec<TreemapSegment> {
    segments(store, root_id, depth_limit, size, minimum_tile_area, never).unwrap()
}

#[test]
fn top_level_tiles_fill_bounds_proportionally_without_overlap() {
    let large = make_test_file_node("/root/large", "large", 75);
    let small = make_test_file_node("/root/small", "small", 25);
    let root = make_test_directory_node("/root", "root", &[&large, &small]);
    let store = make_store(&root, &[(&root, &[large.clone(), small.clone()])]);

    let segments = layout(&store, &root.id, 1, Size::new(400.0, 200.0), 1.0);

    assert_eq!(segments.len(), 2);
    let area_by_id: HashMap<&str, f64> = segments.iter().map(|s| (s.id.as_str(), area(s.rect))).collect();
    assert!((area_by_id.get(large.id.as_str()).copied().unwrap_or(0.0) - 0.75).abs() <= 0.000_001);
    assert!((area_by_id.get(small.id.as_str()).copied().unwrap_or(0.0) - 0.25).abs() <= 0.000_001);
    assert!((segments.iter().map(|s| area(s.rect)).sum::<f64>() - 1.0).abs() <= 0.000_001);
    assert!(area(intersection(segments[0].rect, segments[1].rect)) < 0.000_001);
}

#[test]
fn nested_directory_reserves_header_and_contains_descendant_tiles() {
    let nested_a = make_test_file_node("/root/folder/a", "a", 60);
    let nested_b = make_test_file_node("/root/folder/b", "b", 40);
    let folder = make_test_directory_node("/root/folder", "folder", &[&nested_a, &nested_b]);
    let sibling = make_test_file_node("/root/sibling", "sibling", 25);
    let root = make_test_directory_node("/root", "root", &[&folder, &sibling]);
    let store = make_store(
        &root,
        &[
            (&root, &[folder.clone(), sibling.clone()]),
            (&folder, &[nested_a.clone(), nested_b.clone()]),
        ],
    );

    let segments = layout(&store, &root.id, 3, Size::new(800.0, 400.0), 1.0);

    let folder_segment = segments.iter().find(|s| s.id == folder.id).unwrap();
    let first_child_segment = segments.iter().find(|s| s.id == nested_a.id).unwrap();
    let second_child_segment = segments.iter().find(|s| s.id == nested_b.id).unwrap();

    assert!(folder_segment.shows_container_header);
    assert_eq!(first_child_segment.depth, 1);
    assert_eq!(second_child_segment.depth, 1);
    assert!(contains_rect(folder_segment.rect, first_child_segment.rect));
    assert!(contains_rect(folder_segment.rect, second_child_segment.rect));
    assert!(first_child_segment.rect.min_y() > folder_segment.rect.min_y());
    assert!(second_child_segment.rect.min_y() > folder_segment.rect.min_y());
}

#[test]
fn small_siblings_collapse_into_aggregate_tile() {
    let large = make_test_file_node("/root/large", "large", 10_000);
    let small_nodes: Vec<_> = (0..4)
        .map(|i| make_test_file_node(&format!("/root/small-{i}"), &format!("small-{i}"), 1))
        .collect();
    let mut children = vec![large];
    children.extend(small_nodes);
    let refs: Vec<_> = children.iter().collect();
    let root = make_test_directory_node("/root", "root", &refs);
    let store = make_store(&root, &[(&root, &children)]);

    let segments = layout(
        &store,
        &root.id,
        1,
        Size::new(500.0, 300.0),
        DEFAULT_MINIMUM_TILE_AREA,
    );

    assert_eq!(segments.len(), 2);
    let aggregate = segments.iter().find(|s| s.is_aggregate);
    assert_eq!(aggregate.map(|a| a.label.as_str()), Some("Smaller Items"));
    assert_eq!(aggregate.map(|a| a.total_size), Some(4));
    assert_eq!(aggregate.and_then(|a| a.grouped_item_count), Some(4));
    assert_eq!(aggregate.and_then(|a| a.node_id.clone()), None);
}

#[test]
fn aggregate_size_does_not_count_zero_byte_layout_weights_as_disk_usage() {
    let large = make_test_file_node("/root/large", "large", 10_000);
    let mut children = vec![large];
    children
        .extend((0..3).map(|i| make_test_file_node(&format!("/root/empty-{i}"), &format!("empty-{i}"), 0)));
    let refs: Vec<_> = children.iter().collect();
    let root = make_test_directory_node("/root", "root", &refs);
    let store = make_store(&root, &[(&root, &children)]);

    let segments = layout(
        &store,
        &root.id,
        1,
        Size::new(500.0, 300.0),
        DEFAULT_MINIMUM_TILE_AREA,
    );

    let aggregate = segments.iter().find(|s| s.is_aggregate).unwrap();
    assert_eq!(aggregate.total_size, 0);
    assert_eq!(aggregate.grouped_item_count, Some(3));
}

#[test]
fn aggregate_tile_is_sorted_by_size_before_squarification() {
    let large = make_test_file_node("/root/large", "large", 10_000);
    let medium = make_test_file_node("/root/medium", "medium", 100);
    let mut children = vec![large.clone(), medium.clone()];
    children
        .extend((0..200).map(|i| make_test_file_node(&format!("/root/small-{i}"), &format!("small-{i}"), 1)));
    let refs: Vec<_> = children.iter().collect();
    let root = make_test_directory_node("/root", "root", &refs);
    let store = make_store(&root, &[(&root, &children)]);

    let segments = layout(
        &store,
        &root.id,
        1,
        Size::new(1_000.0, 1_000.0),
        DEFAULT_MINIMUM_TILE_AREA,
    );

    let ids: Vec<String> = segments.iter().map(|s| s.id.clone()).collect();
    assert_eq!(
        ids,
        vec![
            large.id.clone(),
            format!("treemap-aggregate-{}", root.id),
            medium.id.clone()
        ]
    );
}

#[test]
fn descendants_keep_top_level_branch_color_family() {
    let nested = make_test_file_node("/root/folder/nested", "nested", 100);
    let folder = make_test_directory_node("/root/folder", "folder", &[&nested]);
    let root = make_test_directory_node("/root", "root", &[&folder]);
    let store = make_store(
        &root,
        &[
            (&root, std::slice::from_ref(&folder)),
            (&folder, std::slice::from_ref(&nested)),
        ],
    );

    let segments = layout(&store, &root.id, 3, Size::new(600.0, 300.0), 1.0);
    let folder_segment = segments.iter().find(|s| s.id == folder.id).unwrap();
    let nested_segment = segments.iter().find(|s| s.id == nested.id).unwrap();

    assert_eq!(folder_segment.color_token.branch_id, folder.id);
    assert_eq!(nested_segment.color_token.branch_id, folder.id);
    assert_ne!(
        folder_segment.color_token.local_id,
        nested_segment.color_token.local_id
    );
}

#[test]
fn layout_stops_when_cancellation_check_throws() {
    let children: Vec<_> = (0..100)
        .map(|i: i64| make_test_file_node(&format!("/root/{i}"), &i.to_string(), 100 - i))
        .collect();
    let refs: Vec<_> = children.iter().collect();
    let root = make_test_directory_node("/root", "root", &refs);
    let store = make_store(&root, &[(&root, &children)]);
    let mut checks = 0;

    let result = segments(
        &store,
        &root.id,
        3,
        Size::new(800.0, 400.0),
        DEFAULT_MINIMUM_TILE_AREA,
        || {
            checks += 1;
            if checks > 4 { Err(Cancelled) } else { Ok(()) }
        },
    );

    assert_eq!(result, Err(Cancelled));
}

#[test]
fn tiny_directory_tile_does_not_read_unrenderable_children() {
    let file = make_test_file_node("/root/folder/file", "file", 100);
    let folder = make_test_directory_node("/root/folder", "folder", &[&file]);
    let root = make_test_directory_node("/root", "root", &[&folder]);
    let tree = ChartReadProbe::new(make_store(
        &root,
        &[
            (&root, std::slice::from_ref(&folder)),
            (&folder, std::slice::from_ref(&file)),
        ],
    ));

    let segments = segments(
        &tree,
        &root.id,
        3,
        Size::new(40.0, 40.0),
        DEFAULT_MINIMUM_TILE_AREA,
        never,
    )
    .unwrap();

    assert_eq!(segments.len(), 1);
    let tile = segments.first().unwrap();
    assert_eq!(tile.node_id.as_deref(), Some(folder.id.as_str()));
    assert!(!tile.shows_container_header);
    assert_eq!(tile.rect, Rect::new(0.0, 0.0, 1.0, 1.0));
    assert_eq!(tree.child_read_count(&folder.id), 0);
    assert_eq!(tree.projected_node_count(), 1);
}
