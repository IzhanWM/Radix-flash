//! Port of `VolumeCapacitySnapshot` and `VolumeCapacityAccounting`.
//!
//! A volume scan rarely accounts for every used byte (APFS snapshots,
//! purgeable data, unreadable system areas, exclusions). When the gap reaches
//! 64 MiB, a synthetic root leaf, "System & Unattributed" (or "Excluded &
//! Unattributed" when exclusions are active), carries the remainder so the
//! map adds up to the used capacity.

use crate::collation::display_order;
use crate::record::{DirectorySpec, FileNodeRecord, RecordSpec, ScanWarning, WarningCategory};
use crate::snapshot::{ScanTarget, ScanTargetKind};
use crate::stats::AggregateStats;
use crate::store::FileTreeStore;

const UNATTRIBUTED_SUFFIX: &str = "#system-unattributed";
const EXCLUDED_REMAINDER_NAME: &str = "Excluded & Unattributed";
const SYSTEM_REMAINDER_NAME: &str = "System & Unattributed";
const MINIMUM_NEW_REMAINDER: i64 = 64 * 1_024 * 1_024;

/// Capacity figures of the scanned volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VolumeCapacitySnapshot {
    pub total_capacity: i64,
    pub available_capacity: i64,
    pub available_capacity_for_important_usage: Option<i64>,
}

impl VolumeCapacitySnapshot {
    /// Space the system could free (purgeable), when reported.
    #[must_use]
    pub fn estimated_reclaimable_capacity(&self) -> Option<i64> {
        let important = self.available_capacity_for_important_usage?;
        (self.available_capacity >= 0 && important > self.available_capacity)
            .then(|| important - self.available_capacity)
    }

    /// Used bytes, never negative.
    #[must_use]
    pub fn used_capacity(&self) -> i64 {
        self.total_capacity.saturating_sub(self.available_capacity).max(0)
    }
}

/// Bytes the scan counted beyond the volume's used capacity (clones and
/// hard links outside the scan), when at least 64 MiB.
#[must_use]
pub fn overlapping_allocated_bytes(
    store: &FileTreeStore,
    capacity: Option<&VolumeCapacitySnapshot>,
) -> Option<i64> {
    let overlap = store
        .root()
        .allocated_size
        .saturating_sub(capacity?.used_capacity());
    (overlap >= MINIMUM_NEW_REMAINDER).then_some(overlap)
}

/// Swift `makeAllocationOverlapWarning(for:overlappingBytes:)`; it does not
/// affect coverage.
#[must_use]
pub fn make_allocation_overlap_warning(path: &str, overlapping_bytes: i64) -> ScanWarning {
    let mut warning = ScanWarning::new(
        path,
        format!(
            "File allocations overlap by {overlapping_bytes} bytes; APFS clones or files changed \
             during the scan may share physical storage."
        ),
        WarningCategory::FileSystem,
    );
    warning.affects_coverage = false;
    warning
}

/// Replaces the warning about overlapping allocations, which depends on both
/// the tree and the capacity. One about access to the root itself is kept
/// (Swift `updatedWarnings(_:in:target:capacity:)`).
#[must_use]
pub fn updated_warnings(
    warnings: &[ScanWarning],
    store: &FileTreeStore,
    target: &ScanTarget,
    capacity: Option<&VolumeCapacitySnapshot>,
) -> Vec<ScanWarning> {
    if target.kind != ScanTargetKind::Volume {
        return warnings.to_vec();
    }
    let mut updated: Vec<ScanWarning> = warnings
        .iter()
        .filter(|warning| warning.path != target.id || warning.affects_coverage)
        .cloned()
        .collect();
    if let Some(overlapping_bytes) = overlapping_allocated_bytes(store, capacity) {
        updated.push(make_allocation_overlap_warning(&target.path, overlapping_bytes));
    }
    updated
}

fn is_unattributed_node(node: &FileNodeRecord) -> bool {
    node.is_synthetic && node.id.ends_with(UNATTRIBUTED_SUFFIX)
}

/// Whether the root holds an "Excluded & Unattributed" remainder.
#[must_use]
pub fn has_active_exclusions(store: &FileTreeStore) -> bool {
    store
        .children(None)
        .into_iter()
        .any(|node| is_unattributed_node(node) && node.name == EXCLUDED_REMAINDER_NAME)
}

/// Whether the root holds an unattributed remainder.
#[must_use]
pub fn has_unattributed_remainder(store: &FileTreeStore) -> bool {
    store.children(None).into_iter().any(is_unattributed_node)
}

fn rebuilt_root(root: &FileNodeRecord, children: &[FileNodeRecord]) -> FileNodeRecord {
    FileNodeRecord::directory(
        DirectorySpec {
            id: root.id.clone(),
            path: root.path.clone(),
            name: root.name.clone(),
            last_modified: root.last_modified,
            file_identity: root.file_identity.clone(),
            link_count: root.link_count,
            is_package: root.is_package,
            is_accessible: root.is_self_accessible,
        },
        children,
    )
}

fn adjusted_stats(
    existing: &AggregateStats,
    root: &FileNodeRecord,
    removed: Option<&FileNodeRecord>,
    added: Option<&FileNodeRecord>,
) -> AggregateStats {
    let mut stats = AggregateStats {
        total_allocated_size: root.allocated_size,
        total_logical_size: root.logical_size,
        ..*existing
    };
    for (leaf, delta) in [(removed, -1), (added, 1)] {
        if let Some(leaf) = leaf {
            if leaf.is_accessible {
                stats.accessible_item_count += delta;
            } else {
                stats.inaccessible_item_count += delta;
            }
        }
    }
    stats
}

fn rebuilt_store(
    store: &FileTreeStore,
    root: FileNodeRecord,
    children: &[FileNodeRecord],
    removed: Option<&FileNodeRecord>,
    added: Option<&FileNodeRecord>,
) -> FileTreeStore {
    let mut nodes_by_id = store.nodes_by_id();
    let mut child_ids_by_id = store.child_ids_by_id();
    if let Some(removed) = removed {
        nodes_by_id.remove(&removed.id);
        child_ids_by_id.remove(&removed.id);
    }
    child_ids_by_id.insert(
        root.id.clone(),
        children.iter().map(|child| child.id.clone()).collect(),
    );
    nodes_by_id.insert(root.id.clone(), root);
    if let Some(added) = added {
        nodes_by_id.insert(added.id.clone(), added.clone());
    }
    FileTreeStore::from_maps(store.root_id(), nodes_by_id, &child_ids_by_id, None)
}

/// Adds, updates or removes the unattributed remainder of a volume scan so
/// the root's allocation matches the used capacity.
#[must_use]
pub fn reconciled_store(
    store: &FileTreeStore,
    target: &ScanTarget,
    capacity: Option<&VolumeCapacitySnapshot>,
    has_active_exclusions: bool,
) -> FileTreeStore {
    let Some(capacity) = capacity.filter(|_| target.kind == ScanTargetKind::Volume) else {
        return store.clone();
    };
    let root = store.root();
    let current: Vec<FileNodeRecord> = store.children(None).into_iter().cloned().collect();
    let existing = current.iter().find(|node| is_unattributed_node(node)).cloned();
    let ordinary: Vec<FileNodeRecord> = current
        .into_iter()
        .filter(|node| !is_unattributed_node(node))
        .collect();
    let ordinary_ids: Vec<&str> = ordinary.iter().map(|node| node.id.as_str()).collect();
    let scanned_root = rebuilt_root(root, &ordinary);
    let missing = capacity
        .used_capacity()
        .saturating_sub(scanned_root.allocated_size)
        .max(0);
    let includes_remainder = missing >= MINIMUM_NEW_REMAINDER || existing.is_some();

    if !includes_remainder || missing == 0 {
        let stats = adjusted_stats(store.aggregate_stats(), &scanned_root, existing.as_ref(), None);
        if let Some(existing) = &existing
            && let Some(updated) = store.replacing_root_leaf(
                Some(&existing.id),
                None,
                scanned_root.clone(),
                &ordinary_ids,
                stats,
            )
        {
            return updated;
        }
        if existing.is_none()
            && let Some(updated) = store.replacing_records_preserving_topology(
                vec![scanned_root.clone()],
                &ordinary_ids,
                &root.id,
                stats,
            )
        {
            return updated;
        }
        return rebuilt_store(store, scanned_root, &ordinary, existing.as_ref(), None);
    }

    let remainder = FileNodeRecord::new(RecordSpec {
        id: existing.as_ref().map_or_else(
            || format!("{}\0{UNATTRIBUTED_SUFFIX}", root.id),
            |node| node.id.clone(),
        ),
        path: target.path.clone(),
        name: if has_active_exclusions {
            EXCLUDED_REMAINDER_NAME
        } else {
            SYSTEM_REMAINDER_NAME
        }
        .to_owned(),
        allocated_size: missing,
        logical_size: 0,
        descendant_file_count: 0,
        is_synthetic: true,
        ..RecordSpec::default()
    });
    let mut children = ordinary;
    children.push(remainder.clone());
    children.sort_by(display_order);
    let child_ids: Vec<&str> = children.iter().map(|node| node.id.as_str()).collect();
    let reconciled_root = rebuilt_root(root, &children);
    let stats = adjusted_stats(
        store.aggregate_stats(),
        &reconciled_root,
        existing.as_ref(),
        Some(&remainder),
    );
    if existing.is_some()
        && let Some(updated) = store.replacing_records_preserving_topology(
            vec![reconciled_root.clone(), remainder.clone()],
            &child_ids,
            &root.id,
            stats,
        )
    {
        return updated;
    }
    if let Some(updated) = store.replacing_root_leaf(
        existing.as_ref().map(|node| node.id.as_str()),
        Some(remainder.clone()),
        reconciled_root.clone(),
        &child_ids,
        stats,
    ) {
        return updated;
    }
    rebuilt_store(
        store,
        reconciled_root,
        &children,
        existing.as_ref(),
        Some(&remainder),
    )
}
