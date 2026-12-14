//! Ports of `TreemapTooltipPlacement` (where a chart tooltip goes relative
//! to the pointer) and `TreemapTooltipContent` (what it says). Text is
//! English until app localization; sizes, percentages and dates go through
//! [`radix_core::format`], so they follow the user's locale on macOS.

use radix_core::format;
use radix_core::labels::{display_name, system_image_name};
use radix_core::record::FileNodeRecord;

use crate::geometry::{Point, Rect, Size};
use crate::overlay::DiscardPileVisualizationOverlayRole;
use crate::source::{DiskMapTreeReading, DiskMapTreeStore};
use crate::treemap::TreemapSegment;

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

/// Swift `TreemapTooltipContent`: the hover card for a chart segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreemapTooltipContent {
    pub system_image_name: String,
    pub title: String,
    pub size_and_significance: String,
    pub location: String,
    pub metadata: String,
    pub status: Option<String>,
}

impl TreemapTooltipContent {
    /// The card read out to VoiceOver: title, status, size, location, metadata.
    #[must_use]
    pub fn accessibility_description(&self) -> String {
        [
            Some(self.title.as_str()),
            self.status.as_deref(),
            Some(self.size_and_significance.as_str()),
            Some(self.location.as_str()),
            Some(self.metadata.as_str()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(", ")
    }

    /// Swift `content(for:rootNode:treeStore:discardPileRole:)`.
    #[must_use]
    pub fn new(
        segment: &TreemapSegment,
        root_node: &FileNodeRecord,
        tree: &DiskMapTreeStore,
        discard_pile_role: Option<DiscardPileVisualizationOverlayRole>,
    ) -> Self {
        let status = discard_pile_role.map(|role| role.status_text().to_owned());
        let Some(node) = segment.node_id.as_deref().and_then(|id| tree.node(id)) else {
            let item_count = segment.grouped_item_count.unwrap_or(0);
            return Self {
                system_image_name: "square.grid.3x3.fill".to_owned(),
                title: segment.label.clone(),
                size_and_significance: size_and_significance(segment.total_size, root_node),
                location: path_description(&segment.container_node_id, root_node, tree),
                metadata: counted(item_count, "grouped item", "grouped items"),
                status,
            };
        };
        let metadata = if let Some(detail) = free_space_detail(tree, &node.id) {
            detail
        } else if node.is_directory {
            counted(
                usize::try_from(node.descendant_file_count).unwrap_or(0),
                "file",
                "files",
            )
        } else if let Some(modified) = node.last_modified {
            format!("Modified {}", format::date(Some(modified)))
        } else {
            "Modification date unavailable".to_owned()
        };
        let parent = tree.parent_id(&node.id).unwrap_or_else(|| root_node.id.clone());
        Self {
            system_image_name: system_image_name(&node).to_owned(),
            title: display_name(&node).to_owned(),
            size_and_significance: size_and_significance(node.allocated_size, root_node),
            location: path_description(&parent, root_node, tree),
            metadata,
            status,
        }
    }
}

/// Swift `DiskMapTreeStore.freeSpaceDetail(for:)`.
fn free_space_detail(tree: &DiskMapTreeStore, node_id: &str) -> Option<String> {
    let estimate = tree.free_space_reclaimable_estimate(node_id)?;
    let detail = "Free space at scan time".to_owned();
    Some(match estimate {
        Some(bytes) => format!("{detail}\nAbout {} reclaimable", format::size(bytes)),
        None => detail,
    })
}

/// The English plural rule of the string catalog's `%lld …` entries.
fn counted(count: usize, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == 1 { singular } else { plural })
}

fn size_and_significance(size: i64, root_node: &FileNodeRecord) -> String {
    let formatted = format::size(size);
    match format::percentage(size, root_node.allocated_size) {
        Some(percentage) => format!("{formatted} \u{b7} {percentage} of {}", root_node.name),
        None => formatted,
    }
}

/// The names from the root (or the tree root, outside it) to `node_id`.
fn path_description(node_id: &str, root_node: &FileNodeRecord, tree: &DiskMapTreeStore) -> String {
    let path = tree.path_to(node_id);
    let start = path.iter().position(|node| node.id == root_node.id).unwrap_or(0);
    let names: Vec<&str> = path[start..]
        .iter()
        .map(|node| node.name.as_str())
        .filter(|name| !name.is_empty())
        .collect();
    if names.is_empty() {
        root_node.name.clone()
    } else {
        names.join(" \u{203a} ")
    }
}
