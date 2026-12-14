//! The comparison change tree and its Significant projection (Swift
//! `ScanComparisonProjection.swift`).

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::cancel::{Cancelled, check_every_256};
use crate::collation::localized_standard_compare;
use crate::math::saturating_add;
use crate::record::FileNodeRecord;
use crate::sort::sort_by;

use super::model::{ScanComparisonAggregateChange, ScanComparisonChangeKind};

type Check<'a> = &'a mut dyn FnMut() -> Result<(), Cancelled>;

/// A compact graph of aggregate comparison paths. The service stores the
/// graph rather than a recursive value tree so huge comparisons don't
/// duplicate nested arrays for every UI facet.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanComparisonChangeTree {
    pub root_paths: Vec<String>,
    pub nodes_by_path: HashMap<String, ScanComparisonAggregateChange>,
}

#[derive(Clone)]
struct RankedSignificantNode<'a> {
    node: &'a ScanComparisonAggregateChange,
    impact: i64,
    change_count: i64,
}

struct CoverageCandidate<'a> {
    node: &'a ScanComparisonAggregateChange,
    value: i64,
}

struct SignificantSelection {
    selected: Vec<String>,
    hidden: Vec<String>,
    represented_impact: i64,
    total_impact: i64,
}

fn ranks_before(lhs: &RankedSignificantNode<'_>, rhs: &RankedSignificantNode<'_>) -> bool {
    if lhs.impact != rhs.impact {
        return lhs.impact > rhs.impact;
    }
    let (lhs_gross, rhs_gross) = (
        lhs.node.gross_changed_allocated_size(),
        rhs.node.gross_changed_allocated_size(),
    );
    if lhs_gross != rhs_gross {
        return lhs_gross > rhs_gross;
    }
    localized_standard_compare(&lhs.node.relative_path, &rhs.node.relative_path) == Ordering::Less
}

fn coverage_ranks_before(lhs: &CoverageCandidate<'_>, rhs: &CoverageCandidate<'_>) -> bool {
    if lhs.value != rhs.value {
        return lhs.value > rhs.value;
    }
    localized_standard_compare(&lhs.node.relative_path, &rhs.node.relative_path) == Ordering::Less
}

impl ScanComparisonChangeTree {
    /// The empty tree.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// [`Self::significant_projection_with`] with a 95% coverage target and
    /// at most 12 named children per level (the Swift defaults).
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn significant_projection(
        &self,
        change_kinds: &HashSet<ScanComparisonChangeKind>,
        check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<ScanComparisonChangeTreeProjection, Cancelled> {
        self.significant_projection_with(change_kinds, 0.95, 12, check)
    }

    /// Names the fewest nodes per level that cover `coverage_target` of each
    /// selected kind's impact, folding the rest into one remainder node.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn significant_projection_with(
        &self,
        change_kinds: &HashSet<ScanComparisonChangeKind>,
        coverage_target: f64,
        maximum_named_children: usize,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<ScanComparisonChangeTreeProjection, Cancelled> {
        let check: Check<'_> = &mut check;
        check()?;
        let target = coverage_target.clamp(0.0, 1.0);
        let maximum = maximum_named_children.max(1);
        let root_selection =
            self.significant_selection(&self.root_paths, change_kinds, target, maximum, check)?;
        let roots = self.projected_nodes(
            &root_selection.selected,
            &root_selection.hidden,
            None,
            change_kinds,
            target,
            maximum,
            check,
        )?;
        let grouped_affected_count = roots.iter().map(|node| node.grouped_affected_count).sum();
        Ok(ScanComparisonChangeTreeProjection {
            change_kinds: change_kinds.clone(),
            named_root_count: root_selection.selected.len(),
            hidden_root_count: root_selection.hidden.len(),
            represented_impact: root_selection.represented_impact,
            total_impact: root_selection.total_impact,
            grouped_affected_count,
            roots,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn projected_nodes(
        &self,
        selected_paths: &[String],
        hidden_paths: &[String],
        parent_path: Option<&str>,
        change_kinds: &HashSet<ScanComparisonChangeKind>,
        coverage_target: f64,
        maximum_named_children: usize,
        check: Check<'_>,
    ) -> Result<Vec<ScanComparisonChangeTreeNode>, Cancelled> {
        let mut projected = Vec::with_capacity(selected_paths.len() + 1);
        for path in selected_paths {
            check()?;
            let Some(aggregate) = self.nodes_by_path.get(path) else {
                continue;
            };
            let selection = self.significant_selection(
                &aggregate.child_paths,
                change_kinds,
                coverage_target,
                maximum_named_children,
                check,
            )?;
            let children = self.projected_nodes(
                &selection.selected,
                &selection.hidden,
                Some(path),
                change_kinds,
                coverage_target,
                maximum_named_children,
                check,
            )?;
            projected.push(ScanComparisonChangeTreeNode::new(
                aggregate,
                change_kinds,
                children,
            ));
        }

        if !hidden_paths.is_empty() {
            projected.push(ScanComparisonChangeTreeNode::remainder(
                parent_path,
                change_kinds,
                hidden_paths
                    .iter()
                    .filter_map(|path| self.nodes_by_path.get(path)),
                &mut *check,
            )?);
        }
        Ok(projected)
    }

    fn significant_selection(
        &self,
        paths: &[String],
        change_kinds: &HashSet<ScanComparisonChangeKind>,
        coverage_target: f64,
        maximum_named_children: usize,
        check: Check<'_>,
    ) -> Result<SignificantSelection, Cancelled> {
        let mut eligible: Vec<&ScanComparisonAggregateChange> = Vec::new();
        for (offset, path) in paths.iter().enumerate() {
            check_every_256(offset, check)?;
            if let Some(node) = self.nodes_by_path.get(path)
                && node.includes_any(change_kinds)
            {
                eligible.push(node);
            }
        }
        if eligible.is_empty() {
            return Ok(SignificantSelection {
                selected: Vec::new(),
                hidden: Vec::new(),
                represented_impact: 0,
                total_impact: 0,
            });
        }

        let mut selected_ids: HashSet<&str> = HashSet::new();
        for &kind in change_kinds {
            let mut selected_for_kind = select_for_coverage(
                &eligible,
                |node| node.impact(kind),
                coverage_target,
                maximum_named_children,
                check,
            )?;
            if selected_for_kind.is_empty() {
                selected_for_kind = select_for_coverage(
                    &eligible,
                    |node| super::model::count_i64(node.change_count(kind)),
                    coverage_target,
                    maximum_named_children,
                    check,
                )?;
            }
            selected_ids.extend(selected_for_kind);
        }

        let selected_capacity = selected_ids.len().min(eligible.len());
        let mut selected_entries: Vec<RankedSignificantNode<'_>> = Vec::with_capacity(selected_capacity);
        let mut hidden: Vec<String> = Vec::with_capacity(eligible.len() - selected_capacity);
        let mut total_impact = 0i64;
        let mut represented_impact = 0i64;
        let mut total_change_count = 0i64;
        let mut represented_change_count = 0i64;
        for (offset, &node) in eligible.iter().enumerate() {
            check_every_256(offset, check)?;
            let change_count: usize = change_kinds.iter().map(|kind| node.change_count(*kind)).sum();
            let entry = RankedSignificantNode {
                node,
                impact: node.impact_for_kinds(change_kinds),
                change_count: super::model::count_i64(change_count),
            };
            let is_selected = selected_ids.contains(entry.node.id.as_str());
            total_impact = saturating_add(total_impact, entry.impact);
            total_change_count = saturating_add(total_change_count, entry.change_count);
            if is_selected {
                represented_impact = saturating_add(represented_impact, entry.impact);
                represented_change_count = saturating_add(represented_change_count, entry.change_count);
                selected_entries.push(entry);
            } else {
                hidden.push(entry.node.relative_path.clone());
            }
        }
        if total_impact == 0 {
            total_impact = total_change_count;
            represented_impact = represented_change_count;
        }
        sort_by(&mut selected_entries, &mut *check, |lhs, rhs| {
            if ranks_before(lhs, rhs) {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        })?;
        let mut selected = Vec::with_capacity(selected_entries.len());
        for entry in &selected_entries {
            check()?;
            selected.push(entry.node.relative_path.clone());
        }
        Ok(SignificantSelection {
            selected,
            hidden,
            represented_impact,
            total_impact,
        })
    }
}

#[allow(clippy::cast_precision_loss)]
fn select_for_coverage<'a>(
    nodes: &[&'a ScanComparisonAggregateChange],
    value: impl Fn(&ScanComparisonAggregateChange) -> i64,
    coverage_target: f64,
    maximum_count: usize,
    check: Check<'_>,
) -> Result<Vec<&'a str>, Cancelled> {
    if maximum_count == 0 {
        return Ok(Vec::new());
    }

    let mut total = 0.0f64;
    let mut leading: Vec<CoverageCandidate<'a>> = Vec::with_capacity(maximum_count.min(nodes.len()));
    for (offset, &node) in nodes.iter().enumerate() {
        check_every_256(offset, check)?;
        let node_value = value(node);
        if node_value <= 0 {
            continue;
        }
        total += node_value as f64;
        let candidate = CoverageCandidate {
            node,
            value: node_value,
        };
        let insertion_index = leading
            .iter()
            .position(|existing| coverage_ranks_before(&candidate, existing))
            .unwrap_or(leading.len());
        if leading.len() < maximum_count {
            leading.insert(insertion_index, candidate);
        } else if insertion_index < leading.len() {
            leading.insert(insertion_index, candidate);
            leading.pop();
        }
    }
    if total <= 0.0 {
        return Ok(Vec::new());
    }
    let target = total * coverage_target;
    let mut represented = 0.0f64;
    let mut selected = Vec::new();
    for entry in &leading {
        check()?;
        // `guard represented < target else { break }`: NaN also stops.
        if represented.partial_cmp(&target) != Some(Ordering::Less) {
            break;
        }
        selected.push(entry.node.id.as_str());
        represented += entry.value as f64;
    }
    Ok(selected)
}

/// A small recursive projection intended for the Significant UI. Hidden
/// siblings are represented by one synthetic remainder instead of retaining
/// thousands of invisible descendants.
/// Swift `ScanComparisonChangeTreeNode.ID`: a path, or the remainder group
/// of a parent for a set of change kinds. Typed, so a folder named `root`
/// or `other` can never share an ID with a remainder.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ScanComparisonChangeTreeNodeId {
    Path(String),
    Remainder {
        parent_path: Option<String>,
        change_kinds: BTreeSet<ScanComparisonChangeKind>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScanComparisonChangeTreeNode {
    pub id: ScanComparisonChangeTreeNodeId,
    pub relative_path: String,
    pub name: String,
    pub increased_allocated_size: i64,
    pub reclaimed_allocated_size: i64,
    pub allocated_delta: i64,
    pub affected_count: usize,
    pub moved_count: usize,
    pub before_node: Option<FileNodeRecord>,
    pub after_node: Option<FileNodeRecord>,
    pub direct_change_kind: Option<ScanComparisonChangeKind>,
    pub is_directory: bool,
    pub is_remainder: bool,
    pub grouped_affected_count: usize,
    pub children: Option<Vec<ScanComparisonChangeTreeNode>>,
}

impl ScanComparisonChangeTreeNode {
    /// The projection of `aggregate` restricted to `change_kinds`.
    #[must_use]
    pub fn new(
        aggregate: &ScanComparisonAggregateChange,
        change_kinds: &HashSet<ScanComparisonChangeKind>,
        children: Vec<Self>,
    ) -> Self {
        let increased_allocated_size = aggregate.increased_allocated_size_for(change_kinds);
        let reclaimed_allocated_size = aggregate.reclaimed_allocated_size_for(change_kinds);
        Self {
            id: ScanComparisonChangeTreeNodeId::Path(aggregate.id.clone()),
            relative_path: aggregate.relative_path.clone(),
            name: aggregate.name.clone(),
            increased_allocated_size,
            reclaimed_allocated_size,
            allocated_delta: increased_allocated_size - reclaimed_allocated_size,
            affected_count: change_kinds
                .iter()
                .map(|kind| aggregate.change_count(*kind))
                .sum(),
            moved_count: if change_kinds.contains(&ScanComparisonChangeKind::Moved) {
                aggregate.moved_count
            } else {
                0
            },
            before_node: aggregate.before_node.clone(),
            after_node: aggregate.after_node.clone(),
            direct_change_kind: aggregate.direct_change_kind,
            is_directory: aggregate.is_directory(),
            is_remainder: false,
            grouped_affected_count: children.iter().map(|child| child.grouped_affected_count).sum(),
            children: if children.is_empty() { None } else { Some(children) },
        }
    }

    /// One node standing for `hidden_nodes` ("Other smaller changes").
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn remainder<'a>(
        parent_path: Option<&str>,
        change_kinds: &HashSet<ScanComparisonChangeKind>,
        hidden_nodes: impl IntoIterator<Item = &'a ScanComparisonAggregateChange>,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Self, Cancelled> {
        let mut affected_count = 0usize;
        let mut increased_allocated_size = 0i64;
        let mut reclaimed_allocated_size = 0i64;
        let mut moved_count = 0usize;
        let includes_moved = change_kinds.contains(&ScanComparisonChangeKind::Moved);
        for (offset, node) in hidden_nodes.into_iter().enumerate() {
            check_every_256(offset, &mut check)?;
            for kind in change_kinds {
                affected_count += node.change_count(*kind);
                increased_allocated_size = saturating_add(
                    increased_allocated_size,
                    node.increased_allocated_size_by_kind
                        .get(kind)
                        .copied()
                        .unwrap_or(0),
                );
                reclaimed_allocated_size = saturating_add(
                    reclaimed_allocated_size,
                    node.reclaimed_allocated_size_by_kind
                        .get(kind)
                        .copied()
                        .unwrap_or(0),
                );
            }
            if includes_moved {
                moved_count += node.moved_count;
            }
        }
        Ok(Self {
            id: ScanComparisonChangeTreeNodeId::Remainder {
                parent_path: parent_path.map(str::to_owned),
                change_kinds: change_kinds.iter().copied().collect(),
            },
            relative_path: parent_path.unwrap_or("").to_owned(),
            name: "Other smaller changes".to_owned(),
            increased_allocated_size,
            reclaimed_allocated_size,
            allocated_delta: increased_allocated_size - reclaimed_allocated_size,
            affected_count,
            moved_count,
            before_node: None,
            after_node: None,
            direct_change_kind: None,
            is_directory: false,
            is_remainder: true,
            grouped_affected_count: affected_count,
            children: None,
        })
    }

    /// Swift `fileURL`.
    #[must_use]
    pub fn file_path(&self) -> Option<&str> {
        self.after_node
            .as_ref()
            .or(self.before_node.as_ref())
            .map(|node| node.path.as_str())
    }

    /// This node or the first descendant (preorder) with `id`.
    #[must_use]
    pub fn node_with_id(&self, id: &ScanComparisonChangeTreeNodeId) -> Option<&Self> {
        if &self.id == id {
            return Some(self);
        }
        self.children
            .iter()
            .flatten()
            .find_map(|child| child.node_with_id(id))
    }
}

/// The Significant view of a change tree for one set of change kinds.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanComparisonChangeTreeProjection {
    pub roots: Vec<ScanComparisonChangeTreeNode>,
    pub change_kinds: HashSet<ScanComparisonChangeKind>,
    pub named_root_count: usize,
    pub hidden_root_count: usize,
    pub represented_impact: i64,
    pub total_impact: i64,
    pub grouped_affected_count: usize,
}

impl ScanComparisonChangeTreeProjection {
    /// Share of the total impact the named roots represent (1 when there is none).
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn represented_fraction(&self) -> f64 {
        if self.total_impact <= 0 {
            return 1.0;
        }
        self.represented_impact as f64 / self.total_impact as f64
    }

    /// The first node (preorder over roots) with `id`.
    #[must_use]
    pub fn node_with_id(&self, id: &ScanComparisonChangeTreeNodeId) -> Option<&ScanComparisonChangeTreeNode> {
        self.roots.iter().find_map(|root| root.node_with_id(id))
    }
}
