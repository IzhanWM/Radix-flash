//! Nodes in binary form: the flags and values that `radix_tree_node` hands
//! out, and trees that the app makes up (`RustTree(root:childrenByID:)`).
//!
//! Everything is little-endian and packed without padding. A tree is:
//!
//! 1. [`MAGIC`] and the root node.
//! 2. A `u64` count of folders. For each, its ID, a `u64` count of children
//!    and those nodes, in any order.
//!
//! A node is its `u32` flags, a `u64` for each of [`WIDE_COLUMNS`], and four
//! texts: ID, name, path and identity bytes. The path is empty unless
//! [`HAS_PATH`] is set, that is, when it is not the ID. A text is a `u64`
//! length and that many bytes.

use std::collections::HashMap;

use radix_core::RecordSpec;
use radix_core::record::{CloneIdentity, FileIdentity, FileNodeRecord, ResourceEvidence, Timestamp};
use radix_core::store::FileTreeStore;

/// `"RDXTREE2"`.
pub const MAGIC: u64 = u64::from_le_bytes(*b"RDXTREE2");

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
/// The identity is the resource identifier in the identity bytes.
pub const HAS_RESOURCE_IDENTITY: u32 = 1 << 11;
pub const HAS_BIRTH_TIME: u32 = 1 << 12;
pub const HAS_VOLUME_TOKEN: u32 = 1 << 13;
/// The evidence for a device and inode is in the identity bytes.
pub const HAS_EVIDENCE_IDENTIFIER: u32 = 1 << 14;
/// A resource identity's scan device is the identity device.
pub const HAS_SCAN_DEVICE: u32 = 1 << 15;
pub const HAS_PATH: u32 = 1 << 16;

/// The names of the 8-byte values, in order.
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

/// The tree in a block, or `None` if the block does not add up. As when the
/// app reads a folder, repeated IDs keep their first node, children are put
/// in display order and folders get the totals of their children.
#[must_use]
pub fn decode(block: &[u8]) -> Option<FileTreeStore> {
    let mut reader = Reader(block);
    if reader.u64()? != MAGIC {
        return None;
    }
    let root = reader.node()?;
    let folder_count = reader.u64()?;
    let mut children_by_id = HashMap::new();
    for _ in 0..folder_count {
        let id = reader.string()?;
        let child_count = reader.u64()?;
        let children = (0..child_count)
            .map(|_| reader.node())
            .collect::<Option<Vec<_>>>()?;
        children_by_id.insert(id, children);
    }
    reader
        .0
        .is_empty()
        .then(|| FileTreeStore::from_children(root, &children_by_id))
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        let (bytes, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }

    fn text(&mut self) -> Option<&'a [u8]> {
        let length = usize::try_from(self.u64()?).ok()?;
        self.bytes(length)
    }

    fn string(&mut self) -> Option<String> {
        String::from_utf8(self.text()?.to_vec()).ok()
    }

    fn node(&mut self) -> Option<FileNodeRecord> {
        let flags = self.u32()?;
        let has = |flag: u32| flags & flag != 0;
        let mut wide = [0; WIDE_COLUMNS.len()];
        for value in &mut wide {
            *value = self.u64()?;
        }
        let (id, name, path) = (self.string()?, self.string()?, self.string()?);
        let identity_bytes = self.text()?;
        let birth_time = has(HAS_BIRTH_TIME).then(|| Timestamp::from_bit_pattern(wide[12]));
        let file_identity = if has(HAS_RESOURCE_IDENTITY) {
            Some(FileIdentity::ResourceIdentifier {
                data: identity_bytes.to_vec(),
                scan_device: has(HAS_SCAN_DEVICE).then_some(wide[9]),
                birth_time,
            })
        } else if has(HAS_FILE_SYSTEM_IDENTITY) {
            let resource_evidence = if has(HAS_VOLUME_TOKEN) {
                Some(ResourceEvidence::VolumeToken(wide[11]))
            } else {
                has(HAS_EVIDENCE_IDENTIFIER).then(|| ResourceEvidence::Identifier(identity_bytes.to_vec()))
            };
            Some(FileIdentity::FileSystem {
                device: wide[9],
                inode: wide[10],
                resource_evidence,
                birth_time,
            })
        } else {
            None
        };
        Some(FileNodeRecord::new(RecordSpec {
            path: if has(HAS_PATH) { path } else { id.clone() },
            id,
            name,
            is_directory: has(IS_DIRECTORY),
            is_symbolic_link: has(IS_SYMBOLIC_LINK),
            allocated_size: wide[0].cast_signed(),
            unduplicated_allocated_size: Some(wide[1].cast_signed()),
            data_allocated_size: Some(wide[2].cast_signed()),
            logical_size: wide[3].cast_signed(),
            descendant_file_count: wide[4].cast_signed(),
            last_modified: has(HAS_LAST_MODIFIED).then(|| Timestamp::from_bit_pattern(wide[5])),
            file_identity,
            link_count: wide[6],
            clone_identity: has(HAS_CLONE_IDENTITY).then_some(CloneIdentity {
                device: wide[7],
                clone_id: wide[8],
            }),
            may_share_data_blocks: has(MAY_SHARE_DATA_BLOCKS),
            is_package: has(IS_PACKAGE),
            is_accessible: has(IS_ACCESSIBLE),
            is_self_accessible: has(IS_SELF_ACCESSIBLE),
            is_synthetic: has(IS_SYNTHETIC),
            is_auto_summarized: has(IS_AUTO_SUMMARIZED),
        }))
    }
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

    pub(crate) fn bytes(&mut self, bytes: &[u8]) {
        self.u64(bytes.len() as u64);
        self.0.extend_from_slice(bytes);
    }
}
