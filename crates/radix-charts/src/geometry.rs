//! Minimal Core Graphics value types (`CGFloat` is `f64` on 64-bit macOS).

/// A point.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    #[must_use]
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// A size.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Size {
    pub width: f64,
    pub height: f64,
}

impl Size {
    #[must_use]
    pub const fn new(width: f64, height: f64) -> Self {
        Self { width, height }
    }
}

/// An axis-aligned rectangle with a non-negative size.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    #[must_use]
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self { x, y, width, height }
    }

    #[must_use]
    pub const fn from_size(size: Size) -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            width: size.width,
            height: size.height,
        }
    }

    #[must_use]
    pub const fn min_x(&self) -> f64 {
        self.x
    }

    #[must_use]
    pub const fn min_y(&self) -> f64 {
        self.y
    }

    #[must_use]
    pub fn max_x(&self) -> f64 {
        self.x + self.width
    }

    #[must_use]
    pub fn max_y(&self) -> f64 {
        self.y + self.height
    }

    #[must_use]
    pub fn mid_x(&self) -> f64 {
        self.x + self.width / 2.0
    }

    #[must_use]
    pub fn mid_y(&self) -> f64 {
        self.y + self.height / 2.0
    }

    #[must_use]
    pub const fn size(&self) -> Size {
        Size::new(self.width, self.height)
    }

    /// `CGRect.contains(_: CGRect)`: `other` lies entirely inside.
    #[must_use]
    pub fn contains_rect(&self, other: Self) -> bool {
        other.min_x() >= self.min_x()
            && other.min_y() >= self.min_y()
            && other.max_x() <= self.max_x()
            && other.max_y() <= self.max_y()
    }

    /// `CGRect.standardized`: the same rectangle with a non-negative size.
    #[must_use]
    pub fn standardized(&self) -> Self {
        let (x, width) = if self.width < 0.0 {
            (self.x + self.width, -self.width)
        } else {
            (self.x, self.width)
        };
        let (y, height) = if self.height < 0.0 {
            (self.y + self.height, -self.height)
        } else {
            (self.y, self.height)
        };
        Self::new(x, y, width, height)
    }

    /// `CGRect.intersects(_:)`: the rectangles share area (touching edges and
    /// empty rectangles do not count).
    #[must_use]
    pub fn intersects(&self, other: Self) -> bool {
        let (lhs, rhs) = (self.standardized(), other.standardized());
        if lhs.width == 0.0 || lhs.height == 0.0 || rhs.width == 0.0 || rhs.height == 0.0 {
            return false;
        }
        lhs.min_x() < rhs.max_x()
            && rhs.min_x() < lhs.max_x()
            && lhs.min_y() < rhs.max_y()
            && rhs.min_y() < lhs.max_y()
    }

    /// `CGRect.insetBy(dx:dy:)`; a rectangle inset past empty becomes `null`
    /// in Core Graphics, represented here by a zero size at the centre.
    #[must_use]
    pub fn inset_by(&self, dx: f64, dy: f64) -> Self {
        let width = self.width - 2.0 * dx;
        let height = self.height - 2.0 * dy;
        if width < 0.0 || height < 0.0 {
            return Self::new(self.x + self.width / 2.0, self.y + self.height / 2.0, 0.0, 0.0);
        }
        Self::new(self.x + dx, self.y + dy, width, height)
    }

    /// `CGRect.contains(_:)`: min edges inclusive, max edges exclusive.
    #[must_use]
    pub fn contains(&self, point: Point) -> bool {
        point.x >= self.min_x() && point.x < self.max_x() && point.y >= self.min_y() && point.y < self.max_y()
    }

    /// Containment including the max edges.
    #[must_use]
    pub fn contains_inclusively(&self, point: Point) -> bool {
        point.x >= self.min_x()
            && point.x <= self.max_x()
            && point.y >= self.min_y()
            && point.y <= self.max_y()
    }
}
