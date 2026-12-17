//! Ports of `IncrementalScanServiceTests.swift` that run on any POSIX
//! system: checkpoint capture, shallow relists matching full scans, forced
//! source-parent relists, and every fallback reason the service reports
//! before or during an update. The FSEvents provider and history collector
//! tests wait for the macOS provider.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use radix_core::Cancelled;
use radix_core::progress::ScanMetrics;
use radix_core::snapshot::{ScanIncrementalCheckpoint, ScanOptions, ScanSnapshot, ScanTarget, now};
use radix_fs::posix::PosixFileSystem;
use radix_scan::ScanError;
use radix_scan::engine::{
    IncrementalRescanFallbackReason, ScanDirectoryMaterialization, ScanEngine, ScanExecutionMode,
    ScanProgressEvent,
};
use radix_scan::incremental::{
    FileSystemEventFlags, FileSystemEventHistory, FileSystemEventHistoryError,
    FileSystemEventHistoryProvider, FileSystemEventRecord, IncrementalScanService,
};
use radix_scan::summary::SharedCancellationCheck;

type Flags = FileSystemEventFlags;
type Reason = IncrementalRescanFallbackReason;
type BeforeHistory = Box<dyn Fn() -> Result<(), FileSystemEventHistoryError> + Send + Sync>;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "radix-incremental-{label}-{}-{}",
            std::process::id(),
            radix_core::snapshot::new_snapshot_id()
        ));
        fs::create_dir_all(&path).unwrap();
        // Scan the real path, as Swift's temporary directory URLs are.
        Self(fs::canonicalize(&path).unwrap())
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn join(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }

    fn str(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn checkpoint(event_id: u64) -> ScanIncrementalCheckpoint {
    ScanIncrementalCheckpoint::new("test-volume", event_id, now())
}

/// Swift `IncrementalHistoryStub`.
struct HistoryStub {
    checkpoints: Mutex<VecDeque<ScanIncrementalCheckpoint>>,
    events: Vec<FileSystemEventRecord>,
    before_history: BeforeHistory,
    history_requests: AtomicUsize,
}

impl HistoryStub {
    fn new(event_ids: &[u64], events: Vec<FileSystemEventRecord>) -> Arc<Self> {
        Self::with_hook(event_ids, events, Box::new(|| Ok(())))
    }

    fn with_hook(
        event_ids: &[u64],
        events: Vec<FileSystemEventRecord>,
        before_history: BeforeHistory,
    ) -> Arc<Self> {
        Arc::new(Self {
            checkpoints: Mutex::new(event_ids.iter().map(|&id| checkpoint(id)).collect()),
            events,
            before_history,
            history_requests: AtomicUsize::new(0),
        })
    }

    fn history_request_count(&self) -> usize {
        self.history_requests.load(Ordering::SeqCst)
    }
}

impl FileSystemEventHistoryProvider for HistoryStub {
    fn current_checkpoint(
        &self,
        target_path: &str,
    ) -> Result<ScanIncrementalCheckpoint, FileSystemEventHistoryError> {
        self.checkpoints
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| FileSystemEventHistoryError::EventIdUnavailable(target_path.to_owned()))
    }

    fn history(
        &self,
        _target_path: &str,
        since: &ScanIncrementalCheckpoint,
        through: &ScanIncrementalCheckpoint,
        _check: &(dyn Fn() -> Result<(), Cancelled> + Send + Sync),
    ) -> Result<FileSystemEventHistory, FileSystemEventHistoryError> {
        self.history_requests.fetch_add(1, Ordering::SeqCst);
        (self.before_history)()?;
        Ok(FileSystemEventHistory {
            since: since.clone(),
            through: through.clone(),
            events: self.events.clone(),
        })
    }
}

fn engine() -> ScanEngine<PosixFileSystem> {
    ScanEngine::new(Arc::new(PosixFileSystem))
}

fn service(stub: &Arc<HistoryStub>) -> IncrementalScanService<PosixFileSystem> {
    let provider: Arc<dyn FileSystemEventHistoryProvider> =
        Arc::clone(stub) as Arc<dyn FileSystemEventHistoryProvider>;
    IncrementalScanService::new(engine(), provider)
}

fn target(root: &TempDir) -> ScanTarget {
    ScanTarget::from_path(root.str(), None, None)
}

/// Swift `IncrementalScanResult`.
struct Run {
    snapshot: ScanSnapshot,
    execution_modes: Vec<ScanExecutionMode>,
    progress: Vec<ScanMetrics>,
}

fn run(
    operation: impl FnOnce(
        &mut dyn FnMut(ScanProgressEvent),
        &SharedCancellationCheck,
    ) -> Result<ScanSnapshot, ScanError>,
) -> Result<Run, ScanError> {
    let mut execution_modes = Vec::new();
    let mut progress = Vec::new();
    let check: SharedCancellationCheck = Arc::new(|| Ok(()));
    let snapshot = {
        let mut events = |event: ScanProgressEvent| match event {
            ScanProgressEvent::ExecutionMode(mode) => execution_modes.push(mode),
            ScanProgressEvent::Progress(metrics) => progress.push(metrics),
            ScanProgressEvent::Warning(_) | ScanProgressEvent::Finished(_) => {}
        };
        operation(&mut events, &check)?
    };
    Ok(Run {
        snapshot,
        execution_modes,
        progress,
    })
}

fn full_scan(
    service: &IncrementalScanService<PosixFileSystem>,
    target: &ScanTarget,
    options: &ScanOptions,
) -> ScanSnapshot {
    run(|events, check| {
        service.scan(
            target,
            options,
            ScanDirectoryMaterialization::Automatic,
            events,
            check,
        )
    })
    .expect("the scan succeeds")
    .snapshot
}

fn rescan(
    service: &IncrementalScanService<PosixFileSystem>,
    target: &ScanTarget,
    options: &ScanOptions,
    baseline: &ScanSnapshot,
    relisting: &[&str],
) -> Run {
    run(|events, check| service.rescan(target, options, baseline, relisting, events, check))
        .expect("the rescan succeeds")
}

fn engine_scan(target: &ScanTarget, options: &ScanOptions) -> ScanSnapshot {
    engine()
        .scan(target, options, |_| {}, || Ok(()))
        .expect("the scan succeeds")
}

fn node_ids(snapshot: &ScanSnapshot) -> Vec<String> {
    snapshot
        .tree_store
        .indexed_node_indices()
        .iter()
        .filter_map(|index| snapshot.tree_store.node(*index))
        .map(|node| node.id.clone())
        .collect()
}

/// Swift `assertEquivalent`.
fn assert_equivalent(incremental: &ScanSnapshot, full: &ScanSnapshot) {
    let full_ids = node_ids(full);
    assert_eq!(node_ids(incremental), full_ids);
    for id in &full_ids {
        assert_eq!(
            incremental.tree_store.node_by_id(id),
            full.tree_store.node_by_id(id),
            "{id}"
        );
        assert_eq!(
            incremental.tree_store.child_ids(Some(id)),
            full.tree_store.child_ids(Some(id)),
            "{id}"
        );
    }
    let (lhs, rhs) = (incremental.aggregate_stats(), full.aggregate_stats());
    assert_eq!(lhs.file_count, rhs.file_count);
    assert_eq!(lhs.directory_count, rhs.directory_count);
    assert_eq!(lhs.accessible_item_count, rhs.accessible_item_count);
    assert_eq!(lhs.inaccessible_item_count, rhs.inaccessible_item_count);
    let warnings = |snapshot: &ScanSnapshot| {
        let mut warnings: Vec<String> = snapshot
            .scan_warnings
            .iter()
            .map(|warning| format!("{:?}|{}|{}", warning.category, warning.path, warning.message))
            .collect();
        warnings.sort();
        warnings
    };
    assert_eq!(warnings(incremental), warnings(full));
}

#[test]
fn full_scan_captures_checkpoint_and_incremental_rescan_relists_changed_directory() {
    let root = TempDir::new("relist");
    let changed = root.join("Changed");
    let untouched = root.join("Untouched");
    fs::create_dir_all(&changed).unwrap();
    fs::create_dir_all(&untouched).unwrap();
    fs::write(changed.join("before.dat"), [1u8]).unwrap();
    fs::write(untouched.join("stable.dat"), [2u8]).unwrap();
    let stub = HistoryStub::new(
        &[10, 20],
        vec![FileSystemEventRecord::new(
            path_str(&changed.join("after.dat")),
            15,
            Flags::ITEM_CREATED | Flags::ITEM_IS_FILE,
        )],
    );
    let service = service(&stub);
    let target = target(&root);
    let options = ScanOptions::default();
    let baseline = full_scan(&service, &target, &options);
    assert_eq!(
        baseline.incremental_checkpoint.as_ref().map(|c| c.event_id),
        Some(10)
    );

    let untouched_before = baseline.tree_store.node_by_id(path_str(&untouched)).cloned();
    assert!(untouched_before.is_some());
    fs::write(changed.join("after.dat"), [3u8]).unwrap();
    let rescanned = rescan(&service, &target, &options, &baseline, &[]).snapshot;

    assert_eq!(
        rescanned.incremental_checkpoint.as_ref().map(|c| c.event_id),
        Some(20)
    );
    assert_eq!(rescanned.root().descendant_file_count, 3);
    assert_eq!(
        rescanned
            .tree_store
            .node_by_id(path_str(&changed))
            .map(|node| node.descendant_file_count),
        Some(2)
    );
    assert_eq!(
        rescanned.tree_store.node_by_id(path_str(&untouched)).cloned(),
        untouched_before
    );
    assert_eq!(stub.history_request_count(), 1);
}

#[test]
fn root_shallow_relist_applies_mixed_membership_changes() {
    let root = TempDir::new("mixed");
    let modified = root.join("modified.dat");
    let removed = root.join("removed.dat");
    let created = root.join("created.dat");
    let created_directory = root.join("Created");
    fs::write(&modified, [1u8]).unwrap();
    fs::write(&removed, [2u8]).unwrap();
    let stub = HistoryStub::new(
        &[10, 20],
        vec![
            FileSystemEventRecord::new(
                path_str(&modified),
                14,
                Flags::ITEM_MODIFIED | Flags::ITEM_IS_FILE,
            ),
            FileSystemEventRecord::new(path_str(&removed), 15, Flags::ITEM_REMOVED | Flags::ITEM_IS_FILE),
            FileSystemEventRecord::new(path_str(&created), 16, Flags::ITEM_CREATED | Flags::ITEM_IS_FILE),
            FileSystemEventRecord::new(
                path_str(&created_directory),
                17,
                Flags::ITEM_CREATED | Flags::ITEM_IS_DIRECTORY,
            ),
        ],
    );
    let service = service(&stub);
    let target = target(&root);
    let options = ScanOptions::default();
    let baseline = full_scan(&service, &target, &options);

    fs::write(&modified, vec![3u8; 8_192]).unwrap();
    fs::remove_file(&removed).unwrap();
    fs::write(&created, [4u8]).unwrap();
    fs::create_dir(&created_directory).unwrap();
    fs::write(created_directory.join("nested.dat"), [5u8]).unwrap();

    let result = rescan(&service, &target, &options, &baseline, &[]);
    let full = engine_scan(&target, &options);

    assert_eq!(result.execution_modes, [ScanExecutionMode::Incremental]);
    assert_equivalent(&result.snapshot, &full);
    assert_eq!(
        result
            .snapshot
            .incremental_checkpoint
            .as_ref()
            .map(|c| c.event_id),
        Some(20)
    );
    let last = result.progress.last().expect("relists report progress");
    assert_eq!(last.directories_visited, 1);
    assert!(last.progress_fraction > 0.0);
}

#[test]
fn batched_shallow_relists_match_full_scan_across_directories() {
    let root = TempDir::new("batched");
    let directories: Vec<PathBuf> = (0..3)
        .map(|index| root.join(&format!("Directory-{index}")))
        .collect();
    for directory in &directories {
        fs::create_dir(directory).unwrap();
        fs::write(directory.join("existing.dat"), [1u8]).unwrap();
    }
    let changed: Vec<PathBuf> = directories
        .iter()
        .map(|directory| directory.join("changed.dat"))
        .collect();
    let events = changed
        .iter()
        .zip(14u64..)
        .map(|(path, id)| {
            FileSystemEventRecord::new(path_str(path), id, Flags::ITEM_CREATED | Flags::ITEM_IS_FILE)
        })
        .collect();
    let stub = HistoryStub::new(&[10, 20], events);
    let service = service(&stub);
    let target = target(&root);
    let options = ScanOptions::default();
    let baseline = full_scan(&service, &target, &options);

    for path in &changed {
        fs::write(path, vec![6u8; 4_096]).unwrap();
    }
    let incremental = rescan(&service, &target, &options, &baseline, &[]).snapshot;
    let full = engine_scan(&target, &options);

    assert_equivalent(&incremental, &full);
    assert_eq!(
        incremental.incremental_checkpoint.as_ref().map(|c| c.event_id),
        Some(20)
    );
}

#[test]
fn forced_source_parent_relist_captures_move_before_events_arrive() {
    let root = TempDir::new("forced");
    let destination = TempDir::new("forced-destination");
    let source_parent = root.join("Source");
    let stable_parent = root.join("Stable");
    fs::create_dir(&source_parent).unwrap();
    fs::create_dir(&stable_parent).unwrap();
    let source = source_parent.join("moved.dat");
    fs::write(&source, vec![0x5A_u8; 16_384]).unwrap();
    fs::write(stable_parent.join("stable.dat"), [1u8]).unwrap();
    let stub = HistoryStub::new(&[10, 20], vec![]);
    let service = service(&stub);
    let target = target(&root);
    let options = ScanOptions::default();
    let baseline = full_scan(&service, &target, &options);
    let stable_before = baseline.tree_store.node_by_id(path_str(&stable_parent)).cloned();

    fs::rename(&source, destination.path().join("moved.dat")).unwrap();
    let result = rescan(
        &service,
        &target,
        &options,
        &baseline,
        &[path_str(&source_parent)],
    );
    let full = engine_scan(&target, &options);

    assert_eq!(result.execution_modes, [ScanExecutionMode::Incremental]);
    assert!(result.snapshot.tree_store.node_by_id(path_str(&source)).is_none());
    assert_eq!(result.snapshot.root().descendant_file_count, 1);
    assert_eq!(
        result
            .snapshot
            .tree_store
            .node_by_id(path_str(&stable_parent))
            .cloned(),
        stable_before
    );
    assert_eq!(
        result
            .snapshot
            .incremental_checkpoint
            .as_ref()
            .map(|c| c.event_id),
        Some(20)
    );
    assert_eq!(stub.history_request_count(), 1);
    assert_equivalent(&result.snapshot, &full);
}

#[test]
fn no_change_rescan_advances_checkpoint_without_changing_tree() {
    let root = TempDir::new("no-change");
    fs::write(root.join("stable.dat"), [1u8]).unwrap();
    let stub = HistoryStub::new(&[30, 40], vec![]);
    let service = service(&stub);
    let target = target(&root);
    let options = ScanOptions::default();
    let baseline = full_scan(&service, &target, &options);
    let result = rescan(&service, &target, &options, &baseline, &[]);

    assert_eq!(result.execution_modes, [ScanExecutionMode::IncrementalNoChanges]);
    assert_eq!(
        result
            .snapshot
            .incremental_checkpoint
            .as_ref()
            .map(|c| c.event_id),
        Some(40)
    );
    assert_eq!(
        result.snapshot.tree_store.content_id(),
        baseline.tree_store.content_id()
    );
    assert_ne!(result.snapshot.id, baseline.id);
}

#[test]
fn missing_checkpoint_reports_full_fallback_reason() {
    let root = TempDir::new("missing-checkpoint");
    fs::write(root.join("stable.dat"), [1u8]).unwrap();
    let target = target(&root);
    let options = ScanOptions::default();
    let baseline = engine_scan(&target, &options);
    let stub = HistoryStub::new(&[20], vec![]);
    let service = service(&stub);

    let result = rescan(&service, &target, &options, &baseline, &[]);

    assert_eq!(
        result.execution_modes,
        [ScanExecutionMode::FullFallback(Reason::CheckpointUnavailable)]
    );
    assert_eq!(
        result
            .snapshot
            .incremental_checkpoint
            .as_ref()
            .map(|c| c.event_id),
        Some(20)
    );
}

#[test]
fn changed_options_report_full_fallback_reason() {
    let root = TempDir::new("changed-options");
    fs::write(root.join("stable.dat"), [1u8]).unwrap();
    let stub = HistoryStub::new(&[10, 20], vec![]);
    let service = service(&stub);
    let target = target(&root);
    let baseline = full_scan(&service, &target, &ScanOptions::default());
    let mut changed_options = ScanOptions::default();
    changed_options.include_hidden_files = true;

    let result = rescan(&service, &target, &changed_options, &baseline, &[]);

    assert_eq!(
        result.execution_modes,
        [ScanExecutionMode::FullFallback(Reason::ChangedScanOptions)]
    );
    assert_eq!(result.snapshot.scan_options.as_ref(), Some(&changed_options));
    assert_eq!(
        result
            .snapshot
            .incremental_checkpoint
            .as_ref()
            .map(|c| c.event_id),
        Some(20)
    );
}

#[test]
fn unavailable_event_history_reports_full_fallback_reason() {
    let root = TempDir::new("history-unavailable");
    fs::write(root.join("stable.dat"), [1u8]).unwrap();
    let stub = HistoryStub::with_hook(
        &[10, 20, 30],
        vec![],
        Box::new(|| Err(FileSystemEventHistoryError::StreamStartFailed)),
    );
    let service = service(&stub);
    let target = target(&root);
    let options = ScanOptions::default();
    let baseline = full_scan(&service, &target, &options);

    let result = rescan(&service, &target, &options, &baseline, &[]);

    assert_eq!(
        result.execution_modes,
        [ScanExecutionMode::FullFallback(Reason::EventHistoryUnavailable)]
    );
    assert_eq!(
        result
            .snapshot
            .incremental_checkpoint
            .as_ref()
            .map(|c| c.event_id),
        Some(30)
    );
}

#[test]
fn cancelled_event_history_does_not_start_full_fallback() {
    let root = TempDir::new("history-cancelled");
    fs::write(root.join("stable.dat"), [1u8]).unwrap();
    let stub = HistoryStub::with_hook(
        &[10, 20, 30],
        vec![],
        Box::new(|| Err(FileSystemEventHistoryError::Cancelled)),
    );
    let service = service(&stub);
    let target = target(&root);
    let options = ScanOptions::default();
    let baseline = full_scan(&service, &target, &options);

    let mut execution_modes = Vec::new();
    let check: SharedCancellationCheck = Arc::new(|| Ok(()));
    let result = service.rescan::<&str>(
        &target,
        &options,
        &baseline,
        &[],
        &mut |event| {
            if let ScanProgressEvent::ExecutionMode(mode) = event {
                execution_modes.push(mode);
            }
        },
        &check,
    );

    assert!(matches!(result, Err(ScanError::Cancelled)));
    assert!(execution_modes.is_empty());
}

#[test]
fn planner_fallback_preserves_exact_reason() {
    let root = TempDir::new("planner-fallback");
    fs::write(root.join("stable.dat"), [1u8]).unwrap();
    let stub = HistoryStub::new(
        &[10, 20, 30],
        vec![FileSystemEventRecord::new(root.str(), 15, Flags::USER_DROPPED)],
    );
    let service = service(&stub);
    let target = target(&root);
    let options = ScanOptions::default();
    let baseline = full_scan(&service, &target, &options);

    let result = rescan(&service, &target, &options, &baseline, &[]);

    assert_eq!(
        result.execution_modes,
        [ScanExecutionMode::FullFallback(Reason::UserDroppedEvents)]
    );
    assert_eq!(
        result
            .snapshot
            .incremental_checkpoint
            .as_ref()
            .map(|c| c.event_id),
        Some(30)
    );
}

#[test]
fn subtree_disappearing_after_history_planning_falls_back_to_full_scan() {
    let root = TempDir::new("disappearing");
    let changed = root.join("Changed");
    fs::create_dir(&changed).unwrap();
    fs::write(changed.join("payload.dat"), [1u8]).unwrap();
    let removed = changed.clone();
    let stub = HistoryStub::with_hook(
        &[10, 20, 30],
        vec![FileSystemEventRecord::new(
            path_str(&changed),
            15,
            Flags::ITEM_MODIFIED | Flags::ITEM_IS_DIRECTORY,
        )],
        Box::new(move || {
            let _ = fs::remove_dir_all(&removed);
            Ok(())
        }),
    );
    let service = service(&stub);
    let target = target(&root);
    let options = ScanOptions::default();
    let baseline = full_scan(&service, &target, &options);

    let result = rescan(&service, &target, &options, &baseline, &[]);

    assert_eq!(
        result.execution_modes,
        [
            ScanExecutionMode::Incremental,
            ScanExecutionMode::FullFallback(Reason::SubtreeRescanFailed)
        ]
    );
    assert!(
        result
            .snapshot
            .tree_store
            .node_by_id(path_str(&changed))
            .is_none()
    );
    assert_eq!(
        result
            .snapshot
            .incremental_checkpoint
            .as_ref()
            .map(|c| c.event_id),
        Some(30)
    );
    assert_eq!(stub.history_request_count(), 1);
}

#[test]
fn unavailable_target_reports_identity_fallback_before_full_scan_fails() {
    let fixture = TempDir::new("unavailable-target");
    let root = fixture.join("target");
    fs::create_dir(&root).unwrap();
    let stub = HistoryStub::new(&[10, 20], vec![]);
    let service = service(&stub);
    let target = ScanTarget::from_path(path_str(&root), None, None);
    let options = ScanOptions::default();
    let baseline = full_scan(&service, &target, &options);
    fs::rename(&root, fixture.join("original")).unwrap();

    let mut execution_modes = Vec::new();
    let check: SharedCancellationCheck = Arc::new(|| Ok(()));
    let result = service.rescan::<&str>(
        &target,
        &options,
        &baseline,
        &[],
        &mut |event| {
            if let ScanProgressEvent::ExecutionMode(mode) = event {
                execution_modes.push(mode);
            }
        },
        &check,
    );

    assert_eq!(
        execution_modes,
        [ScanExecutionMode::FullFallback(Reason::TargetIdentityUnavailable)]
    );
    assert_eq!(stub.history_request_count(), 0);
    assert!(result.is_err());
}
