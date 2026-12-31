//! Port of `DiscardPileVisualizationOverlay.swift`: chart marks for items in
//! the Discard Pile and items being moved to the Trash, derived from the
//! rendered node IDs without rebuilding the tree or the chart geometry.

use std::collections::{HashMap, HashSet};

use crate::source::DiskMapTreeReading;

type Ids = HashSet<String>;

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
