//! Port of `ScanDirectoryDescriptorPool.swift`: a budget of open directory
//! handles shared by the scan workers.
//!
//! A directory stays open while children may still be opened relative to it
//! (a [`Lease`]). The pool holds at most `max_open_descriptor_count` handles
//! (128 by default). When the budget is spent, or the process runs out of
//! descriptors (`EMFILE`/`ENFILE`) even after one other lease was evicted,
//! an open reports [`OpenOutcome::Fallback`] and the caller opens by path.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};

use radix_core::Cancelled;
use radix_core::record::FileIdentity;
use radix_fs::{ChildName, Directory, FileSystem};

use crate::ScanError;

/// The default budget.
pub const DEFAULT_MAX_OPEN_DESCRIPTOR_COUNT: usize = 128;

/// The result of an open.
#[derive(Debug)]
pub enum OpenOutcome<D: Directory> {
    Lease(Lease<D>),
    /// No descriptor is available; use the path-based fallback.
    Fallback,
}

impl<D: Directory> OpenOutcome<D> {
    /// The lease, if one was granted.
    #[must_use]
    pub fn into_lease(self) -> Option<Lease<D>> {
        match self {
            Self::Lease(lease) => Some(lease),
            Self::Fallback => None,
        }
    }
}

/// A lease's directory behind a read-write lock (Swift `pthread_rwlock_t`):
/// sibling opens relative to it share the read lock and run concurrently,
/// while listing it and closing it take the write lock.
struct LeaseInner<D: Directory> {
    id: u64,
    directory: RwLock<Option<D>>,
    pool: Arc<Shared<D>>,
}

impl<D: Directory> LeaseInner<D> {
    fn read(&self) -> RwLockReadGuard<'_, Option<D>> {
        self.directory.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Option<D>> {
        self.directory.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn close(&self) {
        let directory = self.write().take();
        if let Some(directory) = directory {
            self.pool.release(directory, self.id);
        }
    }
}

impl<D: Directory> Drop for LeaseInner<D> {
    fn drop(&mut self) {
        self.close();
    }
}

/// An open directory held from the pool (Swift `Lease`). Clones share the
/// handle; it closes on [`Lease::close`], on eviction, on pool
/// invalidation, or when the last clone is dropped.
pub struct Lease<D: Directory> {
    inner: Arc<LeaseInner<D>>,
}

impl<D: Directory> Clone for Lease<D> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<D: Directory> fmt::Debug for Lease<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lease")
            .field("id", &self.inner.id)
            .field("is_open", &self.is_open())
            .finish()
    }
}

impl<D: Directory> Lease<D> {
    /// Whether the directory is still open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.inner.read().is_some()
    }

    /// Runs `body` with the open directory, or returns `None` once closed.
    /// The lease is locked exclusively meanwhile, so eviction and sibling
    /// opens wait for `body`.
    pub fn with_directory<R>(&self, body: impl FnOnce(&mut D) -> R) -> Option<R> {
        self.inner.write().as_mut().map(body)
    }

    /// Swift `Lease.openChild(named:using:)`: opens a child under the shared
    /// lock, so siblings open concurrently; `None` once closed.
    fn open_child(
        &self,
        name: &ChildName,
        expected_identity: Option<&FileIdentity>,
    ) -> Option<io::Result<D>> {
        self.inner
            .read()
            .as_ref()
            .map(|directory| directory.open_child(name, expected_identity))
    }

    /// Closes the directory and returns its slot to the pool.
    pub fn close(&self) {
        self.inner.close();
    }

    fn ptr_eq(&self, other: &Arc<LeaseInner<D>>) -> bool {
        Arc::ptr_eq(&self.inner, other)
    }
}

struct State<D: Directory> {
    open_count: usize,
    is_invalidated: bool,
    next_id: u64,
    /// Ordered by creation, so eviction picks the oldest lease.
    active: BTreeMap<u64, Weak<LeaseInner<D>>>,
}

struct Shared<D: Directory> {
    max_open: usize,
    state: Mutex<State<D>>,
}

impl<D: Directory> Shared<D> {
    fn lock(&self) -> MutexGuard<'_, State<D>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn release(&self, directory: D, id: u64) {
        drop(directory);
        let mut state = self.lock();
        state.active.remove(&id);
        state.open_count = state.open_count.saturating_sub(1);
    }

    fn release_reservation(&self) {
        let mut state = self.lock();
        state.open_count = state.open_count.saturating_sub(1);
    }
}

/// Swift `ScanDirectoryDescriptorPool`. Share it between workers with an
/// `Arc`; dropping it invalidates it.
pub struct ScanDirectoryDescriptorPool<D: Directory> {
    shared: Arc<Shared<D>>,
}

impl<D: Directory> fmt::Debug for ScanDirectoryDescriptorPool<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.shared.lock();
        f.debug_struct("ScanDirectoryDescriptorPool")
            .field("max_open", &self.shared.max_open)
            .field("open_count", &state.open_count)
            .field("is_invalidated", &state.is_invalidated)
            .finish()
    }
}

impl<D: Directory> Default for ScanDirectoryDescriptorPool<D> {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_OPEN_DESCRIPTOR_COUNT)
    }
}

impl<D: Directory> Drop for ScanDirectoryDescriptorPool<D> {
    fn drop(&mut self) {
        self.invalidate();
    }
}

fn is_fallback_error(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE))
}

impl<D: Directory> ScanDirectoryDescriptorPool<D> {
    /// A pool of at most `max_open_descriptor_count` (at least 1) handles.
    #[must_use]
    pub fn new(max_open_descriptor_count: usize) -> Self {
        Self {
            shared: Arc::new(Shared {
                max_open: max_open_descriptor_count.max(1),
                state: Mutex::new(State {
                    open_count: 0,
                    is_invalidated: false,
                    next_id: 0,
                    active: BTreeMap::new(),
                }),
            }),
        }
    }

    /// Handles open or reserved right now.
    #[must_use]
    pub fn open_count(&self) -> usize {
        self.shared.lock().open_count
    }

    /// Opens the scan root (or any directory) by path. With a device/inode
    /// `expected_identity`, a different directory fails with `ESTALE`.
    ///
    /// # Errors
    /// [`ScanError::Cancelled`] when `check` cancels or the pool is
    /// invalidated during the open; otherwise the open or identity error.
    pub fn open_root<F: FileSystem<Dir = D> + ?Sized>(
        &self,
        fs: &F,
        path: &str,
        expected_identity: Option<&FileIdentity>,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<OpenOutcome<D>, ScanError> {
        check()?;
        if !self.reserve() {
            return Ok(OpenOutcome::Fallback);
        }
        let mut result = fs.open_directory(path);
        if result.as_ref().is_err_and(is_fallback_error) && self.evict_one(None) {
            result = fs.open_directory(path);
        }
        let directory = match result {
            Ok(directory) => directory,
            Err(error) => {
                self.shared.release_reservation();
                return if is_fallback_error(&error) {
                    Ok(OpenOutcome::Fallback)
                } else {
                    Err(error.into())
                };
            }
        };
        if let Some(expected) = expected_identity.filter(|identity| identity.is_file_system_identity()) {
            let verified = match directory.identity() {
                Ok(actual) if actual == *expected => Ok(()),
                Ok(_) => Err(ScanError::from_errno(libc::ESTALE)),
                Err(error) => Err(error.into()),
            };
            if let Err(error) = verified {
                drop(directory);
                self.shared.release_reservation();
                return Err(error);
            }
        }
        self.finish_open(directory, check)
    }

    /// Opens child `name` relative to `parent` without following symlinks.
    /// The backend verifies a device/inode `expected_identity` (`ESTALE`).
    ///
    /// # Errors
    /// As [`Self::open_root`].
    pub fn open_child(
        &self,
        name: &ChildName,
        parent: &Lease<D>,
        expected_identity: Option<&FileIdentity>,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<OpenOutcome<D>, ScanError> {
        check()?;
        if !self.reserve() {
            return Ok(OpenOutcome::Fallback);
        }
        let open = || parent.open_child(name, expected_identity);
        let Some(mut result) = open() else {
            self.shared.release_reservation();
            return Ok(OpenOutcome::Fallback);
        };
        if result.as_ref().is_err_and(is_fallback_error)
            && self.evict_one(Some(parent))
            && let Some(retried) = open()
        {
            result = retried;
        }
        match result {
            Ok(directory) => self.finish_open(directory, check),
            Err(error) => {
                self.shared.release_reservation();
                if is_fallback_error(&error) {
                    Ok(OpenOutcome::Fallback)
                } else {
                    Err(error.into())
                }
            }
        }
    }

    /// Closes every lease and refuses further opens (Swift `invalidate()`).
    pub fn invalidate(&self) {
        let leases: Vec<Arc<LeaseInner<D>>> = {
            let mut state = self.shared.lock();
            state.is_invalidated = true;
            state.active.values().filter_map(Weak::upgrade).collect()
        };
        for lease in leases {
            lease.close();
        }
    }

    fn finish_open(
        &self,
        directory: D,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<OpenOutcome<D>, ScanError> {
        if let Err(cancelled) = check() {
            drop(directory);
            self.shared.release_reservation();
            return Err(cancelled.into());
        }
        let mut state = self.shared.lock();
        if state.is_invalidated {
            drop(state);
            drop(directory);
            self.shared.release_reservation();
            return Err(ScanError::Cancelled);
        }
        let id = state.next_id;
        state.next_id += 1;
        let inner = Arc::new(LeaseInner {
            id,
            directory: RwLock::new(Some(directory)),
            pool: Arc::clone(&self.shared),
        });
        state.active.insert(id, Arc::downgrade(&inner));
        Ok(OpenOutcome::Lease(Lease { inner }))
    }

    fn reserve(&self) -> bool {
        let mut state = self.shared.lock();
        if state.is_invalidated || state.open_count >= self.shared.max_open {
            return false;
        }
        state.open_count += 1;
        true
    }

    /// Closes one lease other than `excluded`, oldest first.
    fn evict_one(&self, excluded: Option<&Lease<D>>) -> bool {
        let leases: Vec<Arc<LeaseInner<D>>> = self
            .shared
            .lock()
            .active
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        let candidate = leases
            .into_iter()
            .find(|lease| excluded.is_none_or(|excluded| !excluded.ptr_eq(lease)));
        match candidate {
            Some(lease) => {
                lease.close();
                true
            }
            None => false,
        }
    }
}
