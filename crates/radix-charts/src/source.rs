//! Read-only tree access for layouts (Swift `DiskMapTreeReading`,
//! `DiskMapTreeStore` and `DiskMapFreeSpaceVisualization`).
//!
//! A volume map can show the rest of the volume next to the scan. Instead of
//! rebuilding the tree, [`DiskMapTreeStore`] overlays a visual root that has
//! the volume's contents and that space as its children.

use radix_core::cancel::Cancelled;
use radix_core::record::DirectorySpec;
use radix_core::store::FileTreeStore;
use radix_core::{FileNodeRecord, RecordSpec};

const VISUAL_ROOT_SUFFIX: &str = "\0radix-volume-capacity";
const FREE_SPACE_SUFFIX: &str = "\0radix-free-space";
const UNLISTED_SPACE_SUFFIX: &str = "\0radix-unlisted-space";

/// What layouts read from a tree.
pub trait DiskMapTreeReading {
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
}

impl DiskMapTreeReading for FileTreeStore {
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
}

/// Space of a volume that the map draws beside its contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Space {
    pub bytes: i64,
    pub name: String,
}

#[derive(Clone, Debug)]
struct VolumeCapacityOverlay {
    visual_root_id: String,
    /// The space in use that no item of the scan accounts for, if any, and
    /// the free space.
    nodes: Vec<FileNodeRecord>,
}

/// A visualization facade over a scan tree, optionally with the rest of the volume.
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

    /// The tree next to the volume's `free` space and the space in use that
    /// no item accounts for.
    #[must_use]
    pub fn with_volume_space(base: FileTreeStore, free: Space, unlisted: Option<Space>) -> Self {
        let root = base.root();
        let node = |space: Space, suffix: &str| {
            FileNodeRecord::new(RecordSpec {
                id: format!("{}{suffix}", root.id),
                path: root.path.clone(),
                name: space.name,
                allocated_size: space.bytes,
                logical_size: space.bytes,
                descendant_file_count: 0,
                is_synthetic: true,
                ..RecordSpec::default()
            })
        };
        let nodes = unlisted
            .map(|space| node(space, UNLISTED_SPACE_SUFFIX))
            .into_iter()
            .chain([node(free, FREE_SPACE_SUFFIX)])
            .collect();
        let visual_root_id = format!("{}{VISUAL_ROOT_SUFFIX}", root.id);
        Self {
            base,
            overlay: Some(VolumeCapacityOverlay {
                visual_root_id,
                nodes,
            }),
        }
    }

    /// The root's ID, which with volume space is that of the visual root.
    #[must_use]
    pub fn root_id(&self) -> &str {
        self.overlay
            .as_ref()
            .map_or_else(|| self.base.root_id(), |overlay| &overlay.visual_root_id)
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
            [base_root].into_iter().chain(&overlay.nodes),
        )
    }
}

impl DiskMapTreeReading for DiskMapTreeStore {
    fn node(&self, id: &str) -> Option<FileNodeRecord> {
        if let Some(overlay) = &self.overlay {
            if id == overlay.visual_root_id {
                return Some(self.visual_root(overlay));
            }
            if let Some(node) = overlay.nodes.iter().find(|node| node.id == id) {
                return Some(node.clone());
            }
        }
        self.base.node_by_id(id).cloned()
    }

    fn parent_id(&self, id: &str) -> Option<String> {
        if let Some(overlay) = &self.overlay {
            if id == overlay.visual_root_id {
                return None;
            }
            if id == self.base.root_id() || overlay.nodes.iter().any(|node| node.id == id) {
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
            // The volume's contents and its free space share one ring. A ring
            // holding only the volume would repeat what the workspace already
            // says.
            Some(overlay) if id == overlay.visual_root_id => {
                let mut children = DiskMapTreeReading::children(&self.base, self.base.root_id(), check)?;
                children.extend_from_slice(&overlay.nodes);
                Ok(children)
            }
            _ => DiskMapTreeReading::children(&self.base, id, check),
        }
    }
}

/// Whether the ID is that of space beside a volume's contents, which has no
/// item that can be opened or selected.
#[must_use]
pub fn is_capacity_node_id(id: &str) -> bool {
    id.ends_with(FREE_SPACE_SUFFIX) || id.ends_with(UNLISTED_SPACE_SUFFIX)
}

/// Whether this is a volume's free space.
#[must_use]
pub fn is_free_space(node: &FileNodeRecord) -> bool {
    node.is_synthetic && node.id.ends_with(FREE_SPACE_SUFFIX)
}

/// Whether this is space beside a volume's contents, which never counts as an item.
#[must_use]
pub fn is_capacity(node: &FileNodeRecord) -> bool {
    node.is_synthetic && is_capacity_node_id(&node.id)
}
