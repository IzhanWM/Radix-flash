//! Ports of `RadixCoreTests/WorkspaceNavigationModelTests.swift` and the
//! Discard Pile state tests of `RadixCoreTests/TrashFlowControllerTests.swift`.
//!
//! The Swift `WorkspaceNavigationModel` applies one `WorkspaceNavigationState`
//! transition per call and publishes it only when the state changed. The
//! [`Model`] helper below does the same with [`NavigationState`], counting
//! publications in place of a Combine subscriber. Its asynchronous table load
//! is driven by hand with `completing_table_load` / `failing_table_load`.

use std::collections::{HashMap, HashSet};

use radix_core::discard::{DiscardPileHistory, DiscardPileState, Mark};
use radix_core::navigation::{BrowserContent, BrowserRefreshId, NavigationState, TableMaterialization};
use radix_core::snapshot::{ScanSnapshot, ScanTarget, SnapshotSpec, now};
use radix_core::store::FileTreeStore;
use radix_core::text::swift_string_cmp;
use radix_core::{DirectorySpec, FileNodeRecord, RecordSpec, Timestamp};

// MARK: - Fixtures

/// Swift `Date.distantPast` (seconds since the reference date).
const DISTANT_PAST: Timestamp = Timestamp::from_reference_seconds(-63_114_076_800.0);

fn make_test_file_node(id: &str, name: &str, size: i64) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: name.to_owned(),
        is_directory: false,
        allocated_size: size,
        logical_size: size,
        descendant_file_count: 1,
        ..RecordSpec::default()
    })
}

fn make_test_directory_node(id: &str, name: &str, children: &[&FileNodeRecord]) -> FileNodeRecord {
    FileNodeRecord::directory(
        DirectorySpec {
            id: id.to_owned(),
            path: id.to_owned(),
            name: name.to_owned(),
            last_modified: None,
            file_identity: None,
            link_count: 1,
            is_package: false,
            is_accessible: true,
        },
        children.iter().copied(),
    )
}

fn store(root: &FileNodeRecord, entries: &[(&FileNodeRecord, Vec<&FileNodeRecord>)]) -> FileTreeStore {
    let children_by_id: HashMap<String, Vec<FileNodeRecord>> = entries
        .iter()
        .map(|(parent, children)| (parent.id.clone(), children.iter().map(|&c| c.clone()).collect()))
        .collect();
    FileTreeStore::from_children(root.clone(), &children_by_id)
}

fn make_test_snapshot(root: &FileNodeRecord, tree_store: FileTreeStore) -> ScanSnapshot {
    ScanSnapshot::new(SnapshotSpec::new(
        ScanTarget::from_path(&root.path, None, None),
        tree_store,
        now(),
        Some(now()),
        Vec::new(),
        true,
    ))
}

/// A copy of `snapshot` (same ID and metadata) with another tree.
fn snapshot_with_tree(snapshot: &ScanSnapshot, tree_store: FileTreeStore) -> ScanSnapshot {
    ScanSnapshot::new(SnapshotSpec {
        id: Some(snapshot.id),
        target: snapshot.target.clone(),
        tree_store,
        started_at: snapshot.started_at,
        tree_read_started_at: None,
        finished_at: snapshot.finished_at,
        scan_warnings: snapshot.scan_warnings.clone(),
        is_complete: snapshot.is_complete,
        scan_options: snapshot.scan_options.clone(),
        volume_capacity: None,
        source: snapshot.source.clone(),
        incremental_checkpoint: None,
        preserving_expansions_from: None,
    })
}

fn ids(nodes: &[FileNodeRecord]) -> Vec<&str> {
    nodes.iter().map(|node| node.id.as_str()).collect()
}

fn set(values: &[&str]) -> HashSet<String> {
    values.iter().map(|&value| value.to_owned()).collect()
}

struct NavigationFixture {
    root: FileNodeRecord,
    docs: FileNodeRecord,
    cache: FileNodeRecord,
    doc_file: FileNodeRecord,
    cache_file: FileNodeRecord,
    root_file: FileNodeRecord,
    snapshot: ScanSnapshot,
}

fn make_navigation_fixture(root_id: &str) -> NavigationFixture {
    let doc_file = make_test_file_node(&format!("{root_id}/docs/report.txt"), "report.txt", 20);
    let cache_file = make_test_file_node(&format!("{root_id}/cache/item.db"), "item.db", 12);
    let root_file = make_test_file_node(&format!("{root_id}/readme.txt"), "readme.txt", 5);
    let docs = make_test_directory_node(&format!("{root_id}/docs"), "docs", &[&doc_file]);
    let cache = make_test_directory_node(&format!("{root_id}/cache"), "cache", &[&cache_file]);
    let root = make_test_directory_node(root_id, "root", &[&docs, &cache, &root_file]);
    let tree_store = store(
        &root,
        &[
            (&root, vec![&docs, &cache, &root_file]),
            (&docs, vec![&doc_file]),
            (&cache, vec![&cache_file]),
        ],
    );
    let snapshot = make_test_snapshot(&root, tree_store);
    NavigationFixture {
        root,
        docs,
        cache,
        doc_file,
        cache_file,
        root_file,
        snapshot,
    }
}

fn large_fixture() -> (Vec<FileNodeRecord>, ScanSnapshot) {
    let files: Vec<FileNodeRecord> = (0..600)
        .map(|index| make_test_file_node(&format!("/large/file-{index}"), &format!("file-{index}"), 1))
        .collect();
    let refs: Vec<&FileNodeRecord> = files.iter().collect();
    let root = make_test_directory_node("/large", "large", &refs);
    let snapshot = make_test_snapshot(&root, store(&root, &[(&root, refs.clone())]));
    (files, snapshot)
}

// MARK: - Model driver

/// Mirrors `WorkspaceNavigationModel`: every action applies one state
/// transition and publishes it only when the state changed.
struct Model {
    state: NavigationState,
    /// Number of publications (Swift `$state.dropFirst()` subscriber count).
    published: usize,
    /// The snapshot last handed to the model, for `refresh_table_nodes`.
    context: Option<ScanSnapshot>,
}

impl Model {
    fn new() -> Self {
        Self {
            state: NavigationState::empty(),
            published: 0,
            context: None,
        }
    }

    /// Swift `makeConfiguredNavigationModel`.
    fn configured(fixture: &NavigationFixture) -> Self {
        let mut model = Self::new();
        model.reconcile_after_snapshot_applied(Some(&fixture.snapshot));
        model
    }

    fn publish(&mut self, next: NavigationState) {
        if next != self.state {
            self.state = next;
            self.published += 1;
        }
    }

    fn update_scan_context(&mut self, snapshot: Option<&ScanSnapshot>, load_table_nodes_immediately: bool) {
        self.context = snapshot.cloned();
        let next = self
            .state
            .applying_scan_context(snapshot, load_table_nodes_immediately);
        self.publish(next);
    }

    fn reconcile_after_snapshot_applied(&mut self, snapshot: Option<&ScanSnapshot>) {
        self.context = snapshot.cloned();
        let next = self.state.reconciling_after_snapshot_applied(snapshot);
        self.publish(next);
    }

    /// Swift `refreshTableNodesForCurrentContext` (`state.refreshedTableState()`).
    fn refresh_table_nodes(&mut self) {
        let next = self.state.refreshing_table_state();
        self.publish(next);
    }

    fn reset(&mut self) {
        self.publish(NavigationState::empty());
    }

    fn select(&mut self, node_id: Option<&str>) {
        let next = self.state.selecting(node_id);
        self.publish(next);
    }

    fn select_many(&mut self, node_ids: &HashSet<String>, primary_node_id: Option<&str>) {
        let next = self.state.selecting_many(node_ids, primary_node_id);
        self.publish(next);
    }

    fn select_and_focus(&mut self, node_id: &str) {
        let next = self.state.selecting_and_focusing(node_id);
        self.publish(next);
    }

    fn reveal(&mut self, node_id: &str) {
        let next = self.state.revealing(node_id);
        self.publish(next);
    }

    fn set_focused_node_id(&mut self, node_id: Option<&str>) {
        let next = self.state.setting_focused_node_id(node_id);
        self.publish(next);
    }

    fn focus(&mut self, node_id: Option<&str>) {
        let next = self.state.focusing(node_id, true);
        self.publish(next);
    }

    fn clear_selection(&mut self) {
        let next = self.state.selecting(None);
        self.publish(next);
    }

    fn navigate_back(&mut self) {
        let next = self.state.navigating_back();
        self.publish(next);
    }

    fn navigate_forward(&mut self) {
        let next = self.state.navigating_forward();
        self.publish(next);
    }

    fn navigate_to_parent(&mut self) {
        let next = self.state.navigating_to_parent();
        self.publish(next);
    }

    fn reset_focus_to_root(&mut self) {
        let next = self.state.resetting_focus_to_root();
        self.publish(next);
    }

    /// The pending table load the Swift model would start, if any.
    fn pending_load(&self) -> Option<(u64, String)> {
        match self.state.table_materialization() {
            TableMaterialization::Loading {
                tree_content_id,
                directory_id,
            } => Some((*tree_content_id, directory_id.clone())),
            _ => None,
        }
    }

    /// Finishes a table load with the children the loader reads from the store.
    fn complete_load(&mut self, load: &(u64, String), tree_store: &FileTreeStore) {
        let nodes = tree_store.children(Some(&load.1)).into_iter().cloned().collect();
        let next = self.state.completing_table_load(load.0, &load.1, nodes);
        self.publish(next);
    }

    fn fail_load(&mut self, load: &(u64, String)) {
        let next = self.state.failing_table_load(load.0, &load.1);
        self.publish(next);
    }

    // Swift model properties.

    fn selected_node_id(&self) -> Option<&str> {
        self.state.selected_node_id.as_deref()
    }

    fn focused_node_id(&self) -> Option<&str> {
        self.state.focused_node_id.as_deref()
    }

    fn table_node_ids(&self) -> Vec<&str> {
        ids(self.state.table_nodes())
    }

    fn is_loading_table_nodes(&self) -> bool {
        self.state.table_materialization().pending_directory().is_some()
    }

    fn current_focus_node(&self) -> Option<&FileNodeRecord> {
        let store = self.state.tree_store()?;
        self.focused_node_id()
            .and_then(|id| store.node_by_id(id))
            .or_else(|| Some(store.root()))
    }

    fn current_focus_node_parent(&self) -> Option<&FileNodeRecord> {
        let focus = self.current_focus_node()?;
        self.state.tree_store()?.parent(&focus.id)
    }

    fn selected_node(&self) -> Option<&FileNodeRecord> {
        self.state.tree_store()?.node_by_id(self.selected_node_id()?)
    }

    fn selected_node_ids(&self) -> Vec<&str> {
        let selected = &self.state.selected_node_ids;
        let Some(store) = self.state.tree_store() else {
            return Vec::new();
        };
        if selected.len() == 1 {
            return selected
                .iter()
                .filter_map(|id| store.node_by_id(id))
                .map(|node| node.id.as_str())
                .collect();
        }
        let mut result: Vec<&str> = self
            .state
            .table_nodes()
            .iter()
            .filter(|node| selected.contains(&node.id))
            .map(|node| node.id.as_str())
            .collect();
        let mut rest: Vec<&String> = selected
            .iter()
            .filter(|id| !result.contains(&id.as_str()))
            .collect();
        rest.sort_by(|lhs, rhs| swift_string_cmp(lhs, rhs));
        result.extend(
            rest.into_iter()
                .filter_map(|id| store.node_by_id(id))
                .map(|node| node.id.as_str()),
        );
        result
    }

    fn breadcrumb_node_ids(&self) -> Vec<&str> {
        self.state.tree_store().map_or_else(Vec::new, |store| {
            store
                .path_to(self.focused_node_id())
                .into_iter()
                .map(|node| node.id.as_str())
                .collect()
        })
    }

    fn can_navigate_back(&self) -> bool {
        !self.state.focus_back_stack.is_empty()
    }

    fn can_navigate_forward(&self) -> bool {
        !self.state.focus_forward_stack.is_empty()
    }

    fn can_navigate_to_parent(&self) -> bool {
        self.current_focus_node_parent().is_some()
    }

    fn is_focused_at_root(&self) -> bool {
        let Some(root_id) = self.state.tree_store().map(|store| store.root().id.as_str()) else {
            return true;
        };
        self.focused_node_id().unwrap_or(root_id) == root_id
    }

    fn browser_content(&self) -> BrowserContent {
        BrowserContent::new(&self.state, HashSet::new())
    }

    fn refresh_id(&self) -> BrowserRefreshId {
        self.browser_content().refresh_id
    }
}

// MARK: - WorkspaceNavigationModelTests

fn removed_focus_returns_to_nearest_retained_ancestor(remove_parent: bool) {
    let leaf = make_test_directory_node("/home/Projects/app/cache", "cache", &[]);
    let app = make_test_directory_node("/home/Projects/app", "app", &[&leaf]);
    let projects = make_test_directory_node("/home/Projects", "Projects", &[&app]);
    let root = make_test_directory_node("/home", "Home", &[&projects]);
    let mut model = Model::new();
    model.reconcile_after_snapshot_applied(Some(&make_test_snapshot(
        &root,
        store(
            &root,
            &[
                (&root, vec![&projects]),
                (&projects, vec![&app]),
                (&app, vec![&leaf]),
            ],
        ),
    )));
    model.focus(Some(&leaf.id));
    let updated_app = make_test_directory_node(&app.id, &app.name, &[]);
    let updated_projects_children: Vec<&FileNodeRecord> =
        if remove_parent { vec![] } else { vec![&updated_app] };
    let updated_projects = make_test_directory_node(&projects.id, &projects.name, &updated_projects_children);
    let updated_root = make_test_directory_node(&root.id, &root.name, &[&updated_projects]);
    model.reconcile_after_snapshot_applied(Some(&make_test_snapshot(
        &updated_root,
        store(
            &updated_root,
            &[
                (&root, vec![&updated_projects]),
                (&projects, updated_projects_children.clone()),
            ],
        ),
    )));
    let expected = if remove_parent { &projects.id } else { &app.id };
    assert_eq!(model.focused_node_id(), Some(expected.as_str()));
}

#[test]
fn removed_focus_returns_to_nearest_retained_ancestor_when_parent_is_kept() {
    removed_focus_returns_to_nearest_retained_ancestor(false);
}

#[test]
fn removed_focus_returns_to_nearest_retained_ancestor_when_parent_is_removed() {
    removed_focus_returns_to_nearest_retained_ancestor(true);
}

#[test]
fn large_directory_loads_in_background_and_ignores_superseded_result() {
    let (files, snapshot) = large_fixture();
    let mut model = Model::new();
    model.update_scan_context(Some(&snapshot), true);
    assert!(model.is_loading_table_nodes());
    assert!(model.state.table_nodes().is_empty());
    let first_load = model.pending_load().expect("first request");
    // Selection and same-context refreshes must not restart pending work.
    model.select(Some(&files[0].id));
    model.refresh_table_nodes();
    assert_eq!(model.pending_load().as_ref(), Some(&first_load));

    model.reset();
    model.complete_load(&first_load, &snapshot.tree_store);
    assert!(!model.is_loading_table_nodes());
    assert!(model.state.table_nodes().is_empty());

    model.update_scan_context(Some(&snapshot), true);
    let second_load = model.pending_load().expect("second request");
    model.complete_load(&second_load, &snapshot.tree_store);
    assert!(!model.is_loading_table_nodes());
    assert_eq!(model.state.table_nodes(), files.as_slice());
}

#[test]
fn failed_large_directory_load_can_be_requested_again() {
    let (files, snapshot) = large_fixture();
    let mut model = Model::new();
    model.update_scan_context(Some(&snapshot), true);
    let first_load = model.pending_load().expect("first request");
    model.fail_load(&first_load);
    assert!(!model.is_loading_table_nodes());
    assert!(model.state.table_nodes().is_empty());

    model.refresh_table_nodes();
    assert!(model.is_loading_table_nodes());
    let second_load = model.pending_load().expect("second request");
    model.complete_load(&second_load, &snapshot.tree_store);
    assert!(!model.is_loading_table_nodes());
    assert_eq!(model.state.table_nodes(), files.as_slice());
}

#[test]
fn explicitly_deferred_large_directory_waits_for_refresh() {
    let (files, snapshot) = large_fixture();
    let mut model = Model::new();
    model.update_scan_context(Some(&snapshot), false);
    assert!(!model.is_loading_table_nodes());
    assert!(model.pending_load().is_none());
    assert!(model.state.table_nodes().is_empty());
    model.refresh_table_nodes();
    let load = model.pending_load().expect("request after refresh");
    model.complete_load(&load, &snapshot.tree_store);
    assert!(!model.is_loading_table_nodes());
    assert_eq!(model.state.table_nodes(), files.as_slice());
}

#[test]
fn selecting_valid_and_invalid_nodes() {
    let fixture = make_navigation_fixture("/root");
    let mut model = Model::configured(&fixture);

    assert!(model.selected_node_ids().is_empty());

    model.select(Some(&fixture.doc_file.id));
    assert_eq!(model.selected_node_id(), Some(fixture.doc_file.id.as_str()));
    assert_eq!(model.state.selected_node_ids, set(&[&fixture.doc_file.id]));
    assert_eq!(
        model.selected_node().map(|n| n.id.as_str()),
        Some(fixture.doc_file.id.as_str())
    );
    assert_eq!(model.selected_node_ids(), vec![fixture.doc_file.id.as_str()]);
    assert_eq!(
        model.state.selected_ancestor_ids,
        set(&[&fixture.root.id, &fixture.docs.id, &fixture.doc_file.id])
    );

    model.select(Some("/missing"));
    assert_eq!(model.selected_node_id(), None);
    assert!(model.state.selected_node_ids.is_empty());
    assert!(model.selected_node_ids().is_empty());
    assert!(model.state.selected_ancestor_ids.is_empty());

    model.select(Some(&fixture.cache.id));
    assert_eq!(model.selected_node_id(), Some(fixture.cache.id.as_str()));
    assert_eq!(model.selected_node_ids(), vec![fixture.cache.id.as_str()]);
    assert_eq!(
        model.state.selected_ancestor_ids,
        set(&[&fixture.root.id, &fixture.cache.id])
    );

    model.select(None);
    assert_eq!(model.selected_node_id(), None);
    assert!(model.selected_node_ids().is_empty());
    assert!(model.state.selected_ancestor_ids.is_empty());
}

#[test]
fn selecting_multiple_nodes_keeps_primary_selection() {
    let fixture = make_navigation_fixture("/root");
    let mut model = Model::configured(&fixture);

    model.select_many(
        &set(&[&fixture.cache.id, &fixture.root_file.id]),
        Some(&fixture.root_file.id),
    );

    assert_eq!(model.selected_node_id(), Some(fixture.root_file.id.as_str()));
    assert_eq!(
        model.state.selected_node_ids,
        set(&[&fixture.cache.id, &fixture.root_file.id])
    );
    assert_eq!(
        model.selected_node_ids(),
        vec![fixture.cache.id.as_str(), fixture.root_file.id.as_str()]
    );
    assert_eq!(
        model.state.selected_ancestor_ids,
        set(&[&fixture.root.id, &fixture.root_file.id])
    );

    model.focus(Some(&fixture.docs.id));

    assert_eq!(model.selected_node_id(), None);
    assert!(model.state.selected_node_ids.is_empty());
    assert!(model.state.selected_ancestor_ids.is_empty());
}

#[test]
fn focusing_nodes_preserves_history() {
    let fixture = make_navigation_fixture("/root");
    let mut model = Model::configured(&fixture);

    assert_eq!(model.focused_node_id(), Some(fixture.root.id.as_str()));
    assert_eq!(
        model.current_focus_node().map(|n| n.id.as_str()),
        Some(fixture.root.id.as_str())
    );
    assert_eq!(
        model.table_node_ids(),
        vec![
            fixture.docs.id.as_str(),
            fixture.cache.id.as_str(),
            fixture.root_file.id.as_str()
        ]
    );
    assert!(!model.can_navigate_back());

    model.focus(Some(&fixture.docs.id));

    assert_eq!(model.focused_node_id(), Some(fixture.docs.id.as_str()));
    assert_eq!(
        model.current_focus_node().map(|n| n.id.as_str()),
        Some(fixture.docs.id.as_str())
    );
    assert_eq!(
        model.breadcrumb_node_ids(),
        vec![fixture.root.id.as_str(), fixture.docs.id.as_str()]
    );
    assert_eq!(model.table_node_ids(), vec![fixture.doc_file.id.as_str()]);
    assert!(model.can_navigate_back());
    assert!(!model.can_navigate_forward());

    model.focus(Some("/missing"));
    assert_eq!(model.focused_node_id(), Some(fixture.docs.id.as_str()));
}

#[test]
fn back_and_forward_navigation() {
    let fixture = make_navigation_fixture("/root");
    let mut model = Model::configured(&fixture);
    let root_rows = vec![
        fixture.docs.id.as_str(),
        fixture.cache.id.as_str(),
        fixture.root_file.id.as_str(),
    ];

    model.focus(Some(&fixture.docs.id));
    model.focus(Some(&fixture.cache.id));

    assert_eq!(model.focused_node_id(), Some(fixture.cache.id.as_str()));
    assert!(model.can_navigate_back());
    assert!(!model.can_navigate_forward());

    model.navigate_back();
    assert_eq!(model.focused_node_id(), Some(fixture.docs.id.as_str()));
    assert_eq!(
        model.current_focus_node().map(|n| n.id.as_str()),
        Some(fixture.docs.id.as_str())
    );
    assert_eq!(model.table_node_ids(), vec![fixture.doc_file.id.as_str()]);
    assert!(model.can_navigate_back());
    assert!(model.can_navigate_forward());

    model.navigate_back();
    assert_eq!(model.focused_node_id(), Some(fixture.root.id.as_str()));
    assert_eq!(
        model.current_focus_node().map(|n| n.id.as_str()),
        Some(fixture.root.id.as_str())
    );
    assert_eq!(model.table_node_ids(), root_rows);
    assert!(!model.can_navigate_back());
    assert!(model.can_navigate_forward());

    model.navigate_forward();
    assert_eq!(model.focused_node_id(), Some(fixture.docs.id.as_str()));
    assert_eq!(
        model.current_focus_node().map(|n| n.id.as_str()),
        Some(fixture.docs.id.as_str())
    );
    assert_eq!(model.table_node_ids(), vec![fixture.doc_file.id.as_str()]);
    assert!(model.can_navigate_back());
    assert!(model.can_navigate_forward());
}

#[test]
fn navigate_to_parent_records_history() {
    let fixture = make_navigation_fixture("/root");
    let mut model = Model::configured(&fixture);

    assert!(!model.can_navigate_to_parent());
    assert!(model.current_focus_node_parent().is_none());

    model.focus(Some(&fixture.docs.id));
    model.select(Some(&fixture.doc_file.id));

    assert!(model.can_navigate_to_parent());
    assert_eq!(
        model.current_focus_node_parent().map(|n| n.id.as_str()),
        Some(fixture.root.id.as_str())
    );

    model.navigate_to_parent();

    assert_eq!(model.focused_node_id(), Some(fixture.root.id.as_str()));
    assert_eq!(
        model.current_focus_node().map(|n| n.id.as_str()),
        Some(fixture.root.id.as_str())
    );
    assert!(model.current_focus_node_parent().is_none());
    assert!(!model.can_navigate_to_parent());
    assert_eq!(model.selected_node_id(), Some(fixture.doc_file.id.as_str()));
    assert_eq!(
        model.table_node_ids(),
        vec![
            fixture.docs.id.as_str(),
            fixture.cache.id.as_str(),
            fixture.root_file.id.as_str()
        ]
    );
    assert!(model.can_navigate_back());
    assert!(!model.can_navigate_forward());

    model.navigate_back();
    assert_eq!(model.focused_node_id(), Some(fixture.docs.id.as_str()));
}

#[test]
fn reset_focus_to_root_clears_selection_and_records_history() {
    let fixture = make_navigation_fixture("/root");
    let mut model = Model::configured(&fixture);

    model.focus(Some(&fixture.docs.id));
    model.select(Some(&fixture.doc_file.id));

    model.reset_focus_to_root();

    assert_eq!(model.focused_node_id(), Some(fixture.root.id.as_str()));
    assert_eq!(model.selected_node_id(), None);
    assert!(model.state.selected_ancestor_ids.is_empty());
    assert_eq!(
        model.table_node_ids(),
        vec![
            fixture.docs.id.as_str(),
            fixture.cache.id.as_str(),
            fixture.root_file.id.as_str()
        ]
    );
    assert!(model.is_focused_at_root());
    assert!(model.can_navigate_back());

    model.navigate_back();
    assert_eq!(model.focused_node_id(), Some(fixture.docs.id.as_str()));
}

#[test]
fn focus_publishes_single_coherent_state() {
    let fixture = make_navigation_fixture("/root");
    let mut model = Model::configured(&fixture);

    model.focus(Some(&fixture.docs.id));
    model.select(Some(&fixture.doc_file.id));

    let published_before = model.published;
    model.focus(Some(&fixture.cache.id));

    assert_eq!(model.published - published_before, 1);
    let state = &model.state;
    assert_eq!(state.focused_node_id.as_deref(), Some(fixture.cache.id.as_str()));
    assert_eq!(state.selected_node_id, None);
    assert!(state.selected_ancestor_ids.is_empty());
    assert_eq!(
        model.breadcrumb_node_ids(),
        vec![fixture.root.id.as_str(), fixture.cache.id.as_str()]
    );
    assert_eq!(ids(state.table_nodes()), vec![fixture.cache_file.id.as_str()]);
    model.navigate_back();
    assert_eq!(model.focused_node_id(), Some(fixture.docs.id.as_str()));
}

#[test]
fn select_and_focus_publishes_single_coherent_state() {
    let fixture = make_navigation_fixture("/root");
    let mut model = Model::configured(&fixture);
    let published_before = model.published;

    model.select_and_focus(&fixture.docs.id);

    assert_eq!(model.published - published_before, 1);
    let state = &model.state;
    assert_eq!(state.selected_node_id.as_deref(), Some(fixture.docs.id.as_str()));
    assert_eq!(state.focused_node_id.as_deref(), Some(fixture.docs.id.as_str()));
    assert_eq!(
        state.selected_ancestor_ids,
        set(&[&fixture.root.id, &fixture.docs.id])
    );
    assert_eq!(ids(state.table_nodes()), vec![fixture.doc_file.id.as_str()]);
    model.navigate_back();
    assert_eq!(model.focused_node_id(), Some(fixture.root.id.as_str()));
}

#[test]
fn reveal_file_focuses_containing_folder_and_selects_node() {
    let fixture = make_navigation_fixture("/root");
    let mut model = Model::configured(&fixture);
    let published_before = model.published;

    model.reveal(&fixture.doc_file.id);

    assert_eq!(model.published - published_before, 1);
    let state = &model.state;
    assert_eq!(state.focused_node_id.as_deref(), Some(fixture.docs.id.as_str()));
    assert_eq!(
        state.selected_node_id.as_deref(),
        Some(fixture.doc_file.id.as_str())
    );
    assert_eq!(ids(state.table_nodes()), vec![fixture.doc_file.id.as_str()]);
    model.navigate_back();
    assert_eq!(model.focused_node_id(), Some(fixture.root.id.as_str()));
}

#[test]
fn selection_publishes_ancestors_without_refreshing_browser_rows() {
    let fixture = make_navigation_fixture("/root");
    let mut model = Model::configured(&fixture);
    let initial_refresh_id = model.refresh_id();
    let initial_table_node_ids: Vec<String> = model.table_node_ids().into_iter().map(str::to_owned).collect();

    let published_before = model.published;
    model.select(Some(&fixture.doc_file.id));

    assert_eq!(model.published - published_before, 1);
    assert_eq!(model.selected_node_id(), Some(fixture.doc_file.id.as_str()));
    assert_eq!(
        model.state.selected_ancestor_ids,
        set(&[&fixture.root.id, &fixture.docs.id, &fixture.doc_file.id])
    );
    assert_eq!(model.refresh_id(), initial_refresh_id);
    assert_eq!(model.table_node_ids(), initial_table_node_ids);

    let published_before = model.published;
    model.clear_selection();

    assert_eq!(model.published - published_before, 1);
    assert_eq!(model.selected_node_id(), None);
    assert!(model.state.selected_ancestor_ids.is_empty());
    assert_eq!(model.refresh_id(), initial_refresh_id);
    assert_eq!(model.table_node_ids(), initial_table_node_ids);
}

#[test]
fn table_state_tracks_root_fallback_and_focused_files() {
    let fixture = make_navigation_fixture("/root");
    let mut model = Model::configured(&fixture);
    let root_rows = vec![
        fixture.docs.id.as_str(),
        fixture.cache.id.as_str(),
        fixture.root_file.id.as_str(),
    ];

    model.set_focused_node_id(None);

    assert_eq!(model.focused_node_id(), None);
    assert_eq!(
        model.current_focus_node().map(|n| n.id.as_str()),
        Some(fixture.root.id.as_str())
    );
    assert_eq!(model.table_node_ids(), root_rows);

    let root_content_id = model.browser_content().content_id;
    model.set_focused_node_id(Some(&fixture.root_file.id));

    assert_eq!(model.table_node_ids(), root_rows);
    assert_ne!(model.browser_content().content_id, root_content_id);

    model.set_focused_node_id(Some(&fixture.doc_file.id));

    assert_eq!(model.focused_node_id(), Some(fixture.doc_file.id.as_str()));
    assert_eq!(
        model.current_focus_node().map(|n| n.id.as_str()),
        Some(fixture.doc_file.id.as_str())
    );
    assert_eq!(model.table_node_ids(), vec![fixture.doc_file.id.as_str()]);
}

#[test]
fn deferred_table_refresh_changes_browser_content_when_rows_change() {
    let fixture = make_navigation_fixture("/root");
    let mut model = Model::new();
    let root_rows = vec![
        fixture.docs.id.as_str(),
        fixture.cache.id.as_str(),
        fixture.root_file.id.as_str(),
    ];

    model.update_scan_context(Some(&fixture.snapshot), false);

    let deferred_content = model.browser_content();
    assert!(model.state.table_nodes().is_empty());

    model.refresh_table_nodes();

    assert_eq!(model.table_node_ids(), root_rows);
    assert_ne!(model.refresh_id(), deferred_content.refresh_id);

    let loaded_content = model.browser_content();

    model.refresh_table_nodes();

    assert_eq!(model.refresh_id(), loaded_content.refresh_id);

    model.update_scan_context(Some(&fixture.snapshot), false);

    assert!(model.state.table_nodes().is_empty());
    assert_ne!(model.refresh_id(), loaded_content.refresh_id);

    model.refresh_table_nodes();

    assert_eq!(model.table_node_ids(), root_rows);
}

#[test]
fn same_snapshot_id_publishes_updated_folder_sizes() {
    let fixture = make_navigation_fixture("/root");
    let mut model = Model::configured(&fixture);
    let initial_refresh_id = model.refresh_id();

    let updated_doc_file = make_test_file_node(&fixture.doc_file.id, &fixture.doc_file.name, 80);
    let updated_docs = make_test_directory_node(&fixture.docs.id, &fixture.docs.name, &[&updated_doc_file]);
    let updated_root = make_test_directory_node(
        &fixture.root.id,
        &fixture.root.name,
        &[&updated_docs, &fixture.cache, &fixture.root_file],
    );
    let updated_store = store(
        &updated_root,
        &[
            (
                &updated_root,
                vec![&updated_docs, &fixture.cache, &fixture.root_file],
            ),
            (&updated_docs, vec![&updated_doc_file]),
            (&fixture.cache, vec![&fixture.cache_file]),
        ],
    );
    let updated_snapshot = snapshot_with_tree(&fixture.snapshot, updated_store);

    let published_before = model.published;
    model.update_scan_context(Some(&updated_snapshot), true);

    assert_eq!(model.published - published_before, 1);
    assert_ne!(model.refresh_id(), initial_refresh_id);
    assert_eq!(
        model.table_node_ids(),
        vec![
            updated_docs.id.as_str(),
            fixture.cache.id.as_str(),
            fixture.root_file.id.as_str()
        ]
    );
    assert_eq!(
        model.state.table_nodes().first().map(|n| n.allocated_size),
        Some(80)
    );
    assert_eq!(
        model.current_focus_node().map(|n| n.allocated_size),
        Some(updated_root.allocated_size)
    );
}

#[test]
fn snapshot_reconciliation_publishes_single_coherent_state() {
    let fixture = make_navigation_fixture("/root");
    let replacement = make_navigation_fixture("/replacement");
    let mut model = Model::configured(&fixture);

    model.focus(Some(&fixture.docs.id));
    model.select(Some(&fixture.doc_file.id));
    assert!(model.can_navigate_back());

    let published_before = model.published;
    model.reconcile_after_snapshot_applied(Some(&replacement.snapshot));

    assert_eq!(model.published - published_before, 1);
    let state = &model.state;
    assert_eq!(state.snapshot_id(), Some(replacement.snapshot.id));
    assert_eq!(
        state.focused_node_id.as_deref(),
        Some(replacement.root.id.as_str())
    );
    assert_eq!(state.selected_node_id, None);
    assert!(state.selected_ancestor_ids.is_empty());
    assert_eq!(
        ids(state.table_nodes()),
        vec![
            replacement.docs.id.as_str(),
            replacement.cache.id.as_str(),
            replacement.root_file.id.as_str()
        ]
    );
    assert_eq!(
        model.current_focus_node().map(|n| n.id.as_str()),
        Some(replacement.root.id.as_str())
    );
    assert!(!model.can_navigate_back());
    assert!(!model.can_navigate_forward());
}

#[test]
fn unchanged_scan_context_does_not_republish() {
    let fixture = make_navigation_fixture("/root");
    let mut model = Model::configured(&fixture);
    let published_before = model.published;

    model.update_scan_context(Some(&fixture.snapshot), true);
    model.reconcile_after_snapshot_applied(Some(&fixture.snapshot));
    model.refresh_table_nodes();

    assert_eq!(model.published, published_before);
}

// MARK: - TrashFlowControllerTests

fn make_pile(names: &[&str]) -> DiscardPileState {
    DiscardPileState::new(
        names
            .iter()
            .map(|name| {
                Mark::new(
                    make_test_file_node(&format!("/{name}"), name, 1),
                    None,
                    DISTANT_PAST,
                )
            })
            .collect(),
    )
}

fn node_ids(pile: &DiscardPileState) -> Vec<&str> {
    pile.node_ids().collect()
}

#[test]
fn discard_pile_removal_and_clear_restore_exact_ordered_batches() {
    let original = make_pile(&["first", "second", "third"]);
    let mut controller = DiscardPileHistory::new(original.clone());
    controller.remove_ids(&set(&["/first", "/third"]));
    assert_eq!(controller.current(), &make_pile(&["second"]));
    controller.undo();
    assert_eq!(controller.current(), &original);
    controller.redo();
    assert_eq!(controller.current(), &make_pile(&["second"]));
    controller.clear();
    assert!(controller.current().is_empty());
    controller.undo();
    assert_eq!(controller.current(), &make_pile(&["second"]));
    controller.redo();
    assert!(controller.current().is_empty());
}

#[test]
fn completed_direct_trash_move_prunes_only_moved_items() {
    let child = make_test_file_node("/selection/folder/child", "child", 1);
    let folder = make_test_directory_node("/selection/folder", "folder", &[&child]);
    let kept = make_test_file_node("/selection/kept", "kept", 1);
    let root = make_test_directory_node("/selection", "selection", &[&folder, &kept]);
    let tree_store = store(&root, &[(&root, vec![&folder, &kept]), (&folder, vec![&child])]);
    let snapshot = make_test_snapshot(&root, tree_store);
    let mut controller = DiscardPileHistory::default();
    let addition = controller
        .current()
        .adding(&[child.clone(), kept.clone()], &snapshot);
    controller.change(addition.pile, "Add");

    // `removeMovedDiscardPileNodes` replaces the pile when anything changed.
    if let Some(remaining) =
        controller
            .current()
            .removing_moved(std::slice::from_ref(&folder), Some(&snapshot), true)
    {
        controller.replace(remaining);
    }

    assert_eq!(node_ids(controller.current()), vec![kept.id.as_str()]);
}

#[test]
fn no_op_edits_keep_redo_and_new_edit_replaces_it() {
    let mut controller = DiscardPileHistory::default();
    let first = make_pile(&["first"]);
    controller.change(first.clone(), "Add");
    controller.change(first, "Duplicate");
    controller.remove_ids(&set(&["/unknown"]));
    controller.undo();
    assert!(controller.current().is_empty());
    assert!(!controller.can_undo());
    assert!(controller.can_redo());
    controller.clear();
    controller.remove_ids(&HashSet::new());
    assert!(controller.can_redo());
    controller.change(make_pile(&["second"]), "Add");
    assert!(!controller.can_redo());
    controller.undo();
    assert!(controller.current().is_empty());
}

#[test]
fn discard_pile_history_is_bounded_to_fifty_user_edits() {
    let mut controller = DiscardPileHistory::default();
    for count in 1..=60 {
        let names: Vec<String> = (1..=count).map(|n: i32| n.to_string()).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        controller.change(make_pile(&names), "Add");
    }
    let mut undo_count = 0;
    while controller.can_undo() {
        controller.undo();
        undo_count += 1;
    }
    assert_eq!(undo_count, 50);
    assert_eq!(controller.current().node_ids().count(), 10);
    for _ in 0..50 {
        controller.redo();
    }
    assert_eq!(controller.current().node_ids().count(), 60);
}

#[test]
fn programmatic_pile_replacement_invalidates_history() {
    let mut controller = DiscardPileHistory::default();
    controller.change(make_pile(&["first"]), "Add");
    controller.undo();
    assert!(controller.can_redo());
    controller.replace(DiscardPileState::default());
    assert!(!controller.can_redo());
}
