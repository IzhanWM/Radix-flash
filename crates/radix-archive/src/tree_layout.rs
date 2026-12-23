//! The binary tree section of version 6 (Swift `ScanArchiveTreeCodec.swift`).
//!
//! ```text
//! section := magic frame*
//! frame   := nodeCount:u32 (decodedByteCount:u32 storedByteCount:u32){column} payload{column}
//! ```
//!
//! Nodes are stored in preorder and only record how many children they have,
//! so the hierarchy needs no ordinals of its own. Each frame holds one run of
//! nodes split into columns of similar values. Delta state restarts at every
//! frame, so frames encode and decode independently. A column is
//! LZFSE-compressed unless that would not shrink it, in which case both byte
//! counts match. All fixed-width integers are little-endian; other integers
//! are LEB128.

use std::ops::Range;

use radix_core::record::{CloneIdentity, FileIdentity, FileNodeRecord};

use crate::codec;
use crate::error::ScanArchiveError;
use crate::section::SectionStreamError;

pub(crate) const MAGIC: &[u8; 8] = b"RDXTREE\x01";
pub(crate) const NODE_COUNT_PER_FRAME: usize = 16_384;
const MAXIMUM_NODE_COUNT_PER_FRAME: usize = 65_536;
const MAXIMUM_COLUMN_BYTE_COUNT: usize = 64 * 1_024 * 1_024;
const FRAME_HEADER_BYTE_COUNT: usize = 4 + COLUMN_COUNT * 8;
const ALLOCATION_BLOCK_BYTE_COUNT: i64 = 4_096;

/// Limits what an archive may expand to in memory, for columns and for paths.
/// Compression and repeated parent paths could otherwise turn a small file
/// into any amount. Ordinary scans need about a hundred bytes per node, and
/// the fixed part leaves room for very deep trees.
pub(crate) const fn maximum_expanded_byte_count(node_count: usize) -> usize {
    1_024 * 1_024 * 1_024 + node_count * 4_096
}

/// Holds an export to the limits of an import, so that it cannot succeed with
/// an archive that would never open again.
#[derive(Default)]
pub(crate) struct Expansion {
    node_count: usize,
    column_byte_count: usize,
    path_byte_count: usize,
}

impl Expansion {
    pub(crate) fn add_frame(&mut self, frame: &EncodedFrame) -> Result<(), ScanArchiveError> {
        self.node_count += frame.node_count;
        self.column_byte_count += frame.column_byte_count;
        self.path_byte_count += frame.path_byte_count;
        if self.column_byte_count.max(self.path_byte_count) > maximum_expanded_byte_count(self.node_count) {
            return Err(too_large());
        }
        Ok(())
    }
}

fn too_large() -> ScanArchiveError {
    ScanArchiveError::Nodes("node record is too large".to_owned())
}

/// A damaged section, as Swift reports it.
pub(crate) fn stream_error(error: SectionStreamError) -> ScanArchiveError {
    ScanArchiveError::Nodes(error.to_string())
}

pub(crate) fn corrupted() -> ScanArchiveError {
    stream_error(SectionStreamError::Corrupted)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Column {
    /// Three planes of [`flags`] bytes.
    Flags,
    ChildCounts,
    /// Sizes and descendant counts are omitted for directories with children,
    /// because an import always derives those from the children.
    LogicalSizes,
    AllocatedSizes,
    DescendantFileCounts,
    /// Unduplicated and data allocations that differ from the allocated size.
    SharedSizes,
    /// Zigzag deltas between the bit patterns of reference-date seconds.
    Dates,
    /// Zigzag deltas between inode numbers.
    Inodes,
    /// Volume changes, opaque resource identifiers, link counts, and clones.
    Identities,
    NameLengths,
    /// The path component, or the display name of a node with no component.
    Names,
    /// IDs, paths, and names that do not follow from the parent.
    ExplicitLocations,
}

pub(crate) const COLUMN_COUNT: usize = Column::ExplicitLocations as usize + 1;

/// Swift `ScanArchiveNodeFlags`.
pub(crate) mod flags {
    pub(crate) const IS_DIRECTORY: u32 = 1;
    pub(crate) const IS_SYMBOLIC_LINK: u32 = 1 << 1;
    pub(crate) const MAY_SHARE_DATA_BLOCKS: u32 = 1 << 2;
    pub(crate) const IS_PACKAGE: u32 = 1 << 3;
    pub(crate) const IS_ACCESSIBLE: u32 = 1 << 4;
    pub(crate) const IS_SELF_ACCESSIBLE: u32 = 1 << 5;
    pub(crate) const IS_SYNTHETIC: u32 = 1 << 6;
    pub(crate) const IS_AUTO_SUMMARIZED: u32 = 1 << 7;

    pub(crate) const HAS_CHILDREN: u32 = 1 << 8;
    pub(crate) const HAS_DATE: u32 = 1 << 9;
    pub(crate) const HAS_FILE_SYSTEM_IDENTITY: u32 = 1 << 10;
    pub(crate) const HAS_RESOURCE_IDENTITY: u32 = 1 << 11;
    /// The identity's volume differs from the previous one in the frame.
    pub(crate) const CHANGES_VOLUME: u32 = 1 << 12;
    pub(crate) const HAS_CLONE_IDENTITY: u32 = 1 << 13;
    /// The clone's device differs from the current volume's device.
    pub(crate) const HAS_CLONE_DEVICE: u32 = 1 << 14;
    pub(crate) const HAS_LINK_COUNT: u32 = 1 << 15;

    /// The allocated size is not the logical size rounded up to a block.
    pub(crate) const HAS_ALLOCATED_SIZE: u32 = 1 << 16;
    pub(crate) const HAS_UNDUPLICATED_SIZE: u32 = 1 << 17;
    pub(crate) const HAS_DATA_SIZE: u32 = 1 << 18;
    pub(crate) const HAS_DESCENDANT_FILE_COUNT: u32 = 1 << 19;
    pub(crate) const HAS_EXPLICIT_LOCATION: u32 = 1 << 20;
    /// The display name differs from the path component.
    pub(crate) const HAS_EXPLICIT_NAME: u32 = 1 << 21;
    /// The explicit URL names a directory although the node is none, or the
    /// other way around. Swift's URLs hold such a hint and paths here don't:
    /// it only matters for synthetic nodes, which point at the scan root.
    pub(crate) const INVERTS_URL_DIRECTORY_HINT: u32 = 1 << 22;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Volume {
    pub(crate) device: u64,
    pub(crate) token: Option<u64>,
}

/// The logical size rounded up to a block.
pub(crate) const fn block_aligned_size(size: i64) -> i64 {
    size.wrapping_add(ALLOCATION_BLOCK_BYTE_COUNT - 1) & !(ALLOCATION_BLOCK_BYTE_COUNT - 1)
}

/// Whether `component` names an item directly inside a folder.
pub(crate) fn is_safe_component(component: &[u8]) -> bool {
    !component.is_empty()
        && !component.iter().any(|&byte| byte == b'/' || byte == 0)
        && (component.len() > 2 || component.iter().any(|&byte| byte != b'.'))
}

/// A folder's ID with a slash at the end.
pub(crate) fn path_prefix(id: &str) -> String {
    if id.ends_with('/') {
        id.to_owned()
    } else {
        format!("{id}/")
    }
}

// MARK: - Writing

#[derive(Default)]
struct ColumnWriter(Vec<u8>);

impl ColumnWriter {
    #[allow(clippy::cast_possible_truncation)]
    fn unsigned(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.0.push(value as u8 | 0x80);
            value >>= 7;
        }
        self.0.push(value as u8);
    }

    fn delta(&mut self, value: u64, previous: u64) {
        let delta = value.wrapping_sub(previous).cast_signed();
        self.unsigned(((delta << 1) ^ (delta >> 63)).cast_unsigned());
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.unsigned(bytes.len() as u64);
        self.0.extend_from_slice(bytes);
    }
}

pub(crate) struct EncodedFrame {
    pub(crate) data: Vec<u8>,
    pub(crate) node_count: usize,
    /// The size of the frame's columns before compression.
    pub(crate) column_byte_count: usize,
    pub(crate) path_byte_count: usize,
}

/// Encodes one run of preordered nodes into a frame.
#[derive(Default)]
pub(crate) struct FrameEncoder {
    columns: [ColumnWriter; COLUMN_COUNT],
    flags: Vec<u32>,
    previous_date: u64,
    previous_inode: u64,
    volume: Option<Volume>,
    path_byte_count: usize,
}

impl FrameEncoder {
    const fn column(&mut self, column: Column) -> &mut ColumnWriter {
        &mut self.columns[column as usize]
    }

    /// `parent_prefix` is the parent's ID with a trailing slash, or `None`
    /// when the node cannot be located relative to its parent.
    pub(crate) fn append(
        &mut self,
        node: &FileNodeRecord,
        child_count: usize,
        is_root: bool,
        parent_prefix: Option<&str>,
    ) {
        let mut flags = [
            (node.is_directory, flags::IS_DIRECTORY),
            (node.is_symbolic_link, flags::IS_SYMBOLIC_LINK),
            (node.may_share_data_blocks, flags::MAY_SHARE_DATA_BLOCKS),
            (node.is_package, flags::IS_PACKAGE),
            (node.is_accessible, flags::IS_ACCESSIBLE),
            (node.is_self_accessible, flags::IS_SELF_ACCESSIBLE),
            (node.is_synthetic, flags::IS_SYNTHETIC),
            (node.is_auto_summarized, flags::IS_AUTO_SUMMARIZED),
        ]
        .into_iter()
        .filter(|(is_set, _)| *is_set)
        .fold(0, |flags, (_, flag)| flags | flag);

        if child_count > 0 {
            flags |= flags::HAS_CHILDREN;
            self.column(Column::ChildCounts).unsigned(child_count as u64);
        } else {
            flags |= self.append_sizes(node);
        }
        if let Some(date) = node.last_modified {
            flags |= flags::HAS_DATE;
            let (bits, previous) = (date.bit_pattern(), self.previous_date);
            self.column(Column::Dates).delta(bits, previous);
            self.previous_date = bits;
        }
        flags |= self.append_identities(node);
        flags |= self.append_location(node, is_root, parent_prefix);
        self.path_byte_count += node.id.len();
        self.flags.push(flags);
    }

    fn append_sizes(&mut self, node: &FileNodeRecord) -> u32 {
        let mut flags = 0;
        self.column(Column::LogicalSizes)
            .unsigned(node.logical_size.cast_unsigned());
        for (is_set, flag, column, value) in [
            (
                node.allocated_size != block_aligned_size(node.logical_size),
                flags::HAS_ALLOCATED_SIZE,
                Column::AllocatedSizes,
                node.allocated_size,
            ),
            (
                node.unduplicated_allocated_size != node.allocated_size,
                flags::HAS_UNDUPLICATED_SIZE,
                Column::SharedSizes,
                node.unduplicated_allocated_size,
            ),
            (
                node.data_allocated_size != node.unduplicated_allocated_size,
                flags::HAS_DATA_SIZE,
                Column::SharedSizes,
                node.data_allocated_size,
            ),
            (
                node.descendant_file_count != i64::from(!node.is_directory),
                flags::HAS_DESCENDANT_FILE_COUNT,
                Column::DescendantFileCounts,
                node.descendant_file_count,
            ),
        ] {
            if is_set {
                flags |= flag;
                self.column(column).unsigned(value.cast_unsigned());
            }
        }
        flags
    }

    fn append_identities(&mut self, node: &FileNodeRecord) -> u32 {
        let mut flags = 0;
        match &node.file_identity {
            Some(identity @ FileIdentity::FileSystem { device, inode, .. }) => {
                flags |= flags::HAS_FILE_SYSTEM_IDENTITY;
                let volume = Volume {
                    device: *device,
                    token: identity.darwin_identity().map(|identity| identity.volume_token),
                };
                if self.volume != Some(volume) {
                    flags |= flags::CHANGES_VOLUME;
                    let identities = self.column(Column::Identities);
                    identities.unsigned(volume.device);
                    identities.0.push(u8::from(volume.token.is_some()));
                    if let Some(token) = volume.token {
                        identities.unsigned(token);
                    }
                    self.volume = Some(volume);
                }
                let previous = self.previous_inode;
                self.column(Column::Inodes).delta(*inode, previous);
                self.previous_inode = *inode;
            }
            Some(FileIdentity::ResourceIdentifier { data, .. }) => {
                flags |= flags::HAS_RESOURCE_IDENTITY;
                self.column(Column::Identities).bytes(data);
            }
            None => {}
        }
        if node.link_count != 1 {
            flags |= flags::HAS_LINK_COUNT;
            self.column(Column::Identities).unsigned(node.link_count);
        }
        if let Some(CloneIdentity { device, clone_id }) = node.clone_identity {
            flags |= flags::HAS_CLONE_IDENTITY;
            if self.volume.map(|volume| volume.device) != Some(device) {
                flags |= flags::HAS_CLONE_DEVICE;
                self.column(Column::Identities).unsigned(device);
            }
            let previous = self.previous_inode;
            self.column(Column::Identities).delta(clone_id, previous);
        }
        flags
    }

    fn append_location(&mut self, node: &FileNodeRecord, is_root: bool, parent_prefix: Option<&str>) -> u32 {
        if is_root {
            // The manifest holds the root's path.
            self.append_name(&node.name);
            return 0;
        }
        let component = parent_prefix
            .filter(|_| !node.is_synthetic && node.path == node.id)
            .and_then(|prefix| node.id.strip_prefix(prefix))
            .filter(|component| is_safe_component(component.as_bytes()));
        if let Some(component) = component {
            self.append_name(component);
            if node.name == component {
                return 0;
            }
            self.column(Column::ExplicitLocations).bytes(node.name.as_bytes());
            return flags::HAS_EXPLICIT_NAME;
        }
        self.append_name(&node.name);
        let locations = self.column(Column::ExplicitLocations);
        locations.bytes(node.id.as_bytes());
        locations.bytes(node.path.as_bytes());
        if node.is_synthetic && !node.is_directory {
            flags::HAS_EXPLICIT_LOCATION | flags::INVERTS_URL_DIRECTORY_HINT
        } else {
            flags::HAS_EXPLICIT_LOCATION
        }
    }

    fn append_name(&mut self, name: &str) {
        self.column(Column::NameLengths).unsigned(name.len() as u64);
        self.column(Column::Names).0.extend_from_slice(name.as_bytes());
    }

    pub(crate) fn finish(mut self) -> Result<EncodedFrame, ScanArchiveError> {
        let node_flags = std::mem::take(&mut self.flags);
        for plane in 0..3 {
            self.column(Column::Flags)
                .0
                .extend(node_flags.iter().map(|flags| flags.to_le_bytes()[plane]));
        }
        let column_byte_count = self.columns.iter().map(|column| column.0.len()).sum();
        let mut header = Vec::with_capacity(FRAME_HEADER_BYTE_COUNT);
        let mut payload = Vec::new();
        push_u32(&mut header, node_flags.len())?;
        for ColumnWriter(bytes) in &self.columns {
            if bytes.len() > MAXIMUM_COLUMN_BYTE_COUNT {
                return Err(too_large());
            }
            // A result must be smaller than its input, or equal sizes would read as stored.
            let encoded = codec::encode_smaller(bytes);
            let stored = encoded.as_deref().unwrap_or(bytes);
            push_u32(&mut header, bytes.len())?;
            push_u32(&mut header, stored.len())?;
            payload.extend_from_slice(stored);
        }
        header.append(&mut payload);
        Ok(EncodedFrame {
            data: header,
            node_count: node_flags.len(),
            column_byte_count,
            path_byte_count: self.path_byte_count,
        })
    }
}

fn push_u32(bytes: &mut Vec<u8>, value: usize) -> Result<(), ScanArchiveError> {
    let value = u32::try_from(value).map_err(|_| too_large())?;
    bytes.extend_from_slice(&value.to_le_bytes());
    Ok(())
}

// MARK: - Reading

/// Reads column values with bounds checks.
pub(crate) struct ColumnReader<'a>(&'a [u8]);

impl<'a> ColumnReader<'a> {
    pub(crate) const fn is_at_end(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn byte(&mut self) -> Result<u8, ScanArchiveError> {
        let (&byte, rest) = self.0.split_first().ok_or_else(corrupted)?;
        self.0 = rest;
        Ok(byte)
    }

    pub(crate) fn unsigned(&mut self) -> Result<u64, ScanArchiveError> {
        let mut result = 0;
        let mut shift = 0;
        loop {
            let byte = self.byte()?;
            // The tenth byte can only contribute the top bit.
            if shift >= 63 && byte > 1 {
                return Err(corrupted());
            }
            result |= u64::from(byte & 0x7F) << shift;
            if byte < 0x80 {
                return Ok(result);
            }
            shift += 7;
        }
    }

    pub(crate) fn integer<T: TryFrom<u64>>(&mut self) -> Result<T, ScanArchiveError> {
        T::try_from(self.unsigned()?).map_err(|_| corrupted())
    }

    pub(crate) fn delta(&mut self, previous: u64) -> Result<u64, ScanArchiveError> {
        let encoded = self.unsigned()?;
        Ok(previous.wrapping_add((encoded >> 1) ^ (encoded & 1).wrapping_neg()))
    }

    /// Bytes after their count.
    pub(crate) fn bytes(&mut self) -> Result<&'a [u8], ScanArchiveError> {
        let count = self.integer()?;
        let (bytes, rest) = self.0.split_at_checked(count).ok_or_else(corrupted)?;
        self.0 = rest;
        Ok(bytes)
    }

    pub(crate) fn string(&mut self) -> Result<String, ScanArchiveError> {
        std::str::from_utf8(self.bytes()?)
            .map(str::to_owned)
            .map_err(|_| corrupted())
    }
}

/// One frame's columns and sizes as found in the section, before decompression.
#[derive(Debug)]
pub(crate) struct StoredFrame {
    pub(crate) node_count: usize,
    /// Byte ranges in the section, by column.
    stored_ranges: Vec<Range<usize>>,
    decoded_byte_counts: Vec<usize>,
}

impl StoredFrame {
    /// Splits a section into frames, reading only the headers through `read`,
    /// so that a file is known to be plausible before any of it is loaded.
    /// `read` must return as many bytes as asked for.
    pub(crate) fn split(
        section_byte_count: usize,
        expected_node_count: usize,
        mut read: impl FnMut(Range<usize>) -> Result<Vec<u8>, ScanArchiveError>,
    ) -> Result<Vec<Self>, ScanArchiveError> {
        let mut bytes = |offset: usize, count: usize| {
            if section_byte_count - offset < count {
                return Err(stream_error(SectionStreamError::Truncated));
            }
            read(offset..offset + count)
        };
        if bytes(0, MAGIC.len())? != MAGIC {
            return Err(corrupted());
        }
        let mut frames = Vec::new();
        let mut total_node_count = 0;
        let mut total_decoded_byte_count = 0;
        let mut offset = MAGIC.len();
        while total_node_count < expected_node_count {
            let header = bytes(offset, FRAME_HEADER_BYTE_COUNT)?;
            let integers: Vec<usize> = header
                .as_chunks::<4>()
                .0
                .iter()
                .map(|bytes| u32::from_le_bytes(*bytes) as usize)
                .collect();
            let node_count = integers[0];
            if !(1..=MAXIMUM_NODE_COUNT_PER_FRAME).contains(&node_count) {
                return Err(corrupted());
            }
            total_node_count += node_count;

            let mut payload_offset = offset + FRAME_HEADER_BYTE_COUNT;
            let mut frame = Self {
                node_count,
                stored_ranges: Vec::with_capacity(COLUMN_COUNT),
                decoded_byte_counts: Vec::with_capacity(COLUMN_COUNT),
            };
            for &[decoded, stored] in integers[1..].as_chunks::<2>().0 {
                if decoded > MAXIMUM_COLUMN_BYTE_COUNT || stored > decoded {
                    return Err(corrupted());
                }
                if stored > section_byte_count - payload_offset {
                    return Err(stream_error(SectionStreamError::Truncated));
                }
                frame.stored_ranges.push(payload_offset..payload_offset + stored);
                frame.decoded_byte_counts.push(decoded);
                payload_offset += stored;
            }
            // Every node has flags and a name length, which bounds a claimed node
            // count by real data before anything is allocated for it.
            if frame.decoded_byte_counts[Column::Flags as usize] != node_count * 3
                || frame.decoded_byte_counts[Column::NameLengths as usize] < node_count
            {
                return Err(corrupted());
            }
            total_decoded_byte_count += frame.decoded_byte_counts.iter().sum::<usize>();
            if total_decoded_byte_count > maximum_expanded_byte_count(total_node_count) {
                return Err(corrupted());
            }
            frames.push(frame);
            offset = payload_offset;
        }
        if offset != section_byte_count {
            return Err(stream_error(SectionStreamError::TrailingData));
        }
        if total_node_count != expected_node_count {
            return Err(ScanArchiveError::Nodes(format!(
                "node count in manifest: {expected_node_count}, actual count: {total_node_count}"
            )));
        }
        Ok(frames)
    }

    pub(crate) fn decode(&self, section: &[u8]) -> Result<DecodedColumns, ScanArchiveError> {
        let mut bytes = vec![0; self.decoded_byte_counts.iter().sum()];
        let mut ranges = Vec::with_capacity(COLUMN_COUNT);
        let mut start = 0;
        for (stored, &count) in self.stored_ranges.iter().zip(&self.decoded_byte_counts) {
            let range = start..start + count;
            start = range.end;
            let (source, destination) = (&section[stored.clone()], &mut bytes[range.clone()]);
            ranges.push(range);
            if source.len() == destination.len() {
                destination.copy_from_slice(source);
            } else if !codec::decode_exactly(source, destination) {
                return Err(corrupted());
            }
        }
        Ok(DecodedColumns { bytes, ranges })
    }
}

/// One frame's decompressed columns.
pub(crate) struct DecodedColumns {
    bytes: Vec<u8>,
    ranges: Vec<Range<usize>>,
}

impl DecodedColumns {
    pub(crate) fn bytes(&self, column: Column) -> &[u8] {
        &self.bytes[self.ranges[column as usize].clone()]
    }

    pub(crate) fn reader(&self, column: Column) -> ColumnReader<'_> {
        ColumnReader(self.bytes(column))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_survive_their_encoding() {
        let mut writer = ColumnWriter::default();
        let values = [0, 1, 127, 128, 300, u64::from(u32::MAX), u64::MAX];
        for value in values {
            writer.unsigned(value);
            writer.delta(value, 200);
            writer.delta(200, value);
        }
        let mut reader = ColumnReader(&writer.0);
        for value in values {
            assert_eq!(reader.unsigned().unwrap(), value);
            assert_eq!(reader.delta(200).unwrap(), value);
            assert_eq!(reader.delta(value).unwrap(), 200);
        }
        assert!(reader.is_at_end());
        let mut too_long = [0xFF; 10];
        assert!(ColumnReader(&too_long).unsigned().is_err());
        too_long[9] = 1;
        assert_eq!(ColumnReader(&too_long).unsigned().unwrap(), u64::MAX);
    }

    #[test]
    fn exports_stop_at_the_limits_of_an_import() {
        let frame = |bytes, is_path: bool| EncodedFrame {
            data: Vec::new(),
            node_count: 10,
            column_byte_count: if is_path { 0 } else { bytes },
            path_byte_count: if is_path { bytes } else { 0 },
        };
        let limit = maximum_expanded_byte_count(20);
        for is_path in [true, false] {
            let mut expansion = Expansion::default();
            expansion.add_frame(&frame(limit / 2, is_path)).unwrap();
            expansion.add_frame(&frame(limit - limit / 2, is_path)).unwrap();
            assert!(expansion.add_frame(&frame(4_096 * 10 + 1, is_path)).is_err());
        }
    }

    #[test]
    fn components_name_one_item() {
        for (component, is_safe) in [("a", true), ("...", true), (" ", true), ("", false), (".", false)] {
            assert_eq!(is_safe_component(component.as_bytes()), is_safe, "{component}");
        }
        for component in ["..", "a/b", "a\0"] {
            assert!(!is_safe_component(component.as_bytes()));
        }
    }
}
