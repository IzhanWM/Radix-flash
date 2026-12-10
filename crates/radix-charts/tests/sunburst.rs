//! Port of `RadixCoreTests/SunburstGeometryTests.swift`.

mod common;

use std::f64::consts::{FRAC_PI_2, PI, TAU};

use common::{
    ChartReadProbe, distinct_count, make_store, make_test_directory_node, make_test_file_node, never,
};
use radix_charts::color::{ColorComponents, ColorRole, ColorToken, sunburst_components};
use radix_charts::geometry::{Point, Size};
use radix_charts::source::DiskMapTreeReading;
use radix_charts::sunburst::{
    CENTER_RADIUS, DEFAULT_MINIMUM_ANGLE, SunburstHitTestIndex, SunburstSegment, SunburstSegmentIndex,
    center_contains, segments,
};
use radix_core::cancel::Cancelled;
use radix_core::{FileNodeRecord, RecordSpec};

fn layout(tree: &impl DiskMapTreeReading, root_id: &str, depth_limit: usize) -> Vec<SunburstSegment> {
    segments(tree, root_id, depth_limit, DEFAULT_MINIMUM_ANGLE, never).unwrap()
}

fn total_radians(segments: &[SunburstSegment]) -> f64 {
    segments.iter().map(|s| s.end_angle - s.start_angle).sum()
}

fn hit_index(segments: Vec<SunburstSegment>) -> SunburstHitTestIndex {
    SunburstHitTestIndex::new(&SunburstSegmentIndex::new(segments))
}

fn point_inside(segment: &SunburstSegment, size: Size) -> Point {
    let center = Point::new(size.width / 2.0, size.height / 2.0);
    let max_radius = size.width.min(size.height) / 2.0;
    let radius = max_radius * f64::midpoint(segment.inner_radius, segment.outer_radius);
    let angle = f64::midpoint(segment.start_angle, segment.end_angle) - FRAC_PI_2;
    Point::new(center.x + angle.cos() * radius, center.y + angle.sin() * radius)
}

fn point_in_ring(normalized_radius: f64, size: Size) -> Point {
    let center = Point::new(size.width / 2.0, size.height / 2.0);
    let max_radius = size.width.min(size.height) / 2.0;
    Point::new(center.x, center.y - normalized_radius * max_radius)
}

fn make_segment(
    id: &str,
    start_angle: f64,
    end_angle: f64,
    inner_radius: f64,
    outer_radius: f64,
    depth: usize,
) -> SunburstSegment {
    SunburstSegment {
        id: id.to_owned(),
        node_id: Some(id.to_owned()),
        container_node_id: "/root".to_owned(),
        label: id.to_owned(),
        start_angle,
        end_angle,
        inner_radius,
        outer_radius,
        depth,
        color_token: ColorToken::single(id, depth, ColorRole::Normal),
        total_size: 1,
        is_aggregate: false,
    }
}

fn components(tokens: &[ColorToken]) -> Vec<ColorComponents> {
    tokens.iter().map(sunburst_components).collect()
}

#[test]
fn top_level_segments_cover_full_circle() {
    let children = [
        make_test_file_node("/root/a", "a", 3),
        make_test_file_node("/root/b", "b", 1),
    ];
    let root = make_test_directory_node("/root", "root", &children.iter().collect::<Vec<_>>());
    let store = make_store(&root, &[(&root, &children)]);

    let segments = layout(&store, &root.id, 1);

    assert_eq!(segments.len(), 2);
    assert!((total_radians(&segments) - PI * 2.0).abs() <= 0.0001);
}

#[test]
fn mixed_zero_byte_children_do_not_overflow_parent_arc() {
    let children = [
        make_test_file_node("/root/large", "large", 10),
        make_test_file_node("/root/empty-1", "empty-1", 0),
        make_test_file_node("/root/empty-2", "empty-2", 0),
    ];
    let root = make_test_directory_node("/root", "root", &children.iter().collect::<Vec<_>>());
    let store = make_store(&root, &[(&root, &children)]);

    let segments = layout(&store, &root.id, 1);
    let last_segment = segments.last().unwrap();

    assert_eq!(segments.len(), 3);
    assert!((total_radians(&segments) - PI * 2.0).abs() <= 0.0001);
    assert!(last_segment.end_angle <= PI * 2.0 + 0.0001);
}

#[test]
fn saturated_children_stay_within_parent_arc() {
    let children = [
        make_test_file_node("/root/a", "a", i64::MAX),
        make_test_file_node("/root/b", "b", i64::MAX),
    ];
    let root = FileNodeRecord::new(RecordSpec {
        id: "/root".to_owned(),
        path: "/root".to_owned(),
        name: "root".to_owned(),
        is_directory: true,
        allocated_size: i64::MAX,
        logical_size: i64::MAX,
        descendant_file_count: 2,
        ..RecordSpec::default()
    });
    let store = make_store(&root, &[(&root, &children)]);

    let segments = layout(&store, &root.id, 1);
    let last_segment = segments.last().unwrap();

    assert_eq!(segments.len(), 2);
    assert!((total_radians(&segments) - PI * 2.0).abs() <= 0.0001);
    assert!(last_segment.end_angle <= PI * 2.0 + 0.0001);
    assert!(
        segments
            .iter()
            .all(|s| s.start_angle.is_finite() && s.end_angle.is_finite())
    );
}

#[test]
fn small_items_collapse_into_aggregate_segment() {
    for small_size in [0_i64, 1] {
        let children = [
            make_test_file_node("/root/large", "large", 100),
            make_test_file_node("/root/tiny-1", "tiny-1", small_size),
            make_test_file_node("/root/tiny-2", "tiny-2", small_size),
            make_test_file_node("/root/tiny-3", "tiny-3", small_size),
        ];
        let root = make_test_directory_node("/root", "root", &children.iter().collect::<Vec<_>>());
        let store = make_store(&root, &[(&root, &children)]);

        let segments = segments(&store, &root.id, 1, PI / 2.0, never).unwrap();
        let aggregate = segments.iter().find(|s| s.is_aggregate).unwrap();

        assert_eq!(aggregate.node_id, None, "small size {small_size}");
        assert_eq!(aggregate.label, "Smaller Items", "small size {small_size}");
        assert_eq!(aggregate.total_size, 3 * small_size, "small size {small_size}");
        assert_eq!(
            aggregate.color_token.role,
            ColorRole::Aggregate,
            "small size {small_size}"
        );
        assert_eq!(segments.len(), 2, "small size {small_size}");
        assert!(
            (aggregate.end_angle - aggregate.start_angle - (PI * 2.0 * 3.0 / 103.0)).abs() < 0.0001,
            "small size {small_size}"
        );
    }
}

#[test]
fn single_small_item_remains_an_individual_segment() {
    let large = make_test_file_node("/root/large", "large", 99);
    let small = make_test_file_node("/root/small", "small", 1);
    let root = make_test_directory_node("/root", "root", &[&large, &small]);
    let store = make_store(&root, &[(&root, &[large.clone(), small.clone()])]);

    let segments = segments(&store, &root.id, 1, PI / 2.0, never).unwrap();

    assert_eq!(segments.len(), 2);
    assert!(!segments.iter().any(|s| s.is_aggregate));
    assert_eq!(
        segments.last().and_then(|s| s.node_id.as_deref()),
        Some(small.id.as_str())
    );
    assert_eq!(segments.last().map(|s| s.total_size), Some(small.allocated_size));
}

#[test]
fn hit_tester_returns_expected_segment() {
    let children = [
        make_test_file_node("/root/a", "a", 1),
        make_test_file_node("/root/b", "b", 1),
    ];
    let root = make_test_directory_node("/root", "root", &children.iter().collect::<Vec<_>>());
    let store = make_store(&root, &[(&root, &children)]);

    let segments = layout(&store, &root.id, 1);
    let first_segment = segments.first().unwrap().clone();
    let size = Size::new(300.0, 300.0);
    let hit_point = point_inside(&first_segment, size);

    let index = hit_index(segments);
    assert_eq!(
        index.segment_at(hit_point, size).map(|s| s.id.as_str()),
        Some(first_segment.id.as_str())
    );
}

#[test]
fn center_hit_tester_matches_layout_hole() {
    let children = [make_test_file_node("/root/a", "a", 1)];
    let root = make_test_directory_node("/root", "root", &children.iter().collect::<Vec<_>>());
    let store = make_store(&root, &[(&root, &children)]);
    let segments = layout(&store, &root.id, 1);
    let first_segment = segments.first().unwrap();
    let size = Size::new(300.0, 300.0);

    assert_eq!(first_segment.inner_radius, CENTER_RADIUS);
    assert!(center_contains(Point::new(150.0, 150.0), size, CENTER_RADIUS));
    assert!(center_contains(point_in_ring(0.21, size), size, CENTER_RADIUS));
    assert!(!center_contains(point_in_ring(0.23, size), size, CENTER_RADIUS));
    let index = hit_index(segments.clone());
    assert!(index.segment_at(Point::new(150.0, 150.0), size).is_none());
}

#[test]
fn hit_test_index_finds_segment_in_matching_ring() {
    let size = Size::new(300.0, 300.0);
    let inner_ring = make_segment("inner", 0.0, TAU, 0.1, 0.3, 0);
    let outer_ring = make_segment("outer", 0.0, TAU, 0.45, 0.8, 1);
    let index = hit_index(vec![inner_ring, outer_ring]);

    assert_eq!(
        index
            .segment_at(point_in_ring(0.2, size), size)
            .map(|s| s.id.as_str()),
        Some("inner")
    );
    assert_eq!(
        index
            .segment_at(point_in_ring(0.6, size), size)
            .map(|s| s.id.as_str()),
        Some("outer")
    );
    assert!(index.segment_at(point_in_ring(0.38, size), size).is_none());
}

#[test]
fn hit_test_index_finds_angle_in_unsorted_ring() {
    let size = Size::new(300.0, 300.0);
    let first = make_segment("first", 0.0, PI, 0.1, 0.8, 0);
    let second = make_segment("second", PI, PI * 2.0, 0.1, 0.8, 0);
    let point = point_inside(&second, size);
    let index = hit_index(vec![second, first]);

    assert_eq!(
        index.segment_at(point, size).map(|s| s.id.as_str()),
        Some("second")
    );
}

#[test]
fn top_level_sibling_color_tokens_use_distinct_branches() {
    let children = [
        make_test_file_node("/root/a", "a", 3),
        make_test_file_node("/root/b", "b", 2),
        make_test_file_node("/root/c", "c", 1),
    ];
    let root = make_test_directory_node("/root", "root", &children.iter().collect::<Vec<_>>());
    let store = make_store(&root, &[(&root, &children)]);

    let segments = layout(&store, &root.id, 1);
    let tokens: Vec<ColorToken> = segments.iter().map(|s| s.color_token.clone()).collect();

    assert_eq!(
        tokens.iter().map(|t| t.branch_id.as_str()).collect::<Vec<_>>(),
        ["/root/a", "/root/b", "/root/c"]
    );
    assert_eq!(distinct_count(&components(&tokens)), 3);
}

#[test]
fn branch_color_stays_stable_when_sibling_sort_order_changes() {
    let first_store_children = [
        make_test_file_node("/root/a", "a", 3),
        make_test_file_node("/root/b", "b", 2),
    ];
    let first_root =
        make_test_directory_node("/root", "root", &first_store_children.iter().collect::<Vec<_>>());
    let first_store = make_store(&first_root, &[(&first_root, &first_store_children)]);
    let second_store_children = [
        make_test_file_node("/root/a", "a", 1),
        make_test_file_node("/root/b", "b", 4),
    ];
    let second_root =
        make_test_directory_node("/root", "root", &second_store_children.iter().collect::<Vec<_>>());
    let second_store = make_store(&second_root, &[(&second_root, &second_store_children)]);

    let first_segment = layout(&first_store, &first_root.id, 1)
        .into_iter()
        .find(|s| s.node_id.as_deref() == Some("/root/a"))
        .unwrap();
    let second_segment = layout(&second_store, &second_root.id, 1)
        .into_iter()
        .find(|s| s.node_id.as_deref() == Some("/root/a"))
        .unwrap();

    assert_eq!(
        sunburst_components(&first_segment.color_token),
        sunburst_components(&second_segment.color_token)
    );
}

#[test]
fn child_color_tokens_keep_branch_family_but_vary_by_sibling() {
    let children = [
        make_test_file_node("/root/a/one", "one", 3),
        make_test_file_node("/root/a/two", "two", 2),
        make_test_file_node("/root/a/three", "three", 1),
    ];
    let branch = make_test_directory_node("/root/a", "a", &children.iter().collect::<Vec<_>>());
    let root = make_test_directory_node("/root", "root", &[&branch]);
    let store = make_store(
        &root,
        &[(&root, std::slice::from_ref(&branch)), (&branch, &children)],
    );

    let segments = layout(&store, &root.id, 2);
    let child_tokens: Vec<ColorToken> = segments
        .iter()
        .filter(|s| s.depth == 1)
        .map(|s| s.color_token.clone())
        .collect();

    assert_eq!(
        child_tokens
            .iter()
            .map(|t| t.branch_id.clone())
            .collect::<Vec<_>>(),
        vec![branch.id.clone(); 3]
    );
    assert_eq!(distinct_count(&components(&child_tokens)), 3);
}

#[test]
fn focused_subtree_keeps_scan_root_branch_family() {
    let nested_children = [
        make_test_file_node("/root/a/child-1", "child-1", 2),
        make_test_file_node("/root/a/child-2", "child-2", 1),
    ];
    let branch_a = make_test_directory_node("/root/a", "a", &nested_children.iter().collect::<Vec<_>>());
    let branch_b = make_test_file_node("/root/b", "b", 1);
    let root = make_test_directory_node("/root", "root", &[&branch_a, &branch_b]);
    let store = make_store(
        &root,
        &[
            (&root, &[branch_a.clone(), branch_b.clone()]),
            (&branch_a, &nested_children),
        ],
    );

    let focused_segments = layout(&store, &branch_a.id, 1);

    assert_eq!(
        focused_segments
            .iter()
            .map(|s| s.color_token.branch_id.clone())
            .collect::<Vec<_>>(),
        vec![branch_a.id.clone(), branch_a.id.clone()]
    );
}

#[test]
fn layout_stops_when_cancellation_check_throws() {
    let children: Vec<_> = (0..100)
        .map(|i| make_test_file_node(&format!("/root/file-{i}"), &format!("file-{i}"), 1))
        .collect();
    let root = make_test_directory_node("/root", "root", &children.iter().collect::<Vec<_>>());
    let store = make_store(&root, &[(&root, &children)]);
    let mut cancellation_checks = 0;

    let result = segments(&store, &root.id, 2, DEFAULT_MINIMUM_ANGLE, || {
        cancellation_checks += 1;
        if cancellation_checks == 4 {
            Err(Cancelled)
        } else {
            Ok(())
        }
    });

    assert_eq!(result, Err(Cancelled));
}

#[test]
fn grouped_root_reuses_children_for_layout() {
    let children = [
        make_test_file_node("/root/visible", "visible", 999),
        make_test_file_node("/root/small-a", "small-a", 1),
        make_test_file_node("/root/small-b", "small-b", 1),
    ];
    let root = make_test_directory_node("/root", "root", &children.iter().collect::<Vec<_>>());
    let tree = ChartReadProbe::new(make_store(&root, &[(&root, &children)]));

    let segments = segments(&tree, &root.id, 1, DEFAULT_MINIMUM_ANGLE, never).unwrap();

    assert_eq!(segments.len(), 2);
    assert!(segments.iter().any(|s| s.is_aggregate));
    assert_eq!(tree.child_read_count(&root.id), 1);
    assert_eq!(tree.projected_node_count(), children.len());
}
