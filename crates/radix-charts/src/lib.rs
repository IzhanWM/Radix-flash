//! Disk-map layouts (Swift `TreemapLayout`, `SunburstLayout`, the colour
//! assignment, child grouping and the free-space overlay) and the marks of
//! Discard Pile items in them.
//!
//! Layouts are computed from a [`source::DiskMapTreeReading`] into plain
//! shapes in unit or point space. The app draws them and does everything that
//! depends on the pointer or the window.

pub mod color;
pub mod geometry;
pub mod grouping;
pub mod overlay;
pub mod source;
pub mod sunburst;
pub mod treemap;
