//! Brings a scan up to date by reading only the folders that changed since
//! (Swift `IncrementalRescan.swift`). Whenever the result could differ from
//! that of a full scan, it asks for one instead.
//!
//! The app decides whether a rescan is possible at all, reads the event log
//! and lists the open files; this does the rest.

mod events;
mod files;
pub mod history;
mod shared_files;
pub mod watch;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::panic::resume_unwind;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;

use radix_core::exclusion::ScanExclusionMatcher;
use radix_core::parallel::map_chunks;
use radix_core::path::remainder_below;
use radix_core::record::{
    CloneIdentity, DirectorySpec, FileIdentity, FileNodeRecord, ScanWarning, Timestamp,
};
use radix_core::snapshot::{ScanOptions, ScanSnapshot, ScanTarget, ScanTargetKind};
use radix_core::store::{FileTreeStore, FolderChild, FolderUpdate, StoreError};
use radix_core::{Cancelled, NodeIndex, firmlinks};
use radix_fs::FileSystem;

pub use events::{Changes, FileSystemEventFlags, FileSystemEventRecord, IncrementalRescanFallbackReason};
use files::VolumeFiles;
use shared_files::{SharedFiles, nodes_where};

use crate::ScanError;
use crate::engine::{ScanDirectoryMaterialization, ScanEngine, ShallowListingError};
use crate::policy::{ScanVolumeBoundaryPolicy, shallow_relist_worker_limit, subtree_scan_options};
use crate::summary::SharedCancellationCheck;
use crate::warnings::{make_errno_warning, make_warning};
use IncrementalRescanFallbackReason as Reason;

const DATA_VOLUME_PATH: &str = "/System/Volumes/Data";
const SERVICE_FOLDERS: [&str; 4] = ["/private/var", "/Library", "/usr/local/var", "/opt/homebrew/var"];
/// Files written this long before the last scan may still be open and growing.
const RECENT_WRITE_SECONDS: f64 = 24.0 * 60.0 * 60.0;
/// Linked files spread over many packages could otherwise lead from one to the next.
const MAXIMUM_ROUND_COUNT: usize = 10;

/// What came of a rescan.
#[derive(Debug)]
pub enum Outcome {
    Unchanged,
    Updated {
        tree: FileTreeStore,
        warnings: Vec<ScanWarning>,
    },
    NeedsFullScan(FullScanRequired),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FullScanRequired {
    pub reason: IncrementalRescanFallbackReason,
    /// Details for the log.
    pub diagnostic: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Progress {
    /// The folder that was read last.
    pub path: String,
    pub files_read: usize,
    pub folders_read: usize,
    /// Updating the tree of a whole disk takes about as long as reading its
    /// changed folders.
    pub fraction: f64,
    pub is_updating_tree: bool,
}

impl Progress {
    fn include(&mut self, state: &FolderState, path: String) {
        self.path = path;
        match state {
            FolderState::Current {
                update: FolderUpdate::Subtree(contents),
                ..
            } => self.include_tree(contents),
            FolderState::Current {
                update: FolderUpdate::Listing { children, .. },
                ..
            } => {
                self.folders_read += 1;
                for child in children {
                    match child {
                        FolderChild::Existing(_) => {}
                        FolderChild::Node(node) => self.files_read += usize::from(!node.is_directory),
                        FolderChild::Subtree(contents) => self.include_tree(contents),
                    }
                }
            }
            FolderState::Missing | FolderState::OtherVolume => {}
        }
    }

    fn include_tree(&mut self, contents: &FileTreeStore) {
        let stats = contents.aggregate_stats();
        self.files_read += usize::try_from(stats.file_count).unwrap_or(0);
        self.folders_read += usize::try_from(stats.directory_count).unwrap_or(0);
    }
}

/// Why a step of the rescan stopped.
enum Interruption {
    Cancelled,
    FullScan(FullScanRequired),
}

impl Interruption {
    fn with_diagnostic(reason: Reason, diagnostic: impl ToString) -> Self {
        Self::FullScan(FullScanRequired {
            reason,
            diagnostic: Some(diagnostic.to_string()),
        })
    }
}

impl From<Cancelled> for Interruption {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl From<Reason> for Interruption {
    fn from(reason: Reason) -> Self {
        Self::FullScan(FullScanRequired {
            reason,
            diagnostic: None,
        })
    }
}

#[allow(clippy::large_enum_variant)]
enum FolderState {
    Current {
        update: FolderUpdate,
        warnings: Vec<ScanWarning>,
        /// Folders within it that changed without an event.
        changed_folders: Vec<NodeIndex>,
    },
    Missing,
    /// Another disk is mounted here, which the scan leaves out.
    OtherVolume,
}

impl FolderState {
    const fn rescanned(tree: FileTreeStore, warnings: Vec<ScanWarning>) -> Self {
        Self::Current {
            update: FolderUpdate::Subtree(tree),
            warnings,
            changed_folders: Vec::new(),
        }
    }
}

/// Folders to read. The value tells whether to read everything below, too.
type PendingFolders = HashMap<NodeIndex, bool>;
type FolderStates = HashMap<NodeIndex, FolderState>;

/// Swift `IncrementalRescan`.
pub struct IncrementalRescan<'a, F: FileSystem + 'static> {
    engine: &'a ScanEngine<F>,
    baseline: &'a ScanSnapshot,
    options: ScanOptions,
    check: SharedCancellationCheck,
    tree: FileTreeStore,
    target: &'a ScanTarget,
    physical_target_path: String,
    exclusion_matcher: Arc<ScanExclusionMatcher>,
    boundary_policy: ScanVolumeBoundaryPolicy,
    mount_paths: HashSet<String>,
}

impl<F: FileSystem + 'static> fmt::Debug for IncrementalRescan<'_, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IncrementalRescan")
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

impl<'a, F: FileSystem + 'static> IncrementalRescan<'a, F> {
    /// Prepares to update `baseline`, a complete scan with `options`.
    ///
    /// # Errors
    /// [`Cancelled`] when `check` does.
    pub fn new(
        engine: &'a ScanEngine<F>,
        baseline: &'a ScanSnapshot,
        options: &ScanOptions,
        check: SharedCancellationCheck,
    ) -> Result<Self, Cancelled> {
        let target = &baseline.target;
        let tree = baseline.tree_store.materialized(|| check())?;
        let mounts = engine.mounted_file_systems();
        let root_device = tree
            .root()
            .file_identity
            .as_ref()
            .and_then(FileIdentity::file_system_device_id);
        let mut options = options.clone();
        options
            .exclusion_root_path
            .get_or_insert_with(|| target.path.clone());
        Ok(Self {
            exclusion_matcher: engine.exclusion_matcher(&options, &target.path),
            physical_target_path: files::physical_path(&target.id).unwrap_or_else(|| target.id.clone()),
            boundary_policy: ScanVolumeBoundaryPolicy::resolve(&target.path, root_device, &mounts),
            mount_paths: mounts.into_iter().map(|mount| mount.mount_path).collect(),
            engine,
            baseline,
            options,
            check,
            tree,
            target,
        })
    }

    /// Reads the folders that changed since the last scan.
    ///
    /// # Errors
    /// [`Cancelled`] when the check does.
    pub fn run(&self, changes: &Changes, report: &mut dyn FnMut(Progress)) -> Result<Outcome, Cancelled> {
        let mut attempt = || self.update_after(changes, report);
        let result = match attempt() {
            Ok(None) => attempt(),
            result => result,
        };
        Self::outcome(result)
    }

    /// Puts a new scan of one folder in the tree. Of the others, it reads only
    /// those with another copy of a file that changed in this one. `None` when
    /// the tree has no folder at `path`.
    ///
    /// # Errors
    /// [`Cancelled`] when the check does.
    pub fn replace_folder(
        &self,
        path: &str,
        contents: FileTreeStore,
        warnings: Vec<ScanWarning>,
        report: &mut dyn FnMut(Progress),
    ) -> Result<Option<Outcome>, Cancelled> {
        let Some(index) = self.tree.node_index(path).filter(|&index| self.is_folder(index)) else {
            return Ok(None);
        };
        let update = FolderUpdate::Subtree(contents);
        let mut shared_files = SharedFiles::looking_up_clone_sources();
        let result = shared_files
            .record_update(&update, index, &self.tree, &self.check)
            .and_then(|()| self.folders_sharing(&mut shared_files))
            .and_then(|sharing| {
                let pending = sharing.into_iter().map(|index| (index, false)).collect();
                let state = FolderState::Current {
                    update,
                    warnings,
                    changed_folders: Vec::new(),
                };
                self.update(
                    pending,
                    HashMap::from([(index, state)]),
                    &mut shared_files,
                    report,
                )
            });
        Self::outcome(result).map(Some)
    }

    fn outcome(result: Result<Option<Outcome>, Interruption>) -> Result<Outcome, Cancelled> {
        match result {
            Ok(Some(outcome)) => Ok(outcome),
            Ok(None) => Ok(Outcome::NeedsFullScan(FullScanRequired {
                reason: Reason::ChangedSubtreeUnavailable,
                diagnostic: Some("Folders moved while they were read.".to_owned()),
            })),
            Err(Interruption::FullScan(required)) => Ok(Outcome::NeedsFullScan(required)),
            Err(Interruption::Cancelled) => Err(Cancelled),
        }
    }

    /// `None` when a folder was gone for a moment, so that it has to start over.
    fn update_after(
        &self,
        changes: &Changes,
        report: &mut dyn FnMut(Progress),
    ) -> Result<Option<Outcome>, Interruption> {
        let mut shared_files = SharedFiles::default();
        let mut pending = self.changed_folders(changes, &mut shared_files)?;
        let relisted = changes.relisted_folders.iter().filter(|path| {
            **path == self.target.id || self.is_below_target(path) && !self.is_excluded(path, true)
        });
        for path in relisted {
            pending.entry(self.folder_at_or_above(path)).or_default();
        }
        for path in self.folders_of_unlogged_changes(changes)? {
            pending.entry(self.folder_at_or_above(&path)).or_default();
        }
        for index in self.unreadable_folders_now_readable() {
            pending.entry(index).or_default();
        }
        for index in self.folders_sharing(&mut shared_files)? {
            pending.entry(index).or_default();
        }
        if pending.is_empty() {
            shared_files.check_all_paths_are_known(&self.tree, &self.tree, &self.check)?;
            return Ok(Some(Outcome::Unchanged));
        }
        self.update(pending, HashMap::new(), &mut shared_files, report)
    }

    fn update(
        &self,
        mut pending: PendingFolders,
        mut states: FolderStates,
        shared_files: &mut SharedFiles,
        report: &mut dyn FnMut(Progress),
    ) -> Result<Option<Outcome>, Interruption> {
        let mut round_count = 0;
        let mut item_count = 0;
        let mut progress = Progress::default();
        loop {
            let folders: Vec<(NodeIndex, bool)> = pending
                .iter()
                .map(|(&index, &includes_contents)| (index, includes_contents))
                .filter(|(index, _)| {
                    !states.contains_key(index) && !self.is_inside_rescanned_folder(*index, &pending, &states)
                })
                .collect();
            if folders.is_empty() {
                break;
            }
            round_count += 1;
            item_count += self.item_count(&folders)?;
            if round_count > MAXIMUM_ROUND_COUNT || item_count >= self.work_limit() {
                return Err(Reason::IncrementalWorkTooBroad.into());
            }
            pending.clear();
            for (index, state) in self.refresh(&folders, states.len(), &mut progress, report)? {
                match &state {
                    // A disk that was mounted since covers what the tree shows here.
                    FolderState::OtherVolume if self.is_known_boundary(index) => {}
                    // The parent's listing decides what became of it.
                    FolderState::Missing | FolderState::OtherVolume => {
                        pending.extend(self.tree.parent_index(index).map(|parent| (parent, false)));
                    }
                    FolderState::Current {
                        update,
                        changed_folders,
                        ..
                    } => {
                        shared_files.record_update(update, index, &self.tree, &self.check)?;
                        pending.extend(changed_folders.iter().map(|&folder| (folder, false)));
                    }
                }
                states.insert(index, state);
            }
            let sharing = self.folders_sharing(shared_files)?;
            pending.extend(sharing.into_iter().map(|index| (index, false)));
        }

        // A listing that keeps a folder which is gone by now is out of date.
        let keeps_missing_folder = states.values().any(|state| {
            kept_folders(state).any(|child| {
                matches!(
                    states.get(&child),
                    Some(FolderState::Missing | FolderState::OtherVolume)
                )
            })
        });
        if keeps_missing_folder {
            return Ok(None);
        }
        progress.is_updating_tree = true;
        let warnings = self.warnings_after(&states);
        let updates = states
            .into_iter()
            .filter_map(|(index, state)| match state {
                FolderState::Current { update, .. } => Some((index, update)),
                FolderState::Missing | FolderState::OtherVolume => None,
            })
            .collect();
        let tree = self
            .tree
            .applying_with_progress(
                &updates,
                &mut |fraction| {
                    progress.fraction = 0.5 + fraction * 0.5;
                    report(progress.clone());
                },
                || (self.check)(),
            )
            .map_err(|error| match error {
                StoreError::Cancelled => Interruption::Cancelled,
                error => Interruption::with_diagnostic(Reason::TreeUpdateFailed, error),
            })?;
        shared_files.check_all_paths_are_known(&tree, &self.tree, &self.check)?;
        Ok(Some(Outcome::Updated { tree, warnings }))
    }

    // MARK: - Finding changed folders

    fn changed_folders(
        &self,
        changes: &Changes,
        shared_files: &mut SharedFiles,
    ) -> Result<PendingFolders, Interruption> {
        type Flags = FileSystemEventFlags;
        let volume = VolumeFiles::new(self.target);
        let mut folders = PendingFolders::new();
        let mut visited_parents: HashSet<&str> = HashSet::new();
        let mut linked_file_flags: HashMap<u64, Flags> = HashMap::new();
        for (offset, event) in changes.events.iter().enumerate() {
            if offset % 1_024 == 0 {
                (self.check)()?;
            }
            if let Some(reason) = event.flags.history_fallback_reason() {
                return Err(reason.into());
            }
            // The path may be excluded or gone by now, while the file has others.
            if event.flags.concerns_linked_file() {
                let (Some(file_id), Some(volume)) = (event.file_id, &volume) else {
                    return Err(Reason::SharedAllocationTopologyChanged.into());
                };
                shared_files.record_hard_link(volume.identity(file_id));
                let flags = linked_file_flags.entry(file_id).or_default();
                *flags = *flags | event.flags;
                if let Ok(path) = volume.path(file_id).map(|path| self.scan_path(path))
                    && self.is_below_target(&path)
                    && !self.is_excluded(&path, false)
                {
                    folders
                        .entry(self.folder_at_or_above(parent_path(&path)))
                        .or_default();
                }
            }
            if self.target.id == "/" && remainder_below(&event.path, DATA_VOLUME_PATH).is_some() {
                continue;
            }
            if event.path == self.target.id {
                // Changes made under another name are logged elsewhere.
                if event.flags.contains(Flags::ITEM_RENAMED) {
                    return Err(Reason::ChangedScanRoot.into());
                }
                folders.entry(self.root_index()).or_default();
                continue;
            }
            if !self.is_below_target(&event.path) {
                return Err(Reason::EventOutsideTarget.into());
            }
            // A folder that moved away and back can have changed under its other name.
            let covers = event
                .flags
                .contains(Flags::ITEM_RENAMED | Flags::ITEM_IS_DIRECTORY);
            if let Some(index) = self.tree.node_index(&event.path)
                && self.is_folder(index)
            {
                *folders.entry(index).or_default() |= covers;
            }
            let parent = parent_path(&event.path);
            if visited_parents.contains(parent) {
                continue;
            }
            // Only its name can matter to the folder that an excluded item is in.
            let changes_names = event
                .flags
                .intersects(Flags::ITEM_CREATED | Flags::ITEM_REMOVED | Flags::ITEM_RENAMED);
            if !changes_names && self.is_excluded(&event.path, event.flags.contains(Flags::ITEM_IS_DIRECTORY))
            {
                continue;
            }
            visited_parents.insert(parent);
            if !self.is_excluded(parent, true) {
                folders.entry(self.folder_at_or_above(parent)).or_default();
            }
        }
        // macOS doesn't log the path of a file that gained a link, so later changes through
        // the new one lead nowhere if the tree has no trace of the file.
        if let Some(volume) = volume {
            for (file_id, flags) in linked_file_flags {
                if flags.contains(Flags::ITEM_IS_HARD_LINK | Flags::ITEM_CREATED)
                    && volume.may_have_other_paths(file_id, changes.since)
                {
                    shared_files.require_trace(volume.identity(file_id));
                }
            }
        }
        Ok(folders)
    }

    /// Granting access leaves no trace in the log.
    fn unreadable_folders_now_readable(&self) -> Vec<NodeIndex> {
        self.baseline
            .scan_warnings
            .iter()
            .filter(|warning| {
                warning.affects_coverage
                    && !self.is_other_volume(&warning.path)
                    && files::is_readable(&warning.path)
            })
            // It may be hidden in a package or summary.
            .map(|warning| self.folder_at_or_above(&warning.path))
            .collect()
    }

    fn folders_of_unlogged_changes(&self, changes: &Changes) -> Result<HashSet<String>, Interruption> {
        let mut candidates: Vec<NodeIndex> = Vec::new();
        let mut changed_folders: HashSet<String> = HashSet::new();
        for path in &changes.files_open_for_writing {
            let path = self.scan_path(path.clone());
            if let Some(index) = self.tree.node_index(&path) {
                candidates.push(index);
            } else if self.is_below_target(&path)
                && self.is_opaque(self.folder_at_or_above(parent_path(&path)))
                // Allow for a write that raced the start of the last scan.
                && files::status(&path).is_ok_and(|status| {
                    files::modification_date(&status).since_reference_date.floor()
                        > changes.since.since_reference_date - 60.0
                })
            {
                changed_folders.insert(parent_path(&path).to_owned());
            }
        }
        // Processes of other users don't reveal their open files. Those that run all the
        // time keep them in these folders.
        if self.target.id == "/" {
            let mut stack: Vec<NodeIndex> = SERVICE_FOLDERS
                .iter()
                .filter_map(|path| self.tree.node_index(path))
                .collect();
            while let Some(index) = stack.pop() {
                (self.check)()?;
                let children = self.tree.child_indices(index);
                stack.extend_from_slice(children);
                if !children.is_empty() {
                    continue;
                }
                match self.tree.node(index) {
                    Some(node) if node.is_auto_summarized => {
                        changed_folders.insert(node.id.clone());
                    }
                    Some(_) => candidates.push(index),
                    None => {}
                }
            }
        }
        let recent =
            Timestamp::from_reference_seconds(changes.since.since_reference_date - RECENT_WRITE_SECONDS);
        candidates.extend(nodes_where(&self.tree, &self.check, |node| {
            !node.is_directory
                && !node.is_synthetic
                && node.last_modified.is_some_and(|modified| modified > recent)
        })?);
        let chunks: Vec<&[NodeIndex]> = candidates.chunks(1_024).collect();
        let outdated = map_chunks(chunks.len(), &mut || (self.check)(), |chunk| {
            chunks[chunk]
                .iter()
                .filter_map(|&index| self.tree.node(index))
                .filter(|node| !node.is_directory && files::is_outdated(node))
                .map(|node| parent_path(&node.id))
                .collect::<HashSet<_>>()
        })?;
        changed_folders.extend(outdated.into_iter().flatten().map(str::to_owned));
        Ok(changed_folders)
    }

    fn is_excluded(&self, path: &str, is_folder: bool) -> bool {
        self.exclusion_matcher.excludes_known_normalized_path_or_ancestor(
            path,
            &self.target.id,
            Some(is_folder),
            self.options.include_hidden_files,
        )
    }

    fn is_below_target(&self, path: &str) -> bool {
        remainder_below(path, &self.target.id).is_some()
    }

    /// The folder at `path`, or else the closest one above it that the tree contains.
    fn folder_at_or_above(&self, path: &str) -> NodeIndex {
        let mut path = path;
        while path != self.target.id && path != "/" {
            if let Some(index) = self.tree.node_index(path)
                && self.is_folder(index)
            {
                return index;
            }
            path = parent_path(path);
        }
        self.root_index()
    }

    fn root_index(&self) -> NodeIndex {
        self.tree
            .node_index(self.tree.root_id())
            .expect("a tree always contains its root")
    }

    fn is_folder(&self, index: NodeIndex) -> bool {
        self.tree
            .node(index)
            .is_some_and(|node| node.is_directory && !node.is_symbolic_link)
    }

    /// Whether the tree shows this folder without its contents.
    fn is_opaque(&self, index: NodeIndex) -> bool {
        self.tree.child_indices(index).is_empty()
            && self
                .tree
                .node(index)
                .is_some_and(|node| node.is_package || node.is_auto_summarized)
    }

    fn is_inside_rescanned_folder(
        &self,
        index: NodeIndex,
        pending: &PendingFolders,
        states: &FolderStates,
    ) -> bool {
        std::iter::successors(self.tree.parent_index(index), |&folder| {
            self.tree.parent_index(folder)
        })
        .any(|ancestor| {
            pending.get(&ancestor) == Some(&true)
                || matches!(
                    states.get(&ancestor),
                    Some(FolderState::Current {
                        update: FolderUpdate::Subtree(_),
                        ..
                    })
                )
        })
    }

    fn work_limit(&self) -> usize {
        (self.tree.node_count() / 2).max(32)
    }

    fn item_count(&self, folders: &[(NodeIndex, bool)]) -> Result<usize, Cancelled> {
        let limit = self.work_limit();
        let mut item_count = 0;
        for &(index, includes_contents) in folders {
            (self.check)()?;
            item_count += match self.tree.node(index) {
                Some(node) if includes_contents => self.tree.subtree_node_count(&node.id, limit),
                _ => self.tree.child_indices(index).len() + 1,
            };
            if item_count >= limit {
                break;
            }
        }
        Ok(item_count)
    }

    /// The path under which the scan shows what the system calls `path`.
    fn scan_path(&self, path: String) -> String {
        if self.target.id == "/" {
            return remainder_below(&path, DATA_VOLUME_PATH)
                .and_then(firmlinks::startup_volume_path)
                .unwrap_or(path);
        }
        if self.physical_target_path == self.target.id {
            return path;
        }
        match remainder_below(&path, &self.physical_target_path) {
            Some(remainder) => format!("{}/{remainder}", self.target.id),
            None => path,
        }
    }

    // MARK: - Reading folders

    /// Reads folders on several threads. The first failure stops them all.
    fn refresh(
        &self,
        folders: &[(NodeIndex, bool)],
        completed_count: usize,
        progress: &mut Progress,
        report: &mut dyn FnMut(Progress),
    ) -> Result<Vec<(NodeIndex, FolderState)>, Interruption> {
        let stopped = Arc::new(AtomicBool::new(false));
        let check: SharedCancellationCheck = {
            let (stopped, check) = (Arc::clone(&stopped), Arc::clone(&self.check));
            Arc::new(move || {
                if stopped.load(Ordering::Relaxed) {
                    return Err(Cancelled);
                }
                check()
            })
        };
        let worker_count =
            shallow_relist_worker_limit(&self.options, &self.engine.conditions()).clamp(1, folders.len());
        let next = AtomicUsize::new(0);
        let mut states = Vec::with_capacity(folders.len());
        let mut failure = None;
        thread::scope(|scope| {
            let (sender, receiver) = mpsc::channel();
            let workers: Vec<_> = (0..worker_count)
                .map(|_| {
                    let (sender, check, next) = (sender.clone(), &check, &next);
                    scope.spawn(move || {
                        while let Some(&(index, includes_contents)) =
                            folders.get(next.fetch_add(1, Ordering::Relaxed))
                        {
                            let state = check()
                                .map_err(Interruption::from)
                                .and_then(|()| self.state(index, includes_contents, check));
                            if sender.send((index, state)).is_err() {
                                break;
                            }
                        }
                    })
                })
                .collect();
            drop(sender);
            for (index, state) in receiver {
                match state {
                    Ok(state) => {
                        let path = self.tree.node(index).map(|node| node.id.clone());
                        progress.include(&state, path.unwrap_or_default());
                        states.push((index, state));
                    }
                    Err(error) => {
                        stopped.store(true, Ordering::Relaxed);
                        // Those that follow only say that they were stopped.
                        failure.get_or_insert(error);
                    }
                }
                if failure.is_none() {
                    // Folders found along the way add to the total, but the
                    // progress never moves back.
                    #[allow(clippy::cast_precision_loss)]
                    let fraction =
                        (completed_count + states.len()) as f64 / (completed_count + folders.len()) as f64;
                    progress.fraction = progress.fraction.max(fraction * 0.5);
                    report(progress.clone());
                }
            }
            for worker in workers {
                if let Err(panic) = worker.join() {
                    resume_unwind(panic);
                }
            }
        });
        match failure {
            Some(error) => Err(error),
            None => Ok(states),
        }
    }

    fn is_other_volume(&self, path: &str) -> bool {
        use std::os::unix::fs::MetadataExt;
        path != self.target.id
            && files::status(path).is_ok_and(|status| {
                self.boundary_policy
                    .should_stop_descent(Some(status.dev()), self.mount_paths.contains(path))
            })
    }

    /// Whether the last scan stopped at this folder for being on another volume.
    fn is_known_boundary(&self, index: NodeIndex) -> bool {
        self.tree.node(index).is_some_and(|node| {
            let boundary = make_errno_warning(&node.id, libc::EXDEV);
            self.baseline
                .scan_warnings
                .iter()
                .any(|warning| warning.path == node.id && warning.message == boundary.message)
        })
    }

    fn state(
        &self,
        index: NodeIndex,
        includes_contents: bool,
        check: &SharedCancellationCheck,
    ) -> Result<FolderState, Interruption> {
        let folder = self.tree.node(index).ok_or(Reason::ChangedSubtreeUnavailable)?;
        if self.is_other_volume(&folder.id) {
            return Ok(FolderState::OtherVolume);
        }
        let is_root = folder.id == self.target.id;
        if let Err(error) = files::status(&folder.id) {
            if !files::is_missing(&error) {
                return Err(Interruption::with_diagnostic(
                    Reason::DirectoryRelistFailed,
                    format!("lstat: {error}"),
                ));
            }
            if is_root {
                return Err(Reason::TargetIdentityUnavailable.into());
            }
            return Ok(FolderState::Missing);
        }
        if includes_contents || self.is_opaque(index) {
            if is_root {
                return Err(Reason::ChangedScanRoot.into());
            }
            return self.rescanned_state(&folder.id, check);
        }
        let shared_check = Arc::clone(check);
        let listing = match self.engine.shallow_directory_listing(
            &folder.id,
            self.target,
            &self.options,
            Some(1),
            move || shared_check(),
        ) {
            Ok(listing) => listing,
            Err(ShallowListingError::Scan(ScanError::Cancelled)) => return Err(Interruption::Cancelled),
            Err(error) if is_root => {
                return Err(Interruption::with_diagnostic(
                    Reason::DirectoryRelistFailed,
                    error,
                ));
            }
            Err(_) => return self.rescanned_state(&folder.id, check),
        };
        let metadata = listing.directory_metadata;
        if metadata.file_identity.is_none() || metadata.file_identity != folder.file_identity {
            if is_root {
                return Err(Reason::TargetIdentityChanged.into());
            }
            return self.rescanned_state(&folder.id, check);
        }

        let mut children = Vec::with_capacity(listing.entries.len());
        let mut warnings = Vec::new();
        let mut changed_folders = Vec::new();
        for entry in &listing.entries {
            check()?;
            let path = entry.path();
            let Some(metadata) = entry
                .metadata
                .as_ref()
                .filter(|_| entry.enumeration_error.is_none())
            else {
                if is_root {
                    return Err(Reason::DirectoryRelistFailed.into());
                }
                return self.rescanned_state(&folder.id, check);
            };
            if !metadata.is_directory || metadata.is_symbolic_link {
                children.push(FolderChild::Node(metadata.file_node(path)));
                continue;
            }
            let device = metadata
                .file_identity
                .as_ref()
                .and_then(FileIdentity::file_system_device_id);
            if let Some(error) = self
                .boundary_policy
                .descent_boundary_error(device, metadata.is_mount_point)
            {
                children.push(FolderChild::Node(metadata.file_node(path)));
                warnings.push(make_warning(path, &error));
                continue;
            }
            let known = self.tree.node_index(path).filter(|&index| {
                self.is_folder(index)
                    && self.tree.node(index).is_some_and(|known| {
                        known.is_package == metadata.is_package
                            && known.is_self_accessible == metadata.is_readable
                            && metadata.file_identity.is_some()
                            && known.file_identity == metadata.file_identity
                    })
            });
            if let Some(index) = known {
                children.push(FolderChild::Existing(index));
                // An unknown date counts as older than any other.
                if metadata.last_modified > self.tree.node(index).and_then(|known| known.last_modified) {
                    changed_folders.push(index);
                }
            } else if metadata.is_dataless {
                children.push(FolderChild::Node(metadata.file_node(path)));
            } else if let Some(contents) = self.rescanned_snapshot(path, check)? {
                children.push(FolderChild::Subtree(contents.tree_store));
                warnings.extend(contents.scan_warnings);
            }
        }
        // A full scan shows the date of the firmlink rather than that of its target.
        let last_modified = if self.target.id == "/" && firmlinks::is_firmlink(&folder.id) {
            folder.last_modified
        } else {
            metadata.last_modified
        };
        let record = FileNodeRecord::directory(
            DirectorySpec {
                id: folder.id.clone(),
                path: folder.path.clone(),
                name: folder.name.clone(),
                last_modified,
                file_identity: metadata.file_identity,
                link_count: metadata.link_count,
                is_package: metadata.is_package,
                is_accessible: metadata.is_readable,
            },
            [],
        );
        Ok(FolderState::Current {
            update: FolderUpdate::Listing {
                folder: record,
                children,
            },
            warnings,
            changed_folders,
        })
    }

    fn rescanned_state(
        &self,
        path: &str,
        check: &SharedCancellationCheck,
    ) -> Result<FolderState, Interruption> {
        Ok(self
            .rescanned_snapshot(path, check)?
            .map_or(FolderState::Missing, |snapshot| {
                FolderState::rescanned(snapshot.tree_store, snapshot.scan_warnings)
            }))
    }

    /// `None` when the folder is gone. Temporary ones come and go at any time.
    fn rescanned_snapshot(
        &self,
        path: &str,
        check: &SharedCancellationCheck,
    ) -> Result<Option<ScanSnapshot>, Interruption> {
        // It would show the date of the firmlink's target, unlike a full scan. These folders
        // hold most of the disk anyway.
        if self.target.id == "/" && firmlinks::is_firmlink(path) {
            return Err(Reason::IncrementalWorkTooBroad.into());
        }
        let shared_check = Arc::clone(check);
        let name = path.rsplit('/').next().unwrap_or(path);
        let result = self.engine.scan_preserving(
            &ScanTarget::new(path, path, name, ScanTargetKind::Folder),
            &subtree_scan_options(&self.options, path, self.target),
            self.target,
            ScanDirectoryMaterialization::preserving(Some(self.baseline)),
            |_| {},
            move || shared_check(),
        );
        match result {
            Err(ScanError::Cancelled) => Err(Interruption::Cancelled),
            // One that vanished while it was read looks empty.
            _ if files::is_gone(path) => Ok(None),
            Ok(snapshot) => Ok(Some(snapshot)),
            Err(error) => Err(Interruption::with_diagnostic(Reason::SubtreeRescanFailed, error)),
        }
    }

    // MARK: - Hard links and clones

    /// Folders with another path to a changed file, including those that hide it.
    fn folders_sharing(&self, shared_files: &mut SharedFiles) -> Result<HashSet<NodeIndex>, Interruption> {
        let (hard_links, clones) = shared_files.take_unresolved();
        if hard_links.is_empty() && clones.is_empty() {
            return Ok(HashSet::new());
        }
        // A file starts out with its own number as clone ID, so its first clone leads to it.
        // Later ones are found by number, because the log names the source of each clone.
        let mut identities = hard_links;
        identities.extend(
            clones
                .iter()
                .map(|clone| FileIdentity::file_system(clone.device, clone.clone_id)),
        );
        let paths = nodes_where(&self.tree, &self.check, |node| {
            // A file with one path so far can have gained another.
            !node.is_directory
                && (node
                    .file_identity
                    .as_ref()
                    .is_some_and(|identity| identities.contains(&identity.comparable()))
                    || node.clone_identity.is_some_and(|clone| clones.contains(&clone)))
        })?;
        let mut folders: HashSet<NodeIndex> = paths
            .into_iter()
            .filter_map(|index| self.tree.parent_index(index))
            .collect();
        for (id, summary) in self.tree.summarized_allocations() {
            let is_sharing = summary
                .claims()
                .summarized_hard_links()
                .keys()
                .any(|identity| identities.contains(&identity.comparable()));
            if is_sharing {
                folders.extend(self.tree.node_index(id));
            }
        }
        if shared_files.looks_up_clone_sources {
            folders.extend(self.folders_hiding_sources(clones, shared_files));
        }
        Ok(folders)
    }

    /// Packages and summaries with a file that was cloned for the first time.
    /// They have no trace of it yet, so its size would count twice.
    fn folders_hiding_sources(
        &self,
        mut clones: HashSet<CloneIdentity>,
        shared_files: &mut SharedFiles,
    ) -> HashSet<NodeIndex> {
        for summary in self.tree.summarized_allocations().values() {
            if clones.is_empty() {
                break;
            }
            for clone in summary.claims().clone_identities() {
                clones.remove(&clone);
            }
        }
        let mut folders = HashSet::new();
        if clones.is_empty() {
            return folders;
        }
        let Some(volume) = VolumeFiles::new(self.target) else {
            return folders;
        };
        for clone in clones {
            let Ok(source) = volume.path(clone.clone_id) else {
                continue;
            };
            let path = self.scan_path(source.clone());
            if self.is_below_target(&path) && !self.is_excluded(&path, false) {
                let folder = self.folder_at_or_above(parent_path(&path));
                if self.is_opaque(folder) {
                    folders.insert(folder);
                    continue;
                }
            }
            // Another of its paths may be the hidden one.
            if files::link_count(&source) > 1 {
                let identity = volume.identity(clone.clone_id);
                shared_files.record_hard_link(identity.clone());
                shared_files.require_trace(identity);
            }
        }
        folders
    }

    // MARK: - Warnings

    /// Keeps the warnings about everything that was not read again.
    fn warnings_after(&self, states: &FolderStates) -> Vec<ScanWarning> {
        let kept_children: HashMap<NodeIndex, HashSet<NodeIndex>> = states
            .iter()
            .map(|(&index, state)| (index, kept_folders(state).collect()))
            .collect();
        // Whether the folders above took over their old entry for this path.
        let is_kept = |path: &str| {
            let mut path = path;
            while path != self.target.id && path != "/" {
                let index = self.tree.node_index(path);
                path = parent_path(path);
                let Some(kept) = self
                    .tree
                    .node_index(path)
                    .and_then(|parent| kept_children.get(&parent))
                else {
                    continue;
                };
                if !index.is_some_and(|index| kept.contains(&index)) {
                    return false;
                }
            }
            true
        };
        let known = self.baseline.scan_warnings.iter().filter(|warning| {
            let state = self
                .tree
                .node_index(&warning.path)
                .and_then(|index| states.get(&index));
            matches!(state, None | Some(FolderState::OtherVolume)) && is_kept(&warning.path)
        });
        let new = states.iter().filter_map(|(&index, state)| match state {
            FolderState::Current { warnings, .. }
                if !warnings.is_empty() && self.tree.node(index).is_some_and(|node| is_kept(&node.id)) =>
            {
                Some(warnings)
            }
            _ => None,
        });
        known.chain(new.flatten()).cloned().collect()
    }
}

/// The folders whose old contents a listing keeps.
fn kept_folders(state: &FolderState) -> impl Iterator<Item = NodeIndex> {
    let children = match state {
        FolderState::Current {
            update: FolderUpdate::Listing { children, .. },
            ..
        } => children.as_slice(),
        _ => &[],
    };
    children.iter().filter_map(|child| match child {
        FolderChild::Existing(index) => Some(*index),
        FolderChild::Node(_) | FolderChild::Subtree(_) => None,
    })
}

fn parent_path(path: &str) -> &str {
    match path.rfind('/') {
        Some(slash) if slash > 0 => &path[..slash],
        _ => "/",
    }
}
