//! The binary tree block: a whole tree copied to Swift, for the features
//! that still run there (see `RustTree.swiftCopy`).
//!
//! Everything is little-endian and packed without padding, in this order:
//!
//! 1. Header, `u64` each: [`MAGIC`], node count *n*, then the six aggregate
//!    stats (allocated size, logical size, files, directories, accessible
//!    and inaccessible items).
//! 2. Numeric columns of *n* 8-byte values, in the order of [`WIDE_COLUMNS`].
//! 3. Numeric columns of *n* `u32` values: flags, parent (`u32::MAX` for the
//!    root), child start, child count.
//! 4. *n* − 1 `u32` child indices, which the spans index into.
//! 5. Four text columns (ID, name, path, identity bytes): *n* `u64` end
//!    offsets, then that many UTF-8 (or, for the last, raw) bytes. The path
//!    is empty unless [`HAS_PATH`] is set, that is, when it is not the ID.
//! 6. Allocation summaries: a `u64` count, then each summary's owner ID,
//!    minimum allocated size, member count and members.
//!
//! Nodes are in display preorder, so the root is node 0 and the order column
//! Swift's store wants is simply 0, 1, 2, …

use radix_core::comparison::SettledNode;
use radix_core::record::{FileIdentity, FileNodeRecord, ResourceEvidence};
use radix_core::shared_allocation::SharedAllocationClaim;
use radix_core::store::FileTreeStore;

/// `"RDXTREE1"`.
pub const MAGIC: u64 = u64::from_le_bytes(*b"RDXTREE1");

pub const IS_DIRECTORY: u32 = 1;
pub const IS_SYMBOLIC_LINK: u32 = 1 << 1;
pub const IS_PACKAGE: u32 = 1 << 2;
pub const IS_ACCESSIBLE: u32 = 1 << 3;
pub const IS_SELF_ACCESSIBLE: u32 = 1 << 4;
pub const IS_SYNTHETIC: u32 = 1 << 5;
pub const IS_AUTO_SUMMARIZED: u32 = 1 << 6;
pub const MAY_SHARE_DATA_BLOCKS: u32 = 1 << 7;
pub const HAS_LAST_MODIFIED: u32 = 1 << 8;
pub const HAS_CLONE_IDENTITY: u32 = 1 << 9;
/// The identity is a device and inode.
pub const HAS_FILE_SYSTEM_IDENTITY: u32 = 1 << 10;
/// The identity is the resource identifier in the bytes column.
pub const HAS_RESOURCE_IDENTITY: u32 = 1 << 11;
pub const HAS_BIRTH_TIME: u32 = 1 << 12;
pub const HAS_VOLUME_TOKEN: u32 = 1 << 13;
/// The evidence for a device and inode is in the bytes column.
pub const HAS_EVIDENCE_IDENTIFIER: u32 = 1 << 14;
/// A resource identity's scan device is in the device column.
pub const HAS_SCAN_DEVICE: u32 = 1 << 15;
pub const HAS_PATH: u32 = 1 << 16;

/// The names of the 8-byte columns, in order.
pub const WIDE_COLUMNS: [&str; 13] = [
    "allocated size",
    "unduplicated allocated size",
    "data allocated size",
    "logical size",
    "descendant file count",
    "last modified (bits)",
    "link count",
    "clone device",
    "clone ID",
    "identity device",
    "identity inode",
    "volume token",
    "birth time (bits)",
];

/// An identity taken apart into flags, columns and bytes.
#[derive(Default)]
pub(crate) struct IdentityParts<'a> {
    pub(crate) flags: u32,
    pub(crate) device: u64,
    pub(crate) inode: u64,
    pub(crate) volume_token: u64,
    pub(crate) birth_time: u64,
    pub(crate) bytes: &'a [u8],
}

impl<'a> IdentityParts<'a> {
    pub(crate) fn new(identity: Option<&'a FileIdentity>) -> Self {
        let Some(identity) = identity else {
            return Self::default();
        };
        let mut parts = Self::default();
        if let Some(birth_time) = identity.birth_time() {
            parts.flags |= HAS_BIRTH_TIME;
            parts.birth_time = birth_time.bit_pattern();
        }
        match identity {
            FileIdentity::ResourceIdentifier {
                data, scan_device, ..
            } => {
                parts.flags |= HAS_RESOURCE_IDENTITY;
                parts.bytes = data;
                if let Some(device) = scan_device {
                    parts.flags |= HAS_SCAN_DEVICE;
                    parts.device = *device;
                }
            }
            FileIdentity::FileSystem {
                device,
                inode,
                resource_evidence,
                ..
            } => {
                parts.flags |= HAS_FILE_SYSTEM_IDENTITY;
                parts.device = *device;
                parts.inode = *inode;
                match resource_evidence {
                    Some(ResourceEvidence::VolumeToken(token)) => {
                        parts.flags |= HAS_VOLUME_TOKEN;
                        parts.volume_token = *token;
                    }
                    Some(ResourceEvidence::Identifier(identifier)) => {
                        parts.flags |= HAS_EVIDENCE_IDENTIFIER;
                        parts.bytes = identifier;
                    }
                    None => {}
                }
            }
        }
        parts
    }
}

pub(crate) fn node_flags(node: &FileNodeRecord) -> u32 {
    [
        (node.is_directory, IS_DIRECTORY),
        (node.is_symbolic_link, IS_SYMBOLIC_LINK),
        (node.is_package, IS_PACKAGE),
        (node.is_accessible, IS_ACCESSIBLE),
        (node.is_self_accessible, IS_SELF_ACCESSIBLE),
        (node.is_synthetic, IS_SYNTHETIC),
        (node.is_auto_summarized, IS_AUTO_SUMMARIZED),
        (node.may_share_data_blocks, MAY_SHARE_DATA_BLOCKS),
        (node.last_modified.is_some(), HAS_LAST_MODIFIED),
        (node.clone_identity.is_some(), HAS_CLONE_IDENTITY),
        (node.path != node.id, HAS_PATH),
    ]
    .into_iter()
    .filter(|(is_set, _)| *is_set)
    .fold(0, |flags, (_, flag)| flags | flag)
}

/// Encodes a finished scan's tree.
#[must_use]
pub fn encode(store: &FileTreeStore) -> Vec<u8> {
    let order = store.indexed_node_indices();
    let count = order.len();
    // Where each stored node ends up in the block.
    let mut position = vec![u32::MAX; store.backing_node_capacity()];
    for (offset, index) in (0u32..).zip(order) {
        position[index.as_usize()] = offset;
    }
    let nodes: Vec<&FileNodeRecord> = order
        .iter()
        .map(|&index| store.node(index).unwrap_or_else(|| store.root()))
        .collect();
    let identities: Vec<IdentityParts<'_>> = nodes
        .iter()
        .map(|node| IdentityParts::new(node.file_identity.as_ref()))
        .collect();

    let mut block = Block::default();
    let stats = store.aggregate_stats();
    block.u64(MAGIC);
    block.u64(count as u64);
    for value in [
        stats.total_allocated_size,
        stats.total_logical_size,
        stats.file_count,
        stats.directory_count,
        stats.accessible_item_count,
        stats.inaccessible_item_count,
    ] {
        block.i64(value);
    }

    block.signed(&nodes, |node| node.allocated_size);
    block.signed(&nodes, |node| node.unduplicated_allocated_size);
    block.signed(&nodes, |node| node.data_allocated_size);
    block.signed(&nodes, |node| node.logical_size);
    block.signed(&nodes, |node| node.descendant_file_count);
    block.unsigned(&nodes, |node| {
        node.last_modified.map_or(0, |date| date.bit_pattern())
    });
    block.unsigned(&nodes, |node| node.link_count);
    block.unsigned(&nodes, |node| node.clone_identity.map_or(0, |clone| clone.device));
    block.unsigned(&nodes, |node| {
        node.clone_identity.map_or(0, |clone| clone.clone_id)
    });
    block.unsigned(&identities, |identity| identity.device);
    block.unsigned(&identities, |identity| identity.inode);
    block.unsigned(&identities, |identity| identity.volume_token);
    block.unsigned(&identities, |identity| identity.birth_time);

    for (node, identity) in nodes.iter().zip(&identities) {
        block.u32(node_flags(node) | identity.flags);
    }
    for &index in order {
        block.u32(
            store
                .parent_index(index)
                .map_or(u32::MAX, |parent| position[parent.as_usize()]),
        );
    }
    let child_counts: Vec<u32> = order
        .iter()
        .map(|&index| u32::try_from(store.child_indices(index).len()).unwrap_or(u32::MAX))
        .collect();
    let mut start = 0u32;
    for &child_count in &child_counts {
        block.u32(start);
        start = start.saturating_add(child_count);
    }
    for &child_count in &child_counts {
        block.u32(child_count);
    }
    for &index in order {
        for child in store.child_indices(index) {
            block.u32(position[child.as_usize()]);
        }
    }

    block.text(&nodes, |node| node.id.as_bytes());
    block.text(&nodes, |node| node.name.as_bytes());
    block.text(&nodes, |node| {
        if node.path == node.id {
            &[]
        } else {
            node.path.as_bytes()
        }
    });
    block.text(&identities, |identity| identity.bytes);

    block.summaries(store);
    block.0
}

/// Encodes only the allocation summaries, as in the tree block.
#[must_use]
pub fn encode_summaries(store: &FileTreeStore) -> Vec<u8> {
    let mut block = Block::default();
    block.summaries(store);
    block.0
}

/// Packed little-endian output.
#[derive(Default)]
pub(crate) struct Block(pub(crate) Vec<u8>);

impl Block {
    pub(crate) fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn u64(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn i64(&mut self, value: i64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn settled_node(&mut self, node: &SettledNode) {
        self.u32(node.index.raw());
        self.i64(node.allocated_size);
    }

    pub(crate) fn bytes(&mut self, bytes: &[u8]) {
        self.u64(bytes.len() as u64);
        self.0.extend_from_slice(bytes);
    }

    fn signed<T>(&mut self, rows: &[T], value: impl Fn(&T) -> i64) {
        self.0.reserve(rows.len() * 8);
        for row in rows {
            self.i64(value(row));
        }
    }

    fn unsigned<T>(&mut self, rows: &[T], value: impl Fn(&T) -> u64) {
        self.0.reserve(rows.len() * 8);
        for row in rows {
            self.u64(value(row));
        }
    }

    fn text<T>(&mut self, rows: &[T], value: impl Fn(&T) -> &[u8]) {
        let mut end = 0;
        for row in rows {
            end += value(row).len();
            self.u64(end as u64);
        }
        self.0.reserve(end);
        for row in rows {
            self.0.extend_from_slice(value(row));
        }
    }

    fn summaries(&mut self, store: &FileTreeStore) {
        let summaries = store.summarized_allocations();
        self.u64(summaries.len() as u64);
        for (owner_id, summary) in summaries {
            self.bytes(owner_id.as_bytes());
            self.i64(summary.minimum_allocated_size());
            let members = summary.claims().summarized_members();
            self.u64(members.len() as u64);
            for member in members {
                self.claim(member);
            }
        }
    }

    /// Flags, device, inode, volume token, birth time, clone device, clone
    /// ID, allocated size, clone allocated size and link count, then the
    /// identity bytes, owner ID and path.
    fn claim(&mut self, claim: &SharedAllocationClaim) {
        let identity = IdentityParts::new(claim.hard_link_identity.as_ref());
        let clone_flag = if claim.clone_identity.is_some() {
            HAS_CLONE_IDENTITY
        } else {
            0
        };
        self.u32(identity.flags | clone_flag);
        self.u64(identity.device);
        self.u64(identity.inode);
        self.u64(identity.volume_token);
        self.u64(identity.birth_time);
        self.u64(claim.clone_identity.map_or(0, |clone| clone.device));
        self.u64(claim.clone_identity.map_or(0, |clone| clone.clone_id));
        self.i64(claim.allocated_size);
        self.i64(claim.clone_allocated_size);
        self.u64(claim.link_count);
        self.bytes(identity.bytes);
        self.bytes(claim.owner_node_id.as_bytes());
        self.bytes(claim.path.as_bytes());
    }
}
