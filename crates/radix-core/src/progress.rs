//! Port of `ScanMetrics` (Swift `ScanProgress.swift`): live scan counters
//! and the progress estimate.
//!
//! Progress blends a traversal-weight model (the root weighs 1; each
//! directory splits its weight among its children when enumerated) with a
//! work-count extrapolation that caps it in skewed trees, plus the byte ratio
//! for volume scans. It never goes backwards, reserves 95% for traversal,
//! up to 99% for bottom-up assembly, and 100% for completion.

use crate::volume::VolumeCapacitySnapshot;

const TRAVERSAL_SPAN: f64 = 0.95;
const FINALIZATION_CEILING: f64 = 0.99;
/// Cap on the geometric expansion applied per frontier directory.
const MAX_FRONTIER_EXPANSION: f64 = 6.0;
/// The summary coordinator's estimate for a work item before its first entries.
pub const UNOBSERVED_SUMMARY_ESTIMATED_ITEM_COUNT: i64 = 64;

/// Live counters of a running scan. Counts are `i64` (Swift `Int`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanMetrics {
    pub files_visited: i64,
    pub directories_visited: i64,
    pub bytes_discovered: i64,
    pub current_path: String,
    pub discovered_items: i64,
    pub completed_items: i64,
    pub estimated_total_bytes: i64,
    pub volume_capacity: Option<VolumeCapacitySnapshot>,
    /// Finished share of the tree's traversal weight (`0...1`).
    pub completed_traversal_weight: f64,
    /// Weight finished inside summaries still in flight.
    pub atomic_summary_completed_traversal_weight: f64,
    pub atomic_summary_visited_items: i64,
    pub atomic_summary_estimated_remaining_items: i64,
    pub active_atomic_summary_count: i64,
    pub active_package_summary_count: i64,
    pub active_package_summary_visited_items: i64,
    pub active_package_summary_estimated_remaining_items: i64,
    pub active_auto_summary_represented_item_count: i64,
    /// Packages known to need descendant work but not committed yet.
    pub pending_package_summary_count: i64,
    /// Children moved to an auto-summary decision or job.
    pub pending_auto_summary_represented_item_count: i64,
    pub pending_auto_summary_represented_directory_count: i64,
    /// Summary visits not already counted in `completed_items`.
    pub completed_summary_additional_visited_item_count: i64,
    pub completed_package_summary_count: i64,
    pub completed_package_summary_visited_item_count: i64,
    /// Bottom-up assembly progress (`0...1`), while finalizing.
    pub finalization_fraction: f64,
    /// Directories enumerated (successfully or not).
    pub enumerated_directory_count: i64,
    /// Directories discovered but not enumerated yet (the frontier).
    pub pending_directory_count: i64,
    /// Traversable directories counted for extrapolation.
    pub discovered_directory_count: i64,
    pub progress_fraction: f64,
    pub is_finalizing: bool,
}

#[allow(clippy::cast_precision_loss)]
const fn real(value: i64) -> f64 {
    value as f64
}

impl ScanMetrics {
    /// Whole percent, rounded down.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub fn progress_percentage(&self) -> i64 {
        (self.progress_fraction * 100.0).floor() as i64
    }

    /// The last component of the current path.
    #[must_use]
    pub fn current_item_name(&self) -> Option<&str> {
        let trimmed = self.current_path.trim_end_matches('/');
        trimmed.rsplit('/').next().filter(|name| !name.is_empty())
    }

    /// Recomputes `progress_fraction`; it never decreases.
    pub fn recalculate_progress(&mut self, is_complete: bool) {
        if is_complete {
            self.progress_fraction = 1.0;
            return;
        }
        if self.is_finalizing {
            let assembled = self.finalization_fraction.clamp(0.0, 1.0);
            let fraction = TRAVERSAL_SPAN + (FINALIZATION_CEILING - TRAVERSAL_SPAN) * assembled;
            self.progress_fraction = self.progress_fraction.max(fraction);
            return;
        }

        let mut traversal = (self.completed_traversal_weight
            + self.atomic_summary_completed_traversal_weight)
            .clamp(0.0, 1.0);

        let has_counted_work = self.enumerated_directory_count > 0
            || self.pending_package_summary_count > 0
            || self.pending_auto_summary_represented_item_count > 0
            || self.active_atomic_summary_count > 0;
        let has_unfinished_work = self.completed_items < self.discovered_items
            || self.pending_directory_count > 0
            || self.pending_package_summary_count > 0
            || self.pending_auto_summary_represented_item_count > 0
            || self.active_atomic_summary_count > 0;
        if has_counted_work && has_unfinished_work {
            traversal = traversal.min(self.work_count_fraction());
        }

        if self.estimated_total_bytes > 0 {
            let byte_fraction = (real(self.bytes_discovered) / real(self.estimated_total_bytes)).min(1.0);
            traversal = f64::midpoint(traversal, byte_fraction);
        }

        let has_started = self.files_visited > 0 || self.directories_visited > 0 || self.discovered_items > 0;
        let minimum_visible = if has_started { 0.01 } else { 0.0 };
        self.progress_fraction = self
            .progress_fraction
            .max((traversal * TRAVERSAL_SPAN).max(minimum_visible));
    }

    /// Completed work over the extrapolated total; 1 when nothing is estimated.
    fn work_count_fraction(&self) -> f64 {
        let enumerated = real(self.enumerated_directory_count.max(0));
        let ordinary_discovered_items =
            (self.discovered_items - self.pending_auto_summary_represented_item_count).max(0);
        let ordinary_discovered_directories =
            (self.discovered_directory_count - self.pending_auto_summary_represented_directory_count).max(0);
        let ordinary_pending_directories =
            (self.pending_directory_count - self.pending_auto_summary_represented_directory_count).max(0);
        let children_per_directory = if enumerated > 0.0 {
            real(ordinary_discovered_items) / enumerated
        } else {
            0.0
        };
        let subdirectories_per_directory = if enumerated > 0.0 {
            real(ordinary_discovered_directories) / enumerated
        } else {
            0.0
        };
        let expansion = if subdirectories_per_directory < 1.0 {
            (1.0 / (1.0 - subdirectories_per_directory)).min(MAX_FRONTIER_EXPANSION)
        } else {
            MAX_FRONTIER_EXPANSION
        };
        let expected_frontier_yield = real(ordinary_pending_directories) * children_per_directory * expansion;
        let completed_work = real(self.completed_items.max(0))
            + enumerated
            + real(self.completed_summary_additional_visited_item_count.max(0))
            + real(self.atomic_summary_visited_items.max(0));
        let ordinary_remaining = (real(self.discovered_items)
            - real(self.completed_items)
            - enumerated
            - real(self.pending_package_summary_count)
            - real(self.pending_auto_summary_represented_item_count))
        .max(0.0);
        let completed_package_average = if self.completed_package_summary_count > 0 {
            real(self.completed_package_summary_visited_item_count)
                / real(self.completed_package_summary_count)
        } else {
            0.0
        };
        let active_package_average = if self.active_package_summary_count > 0 {
            (real(self.active_package_summary_visited_items)
                + real(self.active_package_summary_estimated_remaining_items))
                / real(self.active_package_summary_count)
        } else {
            0.0
        };
        let unobserved = if self.pending_package_summary_count > self.active_package_summary_count {
            real(UNOBSERVED_SUMMARY_ESTIMATED_ITEM_COUNT)
        } else {
            0.0
        };
        let estimated_package_size = completed_package_average
            .max(active_package_average)
            .max(unobserved);
        let unregistered_packages =
            (self.pending_package_summary_count - self.active_package_summary_count).max(0);
        let unregistered_auto_summary = real(
            (self.pending_auto_summary_represented_item_count
                - self.active_auto_summary_represented_item_count)
                .max(0),
        );
        let summary_remaining = real(self.atomic_summary_estimated_remaining_items.max(0))
            + real(unregistered_packages) * estimated_package_size
            + unregistered_auto_summary;
        let estimated_total =
            completed_work + ordinary_remaining + expected_frontier_yield + summary_remaining;
        if estimated_total > 0.0 {
            (completed_work / estimated_total).min(1.0)
        } else {
            1.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_never_regresses_and_reserves_phases() {
        let mut metrics = ScanMetrics {
            completed_traversal_weight: 0.5,
            files_visited: 1,
            ..ScanMetrics::default()
        };
        metrics.recalculate_progress(false);
        assert!((metrics.progress_fraction - 0.475).abs() < 1e-12);
        metrics.completed_traversal_weight = 0.2;
        metrics.recalculate_progress(false);
        assert!((metrics.progress_fraction - 0.475).abs() < 1e-12);
        metrics.is_finalizing = true;
        metrics.finalization_fraction = 1.0;
        metrics.recalculate_progress(false);
        assert!((metrics.progress_fraction - 0.99).abs() < 1e-12);
        metrics.recalculate_progress(true);
        assert_eq!(metrics.progress_fraction, 1.0);
        assert_eq!(metrics.progress_percentage(), 100);
    }

    #[test]
    fn work_count_caps_weight_in_flat_directories() {
        let mut metrics = ScanMetrics {
            completed_traversal_weight: 0.9,
            enumerated_directory_count: 1,
            discovered_items: 10_000,
            completed_items: 100,
            files_visited: 100,
            ..ScanMetrics::default()
        };
        metrics.recalculate_progress(false);
        assert!(metrics.progress_fraction < 0.05, "{}", metrics.progress_fraction);
    }

    #[test]
    fn started_scans_show_at_least_one_percent() {
        let mut metrics = ScanMetrics {
            discovered_items: 1,
            ..ScanMetrics::default()
        };
        metrics.recalculate_progress(false);
        assert_eq!(metrics.progress_fraction, 0.01);
        assert_eq!(
            ScanMetrics {
                current_path: "/a/b/".to_owned(),
                ..ScanMetrics::default()
            }
            .current_item_name(),
            Some("b")
        );
    }
}
