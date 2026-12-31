//! Platform-independent data model and logic for Radix Flash.
//!
//! This crate must stay free of macOS-only dependencies so that it builds and
//! tests on Linux (cloud sessions and the Linux CI job).
//!
//! It holds the tree of a scan and everything that is worked out from it: the
//! rows of the file table, search, comparisons and volume capacity.

pub mod browser;
pub mod cancel;
pub mod collation;
pub mod comparison;
pub mod exclusion;
pub mod fingerprint;
pub mod firmlinks;
pub mod folding;
pub mod labels;
pub mod math;
pub mod node_ids;
pub mod parallel;
pub mod path;
pub mod progress;
pub mod record;
pub mod shared_allocation;
pub mod snapshot;
pub mod sort;
pub mod stats;
pub mod store;
pub mod text;
pub mod tree;
pub mod volume;

pub use cancel::Cancelled;
pub use exclusion::ScanExclusionMatcher;
pub use record::{
    ChildTotals, CloneIdentity, DirectorySpec, FileIdentity, FileNodeRecord, RecordSpec, ResourceEvidence,
    ScanWarning, Timestamp, WarningCategory,
};
pub use stats::{AggregateStats, AggregateStatsAccumulator};
pub use tree::{FileTree, NodeIndex, TreeBuilder, TreeView};
