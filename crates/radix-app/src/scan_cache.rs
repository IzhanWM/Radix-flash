//! The sidebar scan cache (Swift `SidebarScanCacheController` and
//! `CompletedScanCache`): finished scans of sidebar targets (Smart Locations
//! and Recent Scans) are kept, so choosing one again shows it at once.
//!
//! Entries are keyed by target and scan options and charged their full
//! backing tree, within a 250k-node budget that drops the least recently
//! used scans first. A target inside a kept (or the shown) scan is shown as
//! a scope of that tree, derived on a worker thread, instead of scanned.
//! Discarded snapshots are freed on a background thread; while that is
//! pending, no new scan is admitted (Swift's release queue).
//!
//! Swift's external file transfer revalidation (`markExternalFileTransfer`
//! and the reconciliation requests) is not ported: the app has no drag-out
//! transfers yet.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Duration;

use radix_core::Cancelled;
use radix_core::discard::{IdentityComparison, Mark};
use radix_core::record::FileNodeRecord;
use radix_core::snapshot::{ScanIncrementalCheckpoint, ScanOptions, ScanSnapshot, ScanTarget, SnapshotId};

/// Swift `AppModel`'s `completedScanCacheMaxTotalNodeCount`.
pub const COMPLETED_SCAN_CACHE_MAX_TOTAL_NODE_COUNT: usize = 250_000;

/// Requests a repaint once a scope is ready (egui's `request_repaint`).
type Repaint = Arc<dyn Fn() + Send + Sync>;

/// A cached scan: its target and the options it ran with.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ScanCacheKey {
    target_id: String,
    options: ScanOptions,
}

impl ScanCacheKey {
    #[must_use]
    pub fn new(target: &ScanTarget, options: &ScanOptions) -> Self {
        Self {
            target_id: target.id.clone(),
            options: options.clone(),
        }
    }
}

/// Swift `ScanCacheSnapshotVersion`: tells a replaced snapshot from the
/// one it replaced, even when the snapshot ID is kept.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SnapshotVersion {
    id: SnapshotId,
    content_id: u64,
    checkpoint: Option<ScanIncrementalCheckpoint>,
}

impl SnapshotVersion {
    fn of(snapshot: &ScanSnapshot) -> Self {
        Self {
            id: snapshot.id,
            content_id: snapshot.tree_store.content_id(),
            checkpoint: snapshot.incremental_checkpoint.clone(),
        }
    }
}

// MARK: - Release queue

/// Frees discarded snapshots off the UI thread (Swift
/// `BackgroundReleaseQueue`). Freeing a large tree takes a while on older
/// Macs, and the cache must not take on more while that is pending.
struct ReleaseQueue {
    pending: Arc<AtomicUsize>,
    sender: Option<Sender<Arc<ScanSnapshot>>>,
    /// Tests: discarded snapshots wait here until released by hand.
    held: Option<Vec<Arc<ScanSnapshot>>>,
}

impl std::fmt::Debug for ReleaseQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReleaseQueue")
            .field("pending", &self.pending.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl ReleaseQueue {
    fn background() -> Self {
        Self {
            pending: Arc::new(AtomicUsize::new(0)),
            sender: None,
            held: None,
        }
    }

    #[cfg(test)]
    fn held() -> Self {
        Self {
            held: Some(Vec::new()),
            ..Self::background()
        }
    }

    fn discard(&mut self, snapshot: Arc<ScanSnapshot>) {
        if let Some(held) = self.held.as_mut() {
            held.push(snapshot);
            return;
        }
        // Another owner (usually the shown scan) keeps the tree alive, so
        // dropping this reference frees nothing.
        if Arc::strong_count(&snapshot) > 1 {
            return;
        }
        if self.sender.is_none() {
            self.sender = spawn_release_thread(Arc::clone(&self.pending));
        }
        let Some(sender) = &self.sender else {
            return;
        };
        self.pending.fetch_add(1, Ordering::AcqRel);
        if let Err(failed) = sender.send(snapshot) {
            self.pending.fetch_sub(1, Ordering::AcqRel);
            self.sender = None;
            drop(failed);
        }
    }

    fn is_releasing(&self) -> bool {
        self.held.as_ref().is_some_and(|held| !held.is_empty()) || self.pending.load(Ordering::Acquire) > 0
    }

    /// Tests: frees what [`Self::held`] kept (Swift `waitForPendingReleases`).
    #[cfg(test)]
    fn finish_releases(&mut self) {
        if let Some(held) = self.held.as_mut() {
            held.clear();
        }
    }
}

fn spawn_release_thread(pending: Arc<AtomicUsize>) -> Option<Sender<Arc<ScanSnapshot>>> {
    let (sender, receiver) = mpsc::channel::<Arc<ScanSnapshot>>();
    std::thread::Builder::new()
        .name("radix-snapshot-release".to_owned())
        .spawn(move || {
            for snapshot in receiver {
                drop(snapshot);
                pending.fetch_sub(1, Ordering::AcqRel);
            }
        })
        .ok()?;
    Some(sender)
}

// MARK: - Completed scan cache

/// Swift `CompletedScanCache`: finished snapshots by key, least recently
/// used first out, within a node budget.
#[derive(Debug)]
struct CompletedScanCache {
    max_total_node_count: usize,
    releases: ReleaseQueue,
    snapshots_by_key: HashMap<ScanCacheKey, Arc<ScanSnapshot>>,
    /// Oldest first.
    keys_by_recency: Vec<ScanCacheKey>,
    total_node_count: usize,
}

impl CompletedScanCache {
    fn new(max_total_node_count: usize, releases: ReleaseQueue) -> Self {
        Self {
            max_total_node_count: max_total_node_count.max(1),
            releases,
            snapshots_by_key: HashMap::new(),
            keys_by_recency: Vec::new(),
            total_node_count: 0,
        }
    }

    /// The most recently used key whose entry passes `predicate`.
    fn most_recent_key(
        &self,
        predicate: impl Fn(&ScanCacheKey, &ScanSnapshot) -> bool,
    ) -> Option<ScanCacheKey> {
        self.keys_by_recency
            .iter()
            .rev()
            .find(|&key| {
                self.snapshots_by_key
                    .get(key)
                    .is_some_and(|snapshot| predicate(key, &**snapshot))
            })
            .cloned()
    }

    fn snapshot(&mut self, key: &ScanCacheKey) -> Option<Arc<ScanSnapshot>> {
        let snapshot = Arc::clone(self.snapshots_by_key.get(key)?);
        self.mark_recently_used(key);
        Some(snapshot)
    }

    /// The most recently used snapshot of `target`, or of a tree that
    /// contains it, scanned with `options`.
    fn most_recent_snapshot(
        &mut self,
        target: &ScanTarget,
        options: &ScanOptions,
    ) -> Option<Arc<ScanSnapshot>> {
        let key = self.most_recent_key(|key, snapshot| {
            key.options == *options
                && (key.target_id == target.id || snapshot.tree_store.node_by_id(&target.id).is_some())
        })?;
        self.snapshot(&key)
    }

    fn store(&mut self, snapshot: Arc<ScanSnapshot>, key: ScanCacheKey) {
        if !snapshot.is_complete {
            return;
        }
        let backing_id = snapshot.tree_store.backing_storage_id();
        // Keep one entry per backing tree. A cached parent can produce every
        // contained scope without charging the tree again.
        let containing_key = self.most_recent_key(|candidate, cached| {
            candidate.options == key.options
                && cached.tree_store.backing_storage_id() == backing_id
                && cached.tree_store.node_by_id(&snapshot.target.id).is_some()
                && (*candidate != key || cached.id == snapshot.id)
        });
        if let Some(containing_key) = containing_key {
            if containing_key != key {
                self.remove_snapshot(&key);
            }
            self.mark_recently_used(&containing_key);
            return;
        }

        // No new ownership while discarded trees are still being freed: even
        // repeated clear/store cycles hold only what the first eviction did.
        // Entries that this scan would have replaced are stale, so go too.
        if self.releases.is_releasing() {
            self.remove_all();
            return;
        }

        let superseded: Vec<ScanCacheKey> = self
            .keys_by_recency
            .iter()
            .filter(|candidate| {
                **candidate == key
                    || self
                        .snapshots_by_key
                        .get(*candidate)
                        .is_some_and(|cached| cached.tree_store.backing_storage_id() == backing_id)
            })
            .cloned()
            .collect();
        for candidate in &superseded {
            self.remove_snapshot(candidate);
        }
        self.total_node_count += snapshot.tree_store.backing_node_capacity();
        self.snapshots_by_key.insert(key.clone(), snapshot);
        self.mark_recently_used(&key);
        // One oversized tree stays available for folder navigation; past
        // that, the budget wins over keeping older scans.
        while self.total_node_count > self.max_total_node_count && self.snapshots_by_key.len() > 1 {
            let Some(oldest) = self.keys_by_recency.first().cloned() else {
                break;
            };
            self.remove_snapshot(&oldest);
        }
    }

    fn remove_all(&mut self) {
        self.keys_by_recency.clear();
        self.total_node_count = 0;
        for (_, snapshot) in self.snapshots_by_key.drain() {
            self.releases.discard(snapshot);
        }
    }

    fn is_releasing(&self) -> bool {
        self.releases.is_releasing()
    }

    fn mark_recently_used(&mut self, key: &ScanCacheKey) {
        self.keys_by_recency.retain(|candidate| candidate != key);
        self.keys_by_recency.push(key.clone());
    }

    fn remove_snapshot(&mut self, key: &ScanCacheKey) {
        self.keys_by_recency.retain(|candidate| candidate != key);
        if let Some(snapshot) = self.snapshots_by_key.remove(key) {
            self.total_node_count = self
                .total_node_count
                .saturating_sub(snapshot.tree_store.backing_node_capacity());
            self.releases.discard(snapshot);
        }
    }
}

// MARK: - Sidebar controller

/// What choosing a sidebar target needs.
#[derive(Debug)]
pub enum SidebarResolution {
    /// The shown scan is already this target's.
    Current,
    /// Show this finished snapshot now.
    Restore(Arc<ScanSnapshot>),
    /// A scope of a kept tree is being derived; see
    /// [`SidebarScanCache::poll_sidebar_scope`].
    Scoping,
    /// Nothing reusable: scan the target.
    Scan,
}

/// How a derived scope ended.
#[derive(Debug)]
pub enum ScopeOutcome {
    /// Show this scope of a kept tree.
    Restore(Arc<ScanSnapshot>),
    /// The scope could not be derived (or the cache was cleared meanwhile):
    /// scan the target.
    Scan(ScanTarget),
}

enum ScopeResult {
    Scoped(Option<Box<ScanSnapshot>>),
    Cancelled,
    Failed,
}

/// A scope being derived on a worker thread (Swift `sidebarScopeTask`).
struct PendingScope {
    target: ScanTarget,
    options: ScanOptions,
    baseline: Arc<ScanSnapshot>,
    containing_key: ScanCacheKey,
    canonical_key: ScanCacheKey,
    canonical_version: Option<SnapshotVersion>,
    cache_generation: u64,
    cancel: Arc<AtomicBool>,
    /// `None` until a job runs (tests run jobs by hand).
    receiver: Option<Receiver<ScopeResult>>,
    ready: Option<ScopeResult>,
    repaint: Repaint,
}

/// The moved items whose rows may still be in a shown tree (Swift
/// `movedDisplayedNodes`).
#[derive(Debug)]
struct MovedNodes {
    snapshot_id: SnapshotId,
    nodes: Vec<FileNodeRecord>,
}

/// Swift `SidebarScanCacheController`.
pub struct SidebarScanCache {
    cache: CompletedScanCache,
    active_scan_cache_key: Option<ScanCacheKey>,
    displayed_scan_cache_key: Option<ScanCacheKey>,
    moved_displayed_nodes: Option<MovedNodes>,
    pending_scope: Option<PendingScope>,
    cache_generation: u64,
    /// A scope's original parent stays its canonical baseline until a new
    /// scan starts for the scope's target.
    containing_key_by_scope: HashMap<ScanCacheKey, ScanCacheKey>,
    /// Tests: scope jobs wait for [`Self::run_pending_scope`].
    runs_scopes_by_hand: bool,
}

impl std::fmt::Debug for SidebarScanCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SidebarScanCache")
            .field("cache", &self.cache)
            .field("displayed_scan_cache_key", &self.displayed_scan_cache_key)
            .field("has_pending_scope", &self.pending_scope.is_some())
            .finish_non_exhaustive()
    }
}

impl SidebarScanCache {
    #[must_use]
    pub fn new(max_total_node_count: usize) -> Self {
        Self::with_parts(max_total_node_count, ReleaseQueue::background(), false)
    }

    fn with_parts(max_total_node_count: usize, releases: ReleaseQueue, runs_scopes_by_hand: bool) -> Self {
        Self {
            cache: CompletedScanCache::new(max_total_node_count, releases),
            active_scan_cache_key: None,
            displayed_scan_cache_key: None,
            moved_displayed_nodes: None,
            pending_scope: None,
            cache_generation: 0,
            containing_key_by_scope: HashMap::new(),
            runs_scopes_by_hand,
        }
    }

    pub fn cancel_pending_sidebar_target_restore(&mut self) {
        if let Some(pending) = self.pending_scope.take() {
            pending.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub fn clear_active_scan_tracking(&mut self) {
        self.active_scan_cache_key = None;
    }

    pub fn clear_displayed_snapshot(&mut self) {
        self.displayed_scan_cache_key = None;
        self.moved_displayed_nodes = None;
    }

    /// Items of the shown `snapshot` went to the Trash: until it no longer
    /// has them, the shown tree cannot stand in for a fresh scan.
    pub fn invalidate_displayed_nodes(&mut self, nodes: &[FileNodeRecord], snapshot: &ScanSnapshot) {
        let mut retained: Vec<FileNodeRecord> = match self.moved_displayed_nodes.take() {
            Some(moved) if moved.snapshot_id == snapshot.id => moved
                .nodes
                .into_iter()
                .filter(|node| may_contain(node, snapshot))
                .collect(),
            _ => Vec::new(),
        };
        retained.extend(nodes.iter().cloned());
        self.moved_displayed_nodes = Some(MovedNodes {
            snapshot_id: snapshot.id,
            nodes: retained,
        });
    }

    fn is_reusable(&mut self, snapshot: &ScanSnapshot) -> bool {
        let Some(moved) = &self.moved_displayed_nodes else {
            return true;
        };
        if moved.snapshot_id == snapshot.id && moved.nodes.iter().any(|node| may_contain(node, snapshot)) {
            return false;
        }
        self.moved_displayed_nodes = None;
        true
    }

    /// Forgets every kept scan (files changed on disk).
    pub fn clear_cache(&mut self) {
        self.cache_generation = self.cache_generation.wrapping_add(1);
        self.cache.remove_all();
        self.containing_key_by_scope.clear();
    }

    pub fn prepare_for_scan_start(&mut self, target: &ScanTarget, options: &ScanOptions) {
        let key = ScanCacheKey::new(target, options);
        self.containing_key_by_scope.remove(&key);
        self.active_scan_cache_key = Some(key);
        self.clear_displayed_snapshot();
    }

    /// A scan finished, a folder rescan updated the shown scan, or a kept
    /// snapshot was shown: keep it for its target.
    pub fn handle_completed_scan_snapshot(&mut self, snapshot: &Arc<ScanSnapshot>) {
        let key = self
            .active_scan_cache_key
            .take()
            .or_else(|| self.displayed_scan_cache_key.clone());
        let Some(key) = key.filter(|key| key.target_id == snapshot.target.id) else {
            return;
        };
        if self.is_reusable(snapshot) {
            self.cache.store(Arc::clone(snapshot), key.clone());
        }
        self.displayed_scan_cache_key = Some(key);
    }

    /// Swift `applyCachedOrContainedSidebarTarget`: shows `target` from the
    /// shown or a kept scan when one has it. `current` is the scan on
    /// screen; `repaint` is called when a scope finishes off the UI thread.
    pub fn apply_cached_or_contained_sidebar_target(
        &mut self,
        target: &ScanTarget,
        options: &ScanOptions,
        current: Option<&Arc<ScanSnapshot>>,
        repaint: impl Fn() + Send + Sync + 'static,
    ) -> SidebarResolution {
        let repaint: Repaint = Arc::new(repaint);
        let key = ScanCacheKey::new(target, options);
        let current = match current {
            Some(snapshot) if self.is_reusable(snapshot) => Some(snapshot),
            _ => None,
        };
        if let Some(snapshot) = current
            && snapshot.target.id == target.id
            && self.displayed_scan_cache_key.as_ref() == Some(&key)
        {
            return self.apply_exact_cached_snapshot(Arc::clone(snapshot), key, current);
        }

        if self.schedule_contained_sidebar_target_restore(target, options, current, current, &repaint) {
            return SidebarResolution::Scoping;
        }

        if let Some(cached) = self.cache.most_recent_snapshot(target, options) {
            if cached.target.id == target.id {
                return self.apply_exact_cached_snapshot(cached, key, current);
            }
            if self.schedule_contained_sidebar_target_restore(
                target,
                options,
                Some(&cached),
                current,
                &repaint,
            ) {
                return SidebarResolution::Scoping;
            }
        }

        if let Some(cached) = self.cache.snapshot(&key) {
            return self.apply_exact_cached_snapshot(cached, key, current);
        }
        SidebarResolution::Scan
    }

    fn apply_exact_cached_snapshot(
        &mut self,
        snapshot: Arc<ScanSnapshot>,
        key: ScanCacheKey,
        current: Option<&Arc<ScanSnapshot>>,
    ) -> SidebarResolution {
        self.cancel_pending_sidebar_target_restore();
        self.active_scan_cache_key = None;
        self.displayed_scan_cache_key = Some(key);
        if current.map(|current| current.id) == Some(snapshot.id) {
            SidebarResolution::Current
        } else {
            SidebarResolution::Restore(snapshot)
        }
    }

    fn schedule_contained_sidebar_target_restore(
        &mut self,
        target: &ScanTarget,
        options: &ScanOptions,
        containing: Option<&Arc<ScanSnapshot>>,
        current: Option<&Arc<ScanSnapshot>>,
        repaint: &Repaint,
    ) -> bool {
        let Some(containing) = containing else {
            return false;
        };
        if containing.target.id == target.id
            || !self.can_scope(containing, options, current)
            || containing.tree_store.node_by_id(&target.id).is_none()
        {
            return false;
        }

        let containing_key = ScanCacheKey::new(&containing.target, options);
        let canonical_key = self
            .containing_key_by_scope
            .get(&containing_key)
            .cloned()
            .unwrap_or_else(|| containing_key.clone());
        let canonical_version = self
            .cache
            .snapshot(&canonical_key)
            .map(|snapshot| SnapshotVersion::of(&snapshot));
        self.cancel_pending_sidebar_target_restore();
        let mut pending = PendingScope {
            target: target.clone(),
            options: options.clone(),
            baseline: Arc::clone(containing),
            containing_key,
            canonical_key,
            canonical_version,
            cache_generation: self.cache_generation,
            cancel: Arc::new(AtomicBool::new(false)),
            receiver: None,
            ready: None,
            repaint: Arc::clone(repaint),
        };
        self.start_scope_job(&mut pending);
        self.pending_scope = Some(pending);
        true
    }

    fn start_scope_job(&self, pending: &mut PendingScope) {
        pending.ready = None;
        pending.receiver = if self.runs_scopes_by_hand {
            None
        } else {
            Some(spawn_scope_job(
                Arc::clone(&pending.baseline),
                pending.target.clone(),
                Arc::clone(&pending.cancel),
                Arc::clone(&self.cache.releases.pending),
                Arc::clone(&pending.repaint),
            ))
        };
    }

    /// Whether a scope is being derived.
    #[cfg(test)]
    const fn has_pending_scope(&self) -> bool {
        self.pending_scope.is_some()
    }

    /// Call once per frame: the outcome of the pending scope once it is
    /// ready. `is_target_active` tells whether its target is still the
    /// chosen sidebar row.
    pub fn poll_sidebar_scope(
        &mut self,
        is_target_active: impl Fn(&ScanTarget) -> bool,
    ) -> Option<ScopeOutcome> {
        let pending = self.pending_scope.as_mut()?;
        if pending.ready.is_none() {
            let receiver = pending.receiver.as_ref()?;
            pending.ready = Some(match receiver.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => ScopeResult::Failed,
            });
        }
        // A scan completed during cleanup may have missed admission. Retain
        // the parent before showing a scope, so going back to the parent
        // needs no scan.
        if self.cache.is_releasing() {
            (pending.repaint)();
            return None;
        }
        let mut pending = self.pending_scope.take()?;
        let scoped = match pending.ready.take() {
            Some(ScopeResult::Scoped(scoped)) => scoped,
            Some(ScopeResult::Cancelled) | None => return None,
            Some(ScopeResult::Failed) => {
                return is_target_active(&pending.target).then(|| ScopeOutcome::Scan(pending.target.clone()));
            }
        };
        if !is_target_active(&pending.target) {
            return None;
        }
        if self.cache_generation != pending.cache_generation {
            return Some(ScopeOutcome::Scan(pending.target));
        }

        let canonical_parent = self.cache.snapshot(&pending.canonical_key);
        let changed_canonical_parent = canonical_parent.filter(|latest| {
            pending
                .canonical_version
                .as_ref()
                .is_some_and(|version| SnapshotVersion::of(latest) != *version)
        });
        let latest = match changed_canonical_parent {
            Some(latest) => Some(latest),
            None => self.cache.snapshot(&pending.containing_key),
        };
        if let Some(latest) = latest
            && SnapshotVersion::of(&latest) != SnapshotVersion::of(&pending.baseline)
        {
            // The parent was replaced while the scope was derived. Derive
            // the same target from the replacement and check again.
            pending.containing_key = ScanCacheKey::new(&latest.target, &pending.options);
            pending.baseline = latest;
            self.start_scope_job(&mut pending);
            self.pending_scope = Some(pending);
            return None;
        }

        let Some(scoped) = scoped else {
            return Some(ScopeOutcome::Scan(pending.target));
        };
        self.cache
            .store(Arc::clone(&pending.baseline), pending.containing_key.clone());
        let target_id = pending.target.id.as_str();
        let original_parent = self.containing_key_by_scope.get(&pending.containing_key).cloned();
        let backing_id = pending.baseline.tree_store.backing_storage_id();
        let scope_parent_key = self
            .cache
            .most_recent_key(|key, snapshot| {
                Some(key) == original_parent.as_ref() && snapshot.tree_store.node_by_id(target_id).is_some()
            })
            .or_else(|| {
                self.cache.most_recent_key(|key, snapshot| {
                    key.options == pending.options
                        && snapshot.tree_store.node_by_id(target_id).is_some()
                        && snapshot.tree_store.backing_storage_id() == backing_id
                })
            })
            .unwrap_or_else(|| pending.containing_key.clone());
        let key = ScanCacheKey::new(&pending.target, &pending.options);
        self.containing_key_by_scope.insert(key.clone(), scope_parent_key);
        self.active_scan_cache_key = None;
        self.displayed_scan_cache_key = Some(key);
        Some(ScopeOutcome::Restore(Arc::from(scoped)))
    }

    /// Swift `canScope`: the shown scan scopes only with the options it was
    /// shown with.
    fn can_scope(
        &self,
        snapshot: &ScanSnapshot,
        options: &ScanOptions,
        current: Option<&Arc<ScanSnapshot>>,
    ) -> bool {
        if current.map(|current| current.id) != Some(snapshot.id) {
            return true;
        }
        self.displayed_scan_cache_key
            .as_ref()
            .is_some_and(|key| key.options == *options)
    }

    /// Tests: derives the pending scope on this thread.
    #[cfg(test)]
    fn run_pending_scope(&mut self) {
        if let Some(pending) = self.pending_scope.as_mut()
            && pending.ready.is_none()
        {
            pending.ready = Some(match pending.baseline.scoped(pending.target.clone(), || Ok(())) {
                Ok(scoped) => ScopeResult::Scoped(scoped.map(Box::new)),
                Err(Cancelled) => ScopeResult::Cancelled,
            });
        }
    }
}

/// Swift `mayContain`: whether `snapshot` may still show `node`.
fn may_contain(node: &FileNodeRecord, snapshot: &ScanSnapshot) -> bool {
    snapshot
        .tree_store
        .node_by_id(&node.id)
        .is_some_and(|current| Mark::compare_identity(node, current) != IdentityComparison::Different)
}

/// Derives the scope on a worker thread, then waits for discarded trees to
/// be freed before handing it over (Swift `waitForPendingReleases`).
fn spawn_scope_job(
    baseline: Arc<ScanSnapshot>,
    target: ScanTarget,
    cancel: Arc<AtomicBool>,
    releases_pending: Arc<AtomicUsize>,
    repaint: Repaint,
) -> Receiver<ScopeResult> {
    let (sender, receiver) = mpsc::channel();
    // When the thread cannot start, the dropped sender reads as a failure.
    let _ = std::thread::Builder::new()
        .name("radix-sidebar-scope".to_owned())
        .spawn(move || {
            let check = || {
                if cancel.load(Ordering::Relaxed) {
                    Err(Cancelled)
                } else {
                    Ok(())
                }
            };
            let result = match baseline.scoped(target, check) {
                Ok(scoped) => ScopeResult::Scoped(scoped.map(Box::new)),
                Err(Cancelled) => ScopeResult::Cancelled,
            };
            drop(baseline);
            while releases_pending.load(Ordering::Acquire) > 0 && !cancel.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(2));
            }
            if !cancel.load(Ordering::Relaxed) && sender.send(result).is_ok() {
                repaint();
            }
        });
    receiver
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use radix_core::snapshot::{SnapshotSpec, now};
    use radix_core::store::FileTreeStore;
    use radix_core::{DirectorySpec, FileIdentity, RecordSpec};

    use super::*;

    // MARK: Fixtures

    fn name_of(path: &str) -> String {
        path.rsplit('/').next().unwrap_or(path).to_owned()
    }

    fn file(id: &str, identity: Option<FileIdentity>) -> FileNodeRecord {
        FileNodeRecord::new(RecordSpec {
            id: id.to_owned(),
            path: id.to_owned(),
            name: name_of(id),
            is_directory: false,
            allocated_size: 10,
            logical_size: 10,
            descendant_file_count: 1,
            file_identity: identity,
            ..RecordSpec::default()
        })
    }

    fn directory(id: &str, children: &[&FileNodeRecord]) -> FileNodeRecord {
        FileNodeRecord::directory(
            DirectorySpec {
                id: id.to_owned(),
                path: id.to_owned(),
                name: name_of(id),
                last_modified: None,
                file_identity: None,
                link_count: 1,
                is_package: false,
                is_accessible: true,
            },
            children.iter().copied(),
        )
    }

    fn tree(root: &FileNodeRecord, entries: &[(&FileNodeRecord, Vec<&FileNodeRecord>)]) -> FileTreeStore {
        let children_by_id: HashMap<String, Vec<FileNodeRecord>> = entries
            .iter()
            .map(|(parent, children)| {
                (
                    parent.id.clone(),
                    children.iter().map(|&child| child.clone()).collect(),
                )
            })
            .collect();
        FileTreeStore::from_children(root.clone(), &children_by_id)
    }

    fn snapshot_with(target: ScanTarget, store: FileTreeStore, id: Option<SnapshotId>) -> Arc<ScanSnapshot> {
        let mut spec = SnapshotSpec::new(target, store, now(), Some(now()), Vec::new(), true);
        spec.id = id;
        Arc::new(ScanSnapshot::new(spec))
    }

    fn target(path: &str) -> ScanTarget {
        ScanTarget::from_path(path, None, None)
    }

    /// Swift `makeCacheSnapshot`.
    fn cache_snapshot(path: &str, child_count: usize) -> Arc<ScanSnapshot> {
        let children: Vec<FileNodeRecord> = (0..child_count)
            .map(|index| file(&format!("{path}/file-{index}.txt"), None))
            .collect();
        let child_refs: Vec<&FileNodeRecord> = children.iter().collect();
        let root = directory(path, &child_refs);
        let store = tree(&root, &[(&root, child_refs.clone())]);
        snapshot_with(target(path), store, None)
    }

    /// Swift `makeParentAndChildSnapshot`: `/cache/root/child/file.txt`.
    fn parent_and_child() -> (Arc<ScanSnapshot>, ScanTarget) {
        let leaf = file("/cache/root/child/file.txt", None);
        let child = directory("/cache/root/child", &[&leaf]);
        let root = directory("/cache/root", &[&child]);
        let store = tree(&root, &[(&root, vec![&child]), (&child, vec![&leaf])]);
        (
            snapshot_with(target("/cache/root"), store, None),
            target("/cache/root/child"),
        )
    }

    fn hidden_files() -> ScanOptions {
        ScanOptions {
            include_hidden_files: true,
            ..ScanOptions::default()
        }
    }

    fn held_cache(max_total_node_count: usize) -> CompletedScanCache {
        CompletedScanCache::new(max_total_node_count, ReleaseQueue::held())
    }

    fn controller(max_total_node_count: usize) -> SidebarScanCache {
        SidebarScanCache::with_parts(max_total_node_count, ReleaseQueue::held(), true)
    }

    fn key(snapshot: &ScanSnapshot, options: &ScanOptions) -> ScanCacheKey {
        ScanCacheKey::new(&snapshot.target, options)
    }

    fn scope_of(snapshot: &ScanSnapshot, target: &ScanTarget) -> Arc<ScanSnapshot> {
        Arc::new(snapshot.scoped(target.clone(), || Ok(())).unwrap().unwrap())
    }

    fn apply(
        controller: &mut SidebarScanCache,
        target: &ScanTarget,
        options: &ScanOptions,
        current: Option<&Arc<ScanSnapshot>>,
    ) -> SidebarResolution {
        controller.apply_cached_or_contained_sidebar_target(target, options, current, || {})
    }

    fn scanned(controller: &mut SidebarScanCache, snapshot: &Arc<ScanSnapshot>, options: &ScanOptions) {
        controller.prepare_for_scan_start(&snapshot.target, options);
        controller.handle_completed_scan_snapshot(snapshot);
    }

    /// Runs the pending scope and returns what it restores.
    fn finish_scope(controller: &mut SidebarScanCache) -> Option<ScopeOutcome> {
        controller.run_pending_scope();
        controller.poll_sidebar_scope(|_| true)
    }

    fn restored(outcome: Option<ScopeOutcome>) -> Arc<ScanSnapshot> {
        match outcome {
            Some(ScopeOutcome::Restore(snapshot)) => snapshot,
            other => panic!("expected a restored scope, got {other:?}"),
        }
    }

    // MARK: CompletedScanCache

    #[test]
    fn trims_least_recently_used_snapshots_to_budget() {
        let mut cache = held_cache(2);
        let options = ScanOptions::default();
        let first = cache_snapshot("/cache/first", 0);
        let second = cache_snapshot("/cache/second", 0);
        let third = cache_snapshot("/cache/third", 0);

        cache.store(Arc::clone(&first), key(&first, &options));
        cache.store(Arc::clone(&second), key(&second, &options));
        assert!(cache.snapshot(&key(&first, &options)).is_some());
        cache.store(Arc::clone(&third), key(&third, &options));

        assert!(cache.snapshot(&key(&first, &options)).is_some());
        assert!(cache.snapshot(&key(&second, &options)).is_none());
        assert!(cache.snapshot(&key(&third, &options)).is_some());
    }

    #[test]
    fn replacing_a_snapshot_keeps_the_node_budget_accurate() {
        let mut cache = held_cache(3);
        let options = ScanOptions::default();
        let replaced = cache_snapshot("/cache/replaced", 0);
        let second = cache_snapshot("/cache/second", 1);

        cache.store(Arc::clone(&replaced), key(&replaced, &options));
        cache.store(Arc::clone(&replaced), key(&replaced, &options));
        cache.store(Arc::clone(&second), key(&second, &options));

        assert_eq!(cache.total_node_count, 3);
        assert!(cache.snapshot(&key(&replaced, &options)).is_some());
        assert!(cache.snapshot(&key(&second, &options)).is_some());
    }

    #[test]
    fn charges_the_full_backing_tree_for_a_scope() {
        let (parent, child_target) = parent_and_child();
        let scope = scope_of(&parent, &child_target);
        let mut cache = held_cache(3);
        let other = cache_snapshot("/cache/other", 0);
        let options = ScanOptions::default();
        assert_eq!(scope.tree_store.node_count(), 2);

        cache.store(Arc::clone(&scope), key(&scope, &options));
        cache.store(Arc::clone(&other), key(&other, &options));

        assert!(cache.snapshot(&key(&scope, &options)).is_none());
        assert!(cache.snapshot(&key(&other, &options)).is_some());
    }

    #[test]
    fn keeps_the_parent_instead_of_duplicate_scopes() {
        let (parent, child_target) = parent_and_child();
        let scope = scope_of(&parent, &child_target);
        let mut cache = held_cache(4);
        let other = cache_snapshot("/cache/other", 0);
        let options = ScanOptions::default();

        cache.store(Arc::clone(&parent), key(&parent, &options));
        cache.store(Arc::clone(&other), key(&other, &options));
        cache.store(Arc::clone(&scope), key(&scope, &options));

        assert!(cache.snapshot(&key(&parent, &options)).is_some());
        assert!(cache.snapshot(&key(&other, &options)).is_some());
        assert!(cache.snapshot(&key(&scope, &options)).is_none());
        let found = cache.most_recent_snapshot(&scope.target, &options).unwrap();
        assert_eq!(found.id, parent.id);
    }

    #[test]
    fn replaces_a_scope_with_its_parent_without_double_charging() {
        let (parent, child_target) = parent_and_child();
        let scope = scope_of(&parent, &child_target);
        let mut cache = held_cache(4);
        let other = cache_snapshot("/cache/other", 0);
        let options = ScanOptions::default();

        cache.store(Arc::clone(&scope), key(&scope, &options));
        cache.store(Arc::clone(&parent), key(&parent, &options));
        cache.releases.finish_releases();
        cache.store(Arc::clone(&other), key(&other, &options));

        assert!(cache.snapshot(&key(&scope, &options)).is_none());
        assert!(cache.snapshot(&key(&parent, &options)).is_some());
        assert!(cache.snapshot(&key(&other, &options)).is_some());
    }

    #[test]
    fn recounts_a_replacement_with_a_different_backing_tree() {
        let mut cache = held_cache(3);
        let large = cache_snapshot("/cache/replaced", 4);
        let small = cache_snapshot("/cache/replaced", 0);
        let other = cache_snapshot("/cache/other", 1);
        let options = ScanOptions::default();

        cache.store(Arc::clone(&large), key(&large, &options));
        cache.store(Arc::clone(&small), key(&small, &options));
        cache.releases.finish_releases();
        cache.store(Arc::clone(&other), key(&other, &options));

        assert_eq!(cache.snapshot(&key(&small, &options)).unwrap().id, small.id);
        assert!(cache.snapshot(&key(&other, &options)).is_some());
    }

    #[test]
    fn stops_admission_while_discarded_ownership_is_pending() {
        let first = cache_snapshot("/cache/first", 0);
        let (second, child_target) = parent_and_child();
        let scope = scope_of(&second, &child_target);
        let mut cache = held_cache(1);
        let options = ScanOptions::default();
        let first_key = key(&first, &options);
        let second_key = key(&second, &options);

        cache.store(Arc::clone(&first), first_key.clone());
        cache.store(Arc::clone(&second), second_key.clone());
        assert!(cache.snapshot(&first_key).is_none());
        assert!(cache.snapshot(&second_key).is_some());
        cache.store(Arc::clone(&scope), key(&scope, &options));
        assert!(cache.snapshot(&second_key).is_some());
        // Nothing is freed yet: new scans cannot add to retained ownership,
        // including replacement and clear cycles.
        for _ in 0..10 {
            cache.store(Arc::clone(&first), first_key.clone());
            assert!(cache.snapshot(&first_key).is_none());
            cache.store(Arc::clone(&second), second_key.clone());
            assert!(cache.snapshot(&second_key).is_none());
            cache.remove_all();
        }
        assert!(cache.snapshot(&first_key).is_none());
        assert!(cache.snapshot(&second_key).is_none());
        cache.releases.finish_releases();

        cache.store(Arc::clone(&first), first_key.clone());
        assert!(cache.snapshot(&first_key).is_some());
    }

    #[test]
    fn finds_a_recent_matching_or_containing_snapshot_with_matching_options() {
        let mut cache = held_cache(100);
        let child = directory("/cache/root/child", &[]);
        let root = directory("/cache/root", &[&child]);
        let snapshot = snapshot_with(target("/cache/root"), tree(&root, &[(&root, vec![&child])]), None);
        let options = hidden_files();

        cache.store(Arc::clone(&snapshot), key(&snapshot, &options));

        let child_target = target("/cache/root/child");
        assert_eq!(
            cache
                .most_recent_snapshot(&child_target, &options)
                .map(|found| found.id),
            Some(snapshot.id)
        );
        assert_eq!(
            cache
                .most_recent_snapshot(&snapshot.target, &options)
                .map(|found| found.id),
            Some(snapshot.id)
        );
        assert!(
            cache
                .most_recent_snapshot(&child_target, &ScanOptions::default())
                .is_none()
        );
    }

    #[test]
    fn drops_only_the_last_owner_on_the_release_thread() {
        let mut queue = ReleaseQueue::background();
        let shown = cache_snapshot("/cache/shown", 0);
        queue.discard(Arc::clone(&shown));
        assert!(queue.sender.is_none(), "a shared snapshot frees nothing");
        queue.discard(cache_snapshot("/cache/evicted", 2));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while queue.is_releasing() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!queue.is_releasing());
    }

    // MARK: SidebarScanCache

    #[test]
    fn restores_an_exact_cached_sidebar_target() {
        let mut controller = controller(100);
        let snapshot = cache_snapshot("/cache/exact", 0);
        let options = hidden_files();
        scanned(&mut controller, &snapshot, &options);

        match apply(&mut controller, &snapshot.target, &options, None) {
            SidebarResolution::Restore(restored) => assert_eq!(restored.id, snapshot.id),
            other => panic!("expected a restore, got {other:?}"),
        }
        assert!(!controller.has_pending_scope());
    }

    #[test]
    fn the_shown_scan_of_the_target_needs_nothing() {
        let mut controller = controller(100);
        let snapshot = cache_snapshot("/cache/exact", 0);
        let options = ScanOptions::default();
        scanned(&mut controller, &snapshot, &options);

        assert!(matches!(
            apply(&mut controller, &snapshot.target, &options, Some(&snapshot)),
            SidebarResolution::Current
        ));
    }

    #[test]
    fn retains_the_parent_after_a_scan_misses_admission_during_cleanup() {
        let mut controller = controller(1);
        let (parent, child_target) = parent_and_child();
        let options = ScanOptions::default();
        // Freeing stays pending, so the third scan misses cache admission.
        for snapshot in [
            cache_snapshot("/cache/first", 0),
            cache_snapshot("/cache/second", 0),
            Arc::clone(&parent),
        ] {
            scanned(&mut controller, &snapshot, &options);
        }
        assert!(matches!(
            apply(&mut controller, &parent.target, &options, Some(&parent)),
            SidebarResolution::Current
        ));
        assert!(matches!(
            apply(&mut controller, &child_target, &options, Some(&parent)),
            SidebarResolution::Scoping
        ));
        controller.run_pending_scope();
        assert!(
            controller.poll_sidebar_scope(|_| true).is_none(),
            "waits for freeing"
        );
        controller.cache.releases.finish_releases();
        let child = restored(controller.poll_sidebar_scope(|_| true));
        controller.handle_completed_scan_snapshot(&child);

        match apply(&mut controller, &parent.target, &options, Some(&child)) {
            SidebarResolution::Restore(snapshot) => assert_eq!(snapshot.id, parent.id),
            other => panic!("expected the parent, got {other:?}"),
        }
    }

    #[test]
    fn replaces_the_displayed_cached_snapshot_after_a_refresh() {
        let mut controller = controller(100);
        let cached = cache_snapshot("/cache/refreshed", 1);
        let refreshed_file = file("/cache/refreshed/refreshed.txt", None);
        let refreshed_root = directory("/cache/refreshed", &[&refreshed_file]);
        let refreshed = snapshot_with(
            cached.target.clone(),
            tree(&refreshed_root, &[(&refreshed_root, vec![&refreshed_file])]),
            Some(cached.id),
        );
        let options = ScanOptions::default();

        scanned(&mut controller, &cached, &options);
        // A folder rescan of the shown scan keeps its ID.
        controller.handle_completed_scan_snapshot(&refreshed);

        let SidebarResolution::Restore(restored) = apply(&mut controller, &cached.target, &options, None)
        else {
            panic!("expected a restore");
        };
        assert_eq!(restored.id, cached.id);
        let children: Vec<&str> = restored
            .tree_store
            .children(Some("/cache/refreshed"))
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(children, ["/cache/refreshed/refreshed.txt"]);
    }

    #[test]
    fn keeps_the_current_cached_parent_when_a_child_scope_is_pending() {
        let mut controller = controller(100);
        let (parent, child_target) = parent_and_child();
        let options = hidden_files();
        scanned(&mut controller, &parent, &options);

        assert!(matches!(
            apply(&mut controller, &child_target, &options, Some(&parent)),
            SidebarResolution::Scoping
        ));
        assert!(matches!(
            apply(&mut controller, &parent.target, &options, Some(&parent)),
            SidebarResolution::Current
        ));
        controller.run_pending_scope();
        assert!(controller.poll_sidebar_scope(|_| true).is_none());
        assert!(!controller.has_pending_scope());
    }

    #[test]
    fn prefers_a_newer_containing_snapshot_after_a_target_detour() {
        let mut controller = controller(100);
        let (parent, child_target) = parent_and_child();
        let stale_file = file("/cache/root/child/stale.txt", None);
        let stale_root = directory("/cache/root/child", &[&stale_file]);
        let stale = snapshot_with(
            child_target.clone(),
            tree(&stale_root, &[(&stale_root, vec![&stale_file])]),
            None,
        );
        let unrelated = cache_snapshot("/cache/unrelated", 0);
        let options = hidden_files();

        scanned(&mut controller, &stale, &options);
        scanned(&mut controller, &parent, &options);

        assert!(matches!(
            apply(&mut controller, &child_target, &options, Some(&unrelated)),
            SidebarResolution::Scoping
        ));
        let scope = restored(finish_scope(&mut controller));
        assert!(
            scope
                .tree_store
                .node_by_id("/cache/root/child/file.txt")
                .is_some()
        );
        assert!(
            scope
                .tree_store
                .node_by_id("/cache/root/child/stale.txt")
                .is_none()
        );
    }

    #[test]
    fn scopes_the_current_sidebar_snapshot_when_displayed_options_match() {
        let mut controller = controller(100);
        let (parent, child_target) = parent_and_child();
        let options = hidden_files();
        scanned(&mut controller, &parent, &options);

        assert!(matches!(
            apply(&mut controller, &child_target, &options, Some(&parent)),
            SidebarResolution::Scoping
        ));
        let scope = restored(finish_scope(&mut controller));
        assert_eq!(scope.target, child_target);
        assert_eq!(scope.root().id, child_target.id);
    }

    #[test]
    fn does_not_scope_the_current_snapshot_when_displayed_options_differ() {
        let mut controller = controller(100);
        let (parent, child_target) = parent_and_child();
        scanned(&mut controller, &parent, &hidden_files());

        assert!(matches!(
            apply(
                &mut controller,
                &child_target,
                &ScanOptions::default(),
                Some(&parent)
            ),
            SidebarResolution::Scan
        ));
        assert!(!controller.has_pending_scope());
    }

    #[test]
    fn an_inactive_target_drops_its_scope() {
        let mut controller = controller(100);
        let (parent, child_target) = parent_and_child();
        let options = ScanOptions::default();
        scanned(&mut controller, &parent, &options);

        apply(&mut controller, &child_target, &options, Some(&parent));
        controller.run_pending_scope();
        assert!(controller.poll_sidebar_scope(|_| false).is_none());
        assert!(!controller.has_pending_scope());
    }

    #[test]
    fn a_suspended_scope_uses_the_replaced_parent() {
        let mut controller = controller(100);
        let (parent, child_target) = parent_and_child();
        let options = ScanOptions::default();
        scanned(&mut controller, &parent, &options);
        assert!(matches!(
            apply(&mut controller, &child_target, &options, Some(&parent)),
            SidebarResolution::Scoping
        ));
        // A folder rescan replaces the shown parent while the scope is derived.
        let refreshed = Arc::new(
            parent
                .removing_nodes(&["/cache/root/child/file.txt"], || Ok(()))
                .unwrap()
                .unwrap(),
        );
        controller.handle_completed_scan_snapshot(&refreshed);
        controller.cache.releases.finish_releases();

        assert!(
            finish_scope(&mut controller).is_none(),
            "derives again from the replacement"
        );
        let scope = restored(finish_scope(&mut controller));
        assert!(
            scope
                .tree_store
                .node_by_id("/cache/root/child/file.txt")
                .is_none()
        );
        assert!(scope.tree_store.node_by_id("/cache/root/child").is_some());
    }

    #[test]
    fn a_scope_requires_a_fresh_scan_while_the_shown_tree_still_has_a_moved_file() {
        let mut controller = controller(100);
        let (parent, child_target) = parent_and_child();
        let options = ScanOptions::default();
        scanned(&mut controller, &parent, &options);
        let removed = parent
            .tree_store
            .node_by_id("/cache/root/child/file.txt")
            .unwrap()
            .clone();
        controller.clear_cache();
        controller.invalidate_displayed_nodes(&[removed], &parent);

        assert!(matches!(
            apply(&mut controller, &child_target, &options, Some(&parent)),
            SidebarResolution::Scan
        ));
    }

    #[test]
    fn sidebar_reuse_rejects_moved_rows_unless_the_file_is_different() {
        for (current_inode, requires_scan) in [(1, true), (2, false)] {
            let mut controller = controller(100);
            let options = ScanOptions::default();
            let snapshot_id = radix_core::snapshot::new_snapshot_id();
            let moved = file("/cache/root/file.txt", Some(FileIdentity::file_system(1, 1)));
            let current = file(
                "/cache/root/file.txt",
                Some(FileIdentity::file_system(1, current_inode)),
            );
            let containing = |node: &FileNodeRecord| {
                let root = directory("/cache/root", &[node]);
                snapshot_with(
                    target("/cache/root"),
                    tree(&root, &[(&root, vec![node])]),
                    Some(snapshot_id),
                )
            };
            let original = containing(&moved);
            scanned(&mut controller, &original, &options);
            controller.clear_cache();
            controller.invalidate_displayed_nodes(&[moved], &original);

            let resolution = apply(
                &mut controller,
                &original.target,
                &options,
                Some(&containing(&current)),
            );
            assert_eq!(
                matches!(resolution, SidebarResolution::Scan),
                requires_scan,
                "inode {current_inode}: {resolution:?}"
            );
        }
    }

    #[test]
    fn the_shown_tree_is_reusable_once_the_moved_rows_are_gone() {
        let mut controller = controller(100);
        let (parent, child_target) = parent_and_child();
        let options = ScanOptions::default();
        scanned(&mut controller, &parent, &options);
        let moved = parent
            .tree_store
            .node_by_id("/cache/root/child/file.txt")
            .unwrap()
            .clone();
        controller.clear_cache();
        controller.invalidate_displayed_nodes(&[moved], &parent);
        let updated = Arc::new(
            parent
                .removing_nodes(&["/cache/root/child/file.txt"], || Ok(()))
                .unwrap()
                .unwrap(),
        );

        assert!(matches!(
            apply(&mut controller, &child_target, &options, Some(&updated)),
            SidebarResolution::Scoping
        ));
    }

    #[test]
    fn a_scope_pending_when_the_cache_is_cleared_starts_a_fresh_scan() {
        let mut controller = controller(100);
        let (parent, child_target) = parent_and_child();
        let options = ScanOptions::default();
        scanned(&mut controller, &parent, &options);
        assert!(matches!(
            apply(&mut controller, &child_target, &options, Some(&parent)),
            SidebarResolution::Scoping
        ));

        controller.clear_cache();
        controller.cache.releases.finish_releases();
        match finish_scope(&mut controller) {
            Some(ScopeOutcome::Scan(target)) => assert_eq!(target, child_target),
            other => panic!("expected a scan, got {other:?}"),
        }
    }

    #[test]
    fn a_scope_on_a_worker_thread_reports_back() {
        let mut controller = SidebarScanCache::new(100);
        let (parent, child_target) = parent_and_child();
        let options = ScanOptions::default();
        scanned(&mut controller, &parent, &options);
        assert!(matches!(
            apply(&mut controller, &child_target, &options, Some(&parent)),
            SidebarResolution::Scoping
        ));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let outcome = loop {
            if let Some(outcome) = controller.poll_sidebar_scope(|_| true) {
                break Some(outcome);
            }
            if std::time::Instant::now() >= deadline {
                break None;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(restored(outcome).target, child_target);
    }
}
