//! Writes and reads the version 6 tree section (Swift
//! `ScanArchiveTreeIO.swift`). Frames are handled on all processors.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::thread;

use radix_core::NodeIndex;
use radix_core::parallel::map_chunks;
use radix_core::path::is_safe_subpath;
use radix_core::record::{
    CloneIdentity, FileIdentity, FileNodeRecord, RecordSpec, ResourceEvidence, Timestamp,
};
use radix_core::store::{ChildSpan, FileTreeStore, NodeIdIndex};
use sha2::{Digest, Sha256};

use crate::error::ScanArchiveError;
use crate::models::swift_eq;
use crate::section::{SectionStreamError, checksum_of, checksum_text, io_description};
use crate::service::{
    Operation, ScanArchiveImportProfilePhase as Phase, ScanArchiveProgress, ScanArchiveProgressPhase,
};
use crate::tree_layout::{
    Column, DecodedColumns, EncodedFrame, Expansion, FrameEncoder, MAGIC, NODE_COUNT_PER_FRAME, StoredFrame,
    Volume, block_aligned_size, corrupted, flags, is_safe_component, maximum_expanded_byte_count,
    path_prefix, stream_error,
};

const READ_CHUNK_BYTE_COUNT: usize = 8 * 1_024 * 1_024;

/// How many frames to handle between progress reports. While writing, it also
/// limits how many are in memory.
fn batch_size() -> usize {
    thread::available_parallelism().map_or(1, std::num::NonZero::get) * 4
}

/// Writes the section and returns the checksum of its bytes.
pub(crate) fn write_tree(
    store: &FileTreeStore,
    path: &Path,
    op: &mut Operation<'_>,
) -> Result<String, ScanArchiveError> {
    let mut file = File::create(path)
        .map_err(|_| ScanArchiveError::Nodes("could not create nodes section".to_owned()))?;
    let order = preorder(store, op)?;
    let frames: Vec<&[NodeIndex]> = order.chunks(NODE_COUNT_PER_FRAME).collect();
    let mut hasher = Sha256::new();
    let mut expansion = Expansion::default();
    let mut write = |bytes: &[u8]| {
        hasher.update(bytes);
        file.write_all(bytes)
            .map_err(|error| ScanArchiveError::io(&error))
    };
    let report = |op: &mut Operation<'_>, completed| {
        op.report(ScanArchiveProgress::counted(
            ScanArchiveProgressPhase::WritingNodes,
            completed,
            order.len(),
            "Writing node records",
        ));
    };

    report(op, 0);
    write(MAGIC)?;
    let mut completed = 0;
    for batch in frames.chunks(batch_size()) {
        for frame in map_chunks(batch.len(), op.checker(), |offset| {
            encoded_frame(store, batch[offset])
        })? {
            let frame = frame?;
            expansion.add_frame(&frame)?;
            write(&frame.data)?;
            completed += frame.node_count;
        }
        report(op, completed);
    }
    op.check()?;
    Ok(checksum_text(hasher))
}

/// The format relies on this exact order, so it is derived from the child
/// lists instead of trusting the store's cached traversal.
fn preorder(store: &FileTreeStore, op: &mut Operation<'_>) -> Result<Vec<NodeIndex>, ScanArchiveError> {
    let root = store
        .node_index(store.root_id())
        .ok_or_else(|| ScanArchiveError::Topology("root node is missing from node order".to_owned()))?;
    let mut order = Vec::with_capacity(store.node_count());
    let mut stack = vec![root];
    while let Some(index) = stack.pop() {
        if order.len().is_multiple_of(4_096) {
            op.check()?;
        }
        order.push(index);
        stack.extend(store.child_indices(index).iter().rev());
    }
    if order.len() != store.node_count() {
        return Err(unreachable_nodes(store.node_count().saturating_sub(order.len())));
    }
    Ok(order)
}

fn unreachable_nodes(count: usize) -> ScanArchiveError {
    ScanArchiveError::Topology(format!("{count} node(s) are not reachable from root"))
}

fn encoded_frame(store: &FileTreeStore, indices: &[NodeIndex]) -> Result<EncodedFrame, ScanArchiveError> {
    let mut encoder = FrameEncoder::default();
    let mut prefix_parent = None;
    let mut prefix = None;
    for &index in indices {
        let node = store
            .node(index)
            .ok_or_else(|| ScanArchiveError::Nodes("node index disappeared while exporting".to_owned()))?;
        let parent = store.parent_index(index);
        if parent.is_some() && parent != prefix_parent {
            // Synthetic IDs are not paths, so nothing can be located below them.
            prefix = parent
                .and_then(|parent| store.node(parent))
                .filter(|parent| !parent.is_synthetic)
                .map(|parent| path_prefix(&parent.id));
            prefix_parent = parent;
        }
        encoder.append(
            node,
            store.child_indices(index).len(),
            parent.is_none(),
            prefix.as_deref(),
        );
    }
    encoder.finish()
}

/// Reads and validates the section.
pub(crate) fn read_tree(
    path: &Path,
    root_id: &str,
    expected_node_count: usize,
    expected_checksum: &str,
    op: &mut Operation<'_>,
) -> Result<FileTreeStore, ScanArchiveError> {
    let section = load_section(path, expected_node_count, op)?;
    if !root_id.starts_with('/') || root_id.len() > 1 && root_id.ends_with('/') {
        return Err(ScanArchiveError::Topology(
            "root path does not match target path".to_owned(),
        ));
    }

    let started_at = op.profile_start();
    let tree = Tree::decode(&section, root_id, expected_node_count, expected_checksum, op)?;
    drop(section);
    op.finish_profile(Phase::NodeDecodeWork, started_at);

    op.report(ScanArchiveProgress::new(
        ScanArchiveProgressPhase::ValidatingTopology,
        "Validating topology",
    ));
    let started_at = op.profile_start();
    let topology = tree.topology(op)?;
    op.finish_profile(Phase::PrepareTopology, started_at);

    let started_at = op.profile_start();
    let nodes = tree.records(&topology, op)?;
    drop(tree);
    op.finish_profile(Phase::NodeMaterializationWork, started_at);

    let started_at = op.profile_start();
    let mut index_by_id = NodeIdIndex::with_capacity_and_hasher(nodes.len(), Default::default());
    let mut order = Vec::with_capacity(nodes.len());
    for (raw_index, node) in (0..).zip(&nodes) {
        if raw_index % 4_096 == 0 {
            op.check()?;
        }
        let index = NodeIndex::from_raw(raw_index);
        if index_by_id.insert(node.id.clone(), index).is_some() {
            return Err(ScanArchiveError::Nodes(format!("duplicate node ID {}", node.id)));
        }
        order.push(index);
    }
    // Also derives every parent folder's totals from its children.
    let store = FileTreeStore::from_imported(
        NodeIndex::from_raw(0),
        nodes,
        index_by_id,
        topology.parents,
        topology.spans,
        topology.children,
        order,
    );
    op.finish_profile(Phase::FinalizeTreeStore, started_at);
    Ok(store)
}

/// Loads the section once its headers account for the whole file. Both steps
/// use one handle and the length found first, whatever happens to the file.
fn load_section(
    path: &Path,
    expected_node_count: usize,
    op: &mut Operation<'_>,
) -> Result<Vec<u8>, ScanArchiveError> {
    let failure = |error: std::io::Error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            stream_error(SectionStreamError::Truncated)
        } else {
            ScanArchiveError::Nodes(io_description(&error, path))
        }
    };
    let mut file = File::open(path).map_err(failure)?;
    let byte_count = file.seek(SeekFrom::End(0)).map_err(failure)?;
    let byte_count = usize::try_from(byte_count).map_err(|_| corrupted())?;
    StoredFrame::split(byte_count, expected_node_count, |range| {
        op.check()?;
        let mut bytes = vec![0; range.len()];
        file.seek(SeekFrom::Start(range.start as u64))
            .and_then(|_| file.read_exact(&mut bytes))
            .map_err(failure)?;
        Ok(bytes)
    })?;

    file.seek(SeekFrom::Start(0)).map_err(failure)?;
    let mut section = vec![0; byte_count];
    for chunk in section.chunks_mut(READ_CHUNK_BYTE_COUNT) {
        op.check()?;
        file.read_exact(chunk).map_err(failure)?;
    }
    Ok(section)
}

struct Topology {
    parents: Vec<u32>,
    spans: Vec<ChildSpan>,
    children: Vec<NodeIndex>,
}

enum ExplicitLocation {
    IdAndPath(String, String),
    /// Only the display name is explicit.
    Name(String),
}

/// One frame with the values that other frames or the hierarchy need.
struct Frame {
    first_node: usize,
    columns: DecodedColumns,
    flags: Vec<u32>,
    child_counts: Vec<u32>,
    logical_sizes: Vec<i64>,
    allocated_sizes: Vec<i64>,
    descendant_file_counts: Vec<i64>,
    /// Where each name ends in the name column.
    name_ends: Vec<usize>,
    /// By position in the frame.
    explicit_locations: HashMap<usize, ExplicitLocation>,
}

impl Frame {
    fn new(columns: DecodedColumns, first_node: usize, node_count: usize) -> Result<Self, ScanArchiveError> {
        let flag_planes = columns.bytes(Column::Flags);
        let names = std::str::from_utf8(columns.bytes(Column::Names)).map_err(|_| corrupted())?;
        let mut child_count_column = columns.reader(Column::ChildCounts);
        let mut logical_size_column = columns.reader(Column::LogicalSizes);
        let mut allocated_size_column = columns.reader(Column::AllocatedSizes);
        let mut file_count_column = columns.reader(Column::DescendantFileCounts);
        let mut name_lengths = columns.reader(Column::NameLengths);
        let mut locations = columns.reader(Column::ExplicitLocations);

        let mut flags = Vec::with_capacity(node_count);
        let mut child_counts = Vec::with_capacity(node_count);
        let mut logical_sizes = Vec::with_capacity(node_count);
        let mut allocated_sizes = Vec::with_capacity(node_count);
        let mut descendant_file_counts = Vec::with_capacity(node_count);
        let mut name_ends = Vec::with_capacity(node_count);
        let mut explicit_locations = HashMap::new();
        let mut name_end = 0_usize;
        for position in 0..node_count {
            let node_flags = u32::from_le_bytes([
                flag_planes[position],
                flag_planes[position + node_count],
                flag_planes[position + node_count * 2],
                0,
            ]);
            let has = |flag| node_flags & flag != 0;
            flags.push(node_flags);
            if has(flags::HAS_CHILDREN) {
                // The rest of these values follow from the children.
                let child_count: u32 = child_count_column.integer()?;
                if child_count == 0 {
                    return Err(corrupted());
                }
                child_counts.push(child_count);
                logical_sizes.push(0);
                allocated_sizes.push(0);
                descendant_file_counts.push(0);
            } else {
                child_counts.push(0);
                let logical_size: i64 = logical_size_column.integer()?;
                let allocated_size = if has(flags::HAS_ALLOCATED_SIZE) {
                    allocated_size_column.integer()?
                } else {
                    block_aligned_size(logical_size)
                };
                if allocated_size < 0 {
                    return Err(corrupted());
                }
                logical_sizes.push(logical_size);
                allocated_sizes.push(allocated_size);
                descendant_file_counts.push(if has(flags::HAS_DESCENDANT_FILE_COUNT) {
                    file_count_column.integer()?
                } else {
                    i64::from(!has(flags::IS_DIRECTORY))
                });
            }

            let name_length: usize = name_lengths.integer()?;
            // A name may not start inside a character of the previous one.
            name_end = name_end
                .checked_add(name_length)
                .filter(|&end| names.is_char_boundary(end))
                .ok_or_else(corrupted)?;
            name_ends.push(name_end);

            if has(flags::HAS_EXPLICIT_LOCATION) {
                let location = ExplicitLocation::IdAndPath(locations.string()?, locations.string()?);
                explicit_locations.insert(position, location);
            } else if has(flags::HAS_EXPLICIT_NAME) {
                explicit_locations.insert(position, ExplicitLocation::Name(locations.string()?));
            }
        }
        let is_complete = [
            &child_count_column,
            &logical_size_column,
            &allocated_size_column,
            &file_count_column,
            &name_lengths,
            &locations,
        ]
        .into_iter()
        .all(|column| column.is_at_end());
        if !is_complete || name_end != names.len() {
            return Err(corrupted());
        }
        Ok(Self {
            first_node,
            columns,
            flags,
            child_counts,
            logical_sizes,
            allocated_sizes,
            descendant_file_counts,
            name_ends,
            explicit_locations,
        })
    }

    fn nodes(&self) -> Range<usize> {
        self.first_node..self.first_node + self.flags.len()
    }

    /// The name column is valid UTF-8, and names were checked to split it
    /// between characters.
    fn name(&self, position: usize) -> &str {
        let start = position
            .checked_sub(1)
            .map_or(0, |previous| self.name_ends[previous]);
        let bytes = &self.columns.bytes(Column::Names)[start..self.name_ends[position]];
        std::str::from_utf8(bytes).unwrap_or_default()
    }
}

/// The decoded section.
struct Tree<'a> {
    root_id: &'a str,
    node_count: usize,
    frames: Vec<Frame>,
}

/// Paths below one folder start with this.
struct OpenParent {
    node: usize,
    prefix: String,
}

impl<'a> Tree<'a> {
    fn decode(
        section: &[u8],
        root_id: &'a str,
        node_count: usize,
        expected_checksum: &str,
        op: &mut Operation<'_>,
    ) -> Result<Self, ScanArchiveError> {
        let stored = StoredFrame::split(section.len(), node_count, |range| Ok(section[range].to_vec()))?;
        let first_nodes: Vec<usize> = stored
            .iter()
            .scan(0, |next, frame| {
                let first = *next;
                *next += frame.node_count;
                Some(first)
            })
            .collect();
        // The checksum goes first so that damage is reported as such, whatever
        // decoding the damaged frames happens to find.
        let frames = map_chunks(stored.len() + 1, op.checker(), |chunk| {
            let Some(index) = chunk.checked_sub(1) else {
                if checksum_of(section) != expected_checksum {
                    return Err(ScanArchiveError::Integrity("nodes checksum mismatch".to_owned()));
                }
                return Ok(None);
            };
            let columns = stored[index].decode(section)?;
            Frame::new(columns, first_nodes[index], stored[index].node_count).map(Some)
        })?;
        let mut decoded = Vec::with_capacity(stored.len());
        for frame in frames {
            decoded.extend(frame?);
        }
        Ok(Self {
            root_id,
            node_count,
            frames: decoded,
        })
    }

    /// Rebuilds parent links and child lists from the child counts.
    fn topology(&self, op: &mut Operation<'_>) -> Result<Topology, ScanArchiveError> {
        struct Open {
            node: u32,
            next_slot: u32,
            end_slot: u32,
        }
        // The manifest's node count was checked to fit.
        let edge_count = u32::try_from(self.node_count - 1).map_err(|_| corrupted())?;
        let mut parents = Vec::with_capacity(self.node_count);
        let mut spans = Vec::with_capacity(self.node_count);
        let mut children = vec![NodeIndex::from_raw(0); self.node_count - 1];
        let mut open: Vec<Open> = Vec::new();
        let mut assigned_slot_count = 0;
        let nodes = self
            .frames
            .iter()
            .flat_map(|frame| frame.flags.iter().zip(&frame.child_counts));
        for (node, (&node_flags, &child_count)) in (0..=edge_count).zip(nodes) {
            if node % 4_096 == 0 {
                op.check()?;
            }
            if node == 0 {
                parents.push(u32::MAX);
            } else {
                while open
                    .last()
                    .is_some_and(|parent| parent.next_slot == parent.end_slot)
                {
                    open.pop();
                }
                let parent = open
                    .last_mut()
                    .ok_or_else(|| unreachable_nodes(self.node_count - node as usize))?;
                parents.push(parent.node);
                children[parent.next_slot as usize] = NodeIndex::from_raw(node);
                parent.next_slot += 1;
            }
            if child_count == 0 {
                spans.push(ChildSpan::default());
                continue;
            }
            if node_flags & flags::IS_DIRECTORY == 0 {
                return Err(ScanArchiveError::Topology(format!(
                    "non-directory node ordinal {node} has children"
                )));
            }
            if child_count > edge_count - assigned_slot_count {
                return Err(ScanArchiveError::Topology(
                    "topology contains too many child references".to_owned(),
                ));
            }
            spans.push(ChildSpan {
                start: assigned_slot_count,
                count: child_count,
            });
            open.push(Open {
                node,
                next_slot: assigned_slot_count,
                end_slot: assigned_slot_count + child_count,
            });
            assigned_slot_count += child_count;
        }
        Ok(Topology {
            parents,
            spans,
            children,
        })
    }

    fn records(
        &self,
        topology: &Topology,
        op: &mut Operation<'_>,
    ) -> Result<Vec<FileNodeRecord>, ScanArchiveError> {
        let budget = i64::try_from(maximum_expanded_byte_count(self.node_count)).unwrap_or(i64::MAX);
        let path_budget = AtomicI64::new(budget);
        let mut nodes = Vec::with_capacity(self.node_count);
        for batch in self.frames.chunks(batch_size()) {
            for records in map_chunks(batch.len(), op.checker(), |offset| {
                self.frame_records(&batch[offset], topology, &path_budget)
            })? {
                nodes.append(&mut records?);
            }
            op.report(ScanArchiveProgress::counted(
                ScanArchiveProgressPhase::ReadingNodes,
                nodes.len(),
                self.node_count,
                "Reading node records",
            ));
        }
        Ok(nodes)
    }

    fn frame_records(
        &self,
        frame: &Frame,
        topology: &Topology,
        path_budget: &AtomicI64,
    ) -> Result<Vec<FileNodeRecord>, ScanArchiveError> {
        let mut shared_sizes = frame.columns.reader(Column::SharedSizes);
        let mut dates = frame.columns.reader(Column::Dates);
        let mut inodes = frame.columns.reader(Column::Inodes);
        let mut identities = frame.columns.reader(Column::Identities);
        let mut previous_date = 0;
        let mut previous_inode = 0;
        let mut volume: Option<Volume> = None;
        let mut open_parents: Vec<OpenParent> = Vec::new();
        let mut records: Vec<FileNodeRecord> = Vec::with_capacity(frame.flags.len());

        for (position, &node_flags) in frame.flags.iter().enumerate() {
            let has = |flag| node_flags & flag != 0;
            let allocated_size = frame.allocated_sizes[position];
            let unduplicated_size = if has(flags::HAS_UNDUPLICATED_SIZE) {
                shared_sizes.integer()?
            } else {
                allocated_size
            };
            let data_size = if has(flags::HAS_DATA_SIZE) {
                shared_sizes.integer()?
            } else {
                unduplicated_size
            };
            if data_size > unduplicated_size {
                return Err(corrupted());
            }

            let mut last_modified = None;
            if has(flags::HAS_DATE) {
                previous_date = dates.delta(previous_date)?;
                last_modified = Some(Timestamp::from_reference_seconds(f64::from_bits(previous_date)));
            }

            let mut file_identity = None;
            if has(flags::HAS_FILE_SYSTEM_IDENTITY) {
                if has(flags::CHANGES_VOLUME) {
                    let device = identities.unsigned()?;
                    let has_token = identities.byte()? != 0;
                    volume = Some(Volume {
                        device,
                        token: has_token.then(|| identities.unsigned()).transpose()?,
                    });
                }
                let volume = volume.ok_or_else(corrupted)?;
                previous_inode = inodes.delta(previous_inode)?;
                file_identity = Some(FileIdentity::FileSystem {
                    device: volume.device,
                    inode: previous_inode,
                    resource_evidence: volume.token.map(ResourceEvidence::VolumeToken),
                    birth_time: None,
                });
            } else if has(flags::HAS_RESOURCE_IDENTITY) {
                file_identity = Some(FileIdentity::resource_identifier(identities.bytes()?.to_vec()));
            }
            let link_count = if has(flags::HAS_LINK_COUNT) {
                identities.unsigned()?.max(1)
            } else {
                1
            };
            let mut clone_identity = None;
            if has(flags::HAS_CLONE_IDENTITY) {
                let device = if has(flags::HAS_CLONE_DEVICE) {
                    identities.unsigned()?
                } else {
                    volume.ok_or_else(corrupted)?.device
                };
                clone_identity = Some(CloneIdentity {
                    device,
                    clone_id: identities.delta(previous_inode)?,
                });
            }

            let (id, path, name) = self.location(frame, position, topology, &records, &mut open_parents)?;
            let id_byte_count = i64::try_from(id.len()).unwrap_or(i64::MAX);
            if path_budget.fetch_sub(id_byte_count, Ordering::Relaxed) < id_byte_count {
                return Err(invalid_relative_path(frame.first_node + position));
            }
            records.push(FileNodeRecord::new(RecordSpec {
                path: path.unwrap_or_else(|| id.clone()),
                id,
                name,
                is_directory: has(flags::IS_DIRECTORY),
                is_symbolic_link: has(flags::IS_SYMBOLIC_LINK),
                allocated_size,
                unduplicated_allocated_size: Some(unduplicated_size),
                data_allocated_size: Some(data_size),
                logical_size: frame.logical_sizes[position],
                descendant_file_count: frame.descendant_file_counts[position],
                last_modified,
                file_identity,
                link_count,
                clone_identity,
                may_share_data_blocks: has(flags::MAY_SHARE_DATA_BLOCKS),
                is_package: has(flags::IS_PACKAGE),
                is_accessible: has(flags::IS_ACCESSIBLE),
                is_self_accessible: has(flags::IS_SELF_ACCESSIBLE),
                is_synthetic: has(flags::IS_SYNTHETIC),
                is_auto_summarized: has(flags::IS_AUTO_SUMMARIZED),
            }));
        }
        let is_complete = [&shared_sizes, &dates, &inodes, &identities]
            .into_iter()
            .all(|column| column.is_at_end());
        if !is_complete {
            return Err(corrupted());
        }
        Ok(records)
    }

    /// The node's ID, its path if that differs, and its name.
    fn location(
        &self,
        frame: &Frame,
        position: usize,
        topology: &Topology,
        records: &[FileNodeRecord],
        open_parents: &mut Vec<OpenParent>,
    ) -> Result<(String, Option<String>, String), ScanArchiveError> {
        let node = frame.first_node + position;
        let name = frame.name(position);
        if node == 0 {
            return Ok((self.root_id.to_owned(), None, name.to_owned()));
        }
        let explicit = frame.explicit_locations.get(&position);
        if let Some(ExplicitLocation::IdAndPath(id, path)) = explicit {
            if id.is_empty() || path.is_empty() {
                return Err(ScanArchiveError::Nodes("node has empty ID".to_owned()));
            }
            if frame.flags[position] & flags::IS_SYNTHETIC == 0 {
                if !swift_eq(id, path) {
                    return Err(ScanArchiveError::Nodes(format!(
                        "node {id} path does not match ID"
                    )));
                }
                if !is_safe_subpath(id, self.root_id) {
                    return Err(ScanArchiveError::Topology(format!(
                        "node {id} path is outside target"
                    )));
                }
            }
            return Ok((id.clone(), Some(path.clone()), name.to_owned()));
        }

        // The parent is a path inside the target, so a safe component below it is too.
        let parent = topology.parents[node] as usize;
        let parent_frame = self.frame_containing(parent);
        if parent_frame.flags[parent - parent_frame.first_node] & flags::IS_SYNTHETIC != 0
            || !is_safe_component(name.as_bytes())
        {
            return Err(invalid_relative_path(node));
        }
        while open_parents.last().is_some_and(|open| open.node > parent) {
            open_parents.pop();
        }
        if open_parents.last().is_none_or(|open| open.node != parent) {
            let prefix = match parent.checked_sub(frame.first_node) {
                Some(position) => path_prefix(&records[position].id),
                None => self.earlier_prefix(parent, topology),
            };
            open_parents.push(OpenParent { node: parent, prefix });
        }
        let prefix = open_parents.last().map_or("", |open| &open.prefix);
        let id = [prefix, name].concat();
        let name = match explicit {
            Some(ExplicitLocation::Name(name)) => name,
            _ => name,
        };
        Ok((id, None, name.to_owned()))
    }

    /// Records in other frames may not exist yet, so this walks the names.
    fn earlier_prefix(&self, node: usize, topology: &Topology) -> String {
        let mut components = Vec::new();
        let mut cursor = node;
        let mut prefix = loop {
            if cursor == 0 {
                break path_prefix(self.root_id);
            }
            let frame = self.frame_containing(cursor);
            let position = cursor - frame.first_node;
            if let Some(ExplicitLocation::IdAndPath(id, _)) = frame.explicit_locations.get(&position) {
                break path_prefix(id);
            }
            components.push(frame.name(position));
            cursor = topology.parents[cursor] as usize;
        };
        for component in components.into_iter().rev() {
            prefix.push_str(component);
            prefix.push('/');
        }
        prefix
    }

    fn frame_containing(&self, node: usize) -> &Frame {
        let index = self.frames.partition_point(|frame| frame.nodes().end <= node);
        &self.frames[index]
    }
}

fn invalid_relative_path(node: usize) -> ScanArchiveError {
    ScanArchiveError::Nodes(format!("node ordinal {node} has an invalid relative path"))
}
