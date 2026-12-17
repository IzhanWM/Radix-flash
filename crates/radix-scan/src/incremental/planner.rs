//! Swift `IncrementalRescanPlanner`: converts advisory file-system events
//! into conservative directory relists and subtree rescans that can be
//! spliced into a prior [`FileTreeStore`].

use std::collections::{HashMap, HashSet};

use radix_core::exclusion::ScanExclusionMatcher;
use radix_core::record::FileNodeRecord;
use radix_core::snapshot::ScanTarget;
use radix_core::store::FileTreeStore;

use super::history::{FileSystemEventFlags, FileSystemEventHistory, FileSystemEventRecord};
use crate::engine::IncrementalRescanFallbackReason;

/// What an incremental rescan has to do (Swift `IncrementalRescanPlan`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IncrementalRescanPlan {
    /// Scan the whole target again.
    FullScan(IncrementalRescanFallbackReason),
    /// Nothing relevant changed.
    NoChanges,
    /// Relist these directories (reusing unchanged child folders) and
    /// rescan these subtrees, all disjoint.
    Update {
        relist_directory_ids: Vec<String>,
        rescan_subtree_ids: Vec<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpdateKind {
    RelistDirectory,
    RescanSubtree,
}

/// Swift `IncrementalRescanPlanner`.
#[derive(Clone, Copy, Debug, Default)]
pub struct IncrementalRescanPlanner;

const MINIMUM_BROAD_WORK_ITEM_COUNT: usize = 32;

const MEMBERSHIP_CHANGES: FileSystemEventFlags = FileSystemEventFlags(
    FileSystemEventFlags::ITEM_CREATED.0
        | FileSystemEventFlags::ITEM_REMOVED.0
        | FileSystemEventFlags::ITEM_RENAMED.0,
);
const FILE_OR_SYMLINK: FileSystemEventFlags = FileSystemEventFlags(
    FileSystemEventFlags::ITEM_IS_FILE.0 | FileSystemEventFlags::ITEM_IS_SYMBOLIC_LINK.0,
);

impl IncrementalRescanPlanner {
    /// Swift `plan(history:target:treeStore:exclusionMatcher:includeHiddenFiles:relistingDirectoryPaths:)`.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn plan<S: AsRef<str>>(
        self,
        history: &FileSystemEventHistory,
        target: &ScanTarget,
        tree_store: &FileTreeStore,
        exclusion_matcher: Option<&ScanExclusionMatcher>,
        include_hidden_files: bool,
        relisting_directory_paths: &[S],
    ) -> IncrementalRescanPlan {
        let target_path = target.path.as_str();
        let mut ordered_candidate_node_ids: Vec<String> = Vec::new();
        let mut update_kind_by_node_id: HashMap<String, UpdateKind> = HashMap::new();
        let summaries = tree_store.summarized_allocations();

        for event in &history.events {
            if let Some(fallback) = fallback_reason(event.flags) {
                return IncrementalRescanPlan::FullScan(fallback);
            }

            let event_path = event.path.as_str();
            if !is_equal_to_or_descendant_of(event_path, target_path) {
                return IncrementalRescanPlan::FullScan(IncrementalRescanFallbackReason::EventOutsideTarget);
            }
            if event_path == target_path {
                return IncrementalRescanPlan::FullScan(IncrementalRescanFallbackReason::ChangedScanRoot);
            }
            let known_is_directory = if event.flags.contains(FileSystemEventFlags::ITEM_IS_DIRECTORY) {
                Some(true)
            } else if event.flags.intersects(FILE_OR_SYMLINK) {
                Some(false)
            } else {
                None
            };
            if exclusion_matcher.is_some_and(|matcher| {
                matcher.excludes_known_normalized_path_or_ancestor(
                    event_path,
                    target_path,
                    known_is_directory,
                    include_hidden_files,
                )
            }) {
                continue;
            }
            if event.flags.contains(FileSystemEventFlags::ITEM_CLONED) {
                return IncrementalRescanPlan::FullScan(
                    IncrementalRescanFallbackReason::CloneTopologyChanged,
                );
            }
            if event.flags.intersects(
                FileSystemEventFlags::ITEM_IS_HARD_LINK | FileSystemEventFlags::ITEM_IS_LAST_HARD_LINK,
            ) {
                return IncrementalRescanPlan::FullScan(
                    IncrementalRescanFallbackReason::SharedAllocationTopologyChanged,
                );
            }
            if event
                .flags
                .contains(FileSystemEventFlags::MUST_SCAN_SUBDIRECTORIES)
                && !summaries.is_empty()
            {
                // Coalesced changes can update an ordinary alias of a hidden member.
                return IncrementalRescanPlan::FullScan(
                    IncrementalRescanFallbackReason::SharedAllocationTopologyChanged,
                );
            }
            if let Some(existing_node) = tree_store.node_by_id(event_path) {
                if event.flags.intersects(
                    FileSystemEventFlags::ITEM_MODIFIED
                        | FileSystemEventFlags::ITEM_REMOVED
                        | FileSystemEventFlags::ITEM_RENAMED,
                ) && existing_node.clone_identity.is_some()
                {
                    return IncrementalRescanPlan::FullScan(
                        IncrementalRescanFallbackReason::CloneTopologyChanged,
                    );
                }
                if existing_node.is_directory
                    && summaries
                        .keys()
                        .any(|key| is_equal_to_or_descendant_of(key, event_path))
                {
                    return IncrementalRescanPlan::FullScan(
                        IncrementalRescanFallbackReason::SharedAllocationTopologyChanged,
                    );
                }
                if !existing_node.is_directory
                    && !existing_node.is_symbolic_link
                    && !existing_node.is_synthetic
                    && existing_node.link_count > 1
                {
                    return IncrementalRescanPlan::FullScan(
                        IncrementalRescanFallbackReason::SharedAllocationTopologyChanged,
                    );
                }
            }

            let candidate_path = initial_candidate_path(event, tree_store);
            let Some(matched_node) = materialized_directory(&candidate_path, target_path, tree_store) else {
                return IncrementalRescanPlan::FullScan(
                    IncrementalRescanFallbackReason::NoMaterializedAncestor,
                );
            };
            if matched_node.is_auto_summarized {
                return IncrementalRescanPlan::FullScan(
                    IncrementalRescanFallbackReason::AutoSummarizedBoundary,
                );
            }
            if let Some(summary) = summaries.get(&matched_node.id)
                && (known_is_directory != Some(false)
                    || summary.claims().summarized_member_paths().contains(event_path))
            {
                // A write or unlink can change an alias outside this package.
                return IncrementalRescanPlan::FullScan(
                    IncrementalRescanFallbackReason::SharedAllocationTopologyChanged,
                );
            }
            let update_kind = update_kind(event, matched_node);
            let is_new = !update_kind_by_node_id.contains_key(&matched_node.id);
            if is_new {
                ordered_candidate_node_ids.push(matched_node.id.clone());
            }
            if update_kind == UpdateKind::RescanSubtree || is_new {
                update_kind_by_node_id.insert(matched_node.id.clone(), update_kind);
            }
        }

        for directory_path in relisting_directory_paths.iter().map(AsRef::<str>::as_ref) {
            // Source parents can be outside a cached child scan. They must not
            // broaden that scan's scope or trigger unrelated filesystem work.
            if !is_equal_to_or_descendant_of(directory_path, target_path) {
                continue;
            }
            if exclusion_matcher.is_some_and(|matcher| {
                matcher.excludes_known_normalized_path_or_ancestor(
                    directory_path,
                    target_path,
                    Some(true),
                    include_hidden_files,
                )
            }) {
                continue;
            }
            let Some(matched_node) = materialized_directory(directory_path, target_path, tree_store) else {
                return IncrementalRescanPlan::FullScan(
                    IncrementalRescanFallbackReason::NoMaterializedAncestor,
                );
            };
            if matched_node.is_auto_summarized {
                return IncrementalRescanPlan::FullScan(
                    IncrementalRescanFallbackReason::AutoSummarizedBoundary,
                );
            }
            if !update_kind_by_node_id.contains_key(&matched_node.id) {
                ordered_candidate_node_ids.push(matched_node.id.clone());
                update_kind_by_node_id.insert(matched_node.id.clone(), UpdateKind::RelistDirectory);
            }
            if matched_node.is_package {
                update_kind_by_node_id.insert(matched_node.id.clone(), UpdateKind::RescanSubtree);
            }
        }

        let top_level_node_ids = tree_store.top_level_node_ids(&ordered_candidate_node_ids);
        if top_level_node_ids.is_empty() {
            return IncrementalRescanPlan::NoChanges;
        }

        let top_level_node_id_set: HashSet<&str> = top_level_node_ids.iter().map(String::as_str).collect();
        let mut roots_with_nested_updates: HashSet<&str> = HashSet::new();
        for candidate_id in &ordered_candidate_node_ids {
            if top_level_node_id_set.contains(candidate_id.as_str()) {
                continue;
            }
            let mut cursor = tree_store.parent_id(candidate_id);
            while let Some(ancestor_id) = cursor {
                if let Some(&root) = top_level_node_id_set.get(ancestor_id) {
                    roots_with_nested_updates.insert(root);
                    break;
                }
                cursor = tree_store.parent_id(ancestor_id);
            }
        }

        let mut relist_directory_ids: Vec<String> = Vec::new();
        let mut rescan_subtree_ids: Vec<String> = Vec::new();
        for node_id in &top_level_node_ids {
            let update_kind = if roots_with_nested_updates.contains(node_id.as_str()) {
                Some(UpdateKind::RescanSubtree)
            } else {
                update_kind_by_node_id.get(node_id).copied()
            };
            match update_kind {
                Some(UpdateKind::RelistDirectory) => relist_directory_ids.push(node_id.clone()),
                Some(UpdateKind::RescanSubtree) => {
                    if node_id == tree_store.root_id() || node_id == target_path {
                        return IncrementalRescanPlan::FullScan(
                            IncrementalRescanFallbackReason::ChangedScanRoot,
                        );
                    }
                    rescan_subtree_ids.push(node_id.clone());
                }
                None => {}
            }
        }
        let full_scan_work_threshold = (tree_store.node_count() / 2).max(MINIMUM_BROAD_WORK_ITEM_COUNT);
        let mut incremental_work_item_count = 0usize;
        for directory_id in &relist_directory_ids {
            incremental_work_item_count += tree_store.child_count(Some(directory_id)) + 1;
            if incremental_work_item_count >= full_scan_work_threshold {
                return IncrementalRescanPlan::FullScan(
                    IncrementalRescanFallbackReason::IncrementalWorkTooBroad,
                );
            }
        }
        for subtree_id in &rescan_subtree_ids {
            let remaining_work_item_count = full_scan_work_threshold - incremental_work_item_count;
            incremental_work_item_count +=
                tree_store.subtree_node_count(subtree_id, remaining_work_item_count);
            if incremental_work_item_count >= full_scan_work_threshold {
                return IncrementalRescanPlan::FullScan(
                    IncrementalRescanFallbackReason::IncrementalWorkTooBroad,
                );
            }
        }
        IncrementalRescanPlan::Update {
            relist_directory_ids,
            rescan_subtree_ids,
        }
    }
}

fn materialized_directory<'a>(
    path: &str,
    target_path: &str,
    tree_store: &'a FileTreeStore,
) -> Option<&'a FileNodeRecord> {
    let mut candidate_path = path.to_owned();
    while is_equal_to_or_descendant_of(&candidate_path, target_path) {
        if let Some(node) = tree_store.node_by_id(&candidate_path)
            && node.is_directory
        {
            return Some(node);
        }
        if candidate_path == target_path {
            break;
        }
        candidate_path = parent_path(&candidate_path);
    }
    None
}

fn update_kind(event: &FileSystemEventRecord, matched_node: &FileNodeRecord) -> UpdateKind {
    if event
        .flags
        .contains(FileSystemEventFlags::MUST_SCAN_SUBDIRECTORIES)
        || matched_node.is_package
    {
        return UpdateKind::RescanSubtree;
    }
    let changes_membership = event.flags.intersects(MEMBERSHIP_CHANGES);
    if event.flags.contains(FileSystemEventFlags::ITEM_IS_DIRECTORY) && !changes_membership {
        return UpdateKind::RescanSubtree;
    }
    if !changes_membership && !event.flags.intersects(FILE_OR_SYMLINK) && event.path == matched_node.id {
        return UpdateKind::RescanSubtree;
    }
    UpdateKind::RelistDirectory
}

fn fallback_reason(flags: FileSystemEventFlags) -> Option<IncrementalRescanFallbackReason> {
    if flags.contains(FileSystemEventFlags::USER_DROPPED) {
        return Some(IncrementalRescanFallbackReason::UserDroppedEvents);
    }
    if flags.contains(FileSystemEventFlags::KERNEL_DROPPED) {
        return Some(IncrementalRescanFallbackReason::KernelDroppedEvents);
    }
    if flags.contains(FileSystemEventFlags::EVENT_IDS_WRAPPED) {
        return Some(IncrementalRescanFallbackReason::EventIdsWrapped);
    }
    if flags.contains(FileSystemEventFlags::ROOT_CHANGED) {
        return Some(IncrementalRescanFallbackReason::WatchedRootChanged);
    }
    if flags.intersects(FileSystemEventFlags::VOLUME_MOUNTED | FileSystemEventFlags::VOLUME_UNMOUNTED) {
        return Some(IncrementalRescanFallbackReason::NestedVolumeChanged);
    }
    None
}

fn initial_candidate_path(event: &FileSystemEventRecord, tree_store: &FileTreeStore) -> String {
    if event
        .flags
        .contains(FileSystemEventFlags::MUST_SCAN_SUBDIRECTORIES)
    {
        return event.path.clone();
    }
    let is_directory = event.flags.contains(FileSystemEventFlags::ITEM_IS_DIRECTORY);
    let changes_membership = event.flags.intersects(MEMBERSHIP_CHANGES);
    if is_directory && !changes_membership {
        return event.path.clone();
    }
    if !event.flags.intersects(FILE_OR_SYMLINK)
        && tree_store
            .node_by_id(&event.path)
            .is_some_and(|node| node.is_directory)
        && !changes_membership
    {
        return event.path.clone();
    }
    parent_path(&event.path)
}

/// Swift's `parentPath(of:)`: everything before the last `/`, or `/`.
/// Unlike `URL`, a trailing slash is not trimmed first.
fn parent_path(path: &str) -> String {
    match path.rfind('/') {
        Some(0) | None => "/".to_owned(),
        Some(slash) => path[..slash].to_owned(),
    }
}

/// Swift `path(_:isEqualToOrDescendantOf:)`.
pub(crate) fn is_equal_to_or_descendant_of(path: &str, root_path: &str) -> bool {
    root_path == "/"
        || path == root_path
        || (path.len() > root_path.len()
            && path.starts_with(root_path)
            && path[root_path.len()..].starts_with('/'))
}

#[cfg(test)]
mod tests {
    use radix_core::record::{CloneIdentity, DirectorySpec, FileIdentity, RecordSpec};
    use radix_core::snapshot::{ScanIncrementalCheckpoint, now};

    use super::*;
    use crate::last_path_component;

    type Flags = FileSystemEventFlags;
    type Reason = IncrementalRescanFallbackReason;

    fn history(events: Vec<FileSystemEventRecord>) -> FileSystemEventHistory {
        FileSystemEventHistory {
            since: ScanIncrementalCheckpoint::new("volume", 10, now()),
            through: ScanIncrementalCheckpoint::new("volume", 100, now()),
            events,
        }
    }

    fn event(path: &str, flags: Flags) -> FileSystemEventRecord {
        FileSystemEventRecord::new(path, 20, flags)
    }

    fn directory_with_link_count(path: &str, children: &[FileNodeRecord], link_count: u64) -> FileNodeRecord {
        FileNodeRecord::directory(
            DirectorySpec {
                id: path.to_owned(),
                path: path.to_owned(),
                name: last_path_component(path).to_owned(),
                last_modified: None,
                file_identity: None,
                link_count,
                is_package: false,
                is_accessible: true,
            },
            children,
        )
    }

    fn directory(path: &str, children: &[FileNodeRecord]) -> FileNodeRecord {
        directory_with_link_count(path, children, 1)
    }

    fn file_with(
        path: &str,
        file_identity: Option<FileIdentity>,
        link_count: u64,
        clone_identity: Option<CloneIdentity>,
    ) -> FileNodeRecord {
        FileNodeRecord::new(RecordSpec {
            id: path.to_owned(),
            path: path.to_owned(),
            name: last_path_component(path).to_owned(),
            allocated_size: 1,
            logical_size: 1,
            descendant_file_count: 1,
            file_identity,
            link_count,
            clone_identity,
            ..RecordSpec::default()
        })
    }

    fn file(path: &str) -> FileNodeRecord {
        file_with(path, None, 1, None)
    }

    fn special_directory(path: &str, size: i64, files: i64, is_package: bool) -> FileNodeRecord {
        FileNodeRecord::new(RecordSpec {
            id: path.to_owned(),
            path: path.to_owned(),
            name: last_path_component(path).to_owned(),
            is_directory: true,
            allocated_size: size,
            logical_size: size,
            descendant_file_count: files,
            is_package,
            is_auto_summarized: !is_package,
            ..RecordSpec::default()
        })
    }

    fn store(root: &FileNodeRecord, children: Vec<(&FileNodeRecord, Vec<FileNodeRecord>)>) -> FileTreeStore {
        let children_by_id: HashMap<String, Vec<FileNodeRecord>> = children
            .into_iter()
            .map(|(parent, children)| (parent.id.clone(), children))
            .collect();
        FileTreeStore::from_children(root.clone(), &children_by_id)
    }

    fn scan_target() -> ScanTarget {
        ScanTarget::from_path("/scan", None, None)
    }

    struct Fixture {
        store: FileTreeStore,
        folder: FileNodeRecord,
        package: FileNodeRecord,
    }

    fn fixture() -> Fixture {
        let payload = file("/scan/folder/nested/payload.bin");
        let nested = directory("/scan/folder/nested", std::slice::from_ref(&payload));
        let folder = directory("/scan/folder", std::slice::from_ref(&nested));
        let package = special_directory("/scan/Tool.app", 10, 1, true);
        let auto_summary = special_directory("/scan/cache", 20, 2, false);
        let root_children = [folder.clone(), package.clone(), auto_summary];
        let root = directory("/scan", &root_children);
        let store = store(
            &root,
            vec![
                (&root, root_children.to_vec()),
                (&folder, vec![nested.clone()]),
                (&nested, vec![payload]),
            ],
        );
        Fixture {
            store,
            folder,
            package,
        }
    }

    fn plan(events: Vec<FileSystemEventRecord>, store: &FileTreeStore) -> IncrementalRescanPlan {
        IncrementalRescanPlanner.plan::<&str>(&history(events), &scan_target(), store, None, true, &[])
    }

    fn forced_plan(
        events: Vec<FileSystemEventRecord>,
        store: &FileTreeStore,
        matcher: Option<&ScanExclusionMatcher>,
        paths: &[&str],
    ) -> IncrementalRescanPlan {
        IncrementalRescanPlanner.plan(&history(events), &scan_target(), store, matcher, true, paths)
    }

    fn update(relist: &[&str], rescan: &[&str]) -> IncrementalRescanPlan {
        IncrementalRescanPlan::Update {
            relist_directory_ids: relist.iter().map(|id| (*id).to_owned()).collect(),
            rescan_subtree_ids: rescan.iter().map(|id| (*id).to_owned()).collect(),
        }
    }

    #[test]
    fn events_and_forced_relists_keep_the_scan_namespace() {
        let folder = directory("/private/var/tmp", &[]);
        let parent = directory("/private/var", std::slice::from_ref(&folder));
        let root = directory("/private", std::slice::from_ref(&parent));
        let store = store(
            &root,
            vec![(&root, vec![parent.clone()]), (&parent, vec![folder.clone()])],
        );
        let target = ScanTarget::from_path("/private", None, None);
        let modified = event(&folder.id, Flags::ITEM_MODIFIED | Flags::ITEM_IS_DIRECTORY);
        let removed = event(
            &format!("{}/removed", folder.id),
            Flags::ITEM_REMOVED | Flags::ITEM_IS_FILE,
        );
        let none: &[&str] = &[];
        assert_eq!(
            IncrementalRescanPlanner.plan(&history(vec![modified]), &target, &store, None, true, none),
            update(&[], &[&folder.id])
        );
        assert_eq!(
            IncrementalRescanPlanner.plan(&history(vec![removed]), &target, &store, None, true, none),
            update(&[&folder.id], &[])
        );
        assert_eq!(
            IncrementalRescanPlanner.plan(
                &history(vec![]),
                &target,
                &store,
                None,
                true,
                &[folder.id.as_str()]
            ),
            update(&[&folder.id], &[])
        );
    }

    #[test]
    fn file_event_relists_containing_directory() {
        let fixture = fixture();
        let plan = plan(
            vec![event(
                "/scan/folder/new.txt",
                Flags::ITEM_CREATED | Flags::ITEM_IS_FILE,
            )],
            &fixture.store,
        );
        assert_eq!(plan, update(&[&fixture.folder.id], &[]));
    }

    #[test]
    fn root_level_file_event_relists_scan_root() {
        let fixture = fixture();
        let plan = plan(
            vec![event("/scan/new.txt", Flags::ITEM_CREATED | Flags::ITEM_IS_FILE)],
            &fixture.store,
        );
        assert_eq!(plan, update(&[fixture.store.root_id()], &[]));
    }

    #[test]
    fn disjoint_relist_and_subtree_rescan_share_one_plan() {
        let fixture = fixture();
        let plan = plan(
            vec![
                event("/scan/folder/new.txt", Flags::ITEM_CREATED | Flags::ITEM_IS_FILE),
                event(
                    "/scan/Tool.app/Contents/MacOS/Tool",
                    Flags::ITEM_MODIFIED | Flags::ITEM_IS_FILE,
                ),
            ],
            &fixture.store,
        );
        assert_eq!(plan, update(&[&fixture.folder.id], &[&fixture.package.id]));
    }

    #[test]
    fn ancestor_relist_with_nested_update_falls_back_at_scan_root() {
        let fixture = fixture();
        let plan = plan(
            vec![
                event("/scan/new.txt", Flags::ITEM_CREATED | Flags::ITEM_IS_FILE),
                event("/scan/folder/new.txt", Flags::ITEM_CREATED | Flags::ITEM_IS_FILE),
            ],
            &fixture.store,
        );
        assert_eq!(plan, IncrementalRescanPlan::FullScan(Reason::ChangedScanRoot));
    }

    #[test]
    fn broad_relist_plan_falls_back_to_full_scan() {
        let directories: Vec<FileNodeRecord> = (0..32)
            .map(|index| directory(&format!("/scan/directory-{index}"), &[]))
            .collect();
        let root = directory("/scan", &directories);
        let store = store(&root, vec![(&root, directories.clone())]);
        let events = directories
            .iter()
            .map(|directory| {
                event(
                    &format!("{}/new.txt", directory.id),
                    Flags::ITEM_CREATED | Flags::ITEM_IS_FILE,
                )
            })
            .collect();
        assert_eq!(
            plan(events, &store),
            IncrementalRescanPlan::FullScan(Reason::IncrementalWorkTooBroad)
        );
    }

    #[test]
    fn single_broad_subtree_falls_back_to_full_scan() {
        let changed_files: Vec<FileNodeRecord> = (0..40)
            .map(|index| file(&format!("/scan/changed/file-{index}.dat")))
            .collect();
        let changed = directory("/scan/changed", &changed_files);
        let mut root_children = vec![changed.clone()];
        root_children.extend((0..20).map(|index| file(&format!("/scan/padding-{index}.dat"))));
        let root = directory("/scan", &root_children);
        let store = store(
            &root,
            vec![(&root, root_children.clone()), (&changed, changed_files.clone())],
        );
        let plan = plan(
            vec![event(
                &changed.id,
                Flags::MUST_SCAN_SUBDIRECTORIES | Flags::ITEM_IS_DIRECTORY,
            )],
            &store,
        );
        assert_eq!(
            plan,
            IncrementalRescanPlan::FullScan(Reason::IncrementalWorkTooBroad)
        );
    }

    #[test]
    fn nested_events_coalesce_to_top_level_changed_subtree() {
        let fixture = fixture();
        let plan = plan(
            vec![
                event(
                    "/scan/folder",
                    Flags::MUST_SCAN_SUBDIRECTORIES | Flags::ITEM_IS_DIRECTORY,
                ),
                event(
                    "/scan/folder/nested/payload.bin",
                    Flags::ITEM_MODIFIED | Flags::ITEM_IS_FILE,
                ),
            ],
            &fixture.store,
        );
        assert_eq!(plan, update(&[], &[&fixture.folder.id]));
    }

    #[test]
    fn many_disjoint_events_remain_independent_relists_below_broad_work_threshold() {
        let directories: Vec<FileNodeRecord> = (0..128)
            .map(|index| directory(&format!("/scan/directory-{index}"), &[]))
            .collect();
        let mut root_children = directories.clone();
        root_children.extend((0..512).map(|index| file(&format!("/scan/padding-{index}.dat"))));
        let root = directory("/scan", &root_children);
        let store = store(&root, vec![(&root, root_children.clone())]);
        let events = directories
            .iter()
            .map(|directory| {
                event(
                    &format!("{}/new.txt", directory.id),
                    Flags::ITEM_CREATED | Flags::ITEM_IS_FILE,
                )
            })
            .collect();
        let ids: Vec<&str> = directories
            .iter()
            .map(|directory| directory.id.as_str())
            .collect();
        assert_eq!(plan(events, &store), update(&ids, &[]));
    }

    #[test]
    fn dropped_root_and_mount_events_require_full_scan() {
        let fixture = fixture();
        let cases = [
            (Flags::USER_DROPPED, Reason::UserDroppedEvents),
            (Flags::KERNEL_DROPPED, Reason::KernelDroppedEvents),
            (Flags::EVENT_IDS_WRAPPED, Reason::EventIdsWrapped),
            (Flags::ROOT_CHANGED, Reason::WatchedRootChanged),
            (Flags::VOLUME_MOUNTED, Reason::NestedVolumeChanged),
            (Flags::ITEM_CLONED, Reason::CloneTopologyChanged),
        ];
        for (flags, expected) in cases {
            assert_eq!(
                plan(vec![event("/scan/folder", flags)], &fixture.store),
                IncrementalRescanPlan::FullScan(expected),
                "{flags:?}"
            );
        }
    }

    #[test]
    fn changing_existing_clone_member_requires_full_scan() {
        let clone = file_with(
            "/scan/folder/clone.bin",
            None,
            1,
            Some(CloneIdentity {
                device: 1,
                clone_id: 42,
            }),
        );
        let folder = directory("/scan/folder", std::slice::from_ref(&clone));
        let root = directory("/scan", std::slice::from_ref(&folder));
        let store = store(
            &root,
            vec![(&root, vec![folder.clone()]), (&folder, vec![clone.clone()])],
        );
        for flags in [
            Flags::ITEM_MODIFIED | Flags::ITEM_IS_FILE,
            Flags::ITEM_REMOVED | Flags::ITEM_IS_FILE,
            Flags::ITEM_RENAMED | Flags::ITEM_IS_FILE,
        ] {
            assert_eq!(
                plan(vec![event(&clone.id, flags)], &store),
                IncrementalRescanPlan::FullScan(Reason::CloneTopologyChanged)
            );
        }
    }

    #[test]
    fn hard_link_events_require_full_scan() {
        let hard_link = file_with(
            "/scan/folder/shared.bin",
            Some(FileIdentity::file_system(1, 42)),
            2,
            None,
        );
        let folder = directory("/scan/folder", std::slice::from_ref(&hard_link));
        let root = directory("/scan", std::slice::from_ref(&folder));
        let store = store(
            &root,
            vec![(&root, vec![folder.clone()]), (&folder, vec![hard_link.clone()])],
        );
        let cases = [
            Flags::ITEM_MODIFIED | Flags::ITEM_IS_FILE,
            Flags::ITEM_METADATA_MODIFIED | Flags::ITEM_IS_FILE,
            Flags::ITEM_CREATED | Flags::ITEM_IS_FILE | Flags::ITEM_IS_HARD_LINK,
            Flags::ITEM_REMOVED | Flags::ITEM_IS_FILE | Flags::ITEM_IS_LAST_HARD_LINK,
        ];
        for flags in cases {
            let path = if flags.contains(Flags::ITEM_CREATED) {
                "/scan/folder/new-link.bin"
            } else {
                hard_link.id.as_str()
            };
            assert_eq!(
                plan(vec![event(path, flags)], &store),
                IncrementalRescanPlan::FullScan(Reason::SharedAllocationTopologyChanged),
                "{flags:?}"
            );
        }
    }

    #[test]
    fn directory_link_count_does_not_require_shared_allocation_fallback() {
        let folder = directory_with_link_count("/scan/folder", &[], 12);
        let root = directory("/scan", std::slice::from_ref(&folder));
        let store = store(&root, vec![(&root, vec![folder.clone()])]);
        let plan = plan(
            vec![event(&folder.id, Flags::ITEM_MODIFIED | Flags::ITEM_IS_DIRECTORY)],
            &store,
        );
        assert_eq!(plan, update(&[], &[&folder.id]));
    }

    #[test]
    fn event_inside_package_uses_materialized_package_leaf() {
        let fixture = fixture();
        let plan = plan(
            vec![event(
                "/scan/Tool.app/Contents/MacOS/Tool",
                Flags::ITEM_MODIFIED | Flags::ITEM_IS_FILE,
            )],
            &fixture.store,
        );
        assert_eq!(plan, update(&[], &[&fixture.package.id]));
    }

    #[test]
    fn event_inside_auto_summary_falls_back_to_full_scan() {
        let fixture = fixture();
        let plan = plan(
            vec![event(
                "/scan/cache/shard/payload",
                Flags::ITEM_MODIFIED | Flags::ITEM_IS_FILE,
            )],
            &fixture.store,
        );
        assert_eq!(
            plan,
            IncrementalRescanPlan::FullScan(Reason::AutoSummarizedBoundary)
        );
    }

    #[test]
    fn excluded_known_event_does_not_trigger_rescan() {
        let fixture = fixture();
        let matcher = ScanExclusionMatcher::new(&["*.log"], "/scan", None);
        let plan = forced_plan(
            vec![event(
                "/scan/folder/debug.log",
                Flags::ITEM_MODIFIED | Flags::ITEM_IS_FILE,
            )],
            &fixture.store,
            Some(&matcher),
            &[],
        );
        assert_eq!(plan, IncrementalRescanPlan::NoChanges);
    }

    #[test]
    fn excluded_shared_allocation_event_does_not_trigger_full_scan() {
        let fixture = fixture();
        let matcher = ScanExclusionMatcher::new(&["*.log"], "/scan", None);
        let plan = forced_plan(
            vec![event(
                "/scan/folder/debug.log",
                Flags::ITEM_MODIFIED | Flags::ITEM_IS_FILE | Flags::ITEM_CLONED | Flags::ITEM_IS_HARD_LINK,
            )],
            &fixture.store,
            Some(&matcher),
            &[],
        );
        assert_eq!(plan, IncrementalRescanPlan::NoChanges);
    }

    #[test]
    fn forced_relist_works_without_events_and_coalesces_duplicate_paths() {
        let fixture = fixture();
        let plan = forced_plan(vec![], &fixture.store, None, &["/scan/folder", "/scan/folder/./"]);
        assert_eq!(plan, update(&[&fixture.folder.id], &[]));
    }

    #[test]
    fn forced_root_relist_works_without_events() {
        let fixture = fixture();
        let plan = forced_plan(vec![], &fixture.store, None, &["/scan"]);
        assert_eq!(plan, update(&[fixture.store.root_id()], &[]));
    }

    #[test]
    fn forced_parent_and_nested_event_promote_to_subtree_rescan() {
        let fixture = fixture();
        let plan = forced_plan(
            vec![event(
                "/scan/folder/nested/payload.bin",
                Flags::ITEM_MODIFIED | Flags::ITEM_IS_FILE,
            )],
            &fixture.store,
            None,
            &[&fixture.folder.id],
        );
        assert_eq!(plan, update(&[], &[&fixture.folder.id]));
    }

    #[test]
    fn forced_root_and_nested_event_preserve_full_scan_fallback() {
        let fixture = fixture();
        let plan = forced_plan(
            vec![event(
                "/scan/folder/new.txt",
                Flags::ITEM_CREATED | Flags::ITEM_IS_FILE,
            )],
            &fixture.store,
            None,
            &["/scan"],
        );
        assert_eq!(plan, IncrementalRescanPlan::FullScan(Reason::ChangedScanRoot));
    }

    #[test]
    fn forced_relist_does_not_downgrade_existing_subtree_work() {
        let fixture = fixture();
        let plan = forced_plan(
            vec![event(
                &fixture.folder.id,
                Flags::MUST_SCAN_SUBDIRECTORIES | Flags::ITEM_IS_DIRECTORY,
            )],
            &fixture.store,
            None,
            &[&fixture.folder.id],
        );
        assert_eq!(plan, update(&[], &[&fixture.folder.id]));
    }

    #[test]
    fn forced_paths_outside_target_or_excluded_do_not_trigger_work() {
        let fixture = fixture();
        let matcher = ScanExclusionMatcher::new(&["folder/"], "/scan", None);
        let plan = forced_plan(
            vec![],
            &fixture.store,
            Some(&matcher),
            &["/", "/scan-other", &fixture.folder.id],
        );
        assert_eq!(plan, IncrementalRescanPlan::NoChanges);
    }

    #[test]
    fn forced_missing_directory_uses_nearest_materialized_ancestor() {
        let fixture = fixture();
        let plan = forced_plan(vec![], &fixture.store, None, &["/scan/folder/missing/deeper"]);
        assert_eq!(plan, update(&[&fixture.folder.id], &[]));
    }

    #[test]
    fn forced_package_and_auto_summary_preserve_boundary_behavior() {
        let fixture = fixture();
        let package_plan = forced_plan(vec![], &fixture.store, None, &["/scan/Tool.app/Contents"]);
        let summary_plan = forced_plan(vec![], &fixture.store, None, &["/scan/cache/shard"]);
        assert_eq!(package_plan, update(&[], &[&fixture.package.id]));
        assert_eq!(
            summary_plan,
            IncrementalRescanPlan::FullScan(Reason::AutoSummarizedBoundary)
        );
    }

    #[test]
    fn parent_paths_and_containment_match_swift() {
        assert_eq!(parent_path("/scan/folder/./"), "/scan/folder/.");
        assert_eq!(parent_path("/scan"), "/");
        assert!(is_equal_to_or_descendant_of("/scan/a", "/scan"));
        assert!(is_equal_to_or_descendant_of("/scan", "/scan"));
        assert!(!is_equal_to_or_descendant_of("/scan-other", "/scan"));
        assert!(is_equal_to_or_descendant_of("/anything", "/"));
    }
}
