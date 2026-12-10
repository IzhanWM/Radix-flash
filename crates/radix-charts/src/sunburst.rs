//! Port of `SunburstLayout`, `SunburstRenderer`, `SunburstCenterHitTester`,
//! `SunburstSegmentIndex` and `SunburstHitTestIndex`.
//!
//! Rings of arcs: each child spans an angle proportional to its allocation
//! within its parent's arc. Angles are radians clockwise from 12 o'clock;
//! radii are fractions of half the chart's short side.

use std::collections::{BTreeMap, HashMap};
use std::f64::consts::{FRAC_PI_2, PI, TAU};

use radix_core::FileNodeRecord;
use radix_core::cancel::Cancelled;
use radix_core::labels::display_name;

use crate::color::{ColorBranch, ColorBranchContext, ColorRole, ColorToken};
use crate::geometry::{Point, Size};
use crate::grouping;
use crate::source::DiskMapTreeReading;

/// Radius of the centre disc (the focused node).
pub const CENTER_RADIUS: f64 = 0.22;
/// Default minimum arc before children fold into "Smaller Items" (2°).
pub const DEFAULT_MINIMUM_ANGLE: f64 = PI / 90.0;

type Check<'a> = &'a mut dyn FnMut() -> Result<(), Cancelled>;

/// One arc.
#[derive(Clone, Debug, PartialEq)]
pub struct SunburstSegment {
    pub id: String,
    pub node_id: Option<String>,
    pub container_node_id: String,
    pub label: String,
    pub start_angle: f64,
    pub end_angle: f64,
    pub inner_radius: f64,
    pub outer_radius: f64,
    pub depth: usize,
    pub color_token: ColorToken,
    pub total_size: i64,
    pub is_aggregate: bool,
}

struct GroupEntry {
    id: String,
    node_id: Option<String>,
    label: String,
    total_size: i64,
    layout_weight: i64,
    is_aggregate: bool,
    color_id: String,
    node: Option<FileNodeRecord>,
}

impl GroupEntry {
    fn from_node(node: FileNodeRecord) -> Self {
        Self {
            id: node.id.clone(),
            node_id: Some(node.id.clone()),
            label: display_name(&node).to_owned(),
            total_size: node.allocated_size.max(0),
            layout_weight: node.allocated_size.max(1),
            is_aggregate: false,
            color_id: node.id.clone(),
            node: Some(node),
        }
    }
}

#[allow(clippy::cast_precision_loss)]
const fn to_f64(value: i64) -> f64 {
    value as f64
}

#[allow(clippy::cast_precision_loss)]
const fn count_f64(value: usize) -> f64 {
    value as f64
}

/// Lays out the sunburst of `root_id`, `depth_limit` rings deep.
///
/// # Errors
/// Returns [`Cancelled`] when `check` does.
pub fn segments(
    tree: &impl DiskMapTreeReading,
    root_id: &str,
    depth_limit: usize,
    minimum_angle: f64,
    mut check: impl FnMut() -> Result<(), Cancelled>,
) -> Result<Vec<SunburstSegment>, Cancelled> {
    let check: Check<'_> = &mut check;
    if depth_limit == 0 {
        return Ok(Vec::new());
    }
    check()?;
    let Some(root) = tree.node(root_id) else {
        return Ok(Vec::new());
    };
    let root_children = tree.children(&root.id, check)?;
    let visible = if root_children.is_empty() {
        vec![root.clone()]
    } else {
        root_children
    };
    let ring_width = (0.98 - CENTER_RADIUS) / count_f64(depth_limit.max(1));
    let denominator = f64::max(to_f64(root.allocated_size), count_f64(visible.len()));
    let mut layout = Layout {
        tree,
        depth_limit,
        ring_width,
        minimum_angle,
        result: Vec::new(),
    };
    let arc = Arc {
        parent_id: &root.id,
        denominator,
        start: 0.0,
        end: TAU,
        depth: 0,
    };
    layout.append(visible, &arc, None, None, check)?;
    Ok(layout.result)
}

struct Layout<'t, T> {
    tree: &'t T,
    depth_limit: usize,
    ring_width: f64,
    minimum_angle: f64,
    result: Vec<SunburstSegment>,
}

struct Arc<'a> {
    parent_id: &'a str,
    denominator: f64,
    start: f64,
    end: f64,
    depth: usize,
}

impl<T: DiskMapTreeReading> Layout<'_, T> {
    fn append(
        &mut self,
        children: Vec<FileNodeRecord>,
        arc: &Arc<'_>,
        branch_context: Option<&ColorBranch>,
        color_branches: Option<&ColorBranchContext>,
        check: Check<'_>,
    ) -> Result<(), Cancelled> {
        if arc.depth >= self.depth_limit {
            return Ok(());
        }
        check()?;
        let mut child_total = 0.0;
        for chunk in children.chunks(256) {
            check()?;
            child_total = chunk.iter().fold(child_total, |total, child| {
                total + to_f64(child.allocated_size.max(1))
            });
        }
        let denominator = arc.denominator.max(child_total);
        let total_angle = arc.end - arc.start;
        let first_child_id = children.first().map(|child| child.id.clone());
        let child_records = children.clone();
        let (visible, grouped) = grouping::group(children, check, |child| {
            total_angle * (to_f64(child.allocated_size.max(1)) / denominator.max(1.0)) < self.minimum_angle
        })?;
        let mut entries: Vec<GroupEntry> = visible.into_iter().map(GroupEntry::from_node).collect();
        if let (Some(grouped), Some(first)) = (grouped, first_child_id) {
            let id = format!("aggregate-{first}");
            entries.push(GroupEntry {
                id: id.clone(),
                node_id: None,
                label: "Smaller Items".to_owned(),
                total_size: grouped.size,
                layout_weight: grouped.layout_weight,
                is_aggregate: true,
                color_id: id,
                node: None,
            });
        }
        let owned_branches;
        let branches = match color_branches {
            Some(branches) => branches,
            None => {
                owned_branches = ColorBranchContext::new(
                    self.tree,
                    arc.parent_id,
                    &child_records,
                    entries.iter().filter_map(|entry| entry.node_id.as_deref()),
                    check,
                )?;
                &owned_branches
            }
        };

        let mut cursor = arc.start;
        for entry in entries {
            check()?;
            let segment_end = cursor + total_angle * (to_f64(entry.layout_weight) / denominator);
            let branch = branch_context
                .cloned()
                .or_else(|| branches.branch(entry.node_id.as_deref()))
                .unwrap_or_else(|| ColorBranch {
                    id: entry.color_id.clone(),
                    index: 0,
                });
            self.result.push(SunburstSegment {
                id: entry.id.clone(),
                node_id: entry.node_id.clone(),
                container_node_id: arc.parent_id.to_owned(),
                label: entry.label.clone(),
                start_angle: cursor,
                end_angle: segment_end,
                inner_radius: CENTER_RADIUS + count_f64(arc.depth) * self.ring_width,
                outer_radius: CENTER_RADIUS + count_f64(arc.depth + 1) * self.ring_width - 0.015,
                depth: arc.depth,
                color_token: ColorToken::new(
                    branch.id.clone(),
                    entry.color_id.clone(),
                    branch.index,
                    0,
                    1,
                    arc.depth,
                    ColorRole::new(entry.node_id.as_deref(), entry.is_aggregate),
                ),
                total_size: entry.total_size,
                is_aggregate: entry.is_aggregate,
            });
            if let Some(node) = &entry.node
                && arc.depth + 1 < self.depth_limit
                && node.is_directory
                && node.allocated_size > 0
            {
                let grandchildren = self.tree.children(&node.id, check)?;
                if !grandchildren.is_empty() {
                    let child_arc = Arc {
                        parent_id: &node.id,
                        denominator: to_f64(node.allocated_size),
                        start: cursor,
                        end: segment_end,
                        depth: arc.depth + 1,
                    };
                    self.append(grandchildren, &child_arc, Some(&branch), Some(branches), check)?;
                }
            }
            cursor = segment_end;
        }
        Ok(())
    }
}

/// An annular sector in screen space, for building a path or mesh. Angles
/// are standard math radians measured from +x, increasing clockwise on screen
/// (y down), as Core Graphics arcs with `clockwise: false` in a flipped view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenArc {
    pub center: Point,
    pub inner_radius: f64,
    pub outer_radius: f64,
    pub start_angle: f64,
    pub end_angle: f64,
}

/// The segment's sector in a chart of `size` points (Swift `SunburstRenderer.path`).
#[must_use]
pub fn screen_arc(segment: &SunburstSegment, size: Size) -> ScreenArc {
    let max_radius = size.width.min(size.height) / 2.0;
    ScreenArc {
        center: Point::new(size.width / 2.0, size.height / 2.0),
        inner_radius: max_radius * segment.inner_radius,
        outer_radius: max_radius * segment.outer_radius,
        start_angle: segment.start_angle - FRAC_PI_2,
        end_angle: segment.end_angle - FRAC_PI_2,
    }
}

impl ScreenArc {
    /// The sector's outline: the outer arc forwards, then the inner arc back,
    /// with at most `max_step` radians between points.
    #[must_use]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn outline(&self, max_step: f64) -> Vec<Point> {
        let sweep = self.end_angle - self.start_angle;
        let steps = ((sweep.abs() / max_step.max(1e-6)).ceil() as usize).max(1);
        let point = |radius: f64, angle: f64| {
            Point::new(
                self.center.x + radius * angle.cos(),
                self.center.y + radius * angle.sin(),
            )
        };
        let mut points = Vec::with_capacity(2 * (steps + 1));
        for step in 0..=steps {
            points.push(point(
                self.outer_radius,
                self.start_angle + sweep * count_f64(step) / count_f64(steps),
            ));
        }
        for step in (0..=steps).rev() {
            points.push(point(
                self.inner_radius,
                self.start_angle + sweep * count_f64(step) / count_f64(steps),
            ));
        }
        points
    }
}

/// Whether `point` is inside the centre disc.
#[must_use]
pub fn center_contains(point: Point, size: Size, radius: f64) -> bool {
    let max_radius = size.width.min(size.height) / 2.0;
    if max_radius <= 0.0 || radius <= 0.0 {
        return false;
    }
    let (dx, dy) = (point.x - size.width / 2.0, point.y - size.height / 2.0);
    dx.hypot(dy) / max_radius < radius
}

/// Segments by depth, ID and node ID.
#[derive(Clone, Debug, Default)]
pub struct SunburstSegmentIndex {
    by_depth: BTreeMap<usize, Vec<SunburstSegment>>,
    index_by_id: HashMap<String, (usize, usize)>,
    entry_by_node_id: HashMap<String, (usize, usize, usize)>,
    segment_count: usize,
}

impl SunburstSegmentIndex {
    #[must_use]
    pub fn new(segments: Vec<SunburstSegment>) -> Self {
        let mut index = Self {
            segment_count: segments.len(),
            ..Self::default()
        };
        for (layout_index, segment) in segments.into_iter().enumerate() {
            let ring = index.by_depth.entry(segment.depth).or_default();
            let position = (segment.depth, ring.len());
            index.index_by_id.insert(segment.id.clone(), position);
            if let Some(node_id) = &segment.node_id {
                index
                    .entry_by_node_id
                    .insert(node_id.clone(), (layout_index, position.0, position.1));
            }
            ring.push(segment);
        }
        index
    }

    /// Depths present, ascending.
    pub fn depths(&self) -> impl Iterator<Item = usize> + '_ {
        self.by_depth.keys().copied()
    }

    #[must_use]
    pub const fn segment_count(&self) -> usize {
        self.segment_count
    }

    #[must_use]
    pub fn segments_at_depth(&self, depth: usize) -> &[SunburstSegment] {
        self.by_depth.get(&depth).map_or(&[], Vec::as_slice)
    }

    #[must_use]
    pub fn segment(&self, id: &str) -> Option<&SunburstSegment> {
        let &(depth, position) = self.index_by_id.get(id)?;
        self.by_depth.get(&depth).map(|ring| &ring[position])
    }

    #[must_use]
    pub fn segment_for_node(&self, node_id: &str) -> Option<&SunburstSegment> {
        self.indexed_segment(node_id).map(|(_, segment)| segment)
    }

    /// The node's segment with its position in layout order.
    #[must_use]
    pub fn indexed_segment(&self, node_id: &str) -> Option<(usize, &SunburstSegment)> {
        let &(layout_index, depth, position) = self.entry_by_node_id.get(node_id)?;
        self.by_depth
            .get(&depth)
            .map(|ring| (layout_index, &ring[position]))
    }
}

#[derive(Clone, Debug)]
struct Ring {
    min_inner_radius: f64,
    max_outer_radius: f64,
    segments: Vec<SunburstSegment>,
}

impl Ring {
    fn new(segments: &[SunburstSegment]) -> Self {
        let mut sorted = segments.to_vec();
        sorted.sort_by(|lhs, rhs| lhs.start_angle.total_cmp(&rhs.start_angle));
        let min_inner = segments
            .iter()
            .map(|segment| segment.inner_radius)
            .fold(f64::MAX, f64::min);
        let max_outer = segments
            .iter()
            .map(|segment| segment.outer_radius)
            .fold(0.0, f64::max);
        Self {
            min_inner_radius: if min_inner == f64::MAX { 0.0 } else { min_inner },
            max_outer_radius: max_outer,
            segments: sorted,
        }
    }

    fn contains(&self, normalized_distance: f64) -> bool {
        normalized_distance >= self.min_inner_radius && normalized_distance <= self.max_outer_radius
    }

    fn segment_containing(&self, radians: f64) -> Option<&SunburstSegment> {
        let upper = self
            .segments
            .partition_point(|segment| segment.start_angle <= radians);
        let candidate = self.segments.get(upper.saturating_sub(1))?;
        (radians >= candidate.start_angle && radians <= candidate.end_angle).then_some(candidate)
    }
}

/// Ring-then-angle hit-testing.
#[derive(Clone, Debug)]
pub struct SunburstHitTestIndex {
    rings: Vec<Ring>,
}

impl SunburstHitTestIndex {
    #[must_use]
    pub fn new(index: &SunburstSegmentIndex) -> Self {
        Self {
            rings: index
                .depths()
                .map(|depth| Ring::new(index.segments_at_depth(depth)))
                .collect(),
        }
    }

    /// The segment at `point` in a chart of `size` points.
    #[must_use]
    pub fn segment_at(&self, point: Point, size: Size) -> Option<&SunburstSegment> {
        let max_radius = size.width.min(size.height) / 2.0;
        if self.rings.is_empty() || max_radius <= 0.0 {
            return None;
        }
        let (dx, dy) = (point.x - size.width / 2.0, point.y - size.height / 2.0);
        let distance = dx.hypot(dy) / max_radius;
        let ring = self.rings.iter().find(|ring| ring.contains(distance))?;
        let mut radians = dy.atan2(dx) + FRAC_PI_2;
        if radians < 0.0 {
            radians += TAU;
        }
        ring.segment_containing(radians)
    }
}
