//! Snapshot-wide counts, ported from `ScanAggregateStats` in
//! `ScanSnapshot.swift`.

use crate::math::adding_clamped;
use crate::record::FileNodeRecord;
use crate::tree::TreeView;

/// Totals for a whole scan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AggregateStats {
    pub total_allocated_size: i64,
    pub total_logical_size: i64,
    pub file_count: i64,
    pub directory_count: i64,
    pub accessible_item_count: i64,
    pub inaccessible_item_count: i64,
}

impl AggregateStats {
    /// Computes the stats for every node of `tree`.
    #[must_use]
    pub fn compute<T: TreeView>(tree: &T) -> Self {
        let mut accumulator = AggregateStatsAccumulator::default();
        for index in tree.preorder() {
            accumulator.include(tree.node(index), !tree.children(index).is_empty());
        }
        accumulator.stats(tree.node(tree.root()))
    }
}

/// Incremental form of [`AggregateStats::compute`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AggregateStatsAccumulator {
    file_count: i64,
    directory_count: i64,
    accessible_item_count: i64,
    inaccessible_item_count: i64,
}

impl AggregateStatsAccumulator {
    /// Counts one node. Packages and auto-summarised directories without
    /// materialised children contribute their descendant file counts.
    pub fn include(&mut self, node: &FileNodeRecord, has_materialized_children: bool) {
        if node.is_directory {
            self.directory_count = adding_clamped(self.directory_count, 1);
            if !has_materialized_children && (node.is_package || node.is_auto_summarized) {
                self.file_count = adding_clamped(self.file_count, node.descendant_file_count);
            }
        } else if node.counts_as_file() {
            self.file_count = adding_clamped(self.file_count, 1);
        }
        if node.is_accessible {
            self.accessible_item_count = adding_clamped(self.accessible_item_count, 1);
        } else {
            self.inaccessible_item_count = adding_clamped(self.inaccessible_item_count, 1);
        }
    }

    /// Moves one node between the accessible and inaccessible counts when a
    /// repair changes its accessibility.
    pub fn replace_accessibility(&mut self, previous: &FileNodeRecord, updated: &FileNodeRecord) {
        if previous.is_accessible == updated.is_accessible {
            return;
        }
        if updated.is_accessible {
            self.accessible_item_count = self.accessible_item_count.saturating_add(1);
            self.inaccessible_item_count = self.inaccessible_item_count.saturating_sub(1);
        } else {
            self.accessible_item_count = self.accessible_item_count.saturating_sub(1);
            self.inaccessible_item_count = self.inaccessible_item_count.saturating_add(1);
        }
    }

    /// Final stats; total sizes come from the root record.
    #[must_use]
    pub const fn stats(&self, root: &FileNodeRecord) -> AggregateStats {
        AggregateStats {
            total_allocated_size: root.allocated_size,
            total_logical_size: root.logical_size,
            file_count: self.file_count,
            directory_count: self.directory_count,
            accessible_item_count: self.accessible_item_count,
            inaccessible_item_count: self.inaccessible_item_count,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::RecordSpec;
    use crate::tree::TreeBuilder;

    #[test]
    fn counts_files_directories_and_unmaterialized_summaries() {
        let mut builder = TreeBuilder::new(FileNodeRecord::new(RecordSpec {
            is_directory: true,
            allocated_size: 300,
            logical_size: 250,
            ..RecordSpec::default()
        }));
        let root = builder.root();
        builder.push_child(root, FileNodeRecord::new(RecordSpec::default()));
        builder.push_child(
            root,
            FileNodeRecord::new(RecordSpec {
                is_symbolic_link: true,
                ..RecordSpec::default()
            }),
        );
        builder.push_child(
            root,
            FileNodeRecord::new(RecordSpec {
                is_directory: true,
                is_package: true,
                descendant_file_count: 40,
                ..RecordSpec::default()
            }),
        );
        builder.push_child(
            root,
            FileNodeRecord::new(RecordSpec {
                is_directory: true,
                is_accessible: false,
                ..RecordSpec::default()
            }),
        );
        let stats = AggregateStats::compute(&builder.build());

        assert_eq!(stats.file_count, 41);
        assert_eq!(stats.directory_count, 3);
        assert_eq!(stats.accessible_item_count, 4);
        assert_eq!(stats.inaccessible_item_count, 1);
        assert_eq!(stats.total_allocated_size, 300);
        assert_eq!(stats.total_logical_size, 250);
    }
}
