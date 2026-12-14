//! Port of `ScanDirectoryDescriptorPoolTests.swift`.

mod common;

use std::collections::HashSet;
use std::io;
use std::os::unix::fs::symlink;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use common::{TempDir, never};
use radix_core::record::FileIdentity;
use radix_fs::posix::{PosixDirectory, PosixFileSystem};
use radix_fs::{Batch, ChildName, Directory, EntryMetadata, FileSystem, VolumeCapacity};
use radix_scan::ScanError;
use radix_scan::descriptor_pool::{Lease, OpenOutcome, ScanDirectoryDescriptorPool};

fn lease<D: Directory>(outcome: Result<OpenOutcome<D>, ScanError>) -> Lease<D> {
    match outcome {
        Ok(OpenOutcome::Lease(lease)) => lease,
        Ok(OpenOutcome::Fallback) => panic!("expected a lease, got a fallback"),
        Err(error) => panic!("expected a lease, got {error}"),
    }
}

fn name(value: &str) -> ChildName {
    ChildName::from_bytes(value.as_bytes()).unwrap()
}

/// Descriptors this process holds open on `path` (Linux `/proc/self/fd`).
#[cfg(target_os = "linux")]
fn fixture_descriptor_count(path: &str) -> usize {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| std::fs::read_link(entry.path()).is_ok_and(|target| target.to_str() == Some(path)))
        .count()
}

#[cfg(not(target_os = "linux"))]
fn fixture_descriptor_count(_path: &str) -> usize {
    0
}

#[test]
fn open_child_refuses_directory_replaced_by_symlink() {
    let root = TempDir::new("pool-symlink");
    let outside = TempDir::new("pool-outside");
    let child = root.join("Child");
    std::fs::create_dir(&child).unwrap();

    let pool = ScanDirectoryDescriptorPool::<PosixDirectory>::new(2);
    let root_lease = lease(pool.open_root(&PosixFileSystem, root.str(), None, &mut never));
    std::fs::remove_dir(&child).unwrap();
    symlink(outside.path(), &child).unwrap();

    let error = pool
        .open_child(&name("Child"), &root_lease, None, &mut never)
        .unwrap_err();
    let code = error.raw_os_error();
    assert!(
        matches!(code, Some(libc::ELOOP | libc::ENOTDIR)),
        "unexpected error: {error}"
    );

    std::fs::remove_file(&child).unwrap();
    std::fs::create_dir(&child).unwrap();
    let child_lease = lease(pool.open_child(&name("Child"), &root_lease, None, &mut never));
    child_lease.close();
    root_lease.close();
    assert_eq!(fixture_descriptor_count(root.str()), 0);
    assert_eq!(pool.open_count(), 0);
}

#[test]
fn open_child_rejects_identity_changed_after_enumeration() {
    let root = TempDir::new("pool-identity");
    let child = root.join("Child");
    std::fs::create_dir(&child).unwrap();

    let pool = ScanDirectoryDescriptorPool::<PosixDirectory>::new(2);
    let root_lease = lease(pool.open_root(&PosixFileSystem, root.str(), None, &mut never));
    let error = pool
        .open_child(
            &name("Child"),
            &root_lease,
            Some(&FileIdentity::file_system(0, 0)),
            &mut never,
        )
        .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ESTALE));
    assert_eq!(fixture_descriptor_count(&child), 0);
    assert_eq!(pool.open_count(), 1);

    let child_lease = lease(pool.open_child(&name("Child"), &root_lease, None, &mut never));
    child_lease.close();
    root_lease.close();
    assert_eq!(fixture_descriptor_count(root.str()), 0);
}

#[test]
fn open_root_rejects_identity_changed_after_enumeration() {
    let root = TempDir::new("pool-root-identity");
    let pool = ScanDirectoryDescriptorPool::<PosixDirectory>::new(2);
    let error = pool
        .open_root(
            &PosixFileSystem,
            root.str(),
            Some(&FileIdentity::file_system(0, 0)),
            &mut never,
        )
        .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ESTALE));
    assert_eq!(pool.open_count(), 0);
    let expected = PosixFileSystem.metadata(root.str()).unwrap().file_identity;
    lease(pool.open_root(&PosixFileSystem, root.str(), expected.as_ref(), &mut never)).close();
}

// MARK: - Tracked fake file system

type ChildOpenHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Tracker {
    state: Mutex<TrackerState>,
    /// Runs inside every child open, before the descriptor is opened.
    child_open_hook: Mutex<Option<ChildOpenHook>>,
}

impl std::fmt::Debug for Tracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tracker")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct TrackerState {
    next: i32,
    open: HashSet<i32>,
    close_calls: usize,
    fail_next_child_open: bool,
}

impl Tracker {
    fn open(&self) -> i32 {
        let mut state = self.state.lock().unwrap();
        state.next += 1;
        let descriptor = 200 + state.next;
        state.open.insert(descriptor);
        descriptor
    }

    fn close(&self, descriptor: i32) {
        let mut state = self.state.lock().unwrap();
        state.open.remove(&descriptor);
        state.close_calls += 1;
    }

    fn open_count(&self) -> usize {
        self.state.lock().unwrap().open.len()
    }

    fn close_calls(&self) -> usize {
        self.state.lock().unwrap().close_calls
    }

    fn fail_next_child_open_with_emfile(&self) {
        self.state.lock().unwrap().fail_next_child_open = true;
    }

    fn take_child_failure(&self) -> bool {
        std::mem::take(&mut self.state.lock().unwrap().fail_next_child_open)
    }
}

#[derive(Debug)]
struct FakeDirectory {
    descriptor: i32,
    tracker: Arc<Tracker>,
}

impl Drop for FakeDirectory {
    fn drop(&mut self) {
        self.tracker.close(self.descriptor);
    }
}

impl Directory for FakeDirectory {
    fn identity(&self) -> io::Result<FileIdentity> {
        Err(io::Error::from_raw_os_error(libc::EBADF))
    }

    fn device(&self) -> io::Result<u64> {
        Ok(1)
    }

    fn open_child(&self, _name: &ChildName, _expected: Option<&FileIdentity>) -> io::Result<Self> {
        let hook = self.tracker.child_open_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
        if self.tracker.take_child_failure() {
            return Err(io::Error::from_raw_os_error(libc::EMFILE));
        }
        Ok(Self {
            descriptor: self.tracker.open(),
            tracker: Arc::clone(&self.tracker),
        })
    }

    fn read_batch(&mut self) -> io::Result<Option<Batch>> {
        Ok(None)
    }

    fn child_metadata(&self, _name: &ChildName) -> io::Result<EntryMetadata> {
        Err(io::Error::from_raw_os_error(libc::ENOENT))
    }
}

type RootHook = Box<dyn Fn(&str) -> Option<io::Error> + Send + Sync>;

struct FakeFileSystem {
    tracker: Arc<Tracker>,
    /// Runs before each root open; an error replaces the open.
    root_hook: Option<RootHook>,
    /// Runs after a successful root open.
    after_root_open: Option<Box<dyn Fn() + Send + Sync>>,
}

impl FakeFileSystem {
    fn new(tracker: &Arc<Tracker>) -> Self {
        Self {
            tracker: Arc::clone(tracker),
            root_hook: None,
            after_root_open: None,
        }
    }
}

impl FileSystem for FakeFileSystem {
    type Dir = FakeDirectory;

    fn open_directory(&self, path: &str) -> io::Result<FakeDirectory> {
        if let Some(error) = self.root_hook.as_ref().and_then(|hook| hook(path)) {
            return Err(error);
        }
        let directory = FakeDirectory {
            descriptor: self.tracker.open(),
            tracker: Arc::clone(&self.tracker),
        };
        if let Some(after) = &self.after_root_open {
            after();
        }
        Ok(directory)
    }

    fn metadata(&self, _path: &str) -> io::Result<EntryMetadata> {
        Err(io::Error::from_raw_os_error(libc::ENOENT))
    }

    fn volume_capacity(&self, _path: &str) -> io::Result<VolumeCapacity> {
        Err(io::Error::from_raw_os_error(libc::ENOSYS))
    }
}

#[test]
fn emfile_evicts_another_lease_and_retries_once() {
    let tracker = Arc::new(Tracker::default());
    let fs = FakeFileSystem::new(&tracker);
    let pool = ScanDirectoryDescriptorPool::new(4);
    let root_lease = lease(pool.open_root(&fs, "/virtual/root", None, &mut never));
    let disposable = lease(pool.open_child(&name("Child"), &root_lease, None, &mut never));
    tracker.fail_next_child_open_with_emfile();

    let retried = lease(pool.open_child(&name("Child"), &root_lease, None, &mut never));

    assert!(!disposable.is_open());
    assert!(retried.is_open());
    assert!(root_lease.is_open());
    assert_eq!(tracker.open_count(), 2);
    retried.close();
    root_lease.close();
    assert_eq!(tracker.open_count(), 0);
    assert_eq!(pool.open_count(), 0);
}

#[test]
fn eviction_survives_leases_released_on_other_threads() {
    let tracker = Arc::new(Tracker::default());
    let mut fs = FakeFileSystem::new(&tracker);
    fs.root_hook = Some(Box::new(|path| {
        (path == "/virtual/exhausted").then(|| io::Error::from_raw_os_error(libc::EMFILE))
    }));
    let fs = Arc::new(fs);
    let pool = Arc::new(ScanDirectoryDescriptorPool::new(1_024));
    let deadline = Instant::now() + Duration::from_millis(300);

    // Dropping leases in batches lets a drop land while eviction holds a snapshot.
    let holders: Vec<_> = (0..4)
        .map(|_| {
            let (fs, pool) = (Arc::clone(&fs), Arc::clone(&pool));
            std::thread::spawn(move || {
                while Instant::now() < deadline {
                    let leases: Vec<_> = (0..64)
                        .map(|_| pool.open_root(&*fs, "/virtual/lease", None, &mut never))
                        .collect();
                    drop(leases);
                }
            })
        })
        .collect();
    let evictor = {
        let (fs, pool) = (Arc::clone(&fs), Arc::clone(&pool));
        std::thread::spawn(move || {
            while Instant::now() < deadline + Duration::from_millis(20) {
                let outcome = pool.open_root(&*fs, "/virtual/exhausted", None, &mut never);
                assert!(matches!(outcome, Ok(OpenOutcome::Fallback)));
            }
        })
    };
    for holder in holders {
        holder.join().unwrap();
    }
    evictor.join().unwrap();
    assert_eq!(tracker.open_count(), 0);
    assert_eq!(pool.open_count(), 0);
}

#[test]
fn low_budget_falls_back_without_exceeding_peak_and_recovers_after_close() {
    let tracker = Arc::new(Tracker::default());
    let fs = FakeFileSystem::new(&tracker);
    let pool = ScanDirectoryDescriptorPool::new(2);
    let root_lease = lease(pool.open_root(&fs, "/virtual/root", None, &mut never));
    let first_child = lease(pool.open_child(&name("Child"), &root_lease, None, &mut never));

    assert!(matches!(
        pool.open_child(&name("Child"), &root_lease, None, &mut never),
        Ok(OpenOutcome::Fallback)
    ));
    assert_eq!(tracker.open_count(), 2);

    first_child.close();
    let replacement = lease(pool.open_child(&name("Child"), &root_lease, None, &mut never));
    assert_eq!(tracker.open_count(), 2);

    replacement.close();
    root_lease.close();
    assert_eq!(tracker.open_count(), 0);
}

#[test]
fn dropping_the_last_clone_closes_the_lease() {
    let tracker = Arc::new(Tracker::default());
    let fs = FakeFileSystem::new(&tracker);
    let pool = ScanDirectoryDescriptorPool::new(2);
    let root_lease = lease(pool.open_root(&fs, "/virtual/root", None, &mut never));
    let clone = root_lease.clone();
    drop(root_lease);
    assert_eq!(tracker.open_count(), 1);
    drop(clone);
    assert_eq!(tracker.open_count(), 0);
    assert_eq!(pool.open_count(), 0);
}

#[test]
fn cancellation_closes_every_active_lease_and_rejects_new_opens() {
    let tracker = Arc::new(Tracker::default());
    let fs = FakeFileSystem::new(&tracker);
    let pool = ScanDirectoryDescriptorPool::new(4);
    let root_lease = lease(pool.open_root(&fs, "/virtual/root", None, &mut never));
    let child_lease = lease(pool.open_child(&name("Child"), &root_lease, None, &mut never));

    pool.invalidate();

    assert!(!root_lease.is_open());
    assert!(!child_lease.is_open());
    assert_eq!(tracker.open_count(), 0);
    assert!(matches!(
        pool.open_root(&fs, "/virtual/root", None, &mut never),
        Ok(OpenOutcome::Fallback)
    ));
}

#[test]
fn cancellation_during_open_closes_in_flight_descriptor() {
    let tracker = Arc::new(Tracker::default());
    let pool_cell: Arc<OnceLock<Arc<ScanDirectoryDescriptorPool<FakeDirectory>>>> = Arc::new(OnceLock::new());
    let mut fs = FakeFileSystem::new(&tracker);
    let (hook_tracker, hook_pool) = (Arc::clone(&tracker), Arc::clone(&pool_cell));
    fs.after_root_open = Some(Box::new(move || {
        assert_eq!(hook_tracker.open_count(), 1);
        // Cancel after the open succeeds, before the pool registers its lease.
        hook_pool.get().unwrap().invalidate();
    }));
    let pool = Arc::new(ScanDirectoryDescriptorPool::new(1));
    assert!(pool_cell.set(Arc::clone(&pool)).is_ok());

    let result = pool.open_root(&fs, "/virtual/root", None, &mut never);
    assert!(matches!(result, Err(ScanError::Cancelled)));
    assert_eq!(tracker.open_count(), 0);
    assert_eq!(
        tracker.close_calls(),
        1,
        "the in-flight descriptor must be closed exactly once"
    );
}

#[test]
fn cancellation_check_after_open_closes_the_descriptor() {
    let tracker = Arc::new(Tracker::default());
    let fs = FakeFileSystem::new(&tracker);
    let pool = ScanDirectoryDescriptorPool::new(1);
    let mut calls = 0;
    let mut check = || {
        calls += 1;
        if calls > 1 {
            Err(radix_core::Cancelled)
        } else {
            Ok(())
        }
    };
    let result = pool.open_root(&fs, "/virtual/root", None, &mut check);
    assert!(matches!(result, Err(ScanError::Cancelled)));
    assert_eq!(tracker.open_count(), 0);
    assert_eq!(pool.open_count(), 0);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExclusiveOperation {
    Enumerate,
    Close,
}

/// Swift `testSiblingOpensOverlapAndExcludeOtherOperations`: sibling opens
/// share the parent's lock, while listing or closing the parent waits for
/// them to finish.
#[test]
fn sibling_opens_overlap_and_exclude_other_operations() {
    use std::sync::mpsc;
    const WAIT: Duration = Duration::from_secs(2);

    for operation in [ExclusiveOperation::Enumerate, ExclusiveOperation::Close] {
        let tracker = Arc::new(Tracker::default());
        let (entered_tx, entered) = mpsc::channel::<()>();
        let (resume, resume_rx) = mpsc::channel::<()>();
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        *tracker.child_open_hook.lock().unwrap() = Some(Arc::new(move || {
            entered_tx.send(()).unwrap();
            let _ = resume_rx.lock().unwrap().recv_timeout(Duration::from_secs(10));
        }));
        let fs = FakeFileSystem::new(&tracker);
        let pool = Arc::new(ScanDirectoryDescriptorPool::new(16));
        let parent = lease(pool.open_root(&fs, "/virtual/root", None, &mut never));

        let (finished_tx, finished) = mpsc::channel::<()>();
        for child in ["First", "Second"] {
            let (pool, parent, finished_tx) = (Arc::clone(&pool), parent.clone(), finished_tx.clone());
            std::thread::spawn(move || {
                if let Ok(OpenOutcome::Lease(child)) =
                    pool.open_child(&name(child), &parent, None, &mut never)
                {
                    child.close();
                }
                finished_tx.send(()).unwrap();
            });
        }
        // Both siblings are inside their opens at once.
        entered.recv_timeout(WAIT).expect("the first sibling open starts");
        entered
            .recv_timeout(WAIT)
            .expect("the second sibling open overlaps the first");

        let (started_tx, started) = mpsc::channel::<()>();
        let (completed_tx, completed) = mpsc::channel::<()>();
        let exclusive_parent = parent.clone();
        std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            match operation {
                ExclusiveOperation::Enumerate => {
                    exclusive_parent.with_directory(|_| completed_tx.send(()).unwrap());
                }
                ExclusiveOperation::Close => {
                    exclusive_parent.close();
                    completed_tx.send(()).unwrap();
                }
            }
        });
        started.recv_timeout(WAIT).unwrap();
        resume.send(()).unwrap();
        finished.recv_timeout(WAIT).expect("one sibling finishes");
        assert!(
            completed.recv_timeout(Duration::from_millis(50)).is_err(),
            "{operation:?} must wait for the sibling still opening"
        );
        resume.send(()).unwrap();
        finished.recv_timeout(WAIT).expect("the other sibling finishes");
        completed
            .recv_timeout(WAIT)
            .expect("the exclusive operation runs");
        assert_eq!(parent.is_open(), operation == ExclusiveOperation::Enumerate);
        parent.close();
        assert_eq!(tracker.close_calls(), 3, "{operation:?}");
        assert_eq!(tracker.open_count(), 0, "{operation:?}");
    }
}
