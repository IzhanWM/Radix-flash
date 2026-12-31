//! Port of `SunburstLayout` and `SunburstRings`.
//!
//! Rings of arcs: each child spans an angle proportional to its allocation
//! within its parent's arc. Angles are radians clockwise from 12 o'clock;
//! radii are fractions of half the chart's short side.

use std::f64::consts::{PI, TAU};

use radix_core::FileNodeRecord;
use radix_core::cancel::Cancelled;
use radix_core::labels::display_name;

use crate::color::{ColorBranch, ColorBranchContext, ColorToken};
use crate::grouping;
use crate::source::{DiskMapTreeReading, is_capacity, is_free_space};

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
    /// How many items an aggregate stands for.
    pub grouped_item_count: Option<usize>,
}

/// Splits the disc between the readout in the middle and the rings around it.
///
/// The outer edge never moves, so opening a shallow folder doesn't shrink the
/// map. Fewer levels leave a larger middle instead of a few very thick rings.
/// Inner rings are thicker because they hold the largest items.
#[derive(Clone, Debug, PartialEq)]
pub struct Rings {
    edges: Vec<f64>,
}

impl Rings {
    /// The outer edge of the outermost ring.
    pub const OUTER_RADIUS: f64 = 0.99;
    const INNERMOST_RING_EMPHASIS: f64 = 0.36;

    #[must_use]
    pub fn new(level_count: usize) -> Self {
        let level_count = level_count.max(1);
        let center_radius = match level_count {
            1 => 0.52,
            2 => 0.42,
            3 => 0.38,
            _ => 0.35,
        };
        let available = Self::OUTER_RADIUS - center_radius;
        let last_index = count_f64((level_count - 1).max(1));
        let weights: Vec<f64> = (0..level_count)
            .map(|index| 1.0 + Self::INNERMOST_RING_EMPHASIS * (1.0 - 2.0 * count_f64(index) / last_index))
            .collect();
        let total_weight = weights.iter().fold(0.0, |total, weight| total + weight);
        let mut edge = center_radius;
        let edges = std::iter::once(center_radius)
            .chain(weights.iter().map(|weight| {
                edge += available * weight / total_weight;
                edge
            }))
            .collect();
        Self { edges }
    }

    #[must_use]
    pub fn center_radius(&self) -> f64 {
        self.edges[0]
    }

    #[must_use]
    pub fn inner_radius(&self, level: usize) -> f64 {
        self.edges[level.min(self.edges.len() - 2)]
    }

    #[must_use]
    pub fn outer_radius(&self, level: usize) -> f64 {
        self.edges[(level + 1).min(self.edges.len() - 1)]
    }
}

struct GroupEntry {
    id: String,
    node_id: Option<String>,
    label: String,
    total_size: i64,
    layout_weight: i64,
    grouped_item_count: Option<usize>,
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
            grouped_item_count: None,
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
    let denominator = f64::max(to_f64(root.allocated_size), count_f64(visible.len()));
    let mut layout = Layout {
        tree,
        depth_limit,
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

    // Ring sizes depend on how many levels were actually found.
    let mut segments = layout.result;
    let deepest = segments.iter().map(|segment| segment.depth).max().unwrap_or(0);
    let rings = Rings::new(deepest + 1);
    for segment in &mut segments {
        segment.inner_radius = rings.inner_radius(segment.depth);
        segment.outer_radius = rings.outer_radius(segment.depth);
    }
    Ok(segments)
}

struct Layout<'t, T> {
    tree: &'t T,
    depth_limit: usize,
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
        let (visible, grouped) = grouping::group(children, check, |child| {
            total_angle * (to_f64(child.allocated_size.max(1)) / denominator.max(1.0)) < self.minimum_angle
                && !is_capacity(child)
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
                grouped_item_count: Some(grouped.count),
                color_id: id,
                node: None,
            });
        }
        // Free space closes the circle, so the items run clockwise from the
        // top in the same order as the list.
        if let Some(position) = entries
            .iter()
            .position(|entry| entry.node.as_ref().is_some_and(is_free_space))
        {
            let free_space = entries.remove(position);
            entries.push(free_space);
        }
        let owned_branches;
        let branches = match color_branches {
            Some(branches) => branches,
            None => {
                owned_branches = ColorBranchContext::new(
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
                inner_radius: 0.0,
                outer_radius: 0.0,
                depth: arc.depth,
                color_token: ColorToken {
                    branch_id: branch.id.clone(),
                    local_id: entry.color_id.clone(),
                    branch_index: branch.index,
                    sibling_index: 0,
                    sibling_count: 1,
                    depth: arc.depth,
                },
                total_size: entry.total_size,
                is_aggregate: entry.grouped_item_count.is_some(),
                grouped_item_count: entry.grouped_item_count,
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
