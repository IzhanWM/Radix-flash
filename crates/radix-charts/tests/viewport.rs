//! Ports of `ChartViewportTransformTests.swift` and
//! `ChartViewportMotionTests.swift`.

use radix_charts::geometry::{Point, Rect, Size};
use radix_charts::viewport::{ChartViewportMotion, ChartViewportTransform};

fn close(lhs: f64, rhs: f64) -> bool {
    (lhs - rhs).abs() < 0.000_001
}

fn relative(transform: &ChartViewportTransform, point: Point, frame: Rect) -> (f64, f64) {
    let (local, size) = transform.local_chart_point(point, frame).unwrap();
    (local.x / size.width, local.y / size.height)
}

// MARK: - Transform

#[test]
fn control_zoom_keeps_panned_viewport_center_stable() {
    let frame = Rect::new(10.0, 20.0, 200.0, 100.0);
    let center = Point::new(frame.mid_x(), frame.mid_y());
    let original = ChartViewportTransform::new(2.0, Size::new(60.0, -20.0));
    let zoomed = original.zoomed(1.25, None, frame);
    let (before_x, before_y) = relative(&original, center, frame);
    let (after_x, after_y) = relative(&zoomed, center, frame);
    assert!(close(before_x, after_x) && close(before_y, after_y));
    assert_eq!(zoomed.zoomed(0.8, None, frame), original);
}

#[test]
fn zoom_expands_chart_around_base_center() {
    let base_frame = Rect::new(10.0, 20.0, 200.0, 100.0);
    let transform = ChartViewportTransform::IDENTITY.zoomed(2.0, None, base_frame);
    assert_eq!(transform.scale, 2.0);
    assert_eq!(transform.offset, Size::default());
    assert_eq!(transform.frame(base_frame), Rect::new(-90.0, -30.0, 400.0, 200.0));
}

#[test]
fn zoom_around_anchor_keeps_anchored_point_stable() {
    let base_frame = Rect::new(0.0, 0.0, 200.0, 200.0);
    let anchor = Point::new(150.0, 100.0);
    let transform = ChartViewportTransform::IDENTITY.zoomed(2.0, Some(anchor), base_frame);
    let (point, size) = transform.local_chart_point(anchor, base_frame).unwrap();
    assert_eq!(transform.offset, Size::new(-50.0, 0.0));
    assert_eq!(point, Point::new(300.0, 200.0));
    assert_eq!(size, Size::new(400.0, 400.0));
}

#[test]
fn zoom_around_anchor_keeps_panned_content_stable() {
    let base_frame = Rect::new(0.0, 0.0, 200.0, 100.0);
    let anchor = Point::new(60.0, 40.0);
    let transform = ChartViewportTransform::new(2.0, Size::new(30.0, -10.0));
    let original = relative(&transform, anchor, base_frame);
    let zoomed = transform.zoomed(1.5, Some(anchor), base_frame);
    let after = relative(&zoomed, anchor, base_frame);
    assert_eq!(zoomed.scale, 3.0);
    assert_eq!(zoomed.offset, Size::new(65.0, -10.0));
    assert!(close(after.0, original.0) && close(after.1, original.1));
}

#[test]
fn inverse_mapping_combines_zoom_and_pan_in_non_square_viewport() {
    let base_frame = Rect::new(0.0, 0.0, 300.0, 120.0);
    let transform = ChartViewportTransform::new(2.5, Size::new(-70.0, 35.0));
    let (point, size) = transform
        .local_chart_point(Point::new(80.0, 60.0), base_frame)
        .unwrap();
    assert_eq!(point, Point::new(375.0, 115.0));
    assert_eq!(size, Size::new(750.0, 300.0));
}

#[test]
fn pan_offset_is_constrained_to_keep_base_frame_covered() {
    let base_frame = Rect::new(0.0, 0.0, 200.0, 100.0);
    let transform = ChartViewportTransform::scaled(2.0).panned(Size::new(500.0, -500.0), base_frame);
    assert_eq!(transform.offset, Size::new(100.0, -50.0));
    assert!(transform.frame(base_frame).contains_rect(base_frame));
}

#[test]
fn revealing_point_pans_zoomed_viewport_into_safe_frame() {
    let base_frame = Rect::new(0.0, 0.0, 200.0, 200.0);
    let revealed = ChartViewportTransform::scaled(2.0).revealing(Point::new(280.0, 100.0), base_frame, 10.0);
    assert_eq!(revealed.offset, Size::new(-90.0, 0.0));
}

#[test]
fn revealing_visible_point_preserves_viewport() {
    let base_frame = Rect::new(0.0, 0.0, 200.0, 200.0);
    let transform = ChartViewportTransform::new(2.0, Size::new(20.0, -10.0));
    assert_eq!(
        transform.revealing(Point::new(100.0, 100.0), base_frame, 10.0),
        transform
    );
}

#[test]
fn constrained_shrinks_offset_for_smaller_frame() {
    let smaller_frame = Rect::new(0.0, 0.0, 120.0, 80.0);
    let transform = ChartViewportTransform::new(2.0, Size::new(100.0, -100.0)).constrained(smaller_frame);
    assert_eq!(transform.offset, Size::new(60.0, -40.0));
    assert!(transform.frame(smaller_frame).contains_rect(smaller_frame));
}

#[test]
fn zoom_out_to_minimum_resets_offset() {
    let base_frame = Rect::new(0.0, 0.0, 200.0, 100.0);
    let transform = ChartViewportTransform::new(2.0, Size::new(40.0, -20.0)).zoomed(
        0.1,
        Some(Point::new(50.0, 25.0)),
        base_frame,
    );
    assert_eq!(transform, ChartViewportTransform::IDENTITY);
}

#[test]
fn zoom_stops_at_maximum_scale() {
    let base_frame = Rect::new(0.0, 0.0, 200.0, 100.0);
    let transform = ChartViewportTransform::IDENTITY.zoomed(10.0, None, base_frame);
    assert_eq!(transform.scale, ChartViewportTransform::MAXIMUM_SCALE);
}

// MARK: - Motion

#[test]
fn animation_presents_intermediate_geometry_and_finishes_exactly() {
    let frame = Rect::new(10.0, 20.0, 200.0, 100.0);
    let anchor = Point::new(160.0, 70.0);
    let target = ChartViewportTransform::IDENTITY.zoomed(4.0, Some(anchor), frame);
    let mut motion = ChartViewportMotion::default();
    motion.move_to(target, 10.0, 1.0);
    assert_eq!(motion.transform(), ChartViewportTransform::IDENTITY);
    assert_eq!(motion.target(), target);

    motion.advance(10.5);
    assert!(motion.is_animating());
    let scale = motion.transform().scale;
    assert!(scale > 1.0 && scale < 4.0);
    assert!(motion.transform().frame(frame).contains_rect(frame));
    let (x, y) = relative(&motion.transform(), anchor, frame);
    assert!(close(x, 0.75) && close(y, 0.5), "{x} {y}");

    motion.advance(11.0);
    assert_eq!(motion.transform(), target);
    assert!(!motion.is_animating());
}

#[test]
fn gesture_interrupts_from_presented_frame_without_finishing_old_animation() {
    let frame = Rect::new(0.0, 0.0, 200.0, 100.0);
    let mut motion = ChartViewportMotion::default();
    motion.move_to(ChartViewportTransform::scaled(4.0), 0.0, 1.0);
    motion.advance(0.25);
    let dragged = motion.transform().panned(Size::new(10.0, -5.0), frame);
    motion.move_to(dragged, 0.3, 0.0);
    motion.advance(2.0);
    assert_eq!(motion.transform(), dragged);
    assert_eq!(motion.target(), dragged);
    assert!(!motion.is_animating());
}

#[test]
fn repeated_control_zoom_accumulates_at_target_but_starts_at_presented_frame() {
    let frame = Rect::new(0.0, 0.0, 200.0, 100.0);
    let mut motion = ChartViewportMotion::default();
    motion.move_to(motion.target().zoomed(1.25, None, frame), 0.0, 1.0);
    motion.advance(0.25);
    let presented = motion.transform();
    motion.move_to(motion.target().zoomed(1.25, None, frame), 0.25, 1.0);
    assert_eq!(motion.transform(), presented);
    assert_eq!(motion.target().scale, 1.5625);
    motion.advance(1.25);
    assert_eq!(motion.transform().scale, 1.5625);
}

#[test]
fn reset_interpolates_to_identity_and_stop_retains_presented_frame() {
    let mut motion = ChartViewportMotion::default();
    motion.move_to(ChartViewportTransform::new(4.0, Size::new(90.0, -40.0)), 0.0, 0.0);
    motion.move_to(ChartViewportTransform::IDENTITY, 1.0, 1.0);
    motion.advance(1.5);
    let scale = motion.transform().scale;
    assert!(scale > 1.0 && scale < 4.0);
    let presented = motion.transform();
    motion.stop();
    motion.advance(3.0);
    assert_eq!(motion.transform(), presented);
    assert_eq!(motion.target(), presented);
    assert!(!motion.is_animating());
    motion.move_to(ChartViewportTransform::IDENTITY, 4.0, 0.0);
    assert_eq!(motion.transform(), ChartViewportTransform::IDENTITY);
}
