//! Port of `ChartRectangleSpatialSelectionTests.swift`, plus entry and
//! tie-break cases.

use radix_charts::geometry::Rect;
use radix_charts::spatial::{ChartRectangleSelectionCandidate, ChartSpatialSelectionDirection, next_node_id};

use ChartSpatialSelectionDirection::{Down, Left, Right, Up};

fn candidate(id: &str, x: f64, y: f64, width: f64, height: f64) -> ChartRectangleSelectionCandidate {
    ChartRectangleSelectionCandidate::new(id, Rect::new(x, y, width, height))
}

fn next(
    from: Option<&str>,
    direction: ChartSpatialSelectionDirection,
    candidates: &[ChartRectangleSelectionCandidate],
) -> Option<String> {
    next_node_id(from, direction, candidates)
}

#[test]
fn rectangle_navigation_uses_visible_edge_distance() {
    let candidates = [
        candidate("current", 90.0, 0.0, 10.0, 100.0),
        candidate("adjacent-header", 0.0, 0.0, 88.0, 10.0),
        candidate("distant-center", 50.0, 49.0, 10.0, 2.0),
    ];
    assert_eq!(
        next(Some("current"), Left, &candidates).as_deref(),
        Some("adjacent-header")
    );
}

#[test]
fn rectangle_navigation_does_not_treat_containing_or_contained_tile_as_sideways() {
    let candidates = [
        candidate("current", 20.0, 0.0, 10.0, 10.0),
        candidate("containing", 0.0, 0.0, 100.0, 10.0),
        candidate("child-below", 20.0, 10.0, 10.0, 10.0),
        candidate("right", 40.0, 0.0, 10.0, 10.0),
    ];
    assert_eq!(
        next(Some("current"), Right, &candidates).as_deref(),
        Some("right")
    );
    assert_eq!(
        next(Some("current"), Down, &candidates).as_deref(),
        Some("child-below")
    );
}

#[test]
fn rectangle_navigation_returns_nil_at_directional_edge() {
    let candidates = [
        candidate("left", 20.0, 20.0, 10.0, 10.0),
        candidate("right", 40.0, 20.0, 10.0, 10.0),
    ];
    assert_eq!(next(Some("right"), Right, &candidates), None);
}

#[test]
fn without_a_selection_movement_enters_from_the_opposite_edge() {
    let candidates = [
        candidate("top-left", 0.0, 0.0, 10.0, 10.0),
        candidate("top-right", 20.0, 0.0, 10.0, 10.0),
        candidate("bottom-left", 0.0, 20.0, 10.0, 10.0),
    ];
    // Down enters at the top, choosing the leftmost centre on a tie.
    assert_eq!(next(None, Down, &candidates).as_deref(), Some("top-left"));
    // Up enters at the bottom; Left at the right; Right at the left.
    assert_eq!(next(None, Up, &candidates).as_deref(), Some("bottom-left"));
    assert_eq!(next(None, Left, &candidates).as_deref(), Some("top-right"));
    assert_eq!(next(None, Right, &candidates).as_deref(), Some("top-left"));
    // An unknown selection behaves as none, and no candidates give none.
    assert_eq!(next(Some("gone"), Down, &candidates).as_deref(), Some("top-left"));
    assert_eq!(next(None, Down, &[]), None);
}

#[test]
fn equal_distances_prefer_the_better_aligned_tile_then_the_first() {
    let candidates = [
        candidate("current", 10.0, 0.0, 10.0, 10.0),
        candidate("offset", 13.0, 20.0, 10.0, 10.0),
        candidate("aligned", 10.0, 20.0, 10.0, 10.0),
        candidate("aligned-twin", 10.0, 20.0, 10.0, 10.0),
    ];
    assert_eq!(
        next(Some("current"), Down, &candidates).as_deref(),
        Some("aligned")
    );
}
