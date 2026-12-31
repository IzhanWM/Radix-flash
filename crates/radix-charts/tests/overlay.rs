//! Port of `DiscardPileVisualizationOverlayTests.swift`. Where Swift goes
//! through a chart model (`model.discardPileOverlay`), these tests lay out
//! the segments directly.

mod common;

use std::collections::HashSet;

use common::{make_store, make_test_directory_node, make_test_file_node, never};
use radix_charts::geometry::Size;
use radix_charts::overlay::{DiscardPileVisualizationOverlay, DiscardPileVisualizationOverlayRole as Role};
use radix_charts::source::DiskMapTreeStore;
use radix_charts::{sunburst, treemap};
use radix_core::record::FileNodeRecord;
use radix_core::store::FileTreeStore;

fn ids(values: &[&str]) -> HashSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

struct Fixture {
    root: FileNodeRecord,
    folder: FileNodeRecord,
    child: FileNodeRecord,
    sibling: FileNodeRecord,
    store: FileTreeStore,
}

fn fixture() -> Fixture {
    let child = make_test_file_node("/root/folder/child.bin", "child.bin", 20);
    let folder = make_test_directory_node("/root/folder", "folder", &[&child]);
    let sibling = make_test_file_node("/root/sibling.bin", "sibling.bin", 30);
    let root = make_test_directory_node("/root", "root", &[&folder, &sibling]);
    let store = make_store(
        &root,
        &[
            (&root, &[folder.clone(), sibling.clone()]),
            (&folder, std::slice::from_ref(&child)),
        ],
    );
    Fixture {
        root,
        folder,
        child,
        sibling,
        store,
    }
}

/// The mark the app shows for a node (Swift `role(for:)`).
fn role(overlay: &DiscardPileVisualizationOverlay, id: &str) -> Option<Role> {
    [
        (&overlay.moving_to_trash_root_node_ids, Role::MovingToTrashRoot),
        (&overlay.moving_to_trash_node_ids, Role::MovingToTrashDescendant),
        (&overlay.queued_root_node_ids, Role::QueuedRoot),
        (&overlay.queued_node_ids, Role::QueuedDescendant),
        (
            &overlay.containing_moving_to_trash_node_ids,
            Role::ContainsMovingToTrashItem,
        ),
        (&overlay.containing_queued_node_ids, Role::ContainsQueuedItem),
    ]
    .into_iter()
    .find_map(|(ids, role)| ids.contains(id).then_some(role))
}

fn overlay(
    store: &FileTreeStore,
    rendered: &[&str],
    aggregates: &[&str],
    queued: &[&str],
    moving: &[&str],
) -> DiscardPileVisualizationOverlay {
    DiscardPileVisualizationOverlay::new(
        &ids(rendered),
        &ids(aggregates),
        &ids(queued),
        &ids(moving),
        store,
    )
}

#[test]
fn queued_root_and_rendered_descendants_remain_actionable() {
    let f = fixture();
    let o = overlay(
        &f.store,
        &[&f.folder.id, &f.child.id, &f.sibling.id],
        &[],
        &[&f.folder.id],
        &[],
    );
    assert_eq!(o.queued_node_ids, ids(&[&f.folder.id, &f.child.id]));
    assert_eq!(o.queued_root_node_ids, ids(&[&f.folder.id]));
    assert!(o.containing_queued_node_ids.is_empty());
    assert_eq!(role(&o, &f.folder.id), Some(Role::QueuedRoot));
    assert_eq!(role(&o, &f.child.id), Some(Role::QueuedDescendant));
    assert_eq!(role(&o, &f.sibling.id), None);
}

#[test]
fn unrendered_queued_item_marks_only_its_nearest_rendered_ancestor() {
    let f = fixture();
    let o = overlay(
        &f.store,
        &[&f.root.id, &f.folder.id, &f.sibling.id],
        &[],
        &[&f.child.id],
        &[],
    );
    assert!(o.queued_node_ids.is_empty());
    assert_eq!(o.containing_queued_node_ids, ids(&[&f.folder.id]));
    assert_eq!(role(&o, &f.folder.id), Some(Role::ContainsQueuedItem));
    assert_eq!(role(&o, &f.root.id), None);
}

#[test]
fn topmost_rendered_descendants_become_visual_roots_when_queued_root_is_not_rendered() {
    let f = fixture();
    let o = overlay(
        &f.store,
        &[&f.folder.id, &f.child.id, &f.sibling.id],
        &[],
        &[&f.root.id],
        &[],
    );
    assert_eq!(o.queued_root_node_ids, ids(&[&f.folder.id, &f.sibling.id]));
    assert_eq!(role(&o, &f.folder.id), Some(Role::QueuedRoot));
    assert_eq!(role(&o, &f.child.id), Some(Role::QueuedDescendant));
    assert_eq!(role(&o, &f.sibling.id), Some(Role::QueuedRoot));
}

struct AggregateFixture {
    root: FileNodeRecord,
    tiny: FileNodeRecord,
    tree: DiskMapTreeStore,
}

fn aggregate_fixture() -> AggregateFixture {
    let large = make_test_file_node("/root/large.bin", "large.bin", 10_000);
    let tiny = make_test_file_node("/root/tiny-1.bin", "tiny-1.bin", 1);
    let mut children = vec![large, tiny.clone()];
    children.extend((2..=4).map(|index| {
        make_test_file_node(
            &format!("/root/tiny-{index}.bin"),
            &format!("tiny-{index}.bin"),
            1,
        )
    }));
    let references: Vec<&FileNodeRecord> = children.iter().collect();
    let root = make_test_directory_node("/root", "root", &references);
    let store = make_store(&root, &[(&root, &children)]);
    AggregateFixture {
        root,
        tiny,
        tree: DiskMapTreeStore::new(store),
    }
}

#[test]
fn root_level_sunburst_aggregate_marks_queued_grouped_item() {
    let f = aggregate_fixture();
    let segments =
        sunburst::segments(&f.tree, &f.root.id, 1, sunburst::DEFAULT_MINIMUM_ANGLE, never).unwrap();
    let aggregate = segments
        .iter()
        .find(|segment| segment.is_aggregate)
        .expect("an aggregate segment");
    let rendered: HashSet<String> = segments.iter().filter_map(|s| s.node_id.clone()).collect();
    let o = DiscardPileVisualizationOverlay::new(
        &rendered,
        &ids(&[&aggregate.container_node_id]),
        &ids(&[&f.tiny.id]),
        &ids(&[]),
        &f.tree,
    );
    assert_eq!(
        o.aggregate_roles().get(&aggregate.container_node_id).copied(),
        Some(Role::ContainsQueuedItem)
    );
}

#[test]
fn root_level_treemap_aggregate_marks_queued_grouped_item() {
    let f = aggregate_fixture();
    let segments = treemap::segments(
        &f.tree,
        &f.root.id,
        1,
        Size::new(500.0, 300.0),
        treemap::DEFAULT_MINIMUM_TILE_AREA,
        never,
    )
    .unwrap();
    let aggregate = segments
        .iter()
        .find(|segment| segment.is_aggregate)
        .expect("an aggregate segment");
    let rendered: HashSet<String> = segments.iter().filter_map(|s| s.node_id.clone()).collect();
    let o = DiscardPileVisualizationOverlay::new(
        &rendered,
        &ids(&[&aggregate.container_node_id]),
        &ids(&[&f.tiny.id]),
        &ids(&[]),
        &f.tree,
    );
    assert_eq!(
        o.aggregate_roles().get(&aggregate.container_node_id).copied(),
        Some(Role::ContainsQueuedItem)
    );
}

#[test]
fn aggregate_inside_rendered_member_is_marked_as_descendant() {
    let f = fixture();
    let rendered = [f.folder.id.as_str(), &f.child.id, &f.sibling.id];
    let queued = overlay(&f.store, &rendered, &[&f.folder.id], &[&f.folder.id], &[]);
    let moving = overlay(&f.store, &rendered, &[&f.folder.id], &[], &[&f.folder.id]);
    assert_eq!(
        queued.aggregate_roles().get(&f.folder.id).copied(),
        Some(Role::QueuedDescendant)
    );
    assert_eq!(
        moving.aggregate_roles().get(&f.folder.id).copied(),
        Some(Role::MovingToTrashDescendant)
    );
}

#[test]
fn aggregate_under_queued_layout_root_is_marked_like_its_siblings() {
    let f = fixture();
    let o = overlay(
        &f.store,
        &[&f.folder.id, &f.child.id, &f.sibling.id],
        &[&f.root.id],
        &[&f.root.id],
        &[],
    );
    assert_eq!(role(&o, &f.sibling.id), Some(Role::QueuedRoot));
    assert_eq!(
        o.aggregate_roles().get(&f.root.id).copied(),
        Some(Role::QueuedRoot)
    );
}

#[test]
fn queued_items_outside_rendered_subtree_produce_no_marks() {
    let f = fixture();
    let o = overlay(&f.store, &[&f.sibling.id], &[], &[&f.child.id], &[]);
    assert_eq!(o, DiscardPileVisualizationOverlay::empty());
}

#[test]
fn queued_ancestor_takes_precedence_over_contained_indicator() {
    let f = fixture();
    let o = overlay(&f.store, &[&f.folder.id], &[], &[&f.folder.id, &f.child.id], &[]);
    assert_eq!(role(&o, &f.folder.id), Some(Role::QueuedRoot));
    assert!(o.containing_queued_node_ids.is_empty());
}

#[test]
fn moving_to_trash_state_remains_distinct_from_discard_pile_state() {
    let f = fixture();
    let o = overlay(
        &f.store,
        &[&f.folder.id, &f.child.id, &f.sibling.id],
        &[],
        &[&f.sibling.id],
        &[&f.folder.id],
    );
    assert_eq!(role(&o, &f.folder.id), Some(Role::MovingToTrashRoot));
    assert_eq!(role(&o, &f.child.id), Some(Role::MovingToTrashDescendant));
    assert_eq!(role(&o, &f.sibling.id), Some(Role::QueuedRoot));
}

#[test]
fn mixed_memberships_resolve_at_different_ancestor_depths() {
    let f = fixture();
    let o = overlay(
        &f.store,
        &[&f.folder.id, &f.child.id],
        &[],
        &[&f.child.id],
        &[&f.folder.id],
    );
    assert_eq!(o.queued_node_ids, ids(&[&f.child.id]));
    assert_eq!(o.moving_to_trash_node_ids, ids(&[&f.folder.id, &f.child.id]));
    assert_eq!(role(&o, &f.child.id), Some(Role::MovingToTrashDescendant));

    let reversed = overlay(
        &f.store,
        &[&f.folder.id, &f.child.id],
        &[],
        &[&f.folder.id],
        &[&f.child.id],
    );
    assert_eq!(reversed.queued_node_ids, ids(&[&f.folder.id, &f.child.id]));
    assert_eq!(reversed.moving_to_trash_node_ids, ids(&[&f.child.id]));
    assert_eq!(role(&reversed, &f.child.id), Some(Role::MovingToTrashRoot));
}

#[test]
fn unrendered_moving_item_marks_nearest_rendered_container() {
    let f = fixture();
    let o = overlay(
        &f.store,
        &[&f.root.id, &f.folder.id, &f.sibling.id],
        &[],
        &[],
        &[&f.child.id],
    );
    assert!(o.moving_to_trash_node_ids.is_empty());
    assert_eq!(o.containing_moving_to_trash_node_ids, ids(&[&f.folder.id]));
    assert_eq!(role(&o, &f.folder.id), Some(Role::ContainsMovingToTrashItem));
}
