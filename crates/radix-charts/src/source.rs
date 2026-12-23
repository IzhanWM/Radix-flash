//! Read-only tree access for layouts (Swift `DiskMapTreeReading`,
//! `DiskMapTreeStore` and `DiskMapFreeSpaceVisualization`).
//!
//! A volume map can show free space next to the scanned root. Instead of
//! rebuilding the tree, [`DiskMapTreeStore`] overlays a visual root with two
//! children: the scan root and a synthetic "Free Space" node.

use radix_core::cancel::Cancelled;
use radix_core::collation::display_order;
use radix_core::record::DirectorySpec;
use radix_core::snapshot::{ScanSnapshot, ScanTargetKind};
use radix_core::store::FileTreeStore;
use radix_core::{FileNodeRecord, RecordSpec};

const VISUAL_ROOT_SUFFIX: &str = "\0radix-volume-capacity";
const FREE_SPACE_SUFFIX: &str = "\0radix-free-space";
const DISABLED_LAYOUT_COMPONENT: &str = "free-space:0";

/// What layouts read from a tree.
pub trait DiskMapTreeReading {
    fn root_id(&self) -> &str;
    fn node(&self, id: &str) -> Option<FileNodeRecord>;
    fn parent_id(&self, id: &str) -> Option<String>;
    /// Children in display order.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    fn children(
        &self,
        id: &str,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<Vec<FileNodeRecord>, Cancelled>;
    /// Records from the root to `id` (just the root when unknown).
    fn path_to(&self, id: &str) -> Vec<FileNodeRecord>;
}

impl DiskMapTreeReading for FileTreeStore {
    fn root_id(&self) -> &str {
        Self::root_id(self)
    }

    fn node(&self, id: &str) -> Option<FileNodeRecord> {
        self.node_by_id(id).cloned()
    }

    fn parent_id(&self, id: &str) -> Option<String> {
        Self::parent_id(self, id).map(str::to_owned)
    }

    fn children(
        &self,
        id: &str,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<Vec<FileNodeRecord>, Cancelled> {
        Ok(self
            .children_checked(Some(id), check)?
            .into_iter()
            .cloned()
            .collect())
    }

    fn path_to(&self, id: &str) -> Vec<FileNodeRecord> {
        Self::path_to(self, Some(id)).into_iter().cloned().collect()
    }
}

#[derive(Clone, Debug)]
struct VolumeCapacityOverlay {
    visual_root_id: String,
    free_space_node: FileNodeRecord,
    estimated_reclaimable_capacity: Option<i64>,
}

/// A visualization facade over a scan tree, optionally with free space.
#[derive(Clone, Debug)]
pub struct DiskMapTreeStore {
    base: FileTreeStore,
    overlay: Option<VolumeCapacityOverlay>,
}

impl DiskMapTreeStore {
    /// The tree as it is.
    #[must_use]
    pub const fn new(base: FileTreeStore) -> Self {
        Self { base, overlay: None }
    }

    /// The tree next to `free_space` bytes shown as a node called `name`.
    #[must_use]
    pub fn with_free_space(
        base: FileTreeStore,
        free_space: i64,
        name: String,
        estimated_reclaimable_capacity: Option<i64>,
    ) -> Self {
        let root = base.root();
        let free_space_node = FileNodeRecord::new(RecordSpec {
            id: format!("{}{FREE_SPACE_SUFFIX}", root.id),
            path: root.path.clone(),
            name,
            allocated_size: free_space,
            logical_size: free_space,
            descendant_file_count: 0,
            is_synthetic: true,
            ..RecordSpec::default()
        });
        let visual_root_id = format!("{}{VISUAL_ROOT_SUFFIX}", root.id);
        Self {
            base,
            overlay: Some(VolumeCapacityOverlay {
                visual_root_id,
                free_space_node,
                estimated_reclaimable_capacity,
            }),
        }
    }

    /// The underlying scan tree.
    #[must_use]
    pub const fn base(&self) -> &FileTreeStore {
        &self.base
    }

    /// The scan tree's content ID.
    #[must_use]
    pub const fn content_id(&self) -> u64 {
        self.base.content_id()
    }

    /// Bytes macOS estimated it could reclaim, for the free-space node's
    /// detail line ("Free space at scan time", "About … reclaimable").
    #[must_use]
    pub fn free_space_reclaimable_estimate(&self, node_id: &str) -> Option<Option<i64>> {
        let overlay = self.overlay.as_ref()?;
        (node_id == overlay.free_space_node.id).then_some(overlay.estimated_reclaimable_capacity)
    }

    /// The (visual) root record.
    #[must_use]
    pub fn root(&self) -> FileNodeRecord {
        match &self.overlay {
            None => self.base.root().clone(),
            Some(overlay) => self.visual_root(overlay),
        }
    }

    fn visual_root(&self, overlay: &VolumeCapacityOverlay) -> FileNodeRecord {
        let base_root = self.base.root();
        FileNodeRecord::directory(
            DirectorySpec {
                id: overlay.visual_root_id.clone(),
                path: base_root.path.clone(),
                name: base_root.name.clone(),
                last_modified: base_root.last_modified,
                file_identity: None,
                link_count: 1,
                is_package: base_root.is_package,
                is_accessible: base_root.is_self_accessible,
            },
            [base_root, &overlay.free_space_node],
        )
    }
}

impl DiskMapTreeReading for DiskMapTreeStore {
    fn root_id(&self) -> &str {
        self.overlay
            .as_ref()
            .map_or_else(|| self.base.root_id(), |overlay| &overlay.visual_root_id)
    }

    fn node(&self, id: &str) -> Option<FileNodeRecord> {
        if let Some(overlay) = &self.overlay {
            if id == overlay.visual_root_id {
                return Some(self.visual_root(overlay));
            }
            if id == overlay.free_space_node.id {
                return Some(overlay.free_space_node.clone());
            }
        }
        self.base.node_by_id(id).cloned()
    }

    fn parent_id(&self, id: &str) -> Option<String> {
        if let Some(overlay) = &self.overlay {
            if id == overlay.visual_root_id {
                return None;
            }
            if id == self.base.root_id() || id == overlay.free_space_node.id {
                return Some(overlay.visual_root_id.clone());
            }
        }
        self.base.parent_id(id).map(str::to_owned)
    }

    fn children(
        &self,
        id: &str,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<Vec<FileNodeRecord>, Cancelled> {
        match &self.overlay {
            Some(overlay) if id == overlay.visual_root_id => {
                check()?;
                let mut children = vec![self.base.root().clone(), overlay.free_space_node.clone()];
                children.sort_by(display_order);
                Ok(children)
            }
            _ => DiskMapTreeReading::children(&self.base, id, check),
        }
    }

    fn path_to(&self, id: &str) -> Vec<FileNodeRecord> {
        let Some(overlay) = &self.overlay else {
            return DiskMapTreeReading::path_to(&self.base, id);
        };
        if id == overlay.visual_root_id {
            return vec![self.visual_root(overlay)];
        }
        if id == overlay.free_space_node.id {
            return vec![self.visual_root(overlay), overlay.free_space_node.clone()];
        }
        if self.base.node_by_id(id).is_none() {
            return vec![self.visual_root(overlay)];
        }
        let mut path = vec![self.visual_root(overlay)];
        path.extend(DiskMapTreeReading::path_to(&self.base, id));
        path
    }
}

/// The tree and root a disk map draws, and the layout-ID part that changes
/// with the free-space overlay.
#[derive(Clone, Debug)]
pub struct DiskMapVisualizationInput {
    pub root_node: FileNodeRecord,
    pub tree_store: DiskMapTreeStore,
    pub tree_content_id: u64,
    pub layout_id_component: String,
}

/// Whether `node_id` is a free-space node.
#[must_use]
pub fn is_free_space_node_id(node_id: Option<&str>) -> bool {
    node_id.is_some_and(|id| id.ends_with(FREE_SPACE_SUFFIX))
}

/// The disk-map input for `focus_node`: with free space when requested, the
/// snapshot is a volume, the root is focused, there is free space, and the
/// scan did not over-count the used space.
#[must_use]
pub fn visualization_input(
    snapshot: &ScanSnapshot,
    focus_node: &FileNodeRecord,
    show_free_space: bool,
) -> DiskMapVisualizationInput {
    let free_space = snapshot
        .volume_capacity
        .map(|capacity| capacity.available_capacity);
    let enabled = show_free_space
        && snapshot.target.kind == ScanTargetKind::Volume
        && focus_node.id == snapshot.root().id
        && free_space.is_some_and(|bytes| bytes > 0)
        && snapshot.overlapping_allocated_bytes().is_none();
    let (true, Some(free_space)) = (enabled, free_space) else {
        return DiskMapVisualizationInput {
            root_node: focus_node.clone(),
            tree_store: DiskMapTreeStore::new(snapshot.tree_store.clone()),
            tree_content_id: snapshot.tree_store.content_id(),
            layout_id_component: DISABLED_LAYOUT_COMPONENT.to_owned(),
        };
    };
    let tree_store = DiskMapTreeStore::with_free_space(
        snapshot.tree_store.clone(),
        free_space,
        "Free Space".to_owned(),
        snapshot
            .volume_capacity
            .and_then(|capacity| capacity.estimated_reclaimable_capacity()),
    );
    DiskMapVisualizationInput {
        root_node: tree_store.root(),
        tree_content_id: snapshot.tree_store.content_id(),
        layout_id_component: format!("free-space:{free_space}"),
        tree_store,
    }
}
