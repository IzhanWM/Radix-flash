//! Port of `DiscardPileVisualizationOverlay.swift`: chart marks for items in
//! the Discard Pile and items being moved to the Trash, derived from the
//! rendered node IDs without rebuilding the tree or the chart geometry.

use std::collections::{HashMap, HashSet};

use radix_core::record::FileNodeRecord;
use radix_core::snapshot::ScanSnapshot;

use crate::source::{DiskMapTreeReading, DiskMapTreeStore, DiskMapVisualizationInput, visualization_input};
use crate::sunburst::SunburstSegment;
use crate::treemap::TreemapSegment;

type Ids = HashSet<String>;

/// Swift `DiscardPileVisualizationPresentation`: the chart input for a
/// focus node and the queue state, with a layout ID that ignores the queue
/// (so marks change without a new layout).
#[derive(Clone, Debug)]
pub struct DiscardPileVisualizationPresentation {
    pub visualization_input: DiskMapVisualizationInput,
    pub layout_id: String,
    pub discard_pile_root_node_ids: Ids,
    pub moving_to_trash_root_node_ids: Ids,
}

impl DiscardPileVisualizationPresentation {
    #[must_use]
    pub fn new(
        snapshot: &ScanSnapshot,
        focus_node: &FileNodeRecord,
        show_free_space: bool,
        max_rendered_depth: usize,
        discard_pile_root_node_ids: Ids,
        moving_to_trash_root_node_ids: Ids,
    ) -> Self {
        let visualization_input = visualization_input(snapshot, focus_node, show_free_space);
        let layout_id = [
            format!("{:032X}", snapshot.id),
            focus_node.id.clone(),
            visualization_input.root_node.id.clone(),
            format!("{:016X}", visualization_input.tree_content_id),
            max_rendered_depth.to_string(),
            visualization_input.layout_id_component.clone(),
        ]
        .join("|");
        Self {
            visualization_input,
            layout_id,
            discard_pile_root_node_ids,
            moving_to_trash_root_node_ids,
        }
    }
}

/// Swift `DiscardPileVisualizationOverlayRole`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DiscardPileVisualizationOverlayRole {
    QueuedRoot,
    QueuedDescendant,
    ContainsQueuedItem,
    MovingToTrashRoot,
    MovingToTrashDescendant,
    ContainsMovingToTrashItem,
}

impl DiscardPileVisualizationOverlayRole {
    /// The hover status line (English until app localization).
    #[must_use]
    pub const fn status_text(self) -> &'static str {
        match self {
            Self::QueuedRoot | Self::QueuedDescendant => "In Discard Pile",
            Self::ContainsQueuedItem => "Contains Items in Discard Pile",
            Self::MovingToTrashRoot | Self::MovingToTrashDescendant => "Moving to Trash",
            Self::ContainsMovingToTrashItem => "Contains Items Moving to Trash",
        }
    }
}

/// Swift `DiscardPileVisualizationOverlay`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscardPileVisualizationOverlay {
    pub queued_node_ids: Ids,
    pub queued_root_node_ids: Ids,
    pub containing_queued_node_ids: Ids,
    pub moving_to_trash_node_ids: Ids,
    pub moving_to_trash_root_node_ids: Ids,
    pub containing_moving_to_trash_node_ids: Ids,
    aggregate_role_by_container_node_id: HashMap<String, DiscardPileVisualizationOverlayRole>,
}

impl DiscardPileVisualizationOverlay {
    /// The mark of each group of small items, by the folder that contains it.
    #[must_use]
    pub const fn aggregate_roles(&self) -> &HashMap<String, DiscardPileVisualizationOverlayRole> {
        &self.aggregate_role_by_container_node_id
    }

    /// No marks.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Marks for the rendered nodes and aggregate containers, given the
    /// queued and moving roots (which may lie outside what is rendered).
    #[must_use]
    pub fn new(
        rendered_node_ids: &Ids,
        rendered_aggregate_container_node_ids: &Ids,
        queued_root_node_ids: &Ids,
        moving_to_trash_root_node_ids: &Ids,
        tree: &impl DiskMapTreeReading,
    ) -> Self {
        if (rendered_node_ids.is_empty() && rendered_aggregate_container_node_ids.is_empty())
            || (queued_root_node_ids.is_empty() && moving_to_trash_root_node_ids.is_empty())
        {
            return Self::empty();
        }
        let (queued, moving) = rendered_memberships(
            rendered_node_ids,
            queued_root_node_ids,
            moving_to_trash_root_node_ids,
            tree,
        );
        let queued_roots = visual_root_node_ids(&queued, rendered_node_ids, tree);
        let containing_queued = containing_node_ids(
            queued_root_node_ids,
            &queued,
            rendered_node_ids,
            rendered_aggregate_container_node_ids,
            tree,
        );
        let moving_roots = visual_root_node_ids(&moving, rendered_node_ids, tree);
        let containing_moving = containing_node_ids(
            moving_to_trash_root_node_ids,
            &moving,
            rendered_node_ids,
            rendered_aggregate_container_node_ids,
            tree,
        );

        let mut aggregate_roles = HashMap::new();
        for container in rendered_aggregate_container_node_ids {
            let role = aggregate_member_role(
                container,
                moving_to_trash_root_node_ids,
                &moving,
                rendered_node_ids,
                tree,
                (
                    DiscardPileVisualizationOverlayRole::MovingToTrashRoot,
                    DiscardPileVisualizationOverlayRole::MovingToTrashDescendant,
                ),
            )
            .or_else(|| {
                aggregate_member_role(
                    container,
                    queued_root_node_ids,
                    &queued,
                    rendered_node_ids,
                    tree,
                    (
                        DiscardPileVisualizationOverlayRole::QueuedRoot,
                        DiscardPileVisualizationOverlayRole::QueuedDescendant,
                    ),
                )
            })
            .or_else(|| contained_item_role(container, &containing_moving, &containing_queued));
            if let Some(role) = role {
                aggregate_roles.insert(container.clone(), role);
            }
        }

        Self {
            queued_node_ids: queued,
            queued_root_node_ids: queued_roots,
            containing_queued_node_ids: containing_queued,
            moving_to_trash_node_ids: moving,
            moving_to_trash_root_node_ids: moving_roots,
            containing_moving_to_trash_node_ids: containing_moving,
            aggregate_role_by_container_node_id: aggregate_roles,
        }
    }

    /// The mark for a rendered node; moving to the Trash wins over queued.
    #[must_use]
    pub fn role(&self, node_id: Option<&str>) -> Option<DiscardPileVisualizationOverlayRole> {
        let node_id = node_id?;
        if self.moving_to_trash_root_node_ids.contains(node_id) {
            return Some(DiscardPileVisualizationOverlayRole::MovingToTrashRoot);
        }
        if self.moving_to_trash_node_ids.contains(node_id) {
            return Some(DiscardPileVisualizationOverlayRole::MovingToTrashDescendant);
        }
        if self.queued_root_node_ids.contains(node_id) {
            return Some(DiscardPileVisualizationOverlayRole::QueuedRoot);
        }
        if self.queued_node_ids.contains(node_id) {
            return Some(DiscardPileVisualizationOverlayRole::QueuedDescendant);
        }
        contained_item_role(
            node_id,
            &self.containing_moving_to_trash_node_ids,
            &self.containing_queued_node_ids,
        )
    }

    /// The mark for a node, or for an aggregate segment's container.
    #[must_use]
    pub fn role_with_aggregate(
        &self,
        node_id: Option<&str>,
        aggregate_container_node_id: Option<&str>,
    ) -> Option<DiscardPileVisualizationOverlayRole> {
        self.role(node_id).or_else(|| {
            self.aggregate_role_by_container_node_id
                .get(aggregate_container_node_id?)
                .copied()
        })
    }

    #[must_use]
    pub fn is_moving_to_trash(&self, node_id: Option<&str>) -> bool {
        node_id.is_some_and(|id| self.moving_to_trash_node_ids.contains(id))
    }

    /// Chart actions (open, reveal, queue) are off for items in flight.
    #[must_use]
    pub fn allows_chart_node_action(&self, node_id: Option<&str>) -> bool {
        !self.is_moving_to_trash(node_id)
    }
}

fn aggregate_member_role(
    container_node_id: &str,
    source_root_node_ids: &Ids,
    rendered_member_node_ids: &Ids,
    rendered_node_ids: &Ids,
    tree: &impl DiskMapTreeReading,
    (root, descendant): (
        DiscardPileVisualizationOverlayRole,
        DiscardPileVisualizationOverlayRole,
    ),
) -> Option<DiscardPileVisualizationOverlayRole> {
    let mut is_member = false;
    let mut candidate = Some(container_node_id.to_owned());
    while let Some(current) = candidate {
        if rendered_node_ids.contains(&current) {
            if rendered_member_node_ids.contains(&current) {
                return Some(descendant);
            }
            break;
        }
        if source_root_node_ids.contains(&current) {
            is_member = true;
        }
        candidate = tree.parent_id(&current);
    }
    is_member.then_some(root)
}

fn contained_item_role(
    node_id: &str,
    containing_moving: &Ids,
    containing_queued: &Ids,
) -> Option<DiscardPileVisualizationOverlayRole> {
    if containing_moving.contains(node_id) {
        Some(DiscardPileVisualizationOverlayRole::ContainsMovingToTrashItem)
    } else if containing_queued.contains(node_id) {
        Some(DiscardPileVisualizationOverlayRole::ContainsQueuedItem)
    } else {
        None
    }
}

/// Rendered nodes at or below a queued root, and at or below a moving root.
fn rendered_memberships(
    rendered_node_ids: &Ids,
    queued_root_node_ids: &Ids,
    moving_to_trash_root_node_ids: &Ids,
    tree: &impl DiskMapTreeReading,
) -> (Ids, Ids) {
    let mut queued = Ids::new();
    let mut moving = Ids::new();
    for rendered in rendered_node_ids {
        let mut candidate = Some(rendered.clone());
        while let Some(current) = candidate {
            if queued_root_node_ids.contains(&current) {
                queued.insert(rendered.clone());
            }
            if moving_to_trash_root_node_ids.contains(&current) {
                moving.insert(rendered.clone());
            }
            if (queued_root_node_ids.is_empty() || queued.contains(rendered))
                && (moving_to_trash_root_node_ids.is_empty() || moving.contains(rendered))
            {
                break;
            }
            candidate = tree.parent_id(&current);
        }
    }
    (queued, moving)
}

/// Members whose nearest rendered ancestor is not a member.
fn visual_root_node_ids(
    rendered_member_node_ids: &Ids,
    rendered_node_ids: &Ids,
    tree: &impl DiskMapTreeReading,
) -> Ids {
    rendered_member_node_ids
        .iter()
        .filter(|member| {
            let mut candidate = tree.parent_id(member);
            while let Some(current) = candidate {
                if rendered_node_ids.contains(&current) {
                    return !rendered_member_node_ids.contains(&current);
                }
                candidate = tree.parent_id(&current);
            }
            true
        })
        .cloned()
        .collect()
}

/// For each unrendered source root in the tree, its nearest rendered (or
/// aggregate-container) ancestor, unless that ancestor is itself a member.
fn containing_node_ids(
    source_root_node_ids: &Ids,
    rendered_member_node_ids: &Ids,
    rendered_node_ids: &Ids,
    rendered_aggregate_container_node_ids: &Ids,
    tree: &impl DiskMapTreeReading,
) -> Ids {
    let mut containing = Ids::new();
    for source_root in source_root_node_ids {
        if tree.node(source_root).is_none() || rendered_node_ids.contains(source_root) {
            continue;
        }
        let mut candidate = tree.parent_id(source_root);
        while let Some(current) = candidate {
            if rendered_node_ids.contains(&current)
                || rendered_aggregate_container_node_ids.contains(&current)
            {
                if !rendered_member_node_ids.contains(&current) {
                    containing.insert(current);
                }
                break;
            }
            candidate = tree.parent_id(&current);
        }
    }
    containing
}

/// Swift `DiskMapChartSegment`: what marks need from a rendered segment.
pub trait DiskMapChartSegment {
    fn node_id(&self) -> Option<&str>;
    fn container_node_id(&self) -> &str;
    fn is_aggregate(&self) -> bool;
}

impl DiskMapChartSegment for SunburstSegment {
    fn node_id(&self) -> Option<&str> {
        self.node_id.as_deref()
    }

    fn container_node_id(&self) -> &str {
        &self.container_node_id
    }

    fn is_aggregate(&self) -> bool {
        self.is_aggregate
    }
}

impl DiskMapChartSegment for TreemapSegment {
    fn node_id(&self) -> Option<&str> {
        self.node_id.as_deref()
    }

    fn container_node_id(&self) -> &str {
        &self.container_node_id
    }

    fn is_aggregate(&self) -> bool {
        self.is_aggregate
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CacheKey {
    tree_content_id: u64,
    rendered_layout_version: u64,
    queued_root_node_ids: Ids,
    moving_to_trash_root_node_ids: Ids,
}

/// Swift `DiscardPileVisualizationOverlayCache`: recomputes marks only when
/// the tree, the rendered layout or the queue changes.
#[derive(Clone, Debug, Default)]
pub struct DiscardPileVisualizationOverlayCache {
    cached: Option<(CacheKey, DiscardPileVisualizationOverlay)>,
}

impl DiscardPileVisualizationOverlayCache {
    pub fn overlay<S: DiskMapChartSegment>(
        &mut self,
        rendered_segments: &[S],
        rendered_layout_version: u64,
        queued_root_node_ids: &Ids,
        moving_to_trash_root_node_ids: &Ids,
        tree: &DiskMapTreeStore,
    ) -> DiscardPileVisualizationOverlay {
        if queued_root_node_ids.is_empty() && moving_to_trash_root_node_ids.is_empty() {
            self.cached = None;
            return DiscardPileVisualizationOverlay::empty();
        }
        let key = CacheKey {
            tree_content_id: tree.content_id(),
            rendered_layout_version,
            queued_root_node_ids: queued_root_node_ids.clone(),
            moving_to_trash_root_node_ids: moving_to_trash_root_node_ids.clone(),
        };
        if let Some((cached_key, overlay)) = &self.cached
            && *cached_key == key
        {
            return overlay.clone();
        }
        let rendered_node_ids: Ids = rendered_segments
            .iter()
            .filter_map(|segment| segment.node_id().map(str::to_owned))
            .collect();
        let rendered_aggregate_container_node_ids: Ids = rendered_segments
            .iter()
            .filter(|segment| segment.is_aggregate())
            .map(|segment| segment.container_node_id().to_owned())
            .collect();
        let overlay = DiscardPileVisualizationOverlay::new(
            &rendered_node_ids,
            &rendered_aggregate_container_node_ids,
            queued_root_node_ids,
            moving_to_trash_root_node_ids,
            tree,
        );
        self.cached = Some((key, overlay.clone()));
        overlay
    }
}
