//! Leaf records and their progress accounting (Swift `makeLeafNode`,
//! `makeUnavailableNode`, `prepareOrdinaryLeaves`, `applyLeafMetrics`, and
//! the inline records of `scanDirectory`).

use std::sync::Arc;

use radix_core::Cancelled;
use radix_core::exclusion::ScanExclusionMatcher;
use radix_core::math::adding_clamped;
use radix_core::progress::ScanMetrics;
use radix_core::record::{FileNodeRecord, RecordSpec, ScanWarning};
use radix_core::shared_allocation::{
    AllocationSummary, SharedAllocationClaim, SharedAllocationOwnerAccumulator,
};
use radix_core::snapshot::{ScanOptions, ScanTarget};
use radix_fs::FileSystem;

use crate::ScanError;
use crate::entry::DirectoryEntry;
use crate::metadata::NodeMetadata;
use crate::policy::verifies_directory_identity;
use crate::summary::{
    AtomicDirectorySummarizer, AtomicDirectorySummary, AtomicSummaryProgressKind, ProgressSink,
    SharedCancellationCheck, SummarizeRequest,
};

/// Swift `LeafNodeResult`.
#[derive(Debug)]
pub(crate) struct LeafNodeResult {
    pub node: FileNodeRecord,
    pub warnings: Vec<ScanWarning>,
    pub shared_allocation_accumulator: SharedAllocationOwnerAccumulator,
    pub minimum_allocated_size: Option<i64>,
    pub summary_visited_item_count: i64,
}

impl LeafNodeResult {
    /// Swift `allocationSummary`.
    pub fn allocation_summary(&self) -> Option<AllocationSummary> {
        AllocationSummary::new(
            self.shared_allocation_accumulator.clone(),
            self.minimum_allocated_size,
        )
    }
}

/// What [`make_leaf_node`] needs from the scan.
pub(crate) struct LeafContext<'a, F: FileSystem + 'static> {
    pub options: &'a ScanOptions,
    pub exclusion_matcher: &'a Arc<ScanExclusionMatcher>,
    pub summarizer: &'a AtomicDirectorySummarizer<F>,
    pub check: &'a SharedCancellationCheck,
    pub sink: &'a ProgressSink,
}

/// Swift `makeLeafNode(url:metadata:...)`: a package is summarized through
/// the pool (blocking until done) unless `summarizes_package_contents` is
/// off; anything else becomes a plain file record with its shared-allocation
/// claim.
///
/// # Errors
/// Cancellation, or the pool's shutdown error.
pub(crate) fn make_leaf_node<F: FileSystem + 'static>(
    ctx: &LeafContext<'_, F>,
    path: &str,
    metadata: &NodeMetadata,
    summarizes_package_contents: bool,
    progress_weight: f64,
    metrics: &ScanMetrics,
) -> Result<LeafNodeResult, ScanError> {
    (ctx.check)()?;
    if summarizes_package_contents
        && metadata.is_package
        && metadata.is_directory
        && !ctx.options.treat_packages_as_directories
    {
        let expected_root_identity =
            verifies_directory_identity(path, ctx.summarizer.metadata_loader().firmlinks())
                .then(|| metadata.file_identity.clone())
                .flatten();
        let summary = ctx.summarizer.summarize(SummarizeRequest {
            path: path.to_owned(),
            include_hidden_files: ctx.options.include_hidden_files,
            treat_packages_as_directories: true,
            progress_weight,
            progress_kind: AtomicSummaryProgressKind::Package,
            represented_item_count: 0,
            owner_node_id: path.to_owned(),
            expected_root_identity,
            exclusion_matcher: Arc::clone(ctx.exclusion_matcher),
            cancellation_check: Arc::clone(ctx.check),
            metrics: metrics.clone(),
            progress_sink: Arc::clone(ctx.sink),
            resume_state: None,
        })?;
        return Ok(LeafNodeResult {
            node: package_node(path, metadata, &summary),
            warnings: summary.warnings,
            shared_allocation_accumulator: summary.shared_allocation_accumulator,
            minimum_allocated_size: Some(metadata.allocated_size),
            summary_visited_item_count: summary.visited_item_count,
        });
    }

    let node = metadata.file_node(path);
    let mut shared_allocation_accumulator = SharedAllocationOwnerAccumulator::new();
    if let Some(claim) = metadata.shared_allocation_claim(&node.id, || path.to_owned()) {
        shared_allocation_accumulator.record(claim);
    }
    Ok(LeafNodeResult {
        node,
        warnings: Vec::new(),
        shared_allocation_accumulator,
        minimum_allocated_size: None,
        summary_visited_item_count: 0,
    })
}

/// The leaf record of a summarized package.
fn package_node(path: &str, metadata: &NodeMetadata, summary: &AtomicDirectorySummary) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: path.to_owned(),
        path: path.to_owned(),
        name: ScanTarget::display_name_for(path),
        is_directory: true,
        is_symbolic_link: false,
        allocated_size: metadata.allocated_size.max(summary.allocated_size),
        logical_size: metadata.logical_size.max(summary.logical_size),
        descendant_file_count: summary.descendant_file_count,
        last_modified: metadata.last_modified,
        file_identity: metadata.file_identity.clone(),
        link_count: metadata.link_count,
        is_package: true,
        is_accessible: metadata.is_readable && summary.is_accessible,
        is_self_accessible: metadata.is_readable,
        ..RecordSpec::default()
    })
}

/// The record of an auto-summarized directory.
pub(crate) fn auto_summarized_node(
    path: &str,
    metadata: &NodeMetadata,
    summary: &AtomicDirectorySummary,
) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: path.to_owned(),
        path: path.to_owned(),
        name: ScanTarget::display_name_for(path),
        is_directory: true,
        is_symbolic_link: false,
        allocated_size: metadata.allocated_size.max(summary.allocated_size),
        logical_size: metadata.logical_size.max(summary.logical_size),
        descendant_file_count: summary.descendant_file_count,
        last_modified: metadata.last_modified,
        file_identity: metadata.file_identity.clone(),
        link_count: metadata.link_count,
        is_package: false,
        is_accessible: summary.is_accessible,
        is_self_accessible: metadata.is_readable,
        is_auto_summarized: true,
        ..RecordSpec::default()
    })
}

/// The record of a directory whose listing failed.
pub(crate) fn inaccessible_directory_node(path: &str, metadata: &NodeMetadata) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: path.to_owned(),
        path: path.to_owned(),
        name: ScanTarget::display_name_for(path),
        is_directory: true,
        is_symbolic_link: metadata.is_symbolic_link,
        last_modified: metadata.last_modified,
        file_identity: metadata.file_identity.clone(),
        link_count: metadata.link_count,
        is_package: metadata.is_package,
        is_accessible: false,
        is_self_accessible: false,
        ..RecordSpec::default()
    })
}

/// Swift `makeUnavailableNode(for:isDirectory:)`.
pub(crate) fn unavailable_node(path: &str, is_directory: bool) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: path.to_owned(),
        path: path.to_owned(),
        name: ScanTarget::display_name_for(path),
        is_directory,
        is_accessible: false,
        is_self_accessible: false,
        ..RecordSpec::default()
    })
}

/// Swift `PreparedOrdinaryLeafItem` (the weight is per batch).
#[derive(Debug)]
pub(crate) struct PreparedLeaf {
    pub node: FileNodeRecord,
    pub shared_allocation_claim: Option<SharedAllocationClaim>,
}

/// Swift `prepareOrdinaryLeaves(_:cancellationCheck:)`: records and claims
/// for the files and symlinks of one batch.
///
/// # Errors
/// [`Cancelled`] when `check` cancels (every 256 entries and at the end).
pub(crate) fn prepare_ordinary_leaves(
    entries: Vec<DirectoryEntry>,
    check: &mut dyn FnMut() -> Result<(), Cancelled>,
) -> Result<Vec<PreparedLeaf>, Cancelled> {
    let mut items = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        if index.is_multiple_of(256) {
            check()?;
        }
        let Some(metadata) = entry.metadata.as_ref() else {
            continue;
        };
        if metadata.is_directory && !metadata.is_symbolic_link {
            continue;
        }
        let path = entry.path();
        let node = metadata.file_node(path);
        let shared_allocation_claim = metadata.shared_allocation_claim(&node.id, || path.to_owned());
        items.push(PreparedLeaf {
            node,
            shared_allocation_claim,
        });
    }
    check()?;
    Ok(items)
}

/// Swift `applyLeafMetrics(_:weight:summaryVisitedItemCount:summaryRepresentedItemCount:metrics:)`.
pub(crate) fn apply_leaf_metrics(
    metrics: &mut ScanMetrics,
    node: &FileNodeRecord,
    weight: f64,
    summary_visited_item_count: i64,
    summary_represented_item_count: i64,
) {
    if node.is_directory {
        if !node.is_auto_summarized {
            metrics.directories_visited += 1;
        }
        metrics.files_visited = metrics.files_visited.saturating_add(node.descendant_file_count);
    } else if !node.is_symbolic_link {
        metrics.files_visited += 1;
    }
    metrics.bytes_discovered = metrics.bytes_discovered.saturating_add(node.allocated_size);
    metrics.completed_items += 1;
    metrics.completed_traversal_weight += weight;
    if node.is_directory && (node.is_auto_summarized || node.is_package) {
        let visited_item_count = summary_visited_item_count.max(0);
        let represented_item_count = summary_represented_item_count.max(0).min(visited_item_count);
        metrics.completed_summary_additional_visited_item_count = adding_clamped(
            metrics.completed_summary_additional_visited_item_count,
            visited_item_count - represented_item_count,
        );
        if node.is_package {
            metrics.completed_package_summary_count += 1;
            metrics.completed_package_summary_visited_item_count = adding_clamped(
                metrics.completed_package_summary_visited_item_count,
                visited_item_count,
            );
        }
    }
}
