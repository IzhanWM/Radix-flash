//! Port of `RadixCoreTests/TreemapChartModelTests.swift`: the prepared
//! layout, hit testing and arrow-key selection. Swift loads layouts through
//! an async service; here each test applies the layout directly, as the app
//! does when a background layout finishes. The tests of stale and failed
//! async requests belong to the app shell's loader.

mod common;

use common::{CancellationProbe, never};
use radix_charts::color::{ColorRole, ColorToken};
use radix_charts::geometry::{Point, Rect, Size};
use std::collections::HashSet;

use radix_charts::spatial::ChartSpatialSelectionDirection::{Down, Left, Right, Up};
use radix_charts::treemap::{TreemapHitTestIndex, TreemapSegment};
use radix_charts::treemap_model::{TreemapChartLayout, TreemapChartModel};
use radix_core::cancel::Cancelled;

fn make_treemap_segment(id: &str) -> TreemapSegment {
    TreemapSegment {
        id: id.to_owned(),
        node_id: Some(id.to_owned()),
        container_node_id: "/root".to_owned(),
        label: id.to_owned(),
        rect: Rect::new(0.0, 0.0, 1.0, 1.0),
        depth: 0,
        color_token: ColorToken::single(id, 0, ColorRole::Normal),
        total_size: 1,
        is_aggregate: false,
        grouped_item_count: None,
        shows_container_header: true,
    }
}

#[test]
fn hit_test_index_honors_cancellation_at_early_middle_and_final_polls() {
    let segment = make_treemap_segment("node");
    let completed = CancellationProbe::new(usize::MAX);
    let index = TreemapHitTestIndex::new(vec![segment.clone()], || completed.check()).unwrap();
    assert_eq!(
        index.segment_at(Point::new(100.0, 100.0), Size::new(600.0, 300.0)),
        Some(&segment)
    );
    let check_count = completed.check_count();
    for poll in [1, check_count / 2, check_count] {
        let cancelled = CancellationProbe::new(poll);
        let result = TreemapHitTestIndex::new(vec![segment.clone()], || cancelled.check());
        assert!(matches!(result, Err(Cancelled)), "poll {poll}");
    }
    assert!(TreemapHitTestIndex::new(vec![segment], never).is_ok());
}

struct Spec<'a> {
    id: &'a str,
    rect: Rect,
    depth: usize,
    container: &'a str,
    header: Option<bool>,
    label: Option<&'a str>,
    total_size: i64,
}

impl Default for Spec<'_> {
    fn default() -> Self {
        Self {
            id: "",
            rect: Rect::new(0.0, 0.0, 1.0, 1.0),
            depth: 0,
            container: "/root",
            header: None,
            label: None,
            total_size: 1,
        }
    }
}

/// Swift `makeTreemapSegment(id:rect:depth:containerNodeID:showsContainerHeader:label:totalSize:)`.
fn segment(spec: Spec<'_>) -> TreemapSegment {
    TreemapSegment {
        id: spec.id.to_owned(),
        node_id: Some(spec.id.to_owned()),
        container_node_id: spec.container.to_owned(),
        label: spec.label.unwrap_or(spec.id).to_owned(),
        rect: spec.rect,
        depth: spec.depth,
        color_token: ColorToken::single(spec.id, spec.depth, ColorRole::Normal),
        total_size: spec.total_size,
        is_aggregate: false,
        grouped_item_count: None,
        shows_container_header: spec.header.unwrap_or(spec.depth == 0),
    }
}

fn model_with(segments: Vec<TreemapSegment>) -> TreemapChartModel {
    let mut model = TreemapChartModel::new();
    model.apply_layout(TreemapChartLayout::new(segments, never).unwrap());
    model
}

const SIZE: Size = Size::new(600.0, 300.0);

fn none() -> HashSet<String> {
    HashSet::new()
}

#[test]
fn prepared_layout_replaces_paint_and_lookup_together() {
    let old = segment(Spec {
        id: "same",
        label: Some("Old"),
        total_size: 10,
        ..Spec::default()
    });
    let replacement = segment(Spec {
        id: "same",
        label: Some("New name"),
        total_size: 1_000_000,
        ..Spec::default()
    });
    let sibling = segment(Spec {
        id: "sibling",
        rect: Rect::new(0.9, 0.9, 0.1, 0.1),
        ..Spec::default()
    });
    let mut model = TreemapChartModel::new();
    for (version, current) in [old, replacement].into_iter().enumerate() {
        model.apply_layout(TreemapChartLayout::new(vec![current.clone(), sibling.clone()], never).unwrap());
        let layout = model.rendered_layout();
        assert_eq!(layout.paint().len(), model.rendered_segments().len());
        assert_eq!(
            layout.paint()[0].size_label,
            radix_core::format::size(current.total_size)
        );
        assert_eq!(
            layout.paint()[0].label_character_count,
            current.label.chars().count()
        );
        assert_eq!(model.selected_segment(Some("same")), Some(&current));
        assert_eq!(model.selected_segment(Some(&sibling.id)), Some(&sibling));
        assert_eq!(model.segment_at(Point::new(100.0, 100.0), SIZE), Some(&current));
        assert_eq!(
            model.rendered_layout_version(),
            u64::try_from(version).unwrap() + 1
        );
    }
    assert_eq!(model.selected_segment(Some("missing")), None);
    assert_eq!(model.selected_segment(None), None);
}

#[test]
fn layout_preparation_honors_cancellation_at_early_middle_and_final_polls() {
    let segments: Vec<TreemapSegment> = (0..8)
        .map(|index| {
            segment(Spec {
                id: &format!("node-{index}"),
                ..Spec::default()
            })
        })
        .collect();
    let completed = CancellationProbe::new(usize::MAX);
    let layout = TreemapChartLayout::new(segments.clone(), || completed.check()).unwrap();
    assert_eq!(layout.segments(), segments.as_slice());
    assert_eq!(layout.paint().len(), segments.len());
    let check_count = completed.check_count();
    for poll in [1, check_count / 2, check_count] {
        let cancelled = CancellationProbe::new(poll);
        assert!(
            matches!(
                TreemapChartLayout::new(segments.clone(), || cancelled.check()),
                Err(Cancelled)
            ),
            "poll {poll}"
        );
    }
}

#[test]
fn label_widths_count_grapheme_clusters() {
    let layout = TreemapChartLayout::new(
        vec![segment(Spec {
            id: "e\u{301}🇫🇷",
            label: Some("e\u{301}🇫🇷"),
            ..Spec::default()
        })],
        never,
    )
    .unwrap();
    assert_eq!(layout.paint()[0].label_character_count, 2);
}

#[test]
fn hover_tracks_segments_and_resets_with_a_new_layout() {
    let tile = segment(Spec {
        id: "tile",
        ..Spec::default()
    });
    let mut model = model_with(vec![tile.clone()]);
    assert!(model.set_hovered_segment_id(Some("tile".to_owned())));
    assert!(!model.set_hovered_segment_id(Some("tile".to_owned())));
    assert_eq!(model.hovered_segment(), Some(&tile));
    model.apply_layout(TreemapChartLayout::new(vec![tile], never).unwrap());
    assert_eq!(model.hovered_segment_id(), None);
}

#[test]
fn spatial_selection_starts_among_top_level_tiles() {
    let top_level = segment(Spec {
        id: "top-level",
        rect: Rect::new(0.4, 0.0, 0.6, 1.0),
        ..Spec::default()
    });
    let deeper = segment(Spec {
        id: "deeper",
        rect: Rect::new(0.0, 0.0, 0.2, 0.2),
        depth: 1,
        container: "top-level",
        ..Spec::default()
    });
    let mut model = model_with(vec![top_level, deeper]);
    assert_eq!(
        model
            .spatial_selection_node_id(None, Right, SIZE, &none())
            .as_deref(),
        Some("top-level")
    );
}

#[test]
fn spatial_selection_skips_items_moving_to_trash() {
    let moving = segment(Spec {
        id: "moving",
        rect: Rect::new(0.0, 0.0, 0.5, 1.0),
        ..Spec::default()
    });
    let available = segment(Spec {
        id: "available",
        rect: Rect::new(0.5, 0.0, 0.5, 1.0),
        ..Spec::default()
    });
    let mut model = model_with(vec![moving, available]);
    let excluded: HashSet<String> = ["moving".to_owned()].into();
    assert_eq!(
        model
            .spatial_selection_node_id(None, Right, SIZE, &excluded)
            .as_deref(),
        Some("available")
    );
}

#[test]
fn spatial_selection_does_not_treat_nested_tile_as_sideways_from_container_header() {
    let container = segment(Spec {
        id: "container",
        rect: Rect::new(0.0, 0.0, 0.9, 1.0),
        header: Some(true),
        ..Spec::default()
    });
    let child = segment(Spec {
        id: "child",
        rect: Rect::new(0.5, 0.1, 0.1, 0.2),
        depth: 1,
        container: "container",
        ..Spec::default()
    });
    let right_sibling = segment(Spec {
        id: "right-sibling",
        rect: Rect::new(0.9, 0.0, 0.1, 1.0),
        ..Spec::default()
    });
    let mut model = model_with(vec![container, child, right_sibling]);
    assert_eq!(
        model
            .spatial_selection_node_id(Some("container"), Right, SIZE, &none())
            .as_deref(),
        Some("right-sibling")
    );
    assert_eq!(
        model
            .spatial_selection_node_id(Some("container"), Down, SIZE, &none())
            .as_deref(),
        Some("child")
    );
}

#[test]
fn spatial_selection_does_not_move_sideways_into_ancestor_headers() {
    let ancestor = segment(Spec {
        id: "ancestor",
        rect: Rect::new(0.0, 0.0, 0.8, 1.0),
        header: Some(true),
        ..Spec::default()
    });
    let current = segment(Spec {
        id: "current",
        rect: Rect::new(0.1, 0.1, 0.5, 0.8),
        depth: 1,
        container: "ancestor",
        header: Some(true),
        ..Spec::default()
    });
    let child = segment(Spec {
        id: "child",
        rect: Rect::new(0.1, 0.2, 0.5, 0.3),
        depth: 2,
        container: "current",
        header: Some(false),
        ..Spec::default()
    });
    let right_sibling = segment(Spec {
        id: "right-sibling",
        rect: Rect::new(0.6, 0.1, 0.4, 0.8),
        depth: 1,
        container: "ancestor",
        header: Some(false),
        ..Spec::default()
    });
    let mut model = model_with(vec![ancestor, current, child, right_sibling]);
    assert_eq!(
        model
            .spatial_selection_node_id(Some("current"), Right, SIZE, &none())
            .as_deref(),
        Some("right-sibling")
    );
    assert_eq!(
        model.spatial_selection_node_id(Some("current"), Left, SIZE, &none()),
        None
    );
    assert_eq!(
        model
            .spatial_selection_node_id(Some("current"), Up, SIZE, &none())
            .as_deref(),
        Some("ancestor")
    );
}

#[test]
fn spatial_selection_measures_distance_in_current_displayed_aspect_ratio() {
    let current = segment(Spec {
        id: "current",
        rect: Rect::new(0.499, 0.499, 0.002, 0.002),
        ..Spec::default()
    });
    let normalized = segment(Spec {
        id: "normalized-favorite",
        rect: Rect::new(0.649, 0.579, 0.002, 0.002),
        ..Spec::default()
    });
    let displayed = segment(Spec {
        id: "displayed-favorite",
        rect: Rect::new(0.579, 0.649, 0.002, 0.002),
        ..Spec::default()
    });
    let mut model = model_with(vec![current, normalized, displayed]);
    assert_eq!(
        model
            .spatial_selection_node_id(Some("current"), Right, Size::new(1_000.0, 250.0), &none())
            .as_deref(),
        Some("displayed-favorite")
    );
    assert_eq!(
        model.spatial_selection_node_id(Some("current"), Right, Size::new(250.0, 1_000.0), &none()),
        None
    );
}

#[test]
fn spatial_selection_uses_exposed_container_header_instead_of_covered_center() {
    let parent = segment(Spec {
        id: "parent",
        rect: Rect::new(0.0, 0.0, 0.6, 1.0),
        header: Some(true),
        ..Spec::default()
    });
    let child = segment(Spec {
        id: "child",
        rect: Rect::new(0.0, 0.2, 0.6, 0.3),
        depth: 1,
        container: "parent",
        ..Spec::default()
    });
    let lower = segment(Spec {
        id: "lower-sibling",
        rect: Rect::new(0.0, 0.55, 0.6, 0.45),
        depth: 1,
        container: "parent",
        ..Spec::default()
    });
    let mut model = model_with(vec![parent, child, lower]);
    assert_eq!(
        model
            .spatial_selection_node_id(Some("child"), Down, SIZE, &none())
            .as_deref(),
        Some("lower-sibling")
    );
}
