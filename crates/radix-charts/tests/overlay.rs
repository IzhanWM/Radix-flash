//! Port of `DiscardPileVisualizationOverlayTests.swift`. Where Swift goes
//! through a chart model (`model.discardPileOverlay`), these tests lay out
//! the segments directly and use the overlay cache the models use.

mod common;

use std::collections::HashSet;

use common::{DISTANT_PAST, make_store, make_test_directory_node, make_test_file_node, never};
use radix_charts::geometry::Size;
use radix_charts::overlay::{
    DiscardPileVisualizationOverlay, DiscardPileVisualizationOverlayCache,
    DiscardPileVisualizationOverlayRole as Role, DiscardPileVisualizationPresentation,
};
use radix_charts::source::DiskMapTreeStore;
use radix_charts::{sunburst, treemap};
use radix_core::record::FileNodeRecord;
use radix_core::snapshot::{ScanSnapshot, ScanTarget, SnapshotSpec};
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
    assert_eq!(o.role(Some(&f.folder.id)), Some(Role::QueuedRoot));
    assert_eq!(o.role(Some(&f.child.id)), Some(Role::QueuedDescendant));
    assert_eq!(o.role(Some(&f.sibling.id)), None);
    for id in [&f.folder.id, &f.child.id, &f.sibling.id] {
        assert!(o.allows_chart_node_action(Some(id)));
    }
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
    assert_eq!(o.role(Some(&f.folder.id)), Some(Role::ContainsQueuedItem));
    assert_eq!(o.role(Some(&f.root.id)), None);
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
    assert_eq!(o.role(Some(&f.folder.id)), Some(Role::QueuedRoot));
    assert_eq!(o.role(Some(&f.child.id)), Some(Role::QueuedDescendant));
    assert_eq!(o.role(Some(&f.sibling.id)), Some(Role::QueuedRoot));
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
    let o = DiscardPileVisualizationOverlayCache::default().overlay(
        &segments,
        1,
        &ids(&[&f.tiny.id]),
        &ids(&[]),
        &f.tree,
    );
    assert_eq!(
        o.role_with_aggregate(aggregate.node_id.as_deref(), Some(&aggregate.container_node_id)),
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
    let o = DiscardPileVisualizationOverlayCache::default().overlay(
        &segments,
        1,
        &ids(&[&f.tiny.id]),
        &ids(&[]),
        &f.tree,
    );
    assert_eq!(
        o.role_with_aggregate(aggregate.node_id.as_deref(), Some(&aggregate.container_node_id)),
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
        queued.role_with_aggregate(None, Some(&f.folder.id)),
        Some(Role::QueuedDescendant)
    );
    assert_eq!(
        moving.role_with_aggregate(None, Some(&f.folder.id)),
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
    assert_eq!(o.role(Some(&f.sibling.id)), Some(Role::QueuedRoot));
    assert_eq!(
        o.role_with_aggregate(None, Some(&f.root.id)),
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
    assert_eq!(o.role(Some(&f.folder.id)), Some(Role::QueuedRoot));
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
    assert_eq!(o.role(Some(&f.folder.id)), Some(Role::MovingToTrashRoot));
    assert_eq!(o.role(Some(&f.child.id)), Some(Role::MovingToTrashDescendant));
    assert_eq!(o.role(Some(&f.sibling.id)), Some(Role::QueuedRoot));
    assert_eq!(
        o.role(Some(&f.folder.id)).map(Role::status_text),
        Some("Moving to Trash")
    );
    assert_eq!(
        o.role(Some(&f.sibling.id)).map(Role::status_text),
        Some("In Discard Pile")
    );
    assert!(o.is_moving_to_trash(Some(&f.child.id)));
    assert!(!o.allows_chart_node_action(Some(&f.child.id)));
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
    assert_eq!(o.role(Some(&f.child.id)), Some(Role::MovingToTrashDescendant));

    let reversed = overlay(
        &f.store,
        &[&f.folder.id, &f.child.id],
        &[],
        &[&f.folder.id],
        &[&f.child.id],
    );
    assert_eq!(reversed.queued_node_ids, ids(&[&f.folder.id, &f.child.id]));
    assert_eq!(reversed.moving_to_trash_node_ids, ids(&[&f.child.id]));
    assert_eq!(reversed.role(Some(&f.child.id)), Some(Role::MovingToTrashRoot));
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
    assert_eq!(o.role(Some(&f.folder.id)), Some(Role::ContainsMovingToTrashItem));
}

#[test]
fn marks_track_queue_and_trash_changes_on_the_same_layout() {
    let f = fixture();
    let target = ScanTarget::from_path(&f.root.path, None, None);
    let snapshot = ScanSnapshot::new(SnapshotSpec::new(
        target,
        f.store.clone(),
        DISTANT_PAST,
        Some(DISTANT_PAST),
        Vec::new(),
        true,
    ));
    let presentation = |queued: &[&str], moving: &[&str], depth: usize| {
        DiscardPileVisualizationPresentation::new(&snapshot, &f.root, false, depth, ids(queued), ids(moving))
    };
    let initial = presentation(&[], &[], 2);
    let tree = &initial.visualization_input.tree_store;
    let segments = sunburst::segments(
        tree,
        &initial.visualization_input.root_node.id,
        2,
        sunburst::DEFAULT_MINIMUM_ANGLE,
        never,
    )
    .unwrap();
    let mut cache = DiscardPileVisualizationOverlayCache::default();
    let cases = [
        (
            presentation(&[&f.folder.id], &[], 2),
            Some(Role::QueuedDescendant),
        ),
        (presentation(&[], &[], 2), None),
        (
            presentation(&[], &[&f.folder.id], 2),
            Some(Role::MovingToTrashDescendant),
        ),
    ];
    for (state, expected) in cases {
        assert_eq!(state.layout_id, initial.layout_id);
        let o = cache.overlay(
            &segments,
            1,
            &state.discard_pile_root_node_ids,
            &state.moving_to_trash_root_node_ids,
            &state.visualization_input.tree_store,
        );
        assert_eq!(o.role(Some(&f.child.id)), expected);
    }
    assert_ne!(presentation(&[], &[], 3).layout_id, initial.layout_id);
}
