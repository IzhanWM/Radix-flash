//! Port of `ChartViewportTransform` and `ChartViewportMotion`: the zoom and
//! pan transform shared by chart drawing and hit testing, and its
//! ease-out animation.

use crate::geometry::{Point, Rect, Size};

/// Swift `ChartViewportTransform`: a scale (1–4) about the base frame's
/// centre plus an offset, constrained so the zoomed chart always covers the
/// base frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChartViewportTransform {
    pub scale: f64,
    pub offset: Size,
}

impl Default for ChartViewportTransform {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl ChartViewportTransform {
    pub const IDENTITY: Self = Self {
        scale: Self::MINIMUM_SCALE,
        offset: Size::new(0.0, 0.0),
    };
    pub const MINIMUM_SCALE: f64 = 1.0;
    pub const MAXIMUM_SCALE: f64 = 4.0;
    pub const ZOOM_IN_FACTOR: f64 = 1.25;
    pub const ZOOM_OUT_FACTOR: f64 = 0.8;

    /// Swift `init(scale:offset:)`: the scale is clamped, and an unzoomed
    /// transform has no offset.
    #[must_use]
    pub fn new(scale: f64, offset: Size) -> Self {
        let scale = clamped_scale(scale);
        Self {
            scale,
            offset: if scale <= Self::MINIMUM_SCALE {
                Size::default()
            } else {
                offset
            },
        }
    }

    /// A transform at `scale` without an offset.
    #[must_use]
    pub fn scaled(scale: f64) -> Self {
        Self::new(scale, Size::default())
    }

    #[must_use]
    pub fn is_zoomed(&self) -> bool {
        self.scale > Self::MINIMUM_SCALE
    }

    /// The chart's frame after the transform.
    #[must_use]
    pub fn frame(&self, base_frame: Rect) -> Rect {
        let size = Size::new(base_frame.width * self.scale, base_frame.height * self.scale);
        Rect::new(
            base_frame.mid_x() - (size.width / 2.0) + self.offset.width,
            base_frame.mid_y() - (size.height / 2.0) + self.offset.height,
            size.width,
            size.height,
        )
    }

    /// Swift `localChartPoint(for:in:)`: `point` in the transformed chart's
    /// own coordinates, with the chart's size; `None` outside the chart.
    #[must_use]
    pub fn local_chart_point(&self, point: Point, base_frame: Rect) -> Option<(Point, Size)> {
        let frame = self.frame(base_frame);
        frame.contains(point).then(|| {
            (
                Point::new(point.x - frame.min_x(), point.y - frame.min_y()),
                frame.size(),
            )
        })
    }

    /// Zooms by `factor` about `anchor` (the base frame's centre when
    /// `None`), keeping the content under the anchor in place.
    #[must_use]
    pub fn zoomed(&self, factor: f64, anchor: Option<Point>, base_frame: Rect) -> Self {
        let next_scale = clamped_scale(self.scale * factor);
        if next_scale <= Self::MINIMUM_SCALE {
            return Self::IDENTITY;
        }
        let anchor = anchor.unwrap_or_else(|| Point::new(base_frame.mid_x(), base_frame.mid_y()));
        let current_center = Point::new(
            base_frame.mid_x() + self.offset.width,
            base_frame.mid_y() + self.offset.height,
        );
        let scale_ratio = next_scale / self.scale;
        let next_center = Point::new(
            anchor.x - ((anchor.x - current_center.x) * scale_ratio),
            anchor.y - ((anchor.y - current_center.y) * scale_ratio),
        );
        let next_offset = Size::new(
            next_center.x - base_frame.mid_x(),
            next_center.y - base_frame.mid_y(),
        );
        Self::new(next_scale, next_offset).constrained(base_frame)
    }

    /// Pans a zoomed transform by `delta`; an unzoomed one stays put.
    #[must_use]
    pub fn panned(&self, delta: Size, base_frame: Rect) -> Self {
        if !self.is_zoomed() {
            return Self::IDENTITY;
        }
        let next_offset = Size::new(self.offset.width + delta.width, self.offset.height + delta.height);
        Self::new(self.scale, next_offset).constrained(base_frame)
    }

    /// Pans just enough to bring `point` inside the base frame inset by
    /// `padding` (at most half the frame's smaller side).
    #[must_use]
    pub fn revealing(&self, point: Point, base_frame: Rect, padding: f64) -> Self {
        if !self.is_zoomed() {
            return Self::IDENTITY;
        }
        let maximum_padding = (base_frame.width.min(base_frame.height) / 2.0).max(0.0);
        let inset = padding.max(0.0).min(maximum_padding);
        let safe_frame = base_frame.inset_by(inset, inset);
        let shift = |value: f64, min: f64, max: f64| {
            if value < min {
                min - value
            } else if value > max {
                max - value
            } else {
                0.0
            }
        };
        self.panned(
            Size::new(
                shift(point.x, safe_frame.min_x(), safe_frame.max_x()),
                shift(point.y, safe_frame.min_y(), safe_frame.max_y()),
            ),
            base_frame,
        )
    }

    /// Clamps the offset so the zoomed chart covers `base_frame`.
    #[must_use]
    pub fn constrained(&self, base_frame: Rect) -> Self {
        let next_scale = clamped_scale(self.scale);
        if next_scale <= Self::MINIMUM_SCALE {
            return Self::IDENTITY;
        }
        let maximum_x_offset = (base_frame.width * (next_scale - 1.0) / 2.0).max(0.0);
        let maximum_y_offset = (base_frame.height * (next_scale - 1.0) / 2.0).max(0.0);
        Self::new(
            next_scale,
            Size::new(
                clamp(self.offset.width, -maximum_x_offset, maximum_x_offset),
                clamp(self.offset.height, -maximum_y_offset, maximum_y_offset),
            ),
        )
    }
}

/// Swift's `Comparable.clamped(to:)`: `min(max(value, lower), upper)`.
fn clamp(value: f64, lower: f64, upper: f64) -> f64 {
    value.max(lower).min(upper)
}

fn clamped_scale(scale: f64) -> f64 {
    clamp(
        scale,
        ChartViewportTransform::MINIMUM_SCALE,
        ChartViewportTransform::MAXIMUM_SCALE,
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Transition {
    from: ChartViewportTransform,
    started_at: f64,
    duration: f64,
}

/// Swift `ChartViewportMotion`: the presented transform, its target, and a
/// cubic ease-out between them. Times are in seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ChartViewportMotion {
    transform: ChartViewportTransform,
    target: ChartViewportTransform,
    animation: Option<Transition>,
}

impl ChartViewportMotion {
    /// The transform to draw and hit-test with now.
    #[must_use]
    pub const fn transform(&self) -> ChartViewportTransform {
        self.transform
    }

    /// Where the current animation ends (or the transform, when idle).
    #[must_use]
    pub const fn target(&self) -> ChartViewportTransform {
        self.target
    }

    #[must_use]
    pub const fn is_animating(&self) -> bool {
        self.animation.is_some()
    }

    /// Starts moving from the presented transform to `target`; a zero
    /// duration (or no change) jumps there at once.
    pub fn move_to(&mut self, target: ChartViewportTransform, time: f64, duration: f64) {
        self.target = target;
        if duration <= 0.0 || self.transform == target {
            self.transform = target;
            self.animation = None;
            return;
        }
        self.animation = Some(Transition {
            from: self.transform,
            started_at: time,
            duration,
        });
    }

    /// Updates the presented transform for `time`.
    pub fn advance(&mut self, time: f64) {
        let Some(animation) = self.animation else {
            return;
        };
        let progress = ((time - animation.started_at) / animation.duration).clamp(0.0, 1.0);
        if progress >= 1.0 {
            self.transform = self.target;
            self.animation = None;
            return;
        }
        let remaining = 1.0 - progress;
        let fraction = 1.0 - remaining * remaining * remaining;
        let (from, target) = (animation.from, self.target);
        self.transform = ChartViewportTransform::new(
            from.scale + (target.scale - from.scale) * fraction,
            Size::new(
                from.offset.width + (target.offset.width - from.offset.width) * fraction,
                from.offset.height + (target.offset.height - from.offset.height) * fraction,
            ),
        );
    }

    /// Ends the animation where it is.
    pub fn stop(&mut self) {
        self.target = self.transform;
        self.animation = None;
    }
}
