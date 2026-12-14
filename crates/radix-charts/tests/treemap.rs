//! Port of `RadixCoreTests/TreemapGeometryTests.swift`.

mod common;

use std::collections::HashMap;

use common::{
    ChartReadProbe, area, contains_rect, intersection, make_store, make_test_directory_node,
    make_test_file_node, mid_x, mid_y, never,
};
use radix_charts::color::{Appearance, ColorRole, ColorToken, treemap_components};
use radix_charts::geometry::{Point, Rect, Size};
use radix_charts::treemap::{
    DEFAULT_MINIMUM_TILE_AREA, TreemapHitTestIndex, TreemapSegment, display_rect, rect_in, segments,
    stroke_rect,
};
use radix_charts::viewport::ChartViewportTransform;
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

fn make_treemap_segment(id: &str, rect: Rect, depth: usize, container_node_id: &str) -> TreemapSegment {
    TreemapSegment {
        id: id.to_owned(),
        node_id: Some(id.to_owned()),
        container_node_id: container_node_id.to_owned(),
        label: id.to_owned(),
        rect,
        depth,
        color_token: ColorToken::single(id, 0, ColorRole::Normal),
        total_size: 1,
        is_aggregate: false,
        grouped_item_count: None,
        shows_container_header: false,
    }
}

fn hit_index(segments: Vec<TreemapSegment>) -> TreemapHitTestIndex {
    TreemapHitTestIndex::new(segments, never).unwrap()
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
fn hit_testing_prefers_deepest_containing_tile() {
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
    let size = Size::new(600.0, 300.0);
    let segments = layout(&store, &root.id, 3, size, 1.0);
    let nested_segment = segments.iter().find(|s| s.id == nested.id).unwrap();
    let point = Point::new(
        mid_x(nested_segment.rect) * size.width,
        mid_y(nested_segment.rect) * size.height,
    );

    let index = hit_index(segments.clone());
    let hit = index.segment_at(point, size);

    assert_eq!(hit.map(|s| s.id.as_str()), Some(nested.id.as_str()));
}

#[test]
fn hit_testing_leaves_structural_gutters_unassigned() {
    let left = make_treemap_segment("left", Rect::new(0.0, 0.0, 0.5, 1.0), 0, "/root");
    let right = make_treemap_segment("right", Rect::new(0.5, 0.0, 0.5, 1.0), 0, "/root");
    let size = Size::new(600.0, 300.0);
    let index = hit_index(vec![left, right]);

    assert!(index.segment_at(Point::new(300.0, 150.0), size).is_none());
}

#[test]
fn renderer_maps_segment_into_offset_content_frame() {
    let segment = make_treemap_segment("mapped", Rect::new(0.25, 0.2, 0.5, 0.4), 0, "/root");
    let content_frame = Rect::new(-100.0, 50.0, 800.0, 400.0);

    assert_eq!(
        rect_in(&segment, content_frame),
        Rect::new(100.0, 130.0, 400.0, 160.0)
    );
    assert_eq!(
        display_rect(&segment, content_frame),
        Rect::new(100.75, 130.75, 398.5, 158.5)
    );
}

#[test]
fn transformed_pointer_hits_rendered_segment() {
    let parent = make_treemap_segment("parent", Rect::new(0.25, 0.25, 0.5, 0.5), 0, "/root");
    let child = make_treemap_segment("child", Rect::new(0.4, 0.4, 0.2, 0.2), 1, &parent.id);
    let base_frame = Rect::new(20.0, 30.0, 400.0, 200.0);
    let transform = ChartViewportTransform::new(2.0, Size::new(-50.0, 20.0));
    let content_frame = transform.frame(base_frame);
    let rendered = display_rect(&child, content_frame);
    let pointer = Point::new(mid_x(rendered), mid_y(rendered));
    let (point, size) = transform.local_chart_point(pointer, base_frame).unwrap();

    assert!(base_frame.contains(pointer));
    let child_id = child.id.clone();
    assert_eq!(
        hit_index(vec![parent, child])
            .segment_at(point, size)
            .map(|s| s.id.clone()),
        Some(child_id)
    );
}

#[test]
fn hit_testing_matches_rendered_rects_across_fractional_chart_size() {
    let segments = vec![
        make_treemap_segment("left", Rect::new(0.0, 0.0, 0.6, 1.0), 0, "/root"),
        make_treemap_segment("right", Rect::new(0.6, 0.0, 0.4, 1.0), 0, "/root"),
    ];
    let size = Size::new(617.5, 293.25);
    let index = hit_index(segments.clone());

    let mut x = 0.25;
    while x < size.width {
        let mut y = 0.25;
        while y < size.height {
            let point = Point::new(x, y);
            let expected = segments
                .iter()
                .rev()
                .find(|segment| display_rect(segment, Rect::from_size(size)).contains(point));
            assert_eq!(
                index.segment_at(point, size).map(|s| s.id.as_str()),
                expected.map(|s| s.id.as_str()),
                "Hit-test mismatch at ({}, {})",
                point.x,
                point.y
            );
            y += 4.5;
        }
        x += 3.75;
    }
}

#[test]
fn small_tiles_do_not_produce_an_out_of_bounds_selection_stroke_rect() {
    let segment = make_treemap_segment("tiny", Rect::new(0.0, 0.0, 0.004, 1.0), 0, "/root");
    let content_frame = Rect::new(0.0, 0.0, 500.0, 300.0);

    assert_eq!(stroke_rect(&segment, content_frame, 2.75), None);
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
fn focused_layout_preserves_global_branch_and_sibling_color_identity() {
    let first = make_test_file_node("/root/folder/first", "first", 200);
    let second = make_test_file_node("/root/folder/second", "second", 100);
    let folder = make_test_directory_node("/root/folder", "folder", &[&first, &second]);
    let sibling = make_test_file_node("/root/sibling", "sibling", 600);
    let root = make_test_directory_node("/root", "root", &[&folder, &sibling]);
    let store = make_store(
        &root,
        &[
            (&root, &[folder.clone(), sibling.clone()]),
            (&folder, &[first.clone(), second.clone()]),
        ],
    );
    let size = Size::new(1_200.0, 600.0);
    let root_segments = layout(&store, &root.id, 2, size, 1.0);
    let focused_segments = layout(&store, &folder.id, 1, size, 1.0);
    let root_token = &root_segments
        .iter()
        .find(|s| s.node_id.as_deref() == Some(first.id.as_str()))
        .unwrap()
        .color_token;
    let focused_token = &focused_segments
        .iter()
        .find(|s| s.node_id.as_deref() == Some(first.id.as_str()))
        .unwrap()
        .color_token;

    for appearance in [Appearance::Light, Appearance::Dark] {
        assert_eq!(
            treemap_components(focused_token, appearance).hue,
            treemap_components(root_token, appearance).hue
        );
    }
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
