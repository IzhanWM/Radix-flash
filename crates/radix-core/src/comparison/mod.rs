//! Scan comparison: matching two snapshots by relative path, the evidence
//! rows, their path rollup tree, its Significant projection and row queries
//! (Swift `ScanComparisonService`, `ScanComparisonProjection` and
//! `ScanComparisonQuery`).

mod matching;
mod model;
mod paths;
mod projection;
mod query;
mod service;

pub use matching::{ScanComparisonMatch, SettledNode};
pub use model::{
    ComparedSnapshotSummary, ScanComparison, ScanComparisonAggregateChange, ScanComparisonChangeKind,
    ScanComparisonConfidence, ScanComparisonCoverage, ScanComparisonCoverageIssue,
    ScanComparisonProfilePhase, ScanComparisonRow, ScanComparisonRowTotals, ScanComparisonSummary,
};
pub use paths::relative_path;
pub use projection::{
    ScanComparisonChangeTree, ScanComparisonChangeTreeNode, ScanComparisonChangeTreeNodeId,
    ScanComparisonChangeTreeProjection,
};
pub use query::{
    ScanComparisonRowComparator, ScanComparisonRowField, ScanComparisonRowQuery, ScanComparisonSearchIndex,
};
pub use service::{ScanComparisonProfileReporter, ScanComparisonService};
