//! Node and topology sections (port of `ScanArchiveNodeIO.swift`).
//!
//! Node lines are decoded on up to eight worker threads, in batches split at
//! line boundaries, and consumed in file order on the calling thread, which
//! also runs every cancellation check and progress report.

use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
use std::sync::{Mutex, mpsc};

use radix_core::FileNodeRecord;
use radix_core::store::{ChildSpan, FileTreeStore, NodeIdIndex};
use radix_core::tree::NodeIndex;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use crate::error::ScanArchiveError;
use crate::models::{
    ScanArchiveCompactNode, ScanArchiveNode, ScanArchiveSectionEncoding, ScanArchiveTopology,
    canonical_ordinal, swift_eq,
};
use crate::section::{self, ScanArchiveSectionReader, ScanArchiveSectionWriter};
use crate::service::{
    ImportProfileReporter, Operation, ScanArchiveImportProfilePhase as Phase, ScanArchiveProgress,
    ScanArchiveProgressPhase, decoding_error_description, map_section_failure, map_write_failure,
    should_report_progress,
};

const READ_CHUNK_SIZE: usize = 1_024 * 1_024;
const MAX_NODE_LINE_BYTE_COUNT: usize = 1_024 * 1_024;
const MAXIMUM_INITIAL_RECORD_CAPACITY: usize = 65_536;
const MAXIMUM_CONCURRENT_DECODES: usize = 8;
const FLUSH_BYTE_COUNT: usize = 1_024 * 1_024;
const NO_PARENT: u32 = u32::MAX;

/// Legacy (v3) nodes keyed by ID, with their file order.
#[derive(Debug)]
pub(crate) struct NodePayload {
    pub nodes_by_id: HashMap<String, FileNodeRecord>,
    pub ordered_node_ids: Vec<String>,
}

/// A node section to read.
pub(crate) struct NodeSection<'a> {
    pub path: &'a Path,
    pub expected_checksum: &'a str,
    pub expected_node_count: usize,
    pub encoding: ScanArchiveSectionEncoding,
}

#[derive(Clone, Debug)]
struct NodeLocation {
    id: String,
    path: String,
}

struct CompactTopology {
    root_ordinal: usize,
    parent_raw_indices: Vec<u32>,
    child_spans: Vec<ChildSpan>,
    child_indices: Vec<NodeIndex>,
    ordered_node_indices: Vec<NodeIndex>,
    parents_precede_children: bool,
}

/// Offsets are below `u32::MAX`: the manifest node count is validated.
#[allow(clippy::cast_possible_truncation)]
const fn raw(offset: usize) -> u32 {
    offset as u32
}

struct CompactNodes {
    topology: CompactTopology,
    nodes: Vec<FileNodeRecord>,
    index_by_node_id: NodeIdIndex,
}

impl CompactNodes {
    fn new(topology: CompactTopology, capacity: usize) -> Self {
        Self {
            topology,
            nodes: Vec::with_capacity(capacity),
            index_by_node_id: NodeIdIndex::with_capacity_and_hasher(capacity, Default::default()),
        }
    }

    fn append(&mut self, node: FileNodeRecord) -> Result<(), ScanArchiveError> {
        let ordinal = self.nodes.len();
        if self.topology.child_spans[ordinal].count > 0 && !node.is_directory {
            return Err(ScanArchiveError::Topology(format!(
                "non-directory node ordinal {ordinal} has children"
            )));
        }
        if self
            .index_by_node_id
            .insert(node.id.clone(), NodeIndex::from_raw(raw(ordinal)))
            .is_some()
        {
            return Err(ScanArchiveError::Nodes(format!("duplicate node ID {}", node.id)));
        }
        self.nodes.push(node);
        Ok(())
    }

    fn into_tree_store(self) -> FileTreeStore {
        let topology = self.topology;
        FileTreeStore::from_imported(
            NodeIndex::from_raw(raw(topology.root_ordinal)),
            self.nodes,
            self.index_by_node_id,
            topology.parent_raw_indices,
            topology.child_spans,
            topology.child_indices,
            topology.ordered_node_indices,
        )
    }
}

/// Node ordinals by node index, dense or sparse like the Swift lookup.
enum OrdinalLookup {
    Dense(Vec<Option<usize>>),
    Sparse(HashMap<NodeIndex, usize>),
}

impl OrdinalLookup {
    fn new(
        ordered_node_indices: &[NodeIndex],
        backing_node_capacity: usize,
        op: &mut Operation<'_>,
    ) -> Result<Self, ScanArchiveError> {
        if backing_node_capacity <= (ordered_node_indices.len() * 4).max(4_096) {
            let mut ordinals = vec![None; backing_node_capacity];
            for (ordinal, index) in ordered_node_indices.iter().enumerate() {
                op.check_every_256(ordinal)?;
                ordinals[index.as_usize()] = Some(ordinal);
            }
            Ok(Self::Dense(ordinals))
        } else {
            let mut ordinals = HashMap::with_capacity(ordered_node_indices.len());
            for (ordinal, &index) in ordered_node_indices.iter().enumerate() {
                op.check_every_256(ordinal)?;
                ordinals.insert(index, ordinal);
            }
            Ok(Self::Sparse(ordinals))
        }
    }

    fn get(&self, index: NodeIndex) -> Option<usize> {
        match self {
            Self::Dense(ordinals) => ordinals.get(index.as_usize()).copied().flatten(),
            Self::Sparse(ordinals) => ordinals.get(&index).copied(),
        }
    }
}

/// Buffers small appends into 1 MiB section writes.
struct StreamingJsonWriter {
    writer: ScanArchiveSectionWriter,
    buffer: Vec<u8>,
}

impl StreamingJsonWriter {
    fn new(file: File, encoding: ScanArchiveSectionEncoding) -> Result<Self, ScanArchiveError> {
        Ok(Self {
            writer: ScanArchiveSectionWriter::new(file, encoding).map_err(ScanArchiveError::SectionStream)?,
            buffer: Vec::with_capacity(FLUSH_BYTE_COUNT),
        })
    }

    fn maybe_flush(&mut self, op: &mut Operation<'_>) -> Result<(), ScanArchiveError> {
        if self.buffer.len() >= FLUSH_BYTE_COUNT {
            self.flush(op)?;
        }
        Ok(())
    }

    fn append(&mut self, text: &str, op: &mut Operation<'_>) -> Result<(), ScanArchiveError> {
        self.buffer.extend_from_slice(text.as_bytes());
        self.maybe_flush(op)
    }

    fn flush(&mut self, op: &mut Operation<'_>) -> Result<(), ScanArchiveError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        self.writer
            .append(&self.buffer, op.checker())
            .map_err(map_write_failure)?;
        self.buffer.clear();
        Ok(())
    }

    fn finish(mut self, op: &mut Operation<'_>) -> Result<String, ScanArchiveError> {
        self.flush(op)?;
        self.writer
            .finish_checked(op.checker())
            .map_err(map_write_failure)
    }
}

/// Writes one compact node per line, in preorder; returns the checksum.
pub(crate) fn write_nodes(
    store: &FileTreeStore,
    path: &Path,
    encoding: ScanArchiveSectionEncoding,
    op: &mut Operation<'_>,
) -> Result<String, ScanArchiveError> {
    let file = File::create(path)
        .map_err(|_| ScanArchiveError::Nodes("could not create nodes section".to_owned()))?;
    let total = store.node_count();
    let mut writer = StreamingJsonWriter::new(file, encoding)?;
    for (offset, &index) in store.indexed_node_indices().iter().enumerate() {
        op.check()?;
        let Some(node) = store.node(index) else {
            return Err(ScanArchiveError::Nodes(
                "node index disappeared while exporting".to_owned(),
            ));
        };
        let parent = store.parent_index(index).and_then(|parent| store.node(parent));
        ScanArchiveCompactNode::new(node, parent)
            .write_json(&mut writer.buffer)
            .map_err(ScanArchiveError::Encoding)?;
        writer.buffer.push(b'\n');
        writer.maybe_flush(op)?;
        let processed = offset + 1;
        if should_report_progress(processed) || processed == total {
            op.report(ScanArchiveProgress::counted(
                ScanArchiveProgressPhase::WritingNodes,
                processed,
                total,
                "Writing node records",
            ));
        }
    }
    writer.finish(op)
}

/// Writes `{"r":root,"c":{"parent":[children...]}}` by ordinal.
pub(crate) fn write_topology(
    store: &FileTreeStore,
    path: &Path,
    encoding: ScanArchiveSectionEncoding,
    op: &mut Operation<'_>,
) -> Result<String, ScanArchiveError> {
    let file = File::create(path)
        .map_err(|_| ScanArchiveError::Topology("could not create topology section".to_owned()))?;
    let ordered = store.indexed_node_indices();
    let ordinals = OrdinalLookup::new(ordered, store.backing_node_capacity(), op)?;
    let missing_root = || ScanArchiveError::Topology("root node is missing from node order".to_owned());
    let root_index = store.node_index(store.root_id()).ok_or_else(missing_root)?;
    let root_ordinal = ordinals.get(root_index).ok_or_else(missing_root)?;

    let mut writer = StreamingJsonWriter::new(file, encoding)?;
    writer.append(&format!("{{\"r\":{root_ordinal},\"c\":{{"), op)?;
    let mut wrote_parent = false;
    for (offset, &parent) in ordered.iter().enumerate() {
        op.check()?;
        let children = store.child_indices(parent);
        if !children.is_empty() {
            let parent_ordinal = ordinals.get(parent).ok_or_else(|| {
                ScanArchiveError::Topology("parent node is missing from node order".to_owned())
            })?;
            if wrote_parent {
                writer.append(",", op)?;
            }
            wrote_parent = true;
            writer.append(&format!("\"{parent_ordinal}\":["), op)?;
            for (child_offset, &child) in children.iter().enumerate() {
                op.check_every_256(child_offset)?;
                let child_ordinal = ordinals.get(child).ok_or_else(|| {
                    ScanArchiveError::Topology("child node is missing from node order".to_owned())
                })?;
                if child_offset > 0 {
                    writer.append(",", op)?;
                }
                writer.append(&child_ordinal.to_string(), op)?;
            }
            writer.append("]", op)?;
        }
        let completed = offset + 1;
        if should_report_progress(completed) || completed == ordered.len() {
            op.report(ScanArchiveProgress::counted(
                ScanArchiveProgressPhase::WritingTopology,
                completed,
                ordered.len(),
                "Writing topology",
            ));
        }
    }
    writer.append("}}", op)?;
    writer.finish(op)
}

/// Reads version-3 full-path node records.
pub(crate) fn read_legacy_nodes(
    section: &NodeSection<'_>,
    op: &mut Operation<'_>,
) -> Result<NodePayload, ScanArchiveError> {
    let records: Vec<ScanArchiveNode> = read_node_records(section, op)?;
    let mut nodes_by_id = HashMap::with_capacity(records.len());
    let mut ordered_node_ids = Vec::with_capacity(records.len());
    for (index, record) in records.iter().enumerate() {
        op.check_every_256(index)?;
        let node = record.model_node(None, None, None, false)?;
        if nodes_by_id.contains_key(&node.id) {
            return Err(ScanArchiveError::Nodes(format!("duplicate node ID {}", node.id)));
        }
        ordered_node_ids.push(node.id.clone());
        nodes_by_id.insert(node.id.clone(), node);
    }
    Ok(NodePayload {
        nodes_by_id,
        ordered_node_ids,
    })
}

fn ordinal_in_range(ordinal: i64, count: usize) -> Option<usize> {
    usize::try_from(ordinal).ok().filter(|&value| value < count)
}

#[allow(clippy::too_many_lines)]
fn prepare_compact_topology(
    topology: &ScanArchiveTopology,
    expected_node_count: usize,
    op: &mut Operation<'_>,
) -> Result<CompactTopology, ScanArchiveError> {
    let Some(root_ordinal) = ordinal_in_range(topology.root_ordinal, expected_node_count) else {
        return Err(ScanArchiveError::Topology(format!(
            "root ordinal {} is out of range",
            topology.root_ordinal
        )));
    };

    let mut parent_ordinals = Vec::with_capacity(topology.child_ordinals_by_ordinal.len());
    let mut edge_count: usize = 0;
    for (parent_key, child_ordinals) in &topology.child_ordinals_by_ordinal {
        op.check()?;
        let Some(parent_ordinal) =
            canonical_ordinal(parent_key).and_then(|ordinal| ordinal_in_range(ordinal, expected_node_count))
        else {
            return Err(ScanArchiveError::Topology(format!(
                "parent ordinal {parent_key} is invalid"
            )));
        };
        parent_ordinals.push(parent_ordinal);
        for &child_ordinal in child_ordinals {
            op.check_every_256(edge_count)?;
            if ordinal_in_range(child_ordinal, expected_node_count).is_none() {
                return Err(ScanArchiveError::Topology(format!(
                    "child ordinal {child_ordinal} is out of range"
                )));
            }
            match edge_count.checked_add(1) {
                Some(updated) if updated < expected_node_count => edge_count = updated,
                _ => {
                    return Err(ScanArchiveError::Topology(
                        "topology contains too many child references".to_owned(),
                    ));
                }
            }
        }
    }
    if edge_count != expected_node_count - 1 {
        diagnose_malformed_compact_topology(topology, &parent_ordinals, root_ordinal, edge_count, op)?;
        return Err(ScanArchiveError::Topology(format!(
            "{} node(s) are not reachable from root",
            expected_node_count - edge_count - 1
        )));
    }

    let mut parent_raw_indices = vec![NO_PARENT; expected_node_count];
    let mut child_spans = vec![ChildSpan::default(); expected_node_count];
    let mut child_indices: Vec<NodeIndex> = Vec::with_capacity(edge_count);
    let mut parents_precede_children = true;
    for ((_, child_ordinals), &parent_ordinal) in
        topology.child_ordinals_by_ordinal.iter().zip(&parent_ordinals)
    {
        let child_start = child_indices.len();
        for &child_ordinal in child_ordinals {
            op.check_every_256(child_indices.len())?;
            // Range-checked in the first pass.
            let child = usize::try_from(child_ordinal).unwrap_or(usize::MAX);
            if child == parent_ordinal {
                if child == root_ordinal {
                    return Err(ScanArchiveError::Topology(
                        "root node references itself as a child".to_owned(),
                    ));
                }
                return Err(ScanArchiveError::Topology(format!(
                    "node ordinal {child} references itself as a child"
                )));
            }
            let previous_parent = parent_raw_indices[child];
            if previous_parent != NO_PARENT {
                if previous_parent == raw(parent_ordinal) {
                    return Err(ScanArchiveError::Topology(format!(
                        "child ordinal {child} is duplicated"
                    )));
                }
                return Err(ScanArchiveError::Topology(format!(
                    "child ordinal {child} has multiple parents"
                )));
            }
            parent_raw_indices[child] = raw(parent_ordinal);
            child_indices.push(NodeIndex::from_raw(raw(child)));
            parents_precede_children = parents_precede_children && parent_ordinal < child;
        }
        child_spans[parent_ordinal] = ChildSpan {
            start: raw(child_start),
            count: raw(child_indices.len() - child_start),
        };
    }

    if parent_raw_indices[root_ordinal] != NO_PARENT {
        if parent_raw_indices[root_ordinal] == raw(root_ordinal) {
            return Err(ScanArchiveError::Topology(
                "root node references itself as a child".to_owned(),
            ));
        }
        return Err(ScanArchiveError::Topology(
            "root node is referenced as a child".to_owned(),
        ));
    }
    for (ordinal, &parent) in parent_raw_indices.iter().enumerate() {
        if ordinal != root_ordinal && parent == NO_PARENT {
            return Err(ScanArchiveError::Topology(format!(
                "node ordinal {ordinal} is not reachable"
            )));
        }
    }

    let mut ordered_node_indices = Vec::with_capacity(expected_node_count);
    let mut stack = vec![NodeIndex::from_raw(raw(root_ordinal))];
    while let Some(index) = stack.pop() {
        op.check_every_256(ordered_node_indices.len())?;
        ordered_node_indices.push(index);
        let span = child_spans[index.as_usize()];
        let start = span.start as usize;
        stack.extend(child_indices[start..start + span.count as usize].iter().rev());
    }
    if ordered_node_indices.len() != expected_node_count {
        return Err(ScanArchiveError::Topology(format!(
            "{} node(s) are not reachable from root",
            expected_node_count - ordered_node_indices.len()
        )));
    }

    Ok(CompactTopology {
        root_ordinal,
        parent_raw_indices,
        child_spans,
        child_indices,
        ordered_node_indices,
        parents_precede_children,
    })
}

fn diagnose_malformed_compact_topology(
    topology: &ScanArchiveTopology,
    parent_ordinals: &[usize],
    root_ordinal: usize,
    edge_count: usize,
    op: &mut Operation<'_>,
) -> Result<(), ScanArchiveError> {
    let mut parent_by_child: HashMap<usize, usize> =
        HashMap::with_capacity(edge_count.min(MAXIMUM_INITIAL_RECORD_CAPACITY));
    let mut processed = 0usize;
    for ((_, child_ordinals), &parent_ordinal) in
        topology.child_ordinals_by_ordinal.iter().zip(parent_ordinals)
    {
        for &child_ordinal in child_ordinals {
            op.check_every_256(processed)?;
            processed += 1;
            let child = usize::try_from(child_ordinal).unwrap_or(usize::MAX);
            if child == parent_ordinal {
                if child == root_ordinal {
                    return Err(ScanArchiveError::Topology(
                        "root node references itself as a child".to_owned(),
                    ));
                }
                return Err(ScanArchiveError::Topology(format!(
                    "node ordinal {child} references itself as a child"
                )));
            }
            if let Some(existing) = parent_by_child.insert(child, parent_ordinal) {
                if existing == parent_ordinal {
                    return Err(ScanArchiveError::Topology(format!(
                        "child ordinal {child} is duplicated"
                    )));
                }
                return Err(ScanArchiveError::Topology(format!(
                    "child ordinal {child} has multiple parents"
                )));
            }
        }
    }
    if parent_by_child.contains_key(&root_ordinal) {
        return Err(ScanArchiveError::Topology(
            "root node is referenced as a child".to_owned(),
        ));
    }
    Ok(())
}

fn compact_node_location(
    record: &ScanArchiveCompactNode,
    ordinal: usize,
    root_ordinal: usize,
    expected_root_id: &str,
    parent: Option<&NodeLocation>,
) -> Result<NodeLocation, ScanArchiveError> {
    if ordinal == root_ordinal {
        let id = record.explicit_id.as_deref().unwrap_or(expected_root_id);
        if !swift_eq(id, expected_root_id) {
            return Err(ScanArchiveError::Topology(
                "root ID does not match manifest".to_owned(),
            ));
        }
        return Ok(NodeLocation {
            id: id.to_owned(),
            path: record.explicit_path.as_deref().unwrap_or(id).to_owned(),
        });
    }
    let Some(parent) = parent else {
        return Err(ScanArchiveError::Topology(format!(
            "node ordinal {ordinal} has an unresolved parent"
        )));
    };
    if let Some(explicit_id) = &record.explicit_id {
        return Ok(NodeLocation {
            id: explicit_id.clone(),
            path: record.explicit_path.as_ref().unwrap_or(explicit_id).clone(),
        });
    }
    let component = match record.relative_path.as_deref() {
        Some(component)
            if !component.is_empty()
                && component != "."
                && component != ".."
                && !component.contains('\0')
                && !component.contains('/') =>
        {
            component
        }
        _ => {
            return Err(ScanArchiveError::Nodes(format!(
                "node ordinal {ordinal} has an invalid relative path"
            )));
        }
    };
    let separator = if parent.path == "/" || parent.path.ends_with('/') {
        ""
    } else {
        "/"
    };
    let path = format!("{}{separator}{component}", parent.path);
    Ok(NodeLocation {
        path: record.explicit_path.clone().unwrap_or_else(|| path.clone()),
        id: path,
    })
}

fn model_compact_node(
    record: &ScanArchiveCompactNode,
    location: &NodeLocation,
    ordinal: usize,
    root_ordinal: usize,
    expected_target_path: &str,
    parent_is_known_contained: bool,
) -> Result<FileNodeRecord, ScanArchiveError> {
    let has_validated_relative_location = ordinal != root_ordinal
        && record.explicit_id.is_none()
        && record.explicit_path.is_none()
        && record.relative_path.is_some();
    let resolved_name = if record.payload.name.is_empty() {
        record.relative_path.as_deref()
    } else {
        None
    };
    let node = record.payload.model_node(
        Some(&location.id),
        Some(&location.path),
        resolved_name,
        has_validated_relative_location,
    )?;
    if ordinal == root_ordinal && !swift_eq(&node.path, expected_target_path) {
        return Err(ScanArchiveError::Topology(
            "root path does not match target path".to_owned(),
        ));
    }
    let containment_already_validated = has_validated_relative_location && parent_is_known_contained;
    if !node.is_synthetic
        && !containment_already_validated
        && !radix_core::path::is_safe_subpath(&node.id, expected_target_path)
    {
        return Err(ScanArchiveError::Topology(format!(
            "node {} path is outside target",
            node.id
        )));
    }
    Ok(node)
}

struct CompactContext<'a> {
    expected_root_id: &'a str,
    expected_target_path: &'a str,
}

fn materialize_compact_tree_store(
    records: &[ScanArchiveCompactNode],
    topology: CompactTopology,
    context: &CompactContext<'_>,
    op: &mut Operation<'_>,
) -> Result<FileTreeStore, ScanArchiveError> {
    let root_ordinal = topology.root_ordinal;
    let mut locations: Vec<Option<NodeLocation>> = vec![None; records.len()];
    for (position, index) in topology.ordered_node_indices.iter().enumerate() {
        op.check_every_256(position)?;
        let ordinal = index.as_usize();
        let parent = if ordinal == root_ordinal {
            None
        } else {
            locations[topology.parent_raw_indices[ordinal] as usize].as_ref()
        };
        locations[ordinal] = Some(compact_node_location(
            &records[ordinal],
            ordinal,
            root_ordinal,
            context.expected_root_id,
            parent,
        )?);
    }

    let mut compact_nodes = CompactNodes::new(topology, records.len());
    for (ordinal, record) in records.iter().enumerate() {
        op.check_every_256(ordinal)?;
        let Some(location) = &locations[ordinal] else {
            return Err(ScanArchiveError::Topology(format!(
                "node ordinal {ordinal} is not reachable"
            )));
        };
        compact_nodes.append(model_compact_node(
            record,
            location,
            ordinal,
            root_ordinal,
            context.expected_target_path,
            false,
        )?)?;
        let completed = ordinal + 1;
        if should_report_progress(completed) || completed == records.len() {
            op.report(ScanArchiveProgress::counted(
                ScanArchiveProgressPhase::ValidatingTopology,
                completed,
                records.len(),
                "Validating topology",
            ));
        }
    }
    Ok(compact_nodes.into_tree_store())
}

fn node_count_mismatch(expected: usize, actual: usize) -> ScanArchiveError {
    ScanArchiveError::Nodes(format!(
        "node count in manifest: {expected}, actual count: {actual}"
    ))
}

/// Reads a version-4/5 node section against its ordinal topology.
pub(crate) fn read_compact_tree_store(
    section: &NodeSection<'_>,
    archived_topology: &ScanArchiveTopology,
    expected_root_id: &str,
    expected_target_path: &str,
    op: &mut Operation<'_>,
) -> Result<FileTreeStore, ScanArchiveError> {
    let expected_node_count = section.expected_node_count;
    let context = CompactContext {
        expected_root_id,
        expected_target_path,
    };
    let preparation_started_at = op.profile_start();
    let topology = prepare_compact_topology(archived_topology, expected_node_count, op)?;
    op.finish_profile(Phase::PrepareTopology, preparation_started_at);

    if !topology.parents_precede_children {
        let reading_started_at = op.profile_start();
        let records: Vec<ScanArchiveCompactNode> = read_node_records(section, op)?;
        op.finish_profile(Phase::ReadAndMaterializeNodes, reading_started_at);
        if records.len() != expected_node_count {
            return Err(node_count_mismatch(expected_node_count, records.len()));
        }
        let finalization_started_at = op.profile_start();
        let store = materialize_compact_tree_store(&records, topology, &context, op)?;
        op.finish_profile(Phase::FinalizeTreeStore, finalization_started_at);
        return Ok(store);
    }

    let mut compact_nodes = CompactNodes::new(topology, expected_node_count);
    let mut explicit_path_by_ordinal: HashMap<usize, String> = HashMap::new();
    let reading_started_at = op.profile_start();
    read_node_batches(section, op, &mut |batch: Vec<ScanArchiveCompactNode>, op| {
        for record in batch {
            let ordinal = compact_nodes.nodes.len();
            op.check_every_256(ordinal)?;
            let root_ordinal = compact_nodes.topology.root_ordinal;
            let (parent, parent_is_known_contained) = if ordinal == root_ordinal {
                (None, false)
            } else {
                let parent_ordinal = compact_nodes.topology.parent_raw_indices[ordinal] as usize;
                let Some(parent_node) = compact_nodes.nodes.get(parent_ordinal) else {
                    return Err(ScanArchiveError::Topology(format!(
                        "node ordinal {ordinal} has an unresolved parent"
                    )));
                };
                let location = NodeLocation {
                    id: parent_node.id.clone(),
                    path: explicit_path_by_ordinal
                        .get(&parent_ordinal)
                        .unwrap_or(&parent_node.id)
                        .clone(),
                };
                (Some(location), !parent_node.is_synthetic)
            };
            let location =
                compact_node_location(&record, ordinal, root_ordinal, expected_root_id, parent.as_ref())?;
            if location.path != location.id {
                explicit_path_by_ordinal.insert(ordinal, location.path.clone());
            }
            compact_nodes.append(model_compact_node(
                &record,
                &location,
                ordinal,
                root_ordinal,
                expected_target_path,
                parent_is_known_contained,
            )?)?;
        }
        Ok(())
    })?;
    op.finish_profile(Phase::ReadAndMaterializeNodes, reading_started_at);

    if compact_nodes.nodes.len() != expected_node_count {
        return Err(node_count_mismatch(
            expected_node_count,
            compact_nodes.nodes.len(),
        ));
    }
    let finalization_started_at = op.profile_start();
    let store = compact_nodes.into_tree_store();
    op.finish_profile(Phase::FinalizeTreeStore, finalization_started_at);
    Ok(store)
}

fn read_node_records<R: DeserializeOwned + Send>(
    section: &NodeSection<'_>,
    op: &mut Operation<'_>,
) -> Result<Vec<R>, ScanArchiveError> {
    let mut records = Vec::with_capacity(section.expected_node_count.min(MAXIMUM_INITIAL_RECORD_CAPACITY));
    read_node_batches(section, op, &mut |batch: Vec<R>, _| {
        records.extend(batch);
        Ok(())
    })?;
    Ok(records)
}

fn validate_node_line_size(line: &[u8]) -> Result<(), ScanArchiveError> {
    if line.len() > MAX_NODE_LINE_BYTE_COUNT {
        return Err(ScanArchiveError::Nodes("node record is too large".to_owned()));
    }
    Ok(())
}

fn decode_node_line<R: DeserializeOwned>(line: &[u8]) -> Result<Option<R>, ScanArchiveError> {
    if line.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(line).map(Some).map_err(|error| {
        ScanArchiveError::Nodes(format!(
            "invalid JSONL node: {}",
            decoding_error_description(&error)
        ))
    })
}

fn decode_node_batch<R: DeserializeOwned>(data: &[u8]) -> Result<Vec<R>, ScanArchiveError> {
    let mut result = Vec::new();
    let mut lines = data.split(|&byte| byte == b'\n').peekable();
    while let Some(line) = lines.next() {
        // A final empty piece after the last newline is not a line.
        if lines.peek().is_none() && line.is_empty() {
            break;
        }
        validate_node_line_size(line)?;
        if let Some(record) = decode_node_line(line)? {
            result.push(record);
        }
    }
    Ok(result)
}

type BatchResult<R> = Result<Vec<R>, ScanArchiveError>;

/// Receives decoded batches in file order.
type ConsumeBatch<'c, R> = dyn FnMut(Vec<R>, &mut Operation<'_>) -> Result<(), ScanArchiveError> + 'c;

struct BatchState<R> {
    decoded_node_count: usize,
    next_batch_to_append: usize,
    pending: HashMap<usize, BatchResult<R>>,
}

impl<R> BatchState<R> {
    /// Consumes every batch that is next in file order.
    fn append_ready(
        &mut self,
        expected_node_count: usize,
        op: &mut Operation<'_>,
        consume: &mut ConsumeBatch<'_, R>,
    ) -> Result<(), ScanArchiveError> {
        while let Some(batch) = self.pending.remove(&self.next_batch_to_append) {
            let batch = batch?;
            let updated = self.decoded_node_count + batch.len();
            if updated > expected_node_count {
                return Err(ScanArchiveError::Nodes(
                    "node payload contains more nodes than manifest expected".to_owned(),
                ));
            }
            let started_at = op.profile_start();
            consume(batch, op)?;
            op.finish_profile(Phase::NodeMaterializationWork, started_at);
            self.decoded_node_count = updated;
            self.next_batch_to_append += 1;
            op.report(ScanArchiveProgress::counted(
                ScanArchiveProgressPhase::ReadingNodes,
                self.decoded_node_count,
                expected_node_count,
                "Reading node records",
            ));
        }
        Ok(())
    }
}

fn decode_worker<R: DeserializeOwned>(
    jobs: &Mutex<mpsc::Receiver<(usize, Vec<u8>)>>,
    results: &mpsc::Sender<(usize, BatchResult<R>)>,
    profile: Option<&ImportProfileReporter>,
) {
    loop {
        let job = match jobs.lock() {
            Ok(receiver) => receiver.recv(),
            Err(_) => return,
        };
        let Ok((batch_index, data)) = job else { return };
        let started_at = profile.map(|_| std::time::Instant::now());
        let records = decode_node_batch(&data);
        if let (Some(reporter), Some(started_at)) = (profile, started_at) {
            reporter(Phase::NodeDecodeWork, started_at.elapsed());
        }
        if results.send((batch_index, records)).is_err() {
            return;
        }
    }
}

fn read_node_batches<R: DeserializeOwned + Send>(
    section: &NodeSection<'_>,
    op: &mut Operation<'_>,
    consume: &mut ConsumeBatch<'_, R>,
) -> Result<(), ScanArchiveError> {
    let mut reader = ScanArchiveSectionReader::open_checked(section.path, section.encoding)
        .map_err(|failure| map_section_failure(failure, ScanArchiveError::Nodes))?;
    let maximum_concurrent_decodes = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .clamp(1, MAXIMUM_CONCURRENT_DECODES);
    let expected_node_count = section.expected_node_count;
    let profile = op.profile_reporter();
    let mut hasher = Sha256::new();
    let mut state = BatchState::<R> {
        decoded_node_count: 0,
        next_batch_to_append: 0,
        pending: HashMap::new(),
    };

    let (job_sender, job_receiver) = mpsc::channel::<(usize, Vec<u8>)>();
    let (result_sender, result_receiver) = mpsc::channel::<(usize, BatchResult<R>)>();
    let job_receiver = Mutex::new(job_receiver);
    std::thread::scope(|scope| -> Result<(), ScanArchiveError> {
        // Owned by this closure so the workers stop once it returns.
        let job_sender = job_sender;
        for _ in 0..maximum_concurrent_decodes {
            let (jobs, results) = (&job_receiver, result_sender.clone());
            scope.spawn(move || decode_worker(jobs, &results, profile));
        }
        drop(result_sender);

        let mut buffer: Vec<u8> = Vec::new();
        let mut next_batch_index = 0usize;
        let mut in_flight = 0usize;
        let mut enqueue = |data: Vec<u8>, in_flight: &mut usize| {
            // The workers outlive every send inside this scope.
            let _ = job_sender.send((next_batch_index, data));
            next_batch_index += 1;
            *in_flight += 1;
        };
        let mut receive = |state: &mut BatchState<R>, in_flight: &mut usize, op: &mut Operation<'_>| {
            let wait_started_at = op.profile_start();
            let Ok((batch_index, records)) = result_receiver.recv() else {
                return Ok(false);
            };
            op.finish_profile(Phase::NodeDecodeWait, wait_started_at);
            *in_flight -= 1;
            state.pending.insert(batch_index, records);
            state.append_ready(expected_node_count, op, consume)?;
            Ok::<bool, ScanArchiveError>(true)
        };

        loop {
            op.check()?;
            while in_flight + state.pending.len() >= maximum_concurrent_decodes {
                if !receive(&mut state, &mut in_flight, op)? {
                    break;
                }
            }
            let io_started_at = op.profile_start();
            let chunk = reader
                .read_checked(READ_CHUNK_SIZE, op.checker())
                .map_err(|failure| map_section_failure(failure, ScanArchiveError::Nodes))?;
            if chunk.is_empty() {
                op.finish_profile(Phase::NodeIoWork, io_started_at);
                break;
            }
            hasher.update(&chunk);
            buffer.extend_from_slice(&chunk);
            if let Some(newline) = buffer.iter().rposition(|&byte| byte == b'\n') {
                let rest = buffer.split_off(newline + 1);
                enqueue(std::mem::replace(&mut buffer, rest), &mut in_flight);
            }
            validate_node_line_size(&buffer)?;
            op.finish_profile(Phase::NodeIoWork, io_started_at);
        }
        if !buffer.is_empty() {
            validate_node_line_size(&buffer)?;
            enqueue(std::mem::take(&mut buffer), &mut in_flight);
        }
        while in_flight > 0 {
            if !receive(&mut state, &mut in_flight, op)? {
                break;
            }
        }
        Ok(())
    })?;

    op.report(ScanArchiveProgress::counted(
        ScanArchiveProgressPhase::ReadingNodes,
        state.decoded_node_count,
        expected_node_count,
        "Reading node records",
    ));
    if section::checksum_text(hasher) != section.expected_checksum {
        return Err(ScanArchiveError::Integrity("nodes checksum mismatch".to_owned()));
    }
    Ok(())
}
