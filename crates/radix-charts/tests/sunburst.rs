//! Port of `RadixCoreTests/SunburstGeometryTests.swift`.

mod common;

use std::collections::HashSet;
use std::f64::consts::PI;

use common::{ChartReadProbe, make_store, make_test_directory_node, make_test_file_node, never};
use radix_charts::source::{DiskMapTreeReading, DiskMapTreeStore, Space};
use radix_charts::sunburst::{DEFAULT_MINIMUM_ANGLE, Rings, SunburstSegment, segments};
use radix_core::cancel::Cancelled;
use radix_core::{FileNodeRecord, RecordSpec};

fn layout(tree: &impl DiskMapTreeReading, root_id: &str, depth_limit: usize) -> Vec<SunburstSegment> {
    segments(tree, root_id, depth_limit, DEFAULT_MINIMUM_ANGLE, never).unwrap()
}

fn total_radians(segments: &[SunburstSegment]) -> f64 {
    segments.iter().map(|s| s.end_angle - s.start_angle).sum()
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
        assert_eq!(aggregate.grouped_item_count, Some(3), "small size {small_size}");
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
fn top_level_sibling_color_tokens_use_distinct_branches() {
    let children = [
        make_test_file_node("/root/a", "a", 3),
        make_test_file_node("/root/b", "b", 2),
        make_test_file_node("/root/c", "c", 1),
    ];
    let root = make_test_directory_node("/root", "root", &children.iter().collect::<Vec<_>>());
    let store = make_store(&root, &[(&root, &children)]);

    let segments = layout(&store, &root.id, 1);
    let tokens: Vec<_> = segments.iter().map(|s| &s.color_token).collect();

    assert_eq!(
        tokens.iter().map(|t| t.branch_id.as_str()).collect::<Vec<_>>(),
        ["/root/a", "/root/b", "/root/c"]
    );
    let indexes: HashSet<usize> = tokens.iter().map(|t| t.branch_index).collect();
    assert_eq!(indexes.len(), 3);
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
    let child_tokens: Vec<_> = segments
        .iter()
        .filter(|s| s.depth == 1)
        .map(|s| &s.color_token)
        .collect();

    assert_eq!(
        child_tokens
            .iter()
            .map(|t| t.branch_id.clone())
            .collect::<Vec<_>>(),
        vec![branch.id.clone(); 3]
    );
    let local_ids: HashSet<&str> = child_tokens.iter().map(|t| t.local_id.as_str()).collect();
    assert_eq!(local_ids.len(), 3);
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

#[test]
fn rings_fill_the_disc_and_shallow_maps_keep_a_larger_middle() {
    for level_count in 1..=10 {
        let rings = Rings::new(level_count);
        assert!((rings.outer_radius(level_count - 1) - Rings::OUTER_RADIUS).abs() < 1e-12);
        assert_eq!(rings.inner_radius(0), rings.center_radius());
        let widths: Vec<f64> = (0..level_count)
            .map(|level| rings.outer_radius(level) - rings.inner_radius(level))
            .collect();
        assert!(
            widths.windows(2).all(|pair| pair[0] > pair[1]),
            "{level_count} levels"
        );
        for level in 1..level_count {
            assert_eq!(rings.inner_radius(level), rings.outer_radius(level - 1));
        }
    }
    assert!(Rings::new(1).center_radius() > Rings::new(2).center_radius());
    assert_eq!(Rings::new(4).center_radius(), Rings::new(9).center_radius());
}

#[test]
fn rings_depend_on_the_levels_found_not_on_the_limit() {
    let file = make_test_file_node("/root/file", "file", 3);
    let root = make_test_directory_node("/root", "root", &[&file]);
    let store = make_store(&root, &[(&root, std::slice::from_ref(&file))]);

    let segment = &layout(&store, &root.id, 6)[0];

    let rings = Rings::new(1);
    assert_eq!(segment.inner_radius, rings.center_radius());
    assert_eq!(segment.outer_radius, rings.outer_radius(0));
}

#[test]
fn volume_space_is_beside_the_contents_and_free_space_comes_last() {
    let children = [
        make_test_file_node("/volume/large", "large", 5_000),
        make_test_file_node("/volume/tiny-1", "tiny-1", 1),
        make_test_file_node("/volume/tiny-2", "tiny-2", 1),
    ];
    let root = make_test_directory_node("/volume", "Volume", &children.iter().collect::<Vec<_>>());
    let space = |bytes, name: &str| Space {
        bytes,
        name: name.to_owned(),
    };
    let tree = DiskMapTreeStore::with_volume_space(
        make_store(&root, &[(&root, &children)]),
        space(4_997, "Free Space"),
        Some(space(1, "System & Unattributed")),
    );

    let segments = layout(&tree, tree.root_id(), 1);

    // Too little space for a segment is still never one of the Smaller Items.
    let labels: Vec<&str> = segments.iter().map(|s| s.label.as_str()).collect();
    assert_eq!(
        labels,
        ["large", "System & Unattributed", "Smaller Items", "Free Space"]
    );
    assert_eq!(segments[2].total_size, 2);
    assert!((total_radians(&segments[3..]) / (PI * 2.0) - 0.4997).abs() < 1e-9);
    assert_eq!(tree.node(tree.root_id()).unwrap().allocated_size, 10_000);
    for id in [&segments[1].id, &segments[3].id] {
        assert_eq!(tree.parent_id(id).as_deref(), Some(tree.root_id()));
        assert_eq!(tree.node(id).unwrap().id, *id);
    }
}
