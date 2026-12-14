//! Port of `TreemapTooltipPlacementTests.swift`.

use radix_charts::geometry::{Point, Rect, Size};
use radix_charts::tooltip::{TOOLTIP_GAP, TOOLTIP_MARGIN, tooltip_origin};

const BOUNDS: Rect = Rect::new(0.0, 0.0, 600.0, 400.0);
const TOOLTIP_SIZE: Size = Size::new(200.0, 80.0);

fn origin(pointer: Point, size: Size, bounds: Rect, avoiding: Option<Rect>) -> Point {
    tooltip_origin(pointer, size, bounds, avoiding, TOOLTIP_GAP, TOOLTIP_MARGIN)
}

#[test]
fn places_tooltip_beside_pointer_and_flips_at_edges() {
    for (pointer, expected) in [
        (Point::new(100.0, 100.0), Point::new(114.0, 114.0)),
        (Point::new(580.0, 100.0), Point::new(366.0, 114.0)),
        (Point::new(100.0, 380.0), Point::new(114.0, 286.0)),
    ] {
        assert_eq!(
            origin(pointer, TOOLTIP_SIZE, BOUNDS, None),
            expected,
            "{pointer:?}"
        );
    }
}

#[test]
fn clamps_oversized_tooltip_to_bounds_margin() {
    assert_eq!(
        origin(Point::new(10.0, 10.0), Size::new(800.0, 500.0), BOUNDS, None),
        Point::new(8.0, 8.0)
    );
}

#[test]
fn tiny_bounds_do_not_produce_an_inverted_placement_area() {
    assert_eq!(
        origin(
            Point::new(5.0, 4.0),
            TOOLTIP_SIZE,
            Rect::new(0.0, 0.0, 10.0, 8.0),
            None
        ),
        Point::new(5.0, 4.0)
    );
}

#[test]
fn avoids_viewport_controls_when_alternate_placement_is_available() {
    let controls = Rect::new(440.0, 0.0, 160.0, 56.0);
    let placed = origin(Point::new(350.0, 20.0), TOOLTIP_SIZE, BOUNDS, Some(controls));
    assert_eq!(placed, Point::new(136.0, 34.0));
    assert!(!Rect::new(placed.x, placed.y, TOOLTIP_SIZE.width, TOOLTIP_SIZE.height).intersects(controls));
}
