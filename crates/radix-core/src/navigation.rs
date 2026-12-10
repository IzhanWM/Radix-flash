//! Port of `WorkspaceNavigationState` and `BrowserContent` (Swift
//! `WorkspaceNavigationModel.swift`): selection, focus with back/forward
//! history, and the browser table's current folder.
//!
//! Every transition returns a new state; the app's model (M6) owns one and
//! publishes changes.

use std::cmp::Ordering;
use std::collections::HashSet;

use crate::record::FileNodeRecord;
use crate::snapshot::{ScanSnapshot, SnapshotId};
use crate::store::FileTreeStore;
use crate::text::swift_string_cmp;

/// Table content ID with no snapshot and no focus.
pub const EMPTY_TABLE_CONTENT_ID: &str = "no-snapshot|no-focus";

/// Folders with more children than this load their table rows asynchronously.
pub const IMMEDIATE_TABLE_CHILD_LIMIT: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TableSource {
    tree_content_id: u64,
    directory_id: String,
}

/// Whether the table rows for the current folder are loaded.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum TableMaterialization {
    #[default]
    Unrequested,
    Loading {
        tree_content_id: u64,
        directory_id: String,
    },
    Loaded {
        tree_content_id: u64,
        directory_id: String,
    },
}

impl TableMaterialization {
    fn source(&self) -> Option<TableSource> {
        match self {
            Self::Unrequested => None,
            Self::Loading {
                tree_content_id,
                directory_id,
            }
            | Self::Loaded {
                tree_content_id,
                directory_id,
            } => Some(TableSource {
                tree_content_id: *tree_content_id,
                directory_id: directory_id.clone(),
            }),
        }
    }

    /// The folder being loaded, if loading.
    #[must_use]
    pub fn pending_directory(&self) -> Option<&str> {
        match self {
            Self::Loading { directory_id, .. } => Some(directory_id),
            _ => None,
        }
    }
}

/// The snapshot ID and tree the browser shows.
#[derive(Clone, Debug)]
pub struct BrowserSource {
    pub snapshot_id: SnapshotId,
    pub tree_store: FileTreeStore,
}

impl BrowserSource {
    #[must_use]
    pub fn of(snapshot: &ScanSnapshot) -> Self {
        Self {
            snapshot_id: snapshot.id,
            tree_store: snapshot.tree_store.clone(),
        }
    }
}

/// Selection, focus history and table rows of the workspace.
#[derive(Clone, Debug, Default)]
pub struct NavigationState {
    source: Option<BrowserSource>,
    pub selected_node_id: Option<String>,
    pub selected_node_ids: HashSet<String>,
    pub focused_node_id: Option<String>,
    pub focus_back_stack: Vec<String>,
    pub focus_forward_stack: Vec<String>,
    table_nodes: Vec<FileNodeRecord>,
    table_content_id: String,
    table_content_revision: u64,
    pub selected_ancestor_ids: HashSet<String>,
    table_materialization: TableMaterialization,
}

impl PartialEq for NavigationState {
    fn eq(&self, other: &Self) -> bool {
        self.snapshot_id() == other.snapshot_id()
            && self.tree_store().map(FileTreeStore::content_id)
                == other.tree_store().map(FileTreeStore::content_id)
            && self.selected_node_id == other.selected_node_id
            && self.selected_node_ids == other.selected_node_ids
            && self.focused_node_id == other.focused_node_id
            && self.focus_back_stack == other.focus_back_stack
            && self.focus_forward_stack == other.focus_forward_stack
            && self.table_content_id == other.table_content_id
            && self.table_content_revision == other.table_content_revision
            && self.table_materialization == other.table_materialization
            && self.selected_ancestor_ids == other.selected_ancestor_ids
    }
}

/// Swift `UUID.uuidString`: uppercase, hyphenated.
fn uuid_string(id: SnapshotId) -> String {
    uuid::Uuid::from_u128(id).hyphenated().to_string().to_uppercase()
}

impl NavigationState {
    /// No snapshot, nothing selected or focused.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            table_content_id: EMPTY_TABLE_CONTENT_ID.to_owned(),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn snapshot_id(&self) -> Option<SnapshotId> {
        self.source.as_ref().map(|source| source.snapshot_id)
    }

    #[must_use]
    pub fn tree_store(&self) -> Option<&FileTreeStore> {
        self.source.as_ref().map(|source| &source.tree_store)
    }

    /// Rows of the current folder (empty while loading a large folder).
    #[must_use]
    pub fn table_nodes(&self) -> &[FileNodeRecord] {
        &self.table_nodes
    }

    /// `"<snapshot UUID>|<focus ID>"`, identifying what the table shows.
    #[must_use]
    pub fn table_content_id(&self) -> &str {
        &self.table_content_id
    }

    /// Bumped whenever the rows change.
    #[must_use]
    pub const fn table_content_revision(&self) -> u64 {
        self.table_content_revision
    }

    #[must_use]
    pub const fn table_materialization(&self) -> &TableMaterialization {
        &self.table_materialization
    }

    fn has_node(&self, id: &str) -> bool {
        self.tree_store()
            .is_some_and(|store| store.node_by_id(id).is_some())
    }

    fn resolved_focus_node(&self) -> Option<&FileNodeRecord> {
        let store = self.tree_store()?;
        self.focused_node_id
            .as_deref()
            .and_then(|id| store.node_by_id(id))
            .or_else(|| Some(store.root()))
    }

    /// Switches to `snapshot`, keeping references that still exist and
    /// focusing the root when nothing is focused.
    #[must_use]
    pub fn applying_scan_context(
        &self,
        snapshot: Option<&ScanSnapshot>,
        load_table_nodes_immediately: bool,
    ) -> Self {
        let mut next = self.clone();
        next.source = snapshot.map(BrowserSource::of);
        let Some(snapshot) = snapshot else {
            next.selected_node_id = None;
            next.selected_node_ids.clear();
            next.focused_node_id = None;
            next.focus_back_stack.clear();
            next.focus_forward_stack.clear();
            return next.refreshed_derived_state(true);
        };
        next.clear_missing_navigation_references();
        if next.focused_node_id.is_none() {
            next.focused_node_id = Some(snapshot.root().id.clone());
        }
        next.refreshed_derived_state(load_table_nodes_immediately)
    }

    /// Applies an updated snapshot of the same scan: history is cleared, and
    /// a focus that disappeared moves to its nearest surviving ancestor.
    #[must_use]
    pub fn reconciling_after_snapshot_applied(&self, snapshot: Option<&ScanSnapshot>) -> Self {
        let mut next = self.clone();
        next.source = snapshot.map(BrowserSource::of);
        next.focus_back_stack.clear();
        next.focus_forward_stack.clear();
        let Some(snapshot) = snapshot else {
            next.selected_node_id = None;
            next.selected_node_ids.clear();
            next.focused_node_id = None;
            return next.refreshed_derived_state(true);
        };
        let tree = &snapshot.tree_store;
        let focus_missing = next
            .focused_node_id
            .as_deref()
            .is_none_or(|id| tree.node_by_id(id).is_none());
        if focus_missing {
            let mut ancestor = self.focused_node_id.clone();
            while let Some(missing) = ancestor.as_deref() {
                if tree.node_by_id(missing).is_some() {
                    break;
                }
                ancestor = self
                    .tree_store()
                    .and_then(|old| old.parent_id(missing))
                    .map(str::to_owned);
            }
            next.focused_node_id = Some(ancestor.unwrap_or_else(|| snapshot.root().id.clone()));
        }
        next.clear_missing_selection_references();
        next.refreshed_derived_state(true)
    }

    /// Selects one node (or nothing when `node_id` is unknown).
    #[must_use]
    pub fn selecting(&self, node_id: Option<&str>) -> Self {
        let mut next = self.clone();
        match node_id.filter(|id| self.has_node(id)) {
            Some(id) => {
                next.selected_node_id = Some(id.to_owned());
                next.selected_node_ids = HashSet::from([id.to_owned()]);
            }
            None => {
                next.selected_node_id = None;
                next.selected_node_ids.clear();
            }
        }
        next.refreshed_selection_state()
    }

    /// Selects several nodes, keeping the primary when possible.
    #[must_use]
    pub fn selecting_many(&self, node_ids: &HashSet<String>, primary_node_id: Option<&str>) -> Self {
        let Some(store) = self.tree_store() else {
            return self.selecting(None);
        };
        let valid: HashSet<String> = node_ids
            .iter()
            .filter(|id| store.node_by_id(id).is_some())
            .cloned()
            .collect();
        if valid.is_empty() {
            return self.selecting(None);
        }
        let mut next = self.clone();
        next.selected_node_id = match primary_node_id.filter(|id| valid.contains(*id)) {
            Some(primary) => Some(primary.to_owned()),
            None => match &self.selected_node_id {
                Some(current) if valid.contains(current) => Some(current.clone()),
                _ => next.first_selected_id(&valid),
            },
        };
        next.selected_node_ids = valid;
        next.refreshed_selection_state()
    }

    fn push_focus(&mut self, target: &str) {
        if self.focused_node_id.as_deref() != Some(target) {
            if let Some(current) = self.focused_node_id.take() {
                self.focus_back_stack.push(current);
            }
            self.focus_forward_stack.clear();
            self.focused_node_id = Some(target.to_owned());
        }
    }

    /// Selects `node_id` and focuses it, recording history.
    #[must_use]
    pub fn selecting_and_focusing(&self, node_id: &str) -> Self {
        if !self.has_node(node_id) {
            return self.selecting(None);
        }
        let mut next = self.clone();
        next.selected_node_id = Some(node_id.to_owned());
        next.selected_node_ids = HashSet::from([node_id.to_owned()]);
        next.push_focus(node_id);
        next.refreshed_derived_state(true)
    }

    /// Focuses the parent of `node_id` and selects it, recording history.
    #[must_use]
    pub fn revealing(&self, node_id: &str) -> Self {
        let Some(store) = self
            .tree_store()
            .filter(|store| store.node_by_id(node_id).is_some())
        else {
            return self.selecting(None);
        };
        let target = store.parent_id(node_id).unwrap_or(node_id).to_owned();
        let mut next = self.clone();
        next.push_focus(&target);
        next.selected_node_id = Some(node_id.to_owned());
        next.selected_node_ids = HashSet::from([node_id.to_owned()]);
        next.refreshed_derived_state(true)
    }

    /// Sets the focus without recording history (`None` clears it).
    #[must_use]
    pub fn setting_focused_node_id(&self, node_id: Option<&str>) -> Self {
        match node_id {
            None => {
                let mut next = self.clone();
                next.focused_node_id = None;
                next.refreshed_derived_state(true)
            }
            Some(id) => self.focusing(Some(id), false),
        }
    }

    /// Focuses `node_id`, optionally recording history, and clears a
    /// selection outside the new focus.
    #[must_use]
    pub fn focusing(&self, node_id: Option<&str>, record_history: bool) -> Self {
        let Some(id) = node_id.filter(|id| self.has_node(id) && self.focused_node_id.as_deref() != Some(*id))
        else {
            return self.clone();
        };
        let mut next = self.clone();
        if record_history && let Some(current) = next.focused_node_id.take() {
            next.focus_back_stack.push(current);
            next.focus_forward_stack.clear();
        }
        next.focused_node_id = Some(id.to_owned());
        next.clear_selection_if_needed(id);
        next.refreshed_derived_state(true)
    }

    /// Goes back in focus history.
    #[must_use]
    pub fn navigating_back(&self) -> Self {
        let mut next = self.clone();
        let Some(previous) = next.focus_back_stack.pop().filter(|id| self.has_node(id)) else {
            return self.clone();
        };
        if let Some(current) = next.focused_node_id.take() {
            next.focus_forward_stack.push(current);
        }
        next.clear_selection_if_needed(&previous);
        next.focused_node_id = Some(previous);
        next.refreshed_derived_state(true)
    }

    /// Goes forward in focus history.
    #[must_use]
    pub fn navigating_forward(&self) -> Self {
        let mut next = self.clone();
        let Some(target) = next.focus_forward_stack.pop().filter(|id| self.has_node(id)) else {
            return self.clone();
        };
        if let Some(current) = next.focused_node_id.take() {
            next.focus_back_stack.push(current);
        }
        next.clear_selection_if_needed(&target);
        next.focused_node_id = Some(target);
        next.refreshed_derived_state(true)
    }

    /// Drops history entries equal to the focus or inside `excluded_node_ids`.
    #[must_use]
    pub fn reconciling_focus_history(&self, excluded_node_ids: &HashSet<String>) -> Self {
        let Some(store) = self.tree_store() else {
            return self.clone();
        };
        let excluded = store.prepared_node_set(excluded_node_ids.iter());
        let keep = |id: &String| {
            Some(id.as_str()) != self.focused_node_id.as_deref()
                && !store.is_node_or_descendant(id, &excluded)
        };
        let mut next = self.clone();
        next.focus_back_stack = self
            .focus_back_stack
            .iter()
            .filter(|id| keep(id))
            .cloned()
            .collect();
        next.focus_forward_stack = self
            .focus_forward_stack
            .iter()
            .filter(|id| keep(id))
            .cloned()
            .collect();
        next
    }

    /// Focuses the parent of the focused node.
    #[must_use]
    pub fn navigating_to_parent(&self) -> Self {
        let Some(focus) = self.resolved_focus_node() else {
            return self.clone();
        };
        let Some(parent) = self.tree_store().and_then(|store| store.parent_id(&focus.id)) else {
            return self.clone();
        };
        let parent = parent.to_owned();
        self.focusing(Some(&parent), true)
    }

    /// Focuses the root and clears the selection.
    #[must_use]
    pub fn resetting_focus_to_root(&self) -> Self {
        let Some(root_id) = self.tree_store().map(|store| store.root().id.clone()) else {
            return self.clone();
        };
        let mut next = self.focusing(Some(&root_id), true);
        next.selected_node_id = None;
        next.selected_node_ids.clear();
        next.refreshed_selection_state()
    }

    fn clear_missing_navigation_references(&mut self) {
        if self.source.is_none() {
            return;
        }
        self.clear_missing_selection_references();
        if self
            .focused_node_id
            .as_deref()
            .is_some_and(|id| !self.has_node(id))
        {
            self.focused_node_id = None;
        }
        let store = self.tree_store().cloned();
        if let Some(store) = store {
            self.focus_back_stack.retain(|id| store.node_by_id(id).is_some());
            self.focus_forward_stack
                .retain(|id| store.node_by_id(id).is_some());
        }
    }

    fn clear_missing_selection_references(&mut self) {
        let Some(store) = self.tree_store().cloned() else {
            self.selected_node_id = None;
            self.selected_node_ids.clear();
            return;
        };
        self.selected_node_ids.retain(|id| store.node_by_id(id).is_some());
        match &self.selected_node_id {
            Some(id) if store.node_by_id(id).is_some() => {
                self.selected_node_ids.insert(id.clone());
            }
            _ => self.selected_node_id = None,
        }
        if self.selected_node_id.is_none() {
            self.selected_node_id = self.first_selected_id(&self.selected_node_ids);
        }
    }

    fn clear_selection_if_needed(&mut self, focus_id: &str) {
        let Some(selected) = &self.selected_node_id else {
            return;
        };
        if selected == focus_id
            || self
                .tree_store()
                .is_some_and(|store| store.is_ancestor(focus_id, selected))
        {
            return;
        }
        self.selected_node_id = None;
        self.selected_node_ids.clear();
    }

    fn refreshed_derived_state(&self, load_table_nodes_immediately: bool) -> Self {
        self.refreshed_selection_state()
            .refreshed_table_state(load_table_nodes_immediately)
    }

    fn refreshed_selection_state(&self) -> Self {
        let mut next = self.clone();
        let Some(store) = self.tree_store() else {
            next.selected_node_id = None;
            next.selected_node_ids.clear();
            next.selected_ancestor_ids.clear();
            return next;
        };
        next.selected_ancestor_ids = match &next.selected_node_id {
            Some(id) => store
                .path_to(Some(id))
                .into_iter()
                .map(|node| node.id.clone())
                .collect(),
            None => HashSet::new(),
        };
        next
    }

    fn refreshed_table_state(&self, load_nodes: bool) -> Self {
        let mut next = self.clone();
        let focus = self.resolved_focus_node().cloned();
        next.table_content_id = format!(
            "{}|{}",
            self.snapshot_id()
                .map_or_else(|| "no-snapshot".to_owned(), uuid_string),
            focus.as_ref().map_or("no-focus", |node| node.id.as_str())
        );
        let directory = match (load_nodes, self.tree_store(), &focus) {
            (true, Some(store), Some(focus)) => {
                if focus.is_directory {
                    Some(focus.clone())
                } else {
                    store.parent(&focus.id).cloned()
                }
            }
            _ => None,
        };
        let (Some(store), Some(directory)) = (self.tree_store(), directory) else {
            next.table_materialization = TableMaterialization::Unrequested;
            next.replace_table_nodes(Vec::new());
            return next;
        };
        let source = TableSource {
            tree_content_id: store.content_id(),
            directory_id: directory.id.clone(),
        };
        if self.table_materialization.source().as_ref() == Some(&source) {
            return next;
        }
        if store.child_count(Some(&directory.id)) > IMMEDIATE_TABLE_CHILD_LIMIT {
            next.table_materialization = TableMaterialization::Loading {
                tree_content_id: source.tree_content_id,
                directory_id: source.directory_id,
            };
            next.replace_table_nodes(Vec::new());
        } else {
            next.table_materialization = TableMaterialization::Loaded {
                tree_content_id: source.tree_content_id,
                directory_id: source.directory_id,
            };
            next.replace_table_nodes(store.children(Some(&directory.id)).into_iter().cloned().collect());
        }
        next
    }

    fn replace_table_nodes(&mut self, nodes: Vec<FileNodeRecord>) {
        if self.table_nodes != nodes {
            self.table_nodes = nodes;
            self.table_content_revision = self.table_content_revision.wrapping_add(1);
        }
    }

    /// The first table row among `node_ids`, else the smallest ID.
    fn first_selected_id(&self, node_ids: &HashSet<String>) -> Option<String> {
        if node_ids.is_empty() {
            return None;
        }
        self.table_nodes
            .iter()
            .find(|node| node_ids.contains(&node.id))
            .map(|node| node.id.clone())
            .or_else(|| {
                node_ids
                    .iter()
                    .min_by(|lhs, rhs| swift_string_cmp(lhs, rhs))
                    .cloned()
            })
    }

    /// Loads the rows of a large folder once its children are ready.
    /// Ignored unless the state is still loading that folder of that tree.
    #[must_use]
    pub fn completing_table_load(
        &self,
        tree_content_id: u64,
        directory_id: &str,
        nodes: Vec<FileNodeRecord>,
    ) -> Self {
        let TableMaterialization::Loading {
            tree_content_id: pending_tree,
            directory_id: pending_directory,
        } = &self.table_materialization
        else {
            return self.clone();
        };
        if *pending_tree != tree_content_id || pending_directory != directory_id {
            return self.clone();
        }
        let mut next = self.clone();
        next.table_materialization = TableMaterialization::Loaded {
            tree_content_id,
            directory_id: directory_id.to_owned(),
        };
        next.replace_table_nodes(nodes);
        next
    }
}

impl NavigationState {
    /// Recomputes the table rows for the current focus (Swift
    /// `refreshTableNodesForCurrentContext`).
    #[must_use]
    pub fn refreshing_table_state(&self) -> Self {
        self.refreshed_table_state(true)
    }

    /// Gives up a failed load of a large folder (back to unrequested).
    #[must_use]
    pub fn failing_table_load(&self, tree_content_id: u64, directory_id: &str) -> Self {
        let mut next = self.clone();
        if let TableMaterialization::Loading {
            tree_content_id: pending_tree,
            directory_id: pending_directory,
        } = &self.table_materialization
            && *pending_tree == tree_content_id
            && pending_directory == directory_id
        {
            next.table_materialization = TableMaterialization::Unrequested;
        }
        next
    }
}

/// What the browser table should show, with the key that changes whenever a
/// refresh is needed.
#[derive(Clone, Debug)]
pub struct BrowserContent {
    source: Option<BrowserSource>,
    pub nodes: Vec<FileNodeRecord>,
    pub content_id: String,
    pub hidden_node_ids: HashSet<String>,
    pub is_loading: bool,
    pub refresh_id: BrowserRefreshId,
}

/// Changes whenever the browser content must be recomputed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserRefreshId {
    snapshot_id: Option<SnapshotId>,
    tree_content_id: Option<u64>,
    content_id: String,
    revision: u64,
    materialization: TableMaterialization,
    hidden_node_ids: Vec<String>,
}

impl BrowserContent {
    /// The content for `state` with `hidden_node_ids` (such as the Discard Pile).
    #[must_use]
    pub fn new(state: &NavigationState, hidden_node_ids: HashSet<String>) -> Self {
        let mut sorted_hidden: Vec<String> = hidden_node_ids.iter().cloned().collect();
        sorted_hidden.sort_by(|lhs, rhs| swift_string_cmp(lhs, rhs).then_with(|| lhs.cmp(rhs)));
        Self {
            source: state.source.clone(),
            nodes: state.table_nodes.clone(),
            content_id: state.table_content_id.clone(),
            is_loading: state.table_materialization.pending_directory().is_some(),
            refresh_id: BrowserRefreshId {
                snapshot_id: state.snapshot_id(),
                tree_content_id: state.tree_store().map(FileTreeStore::content_id),
                content_id: state.table_content_id.clone(),
                revision: state.table_content_revision,
                materialization: state.table_materialization.clone(),
                hidden_node_ids: sorted_hidden,
            },
            hidden_node_ids,
        }
    }

    /// Nothing to show.
    #[must_use]
    pub fn empty() -> Self {
        Self::new(&NavigationState::empty(), HashSet::new())
    }

    #[must_use]
    pub fn snapshot_id(&self) -> Option<SnapshotId> {
        self.source.as_ref().map(|source| source.snapshot_id)
    }

    #[must_use]
    pub fn tree_store(&self) -> Option<&FileTreeStore> {
        self.source.as_ref().map(|source| &source.tree_store)
    }
}

/// Orders IDs as Swift `Set.min()` would pick the first.
#[must_use]
pub fn smallest_id<'a>(ids: impl IntoIterator<Item = &'a String>) -> Option<&'a String> {
    ids.into_iter()
        .min_by(|lhs, rhs| match swift_string_cmp(lhs, rhs) {
            Ordering::Equal => lhs.cmp(rhs),
            ordering => ordering,
        })
}
