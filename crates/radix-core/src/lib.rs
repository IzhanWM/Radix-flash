//! Platform-independent data model and logic for Radix Flash.
//!
//! This crate must stay free of macOS-only dependencies so that it builds and
//! tests on Linux (cloud sessions and the Linux CI job).
//!
//! Milestone M0 contains the node record types, a minimal tree, aggregate
//! statistics and the scan-result fingerprints used as the parity oracle
//! against the Swift app. The full `FileTreeStore` port lands in M1.

pub mod browser;
pub mod cancel;
pub mod cloud;
pub mod collation;
pub mod comparison;
pub mod discard;
pub mod exclusion;
pub mod fingerprint;
pub mod firmlinks;
pub mod format;
pub mod labels;
pub mod math;
pub mod navigation;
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
pub mod trash;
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
