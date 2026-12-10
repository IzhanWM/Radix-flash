//! Ports of the `ScanMetrics` progress tests in `ScanEngineTests.swift`.

use radix_core::progress::ScanMetrics;

fn percent(metrics: ScanMetrics) -> i64 {
    let mut metrics = metrics;
    metrics.recalculate_progress(false);
    metrics.progress_percentage()
}

#[test]
fn in_flight_atomic_summary_work_folds_into_traversal_progress() {
    let value = percent(ScanMetrics {
        discovered_items: 1,
        completed_traversal_weight: 0.2,
        atomic_summary_completed_traversal_weight: 0.3,
        ..ScanMetrics::default()
    });
    assert!((45..=50).contains(&value), "{value}");
}

#[test]
fn known_pending_summaries_use_observed_descendant_work_in_count_cap() {
    let value = percent(ScanMetrics {
        files_visited: 10_000,
        discovered_items: 4,
        completed_items: 2,
        enumerated_directory_count: 1,
        completed_traversal_weight: 0.9,
        pending_package_summary_count: 2,
        completed_package_summary_count: 1,
        completed_package_summary_visited_item_count: 10_000,
        completed_summary_additional_visited_item_count: 10_000,
        ..ScanMetrics::default()
    });
    assert!((30..=34).contains(&value), "{value}");
}

#[test]
fn unobserved_pending_summary_retains_conservative_remaining_work() {
    let value = percent(ScanMetrics {
        discovered_items: 1,
        enumerated_directory_count: 1,
        completed_traversal_weight: 0.9,
        pending_package_summary_count: 1,
        ..ScanMetrics::default()
    });
    assert!(value < 5, "{value}");
}

#[test]
fn summary_only_work_participates_in_count_cap_without_ordinary_enumeration() {
    let value = percent(ScanMetrics {
        discovered_items: 1,
        completed_traversal_weight: 0.9,
        pending_package_summary_count: 1,
        atomic_summary_visited_items: 100,
        atomic_summary_estimated_remaining_items: 900,
        active_atomic_summary_count: 1,
        active_package_summary_count: 1,
        active_package_summary_visited_items: 100,
        active_package_summary_estimated_remaining_items: 900,
        ..ScanMetrics::default()
    });
    assert!((9..=10).contains(&value), "{value}");
}

#[test]
fn summary_visited_work_uses_same_units_across_overlay_commit_transition() {
    let mut active = ScanMetrics {
        discovered_items: 4,
        completed_items: 1,
        enumerated_directory_count: 1,
        completed_traversal_weight: 0.5,
        atomic_summary_completed_traversal_weight: 0.4,
        atomic_summary_visited_items: 1_000,
        active_atomic_summary_count: 1,
        active_package_summary_count: 1,
        active_package_summary_visited_items: 1_000,
        pending_package_summary_count: 1,
        ..ScanMetrics::default()
    };
    active.recalculate_progress(false);
    let mut committed = ScanMetrics {
        discovered_items: 4,
        completed_items: 2,
        enumerated_directory_count: 1,
        completed_traversal_weight: 0.9,
        completed_summary_additional_visited_item_count: 1_000,
        completed_package_summary_count: 1,
        completed_package_summary_visited_item_count: 1_000,
        ..ScanMetrics::default()
    };
    committed.recalculate_progress(false);
    assert!(active.progress_percentage() >= 85);
    assert!((committed.progress_fraction - active.progress_fraction).abs() <= 0.0001);
}

#[test]
fn in_flight_atomic_summary_work_participates_in_count_cap() {
    let value = percent(ScanMetrics {
        discovered_items: 10,
        completed_items: 2,
        enumerated_directory_count: 1,
        completed_traversal_weight: 0.9,
        atomic_summary_visited_items: 1_000,
        atomic_summary_estimated_remaining_items: 9_000,
        active_atomic_summary_count: 1,
        active_package_summary_count: 1,
        active_package_summary_visited_items: 1_000,
        active_package_summary_estimated_remaining_items: 9_000,
        pending_package_summary_count: 1,
        ..ScanMetrics::default()
    });
    assert!((9..=10).contains(&value), "{value}");
}

#[test]
fn active_auto_summary_transfers_represented_children_out_of_ordinary_work() {
    let value = percent(ScanMetrics {
        discovered_items: 1_001,
        enumerated_directory_count: 1,
        completed_traversal_weight: 0.99,
        pending_auto_summary_represented_item_count: 1_000,
        atomic_summary_visited_items: 900,
        atomic_summary_estimated_remaining_items: 100,
        active_atomic_summary_count: 1,
        active_auto_summary_represented_item_count: 1_000,
        ..ScanMetrics::default()
    });
    assert!((85..=90).contains(&value), "{value}");
}

#[test]
fn mixed_summary_populations_add_disjoint_remaining_work() {
    let value = percent(ScanMetrics {
        discovered_items: 103,
        enumerated_directory_count: 1,
        completed_traversal_weight: 0.9,
        pending_package_summary_count: 2,
        pending_auto_summary_represented_item_count: 100,
        atomic_summary_visited_items: 150,
        atomic_summary_estimated_remaining_items: 950,
        active_atomic_summary_count: 2,
        active_package_summary_count: 1,
        active_package_summary_visited_items: 100,
        active_package_summary_estimated_remaining_items: 900,
        active_auto_summary_represented_item_count: 100,
        ..ScanMetrics::default()
    });
    assert!((6..=7).contains(&value), "{value}");
}
