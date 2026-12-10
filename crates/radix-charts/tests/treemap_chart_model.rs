//! Port of the `TreemapHitTestIndex` test in
//! `RadixCoreTests/TreemapChartModelTests.swift` (the rest of that file
//! exercises the unported `TreemapChartModel` / `TreemapChartLayout`).

mod common;

use common::{CancellationProbe, never};
use radix_charts::color::{ColorRole, ColorToken};
use radix_charts::geometry::{Point, Rect, Size};
use radix_charts::treemap::{TreemapHitTestIndex, TreemapSegment};
use radix_core::cancel::Cancelled;

fn make_treemap_segment(id: &str) -> TreemapSegment {
    TreemapSegment {
        id: id.to_owned(),
        node_id: Some(id.to_owned()),
        container_node_id: "/root".to_owned(),
        label: id.to_owned(),
        rect: Rect::new(0.0, 0.0, 1.0, 1.0),
        depth: 0,
        color_token: ColorToken::single(id, 0, ColorRole::Normal),
        total_size: 1,
        is_aggregate: false,
        grouped_item_count: None,
        shows_container_header: true,
    }
}

#[test]
fn hit_test_index_honors_cancellation_at_early_middle_and_final_polls() {
    let segment = make_treemap_segment("node");
    let completed = CancellationProbe::new(usize::MAX);
    let index = TreemapHitTestIndex::new(vec![segment.clone()], || completed.check()).unwrap();
    assert_eq!(
        index.segment_at(Point::new(100.0, 100.0), Size::new(600.0, 300.0)),
        Some(&segment)
    );
    let check_count = completed.check_count();
    for poll in [1, check_count / 2, check_count] {
        let cancelled = CancellationProbe::new(poll);
        let result = TreemapHitTestIndex::new(vec![segment.clone()], || cancelled.check());
        assert!(matches!(result, Err(Cancelled)), "poll {poll}");
    }
    assert!(TreemapHitTestIndex::new(vec![segment], never).is_ok());
}
