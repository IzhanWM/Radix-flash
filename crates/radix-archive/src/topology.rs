//! Legacy (v3) topology validation (port of
//! `ScanArchiveTopologyValidator.swift`).

use std::collections::{HashMap, HashSet};

use radix_core::FileNodeRecord;

use crate::error::ScanArchiveError;
use crate::models::{ScanArchiveResolvedTopology, swift_eq};
use crate::service::{Operation, ScanArchiveProgress, ScanArchiveProgressPhase, should_report_progress};

struct Frame<'a> {
    node_id: &'a str,
    child_ids: &'a [String],
    next_child_index: usize,
    seen_child_ids: HashSet<&'a str>,
}

/// Checks that the resolved topology is a tree over exactly the payload
/// nodes, rooted at the manifest root, with every child inside the target.
pub(crate) fn validate_topology(
    topology: &ScanArchiveResolvedTopology,
    nodes_by_id: &HashMap<String, FileNodeRecord>,
    expected_root_id: &str,
    expected_target_path: &str,
    op: &mut Operation<'_>,
) -> Result<(), ScanArchiveError> {
    if !swift_eq(&topology.root_id, expected_root_id) {
        return Err(ScanArchiveError::Topology(
            "root ID does not match manifest".to_owned(),
        ));
    }
    let Some(root_node) = nodes_by_id.get(&topology.root_id) else {
        return Err(ScanArchiveError::Topology("root node is missing".to_owned()));
    };
    if !swift_eq(&root_node.path, expected_target_path) {
        return Err(ScanArchiveError::Topology(
            "root path does not match target path".to_owned(),
        ));
    }
    let child_ids_by_id: HashMap<&str, &[String]> = topology
        .child_ids_by_id
        .iter()
        .map(|(parent, children)| (parent.as_str(), children.as_slice()))
        .collect();
    for (parent_id, _) in &topology.child_ids_by_id {
        if !nodes_by_id.contains_key(parent_id) {
            return Err(ScanArchiveError::Topology(format!(
                "child map parent {parent_id} is missing from node payload"
            )));
        }
    }

    let mut parented: HashSet<&str> = HashSet::new();
    let mut visited: HashSet<&str> = HashSet::new();
    let mut visiting: HashSet<&str> = HashSet::new();
    let mut stack: Vec<Frame<'_>> = Vec::new();

    fn enter_node<'a>(
        node_id: &'a str,
        nodes_by_id: &HashMap<String, FileNodeRecord>,
        child_ids_by_id: &HashMap<&str, &'a [String]>,
        stack: &mut Vec<Frame<'a>>,
        visiting: &mut HashSet<&'a str>,
        visited: &HashSet<&'a str>,
    ) -> Result<(), ScanArchiveError> {
        let Some(node) = nodes_by_id.get(node_id) else {
            return Err(ScanArchiveError::Topology(format!(
                "node {node_id} is missing from node payload"
            )));
        };
        if visiting.contains(node_id) {
            return Err(ScanArchiveError::Topology(format!(
                "cycle detected at node {node_id}"
            )));
        }
        if visited.contains(node_id) {
            return Ok(());
        }
        visiting.insert(node_id);
        let child_ids = child_ids_by_id.get(node_id).copied().unwrap_or_default();
        if !child_ids.is_empty() && !node.is_directory {
            return Err(ScanArchiveError::Topology(format!(
                "non-directory node {node_id} has children"
            )));
        }
        stack.push(Frame {
            node_id,
            child_ids,
            next_child_index: 0,
            seen_child_ids: HashSet::new(),
        });
        Ok(())
    }

    enter_node(
        &topology.root_id,
        nodes_by_id,
        &child_ids_by_id,
        &mut stack,
        &mut visiting,
        &visited,
    )?;
    while let Some(mut frame) = stack.pop() {
        if frame.next_child_index >= frame.child_ids.len() {
            visiting.remove(frame.node_id);
            visited.insert(frame.node_id);
            if should_report_progress(visited.len()) || visited.len() == nodes_by_id.len() {
                op.check()?;
                op.report(ScanArchiveProgress::counted(
                    ScanArchiveProgressPhase::ValidatingTopology,
                    visited.len(),
                    nodes_by_id.len(),
                    "Validating topology",
                ));
            }
            continue;
        }
        let child_id = frame.child_ids[frame.next_child_index].as_str();
        frame.next_child_index += 1;
        if !frame.seen_child_ids.insert(child_id) {
            return Err(ScanArchiveError::Topology(format!(
                "node {} contains duplicate child {child_id}",
                frame.node_id
            )));
        }
        let parent_id = frame.node_id;
        stack.push(frame);

        if swift_eq(child_id, parent_id) {
            return Err(ScanArchiveError::Topology(format!(
                "node {parent_id} references itself as a child"
            )));
        }
        let Some(child_node) = nodes_by_id.get(child_id) else {
            return Err(ScanArchiveError::Topology(format!(
                "child {child_id} is missing from node payload"
            )));
        };
        if let Some(parent_node) = nodes_by_id.get(parent_id)
            && !child_node.is_synthetic
            && !radix_core::path::is_safe_subpath(&child_node.path, expected_target_path)
        {
            return Err(ScanArchiveError::Topology(format!(
                "child {child_id} path is outside target {}",
                parent_node.id
            )));
        }
        if !parented.insert(child_id) {
            return Err(ScanArchiveError::Topology(format!(
                "child {child_id} has multiple parents"
            )));
        }
        enter_node(
            child_id,
            nodes_by_id,
            &child_ids_by_id,
            &mut stack,
            &mut visiting,
            &visited,
        )?;
    }

    if visited.len() != nodes_by_id.len() {
        return Err(ScanArchiveError::Topology(format!(
            "{} node(s) are not reachable from root",
            nodes_by_id.len() - visited.len()
        )));
    }
    Ok(())
}
