//! Port of `RadixCoreTests/SunburstChartModelTests.swift`: ring-based
//! arrow-key selection, hover reset and selection highlights. As for the
//! treemap, layouts are applied directly; the async request tests belong
//! to the app shell's loader.

use std::collections::HashSet;

use radix_charts::color::{ColorRole, ColorToken};
use radix_charts::geometry::{Point, Rect};
use radix_charts::spatial::ChartSpatialSelectionDirection::{self, Down, Left, Right, Up};
use radix_charts::sunburst::SunburstSegment;
use radix_charts::sunburst_model::{SunburstChartModel, SunburstSelectionRole};

struct Spec<'a> {
    id: &'a str,
    depth: usize,
    start: f64,
    end: f64,
    inner: f64,
    outer: f64,
    selectable: bool,
}

impl Default for Spec<'_> {
    fn default() -> Self {
        Self {
            id: "",
            depth: 0,
            start: 0.0,
            end: 1.0,
            inner: 0.0,
            outer: 1.0,
            selectable: true,
        }
    }
}

/// Swift `makeSegment(id:depth:startAngle:endAngle:innerRadius:outerRadius:isSelectable:)`.
fn segment(spec: Spec<'_>) -> SunburstSegment {
    SunburstSegment {
        id: spec.id.to_owned(),
        node_id: spec.selectable.then(|| spec.id.to_owned()),
        container_node_id: "/root".to_owned(),
        label: spec.id.to_owned(),
        start_angle: spec.start,
        end_angle: spec.end,
        inner_radius: spec.inner,
        outer_radius: spec.outer,
        depth: spec.depth,
        color_token: ColorToken::single(spec.id, spec.depth, ColorRole::Normal),
        total_size: 1,
        is_aggregate: false,
    }
}

fn arc(id: &str, depth: usize, start: f64, end: f64) -> SunburstSegment {
    segment(Spec {
        id,
        depth,
        start,
        end,
        ..Spec::default()
    })
}

fn loaded(segments: Vec<SunburstSegment>) -> SunburstChartModel {
    let mut model = SunburstChartModel::new();
    model.apply_segments(segments);
    model
}

fn select(
    model: &SunburstChartModel,
    from: Option<&str>,
    direction: ChartSpatialSelectionDirection,
    excluded: &[&str],
) -> Option<String> {
    let excluded: HashSet<String> = excluded.iter().map(|id| (*id).to_owned()).collect();
    model
        .keyboard_selection(from, direction, &excluded)
        .and_then(|segment| segment.node_id.clone())
}

#[test]
fn keyboard_selection_moves_around_current_ring_and_wraps() {
    let aggregate = segment(Spec {
        id: "aggregate",
        start: 1.0,
        end: 2.0,
        selectable: false,
        ..Spec::default()
    });
    let model = loaded(vec![
        arc("third", 0, 3.0, 4.0),
        aggregate,
        arc("first", 0, 0.0, 1.0),
        arc("second", 0, 2.0, 3.0),
    ]);
    assert_eq!(select(&model, Some("first"), Left, &[]).as_deref(), Some("third"));
    assert_eq!(
        select(&model, Some("first"), Right, &[]).as_deref(),
        Some("second")
    );
    assert_eq!(
        select(&model, Some("third"), Right, &[]).as_deref(),
        Some("first")
    );
}

#[test]
fn keyboard_selection_skips_items_moving_to_trash() {
    let model = loaded(vec![
        arc("first", 0, 0.0, 1.0),
        arc("moving", 0, 1.0, 2.0),
        arc("last", 0, 2.0, 3.0),
    ]);
    assert_eq!(
        select(&model, Some("first"), Right, &["moving"]).as_deref(),
        Some("last")
    );
    assert_eq!(
        select(&model, None, Right, &["first", "moving"]).as_deref(),
        Some("last")
    );
}

#[test]
fn keyboard_selection_moves_one_ring_in_and_out() {
    let model = loaded(vec![
        arc("unrelated-child", 1, 2.0, 4.0),
        arc("second-child", 1, 0.8, 2.0),
        arc("other-parent", 0, 2.0, 4.0),
        arc("first-child", 1, 0.0, 0.8),
        arc("parent", 0, 0.0, 2.0),
    ]);
    assert_eq!(
        select(&model, Some("second-child"), Up, &[]).as_deref(),
        Some("parent")
    );
    assert_eq!(
        select(&model, Some("parent"), Down, &[]).as_deref(),
        Some("second-child")
    );
    assert_eq!(select(&model, Some("parent"), Up, &[]), None);
    assert_eq!(select(&model, Some("second-child"), Down, &[]), None);
}

#[test]
fn keyboard_selection_starts_at_first_segment_in_top_level_ring() {
    let model = loaded(vec![
        arc("deeper", 1, 0.0, 1.0),
        arc("later", 0, 1.0, 2.0),
        arc("first", 0, 0.0, 1.0),
    ]);
    assert_eq!(select(&model, None, Right, &[]).as_deref(), Some("first"));
    assert_eq!(
        select(&model, Some("missing"), Down, &[]).as_deref(),
        Some("first")
    );
}

#[test]
fn keyboard_selection_uses_id_to_order_equal_angles() {
    let model = loaded(vec![arc("b", 0, 0.0, 1.0), arc("a", 0, 0.0, 1.0)]);
    assert_eq!(select(&model, None, Right, &[]).as_deref(), Some("a"));
    assert_eq!(select(&model, Some("a"), Right, &[]).as_deref(), Some("b"));
}

#[test]
fn applying_a_new_layout_clears_hover_state() {
    let mut model = loaded(vec![arc("old-segment", 0, 0.0, 1.0)]);
    assert!(model.set_hovered_segment_id(Some("old-segment".to_owned())));
    assert_eq!(
        model.hovered_segment().map(|segment| segment.id.as_str()),
        Some("old-segment")
    );
    model.apply_segments(vec![arc("new-segment", 0, 0.0, 1.0)]);
    assert_eq!(model.hovered_segment_id(), None);
    assert_eq!(model.rendered_layout_version(), 2);
    assert_eq!(model.rendered_colors().len(), 1);
}

#[test]
fn selection_overlay_segments_include_ancestors_and_selected_last() {
    let mut model = loaded(vec![
        arc("second-ancestor", 1, 0.0, 1.0),
        arc("sibling", 1, 0.0, 1.0),
        arc("first-ancestor", 0, 0.0, 1.0),
        arc("selected", 1, 0.0, 1.0),
    ]);
    let ancestors: HashSet<String> = ["first-ancestor", "selected", "second-ancestor", "missing"]
        .iter()
        .map(|id| (*id).to_owned())
        .collect();
    let overlay = model.selection_overlay_segments(Some("selected"), &ancestors);
    assert_eq!(
        overlay
            .iter()
            .map(|entry| entry.segment.id.as_str())
            .collect::<Vec<_>>(),
        ["second-ancestor", "first-ancestor", "selected"]
    );
    assert_eq!(
        overlay.iter().map(|entry| entry.role).collect::<Vec<_>>(),
        [
            SunburstSelectionRole::Ancestor,
            SunburstSelectionRole::Ancestor,
            SunburstSelectionRole::Selected
        ]
    );
    assert!(model.selection_overlay_segments(None, &ancestors).is_empty());
}

#[test]
fn selection_overlay_cache_is_invalidated_by_new_layout() {
    let mut model = loaded(vec![arc("selected", 0, 0.0, 1.0)]);
    let none = HashSet::new();
    assert_eq!(
        model
            .selection_overlay_segments(Some("selected"), &none)
            .last()
            .map(|entry| entry.segment.depth),
        Some(0)
    );
    model.apply_segments(vec![arc("selected", 1, 0.0, 1.0)]);
    assert_eq!(
        model
            .selection_overlay_segments(Some("selected"), &none)
            .last()
            .map(|entry| entry.segment.depth),
        Some(1)
    );
}

#[test]
fn keyboard_selection_point_is_the_segment_centre() {
    let quarter = segment(Spec {
        id: "quarter",
        start: 0.0,
        end: std::f64::consts::PI,
        inner: 0.5,
        outer: 1.0,
        ..Spec::default()
    });
    // The arc's middle points along +x (angles start at 12 o'clock); the
    // radius midpoint is 0.75 of the half-width.
    let point = SunburstChartModel::keyboard_selection_point(&quarter, Rect::new(0.0, 0.0, 200.0, 100.0));
    assert!(
        (point.x - (100.0 + 37.5)).abs() < 1e-9 && (point.y - 50.0).abs() < 1e-9,
        "{point:?}"
    );
    let model = loaded(vec![quarter]);
    let hit = model.segment_at(
        Point::new(150.0, 50.0),
        radix_charts::geometry::Size::new(200.0, 100.0),
    );
    assert_eq!(hit.map(|segment| segment.id.as_str()), Some("quarter"));
}
