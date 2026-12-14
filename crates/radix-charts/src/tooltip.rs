//! Port of `TreemapTooltipPlacement`: where a chart tooltip goes relative
//! to the pointer. (The tooltip's text, `TreemapTooltipContent`, needs the
//! app's size and date formatters and arrives with the chart models.)

use crate::geometry::{Point, Rect, Size};

/// The default gap between pointer and tooltip.
pub const TOOLTIP_GAP: f64 = 14.0;
/// The default margin kept inside the bounds.
pub const TOOLTIP_MARGIN: f64 = 8.0;

/// Swift `TreemapTooltipPlacement.origin(for:tooltipSize:in:avoiding:gap:margin:)`:
/// below-right of the pointer, flipped left or up where it would leave the
/// bounds (inset by `margin`), clamped inside them. With an `avoiding`
/// frame (the viewport controls), the first of the four placements that
/// does not overlap it, else the preferred one.
#[must_use]
pub fn tooltip_origin(
    pointer: Point,
    tooltip_size: Size,
    bounds: Rect,
    avoiding: Option<Rect>,
    gap: f64,
    margin: f64,
) -> Point {
    let bounds = bounds.standardized();
    let horizontal_margin = margin.max(0.0).min((bounds.width / 2.0).max(0.0));
    let vertical_margin = margin.max(0.0).min((bounds.height / 2.0).max(0.0));
    let available = bounds.inset_by(horizontal_margin, vertical_margin);
    let width = tooltip_size.width.max(0.0);
    let height = tooltip_size.height.max(0.0);
    let gap = gap.max(0.0);

    let trailing_x = pointer.x + gap;
    let leading_x = pointer.x - gap - width;
    let below_y = pointer.y + gap;
    let above_y = pointer.y - gap - height;
    let preferred_x = if trailing_x + width <= available.max_x() {
        trailing_x
    } else {
        leading_x
    };
    let alternate_x = if preferred_x == trailing_x {
        leading_x
    } else {
        trailing_x
    };
    let preferred_y = if below_y + height <= available.max_y() {
        below_y
    } else {
        above_y
    };
    let alternate_y = if preferred_y == below_y { above_y } else { below_y };
    let clamp = |value: f64, lower: f64, upper: f64| value.max(lower).min(upper);
    let candidates = [
        (preferred_x, preferred_y),
        (alternate_x, preferred_y),
        (preferred_x, alternate_y),
        (alternate_x, alternate_y),
    ]
    .map(|(x, y)| {
        Point::new(
            clamp(
                x,
                available.min_x(),
                (available.max_x() - width).max(available.min_x()),
            ),
            clamp(
                y,
                available.min_y(),
                (available.max_y() - height).max(available.min_y()),
            ),
        )
    });

    let Some(avoiding) = avoiding else {
        return candidates[0];
    };
    let avoiding = avoiding.standardized();
    candidates
        .into_iter()
        .find(|candidate| !Rect::new(candidate.x, candidate.y, width, height).intersects(avoiding))
        .unwrap_or(candidates[0])
}
