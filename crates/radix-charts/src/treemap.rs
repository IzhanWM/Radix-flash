//! Port of `TreemapLayout`.
//!
//! A squarified treemap: children are sorted by size and laid out in rows
//! that keep tiles close to square. Directories big enough get a header and
//! nest their own children, up to a depth limit; children too small to read
//! fold into one "Smaller Items" tile.

use std::cmp::Ordering;
use std::collections::HashMap;

use radix_core::cancel::Cancelled;
use radix_core::collation::localized_standard_compare;
use radix_core::labels::display_name;
use radix_core::{FileNodeRecord, sort};

use crate::color::{ColorBranch, ColorBranchContext, ColorToken};
use crate::geometry::{Rect, Size};
use crate::grouping;
use crate::source::{DiskMapTreeReading, is_capacity};

const CONTAINER_INSET: f64 = 2.0;
const CONTAINER_HEADER_HEIGHT: f64 = 18.0;
const MINIMUM_CONTAINER_WIDTH: f64 = 52.0;
const MINIMUM_CONTAINER_HEIGHT: f64 = 46.0;
/// Default minimum tile area in points.
pub const DEFAULT_MINIMUM_TILE_AREA: f64 = 120.0;

type Check<'a> = &'a mut dyn FnMut() -> Result<(), Cancelled>;

/// One tile.
#[derive(Clone, Debug, PartialEq)]
pub struct TreemapSegment {
    pub id: String,
    pub node_id: Option<String>,
    pub container_node_id: String,
    pub label: String,
    /// Unit-space rectangle; the renderer scales it to the chart size.
    pub rect: Rect,
    pub depth: usize,
    pub color_token: ColorToken,
    pub total_size: i64,
    pub is_aggregate: bool,
    pub grouped_item_count: Option<usize>,
    pub shows_container_header: bool,
}

#[derive(Clone, Debug)]
struct Entry {
    id: String,
    node_id: Option<String>,
    label: String,
    total_size: i64,
    is_aggregate: bool,
    grouped_item_count: Option<usize>,
    color_id: String,
    node: Option<FileNodeRecord>,
}

impl Entry {
    fn from_node(node: FileNodeRecord) -> Self {
        Self {
            id: node.id.clone(),
            node_id: Some(node.id.clone()),
            label: display_name(&node).to_owned(),
            total_size: node.allocated_size.max(0),
            is_aggregate: false,
            grouped_item_count: None,
            color_id: node.id.clone(),
            node: Some(node),
        }
    }
}

struct Tile<'a> {
    entry: &'a Entry,
    rect: Rect,
}

#[allow(clippy::cast_precision_loss)]
fn weight(size: i64) -> f64 {
    size.max(1) as f64
}

/// Lays out the treemap of `root_id` in `size` points, `depth_limit` levels deep.
///
/// # Errors
/// Returns [`Cancelled`] when `check` does.
pub fn segments(
    tree: &impl DiskMapTreeReading,
    root_id: &str,
    depth_limit: usize,
    size: Size,
    minimum_tile_area: f64,
    mut check: impl FnMut() -> Result<(), Cancelled>,
) -> Result<Vec<TreemapSegment>, Cancelled> {
    let check: Check<'_> = &mut check;
    if depth_limit == 0 || size.width <= 0.0 || size.height <= 0.0 {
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
    let bounds = Rect::from_size(size);
    let minimum_tile_area = minimum_tile_area.max(1.0);
    let entries = grouped_children(visible, &root.id, bounds, minimum_tile_area, check)?;
    let branches =
        ColorBranchContext::new(entries.iter().filter_map(|entry| entry.node_id.as_deref()), check)?;
    let mut layout = Layout {
        tree,
        size,
        depth_limit,
        branches: &branches,
        minimum_tile_area,
        result: Vec::new(),
    };
    layout.append(&entries, &root.id, bounds, 0, None, check)?;
    Ok(layout.result)
}

struct Layout<'t, T> {
    tree: &'t T,
    size: Size,
    depth_limit: usize,
    branches: &'t ColorBranchContext,
    minimum_tile_area: f64,
    result: Vec<TreemapSegment>,
}

impl<T: DiskMapTreeReading> Layout<'_, T> {
    fn append(
        &mut self,
        entries: &[Entry],
        parent_id: &str,
        bounds: Rect,
        depth: usize,
        branch_context: Option<&ColorBranch>,
        check: Check<'_>,
    ) -> Result<(), Cancelled> {
        if depth >= self.depth_limit || bounds.width <= 0.0 || bounds.height <= 0.0 {
            return Ok(());
        }
        check()?;
        let tiles = squarified_tiles(entries, bounds, check)?;
        let mut sibling_indexes: HashMap<&str, usize> = HashMap::new();
        for entry in entries.iter().filter(|entry| !entry.is_aggregate) {
            check()?;
            let next = sibling_indexes.len();
            sibling_indexes.insert(&entry.id, next);
        }
        let sibling_count = sibling_indexes.len().max(1);

        for tile in tiles {
            check()?;
            let entry = tile.entry;
            let sibling_index = sibling_indexes.get(entry.id.as_str()).copied().unwrap_or(0);
            let branch = branch_context
                .cloned()
                .or_else(|| self.branches.branch(entry.node_id.as_deref()))
                .unwrap_or_else(|| ColorBranch {
                    id: entry.color_id.clone(),
                    index: sibling_index,
                });
            let child_bounds = child_content_bounds(tile.rect);
            let child_nodes = match (&child_bounds, &entry.node) {
                (Some(_), Some(node)) if node.is_directory && depth + 1 < self.depth_limit => {
                    self.tree.children(&node.id, check)?
                }
                _ => Vec::new(),
            };
            self.result.push(TreemapSegment {
                id: entry.id.clone(),
                node_id: entry.node_id.clone(),
                container_node_id: parent_id.to_owned(),
                label: entry.label.clone(),
                rect: normalized(tile.rect, self.size),
                depth,
                color_token: ColorToken {
                    branch_id: branch.id.clone(),
                    local_id: entry.color_id.clone(),
                    branch_index: branch.index,
                    sibling_index,
                    sibling_count,
                    depth,
                },
                total_size: entry.total_size,
                is_aggregate: entry.is_aggregate,
                grouped_item_count: entry.grouped_item_count,
                shows_container_header: !child_nodes.is_empty(),
            });
            if let (Some(node), Some(child_bounds)) = (&entry.node, child_bounds)
                && !child_nodes.is_empty()
            {
                let child_entries =
                    grouped_children(child_nodes, &node.id, child_bounds, self.minimum_tile_area, check)?;
                self.append(
                    &child_entries,
                    &node.id,
                    child_bounds,
                    depth + 1,
                    Some(&branch),
                    check,
                )?;
            }
        }
        Ok(())
    }
}

fn grouped_children(
    children: Vec<FileNodeRecord>,
    parent_id: &str,
    bounds: Rect,
    minimum_tile_area: f64,
    check: Check<'_>,
) -> Result<Vec<Entry>, Cancelled> {
    if children.len() <= 1 {
        return Ok(children.into_iter().map(Entry::from_node).collect());
    }
    let mut total_weight = 0.0;
    for child in &children {
        check()?;
        total_weight += weight(child.allocated_size);
    }
    let available_area = (bounds.width * bounds.height).max(1.0);
    let (visible, grouped) = grouping::group(children, check, |child| {
        available_area * (weight(child.allocated_size) / f64::max(total_weight, 1.0)) < minimum_tile_area
            && !is_capacity(child)
    })?;
    let mut entries: Vec<Entry> = visible.into_iter().map(Entry::from_node).collect();
    if let Some(grouped) = grouped {
        let id = format!("treemap-aggregate-{parent_id}");
        entries.push(Entry {
            id: id.clone(),
            node_id: None,
            label: "Smaller Items".to_owned(),
            total_size: grouped.size.max(0),
            is_aggregate: true,
            grouped_item_count: Some(grouped.count),
            color_id: id,
            node: None,
        });
    }
    sort::sort_by(&mut entries, check, |lhs, rhs| {
        match rhs.total_size.cmp(&lhs.total_size) {
            Ordering::Equal => localized_standard_compare(&lhs.id, &rhs.id),
            ordering => ordering,
        }
    })?;
    Ok(entries)
}

fn squarified_tiles<'a>(
    entries: &'a [Entry],
    bounds: Rect,
    check: Check<'_>,
) -> Result<Vec<Tile<'a>>, Cancelled> {
    if entries.is_empty() || bounds.width <= 0.0 || bounds.height <= 0.0 {
        return Ok(Vec::new());
    }
    let mut total_weight = 0.0;
    for entry in entries {
        check()?;
        total_weight += weight(entry.total_size);
    }
    let scale = (bounds.width * bounds.height) / f64::max(total_weight, 1.0);
    let mut next = 0;
    let mut remaining = bounds;
    let mut row: Vec<(&Entry, f64)> = Vec::new();
    let (mut row_area, mut row_min, mut row_max) = (0.0, f64::MAX, 0.0_f64);
    let mut result = Vec::with_capacity(entries.len());
    while next < entries.len() {
        check()?;
        let entry = &entries[next];
        let area = weight(entry.total_size) * scale;
        let short_side = remaining.width.min(remaining.height);
        let candidate = (row_area + area, row_min.min(area), row_max.max(area));
        if row.is_empty()
            || worst_aspect_ratio(candidate.0, candidate.1, candidate.2, short_side)
                <= worst_aspect_ratio(row_area, row_min, row_max, short_side)
        {
            row.push((entry, area));
            (row_area, row_min, row_max) = candidate;
            next += 1;
        } else {
            remaining = layout_row(&row, row_area, remaining, check, &mut result)?;
            row.clear();
            (row_area, row_min, row_max) = (0.0, f64::MAX, 0.0);
        }
    }
    if !row.is_empty() {
        layout_row(&row, row_area, remaining, check, &mut result)?;
    }
    Ok(result)
}

fn worst_aspect_ratio(sum: f64, minimum: f64, maximum: f64, short_side: f64) -> f64 {
    if short_side <= 0.0 || sum <= 0.0 || minimum <= 0.0 {
        return f64::INFINITY;
    }
    let sum_squared = sum * sum;
    let side_squared = short_side * short_side;
    f64::max(
        (side_squared * maximum) / sum_squared,
        sum_squared / (side_squared * minimum),
    )
}

/// `CGFloat.leastNonzeroMagnitude`.
const LEAST_NONZERO: f64 = 5e-324;

fn layout_row<'a>(
    row: &[(&'a Entry, f64)],
    row_area: f64,
    bounds: Rect,
    check: Check<'_>,
    result: &mut Vec<Tile<'a>>,
) -> Result<Rect, Cancelled> {
    if row.is_empty() || bounds.width <= 0.0 || bounds.height <= 0.0 {
        return Ok(bounds);
    }
    let last = row.len() - 1;
    if bounds.width >= bounds.height {
        let column_width = (row_area / bounds.height).min(bounds.width);
        let mut cursor = bounds.min_y();
        for (index, &(entry, area)) in row.iter().enumerate() {
            check()?;
            let height = if index == last {
                (bounds.max_y() - cursor).max(0.0)
            } else {
                (area / column_width.max(LEAST_NONZERO)).min(bounds.max_y() - cursor)
            };
            result.push(Tile {
                entry,
                rect: Rect::new(bounds.min_x(), cursor, column_width, height),
            });
            cursor += height;
        }
        return Ok(Rect::new(
            bounds.min_x() + column_width,
            bounds.min_y(),
            (bounds.width - column_width).max(0.0),
            bounds.height,
        ));
    }
    let row_height = (row_area / bounds.width).min(bounds.height);
    let mut cursor = bounds.min_x();
    for (index, &(entry, area)) in row.iter().enumerate() {
        check()?;
        let width = if index == last {
            (bounds.max_x() - cursor).max(0.0)
        } else {
            (area / row_height.max(LEAST_NONZERO)).min(bounds.max_x() - cursor)
        };
        result.push(Tile {
            entry,
            rect: Rect::new(cursor, bounds.min_y(), width, row_height),
        });
        cursor += width;
    }
    Ok(Rect::new(
        bounds.min_x(),
        bounds.min_y() + row_height,
        bounds.width,
        (bounds.height - row_height).max(0.0),
    ))
}

fn child_content_bounds(rect: Rect) -> Option<Rect> {
    if rect.width < MINIMUM_CONTAINER_WIDTH || rect.height < MINIMUM_CONTAINER_HEIGHT {
        return None;
    }
    let mut content = rect.inset_by(CONTAINER_INSET, CONTAINER_INSET);
    content.y += CONTAINER_HEADER_HEIGHT;
    content.height -= CONTAINER_HEADER_HEIGHT;
    (content.width > 0.0 && content.height > 0.0).then_some(content)
}

fn normalized(rect: Rect, size: Size) -> Rect {
    Rect::new(
        rect.x / size.width,
        rect.y / size.height,
        rect.width / size.width,
        rect.height / size.height,
    )
}
