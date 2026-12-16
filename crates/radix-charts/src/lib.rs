//! Disk-map geometry for Radix Flash (Swift `TreemapGeometry`,
//! `SunburstGeometry`, the colour resolvers, child grouping and the
//! free-space overlay).
//!
//! Layouts are computed from a [`source::DiskMapTreeReading`] into plain
//! shapes in unit or point space; the app turns them into meshes. Nothing
//! here depends on egui, so layouts can be built off the UI thread and
//! cached per layout ID.

pub mod color;
pub mod geometry;
pub mod grouping;
pub mod loader;
pub mod overlay;
pub mod source;
pub mod spatial;
pub mod sunburst;
pub mod sunburst_model;
pub mod tooltip;
pub mod treemap;
pub mod treemap_model;
pub mod viewport;
