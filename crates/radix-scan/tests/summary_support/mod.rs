//! Shared fixtures for the summary integration tests: a POSIX file system
//! that can inject listing failures (Swift's
//! `BulkDirectoryEnumerator.ForcedFailure`) and hide identities (Swift's
//! `fileSystemInfoProvider` override), plus small helpers.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use radix_core::Cancelled;
use radix_core::exclusion::ScanExclusionMatcher;
use radix_core::progress::ScanMetrics;
use radix_core::record::FileIdentity;
use radix_fs::posix::{PosixDirectory, PosixFileSystem};
use radix_fs::{Batch, ChildName, Directory, EntryMetadata, FileSystem, VolumeCapacity};
use radix_scan::summary::ProgressSink;

/// Once a directory has returned `batch_count` batches, its next read fails
/// with `error`. `ENOTSUP` fails with [`io::ErrorKind::Unsupported`], after
/// which the directory relists from the start (the backend contract).
#[derive(Clone, Copy, Debug)]
pub struct ForcedFailure {
    pub batch_count: usize,
    pub error: i32,
}

impl ForcedFailure {
    pub const fn unavailable(after_batch_count: usize) -> Self {
        Self {
            batch_count: after_batch_count,
            error: libc::ENOTSUP,
        }
    }

    pub const fn error(after_batch_count: usize, error: i32) -> Self {
        Self {
            batch_count: after_batch_count,
            error,
        }
    }
}

/// A POSIX file system with injectable failures.
#[derive(Debug, Default)]
pub struct FaultFs {
    inner: PosixFileSystem,
    global: Mutex<Option<ForcedFailure>>,
    once_by_path: Mutex<HashMap<String, ForcedFailure>>,
    hidden_identities: Mutex<HashSet<String>>,
}

impl FaultFs {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Every directory opened by path from now on fails this way.
    pub fn set_global_failure(&self, failure: Option<ForcedFailure>) {
        *self.global.lock().unwrap() = failure;
    }

    /// The next open of `path` fails this way (Swift's per-cursor failure).
    pub fn arm_once(&self, path: &str, failure: ForcedFailure) {
        self.once_by_path.lock().unwrap().insert(path.to_owned(), failure);
    }

    /// `metadata(path)` reports no identity.
    pub fn hide_identity(&self, path: &str) {
        self.hidden_identities.lock().unwrap().insert(path.to_owned());
    }
}

/// A directory of [`FaultFs`].
#[derive(Debug)]
pub struct FaultDir {
    inner: PosixDirectory,
    path: Option<String>,
    failure: Option<ForcedFailure>,
    successful_batch_count: usize,
    relists: bool,
}

impl Directory for FaultDir {
    fn identity(&self) -> io::Result<FileIdentity> {
        self.inner.identity()
    }

    fn device(&self) -> io::Result<u64> {
        self.inner.device()
    }

    fn open_child(&self, name: &ChildName, expected_identity: Option<&FileIdentity>) -> io::Result<Self> {
        Ok(Self {
            inner: self.inner.open_child(name, expected_identity)?,
            path: None,
            failure: None,
            successful_batch_count: 0,
            relists: false,
        })
    }

    fn read_batch(&mut self) -> io::Result<Option<Batch>> {
        if let Some(failure) = self.failure
            && self.successful_batch_count == failure.batch_count
        {
            self.failure = None;
            if failure.error == libc::ENOTSUP {
                self.relists = true;
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "forced unavailable listing",
                ));
            }
            return Err(io::Error::from_raw_os_error(failure.error));
        }
        if self.relists {
            self.relists = false;
            let path = self.path.as_deref().expect("relisting needs a path");
            self.inner = PosixFileSystem.open_directory(path)?;
        }
        let batch = self.inner.read_batch()?;
        if batch.is_some() {
            self.successful_batch_count += 1;
        }
        Ok(batch)
    }

    fn child_metadata(&self, name: &ChildName) -> io::Result<EntryMetadata> {
        self.inner.child_metadata(name)
    }
}

impl FileSystem for FaultFs {
    type Dir = FaultDir;

    fn open_directory(&self, path: &str) -> io::Result<FaultDir> {
        let failure = self
            .once_by_path
            .lock()
            .unwrap()
            .remove(path)
            .or(*self.global.lock().unwrap());
        Ok(FaultDir {
            inner: self.inner.open_directory(path)?,
            path: Some(path.to_owned()),
            failure,
            successful_batch_count: 0,
            relists: false,
        })
    }

    fn metadata(&self, path: &str) -> io::Result<EntryMetadata> {
        let mut metadata = self.inner.metadata(path)?;
        if self.hidden_identities.lock().unwrap().contains(path) {
            metadata.file_identity = None;
        }
        Ok(metadata)
    }

    fn volume_capacity(&self, path: &str) -> io::Result<VolumeCapacity> {
        self.inner.volume_capacity(path)
    }
}

/// An exclusion matcher for `patterns` under `root`.
pub fn matcher(patterns: &[&str], root: &str) -> Arc<ScanExclusionMatcher> {
    Arc::new(ScanExclusionMatcher::new(patterns, root, None))
}

/// Writes `count` 128-byte `payload-N.bin` files into `directory`.
pub fn make_probe_files(directory: &str, count: usize) {
    std::fs::create_dir_all(directory).unwrap();
    for index in 0..count {
        std::fs::write(format!("{directory}/payload-{index}.bin"), [0x61; 128]).unwrap();
    }
}

/// Swift `CancellationProbe`: cancels from the `throw_on_check`-th check on.
#[derive(Debug)]
pub struct CancellationProbe {
    throw_on_check: usize,
    checks: Mutex<usize>,
}

impl CancellationProbe {
    pub fn new(throw_on_check: usize) -> Arc<Self> {
        Arc::new(Self {
            throw_on_check,
            checks: Mutex::new(0),
        })
    }

    pub fn check_count(&self) -> usize {
        *self.checks.lock().unwrap()
    }

    pub fn check(&self) -> Result<(), Cancelled> {
        let mut checks = self.checks.lock().unwrap();
        *checks += 1;
        if *checks >= self.throw_on_check {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }
}

/// A sink recording every publication.
#[derive(Clone, Debug, Default)]
pub struct RecordingSink {
    publications: Arc<Mutex<Vec<ScanMetrics>>>,
}

impl RecordingSink {
    pub fn sink(&self) -> ProgressSink {
        let publications = Arc::clone(&self.publications);
        Arc::new(move |metrics: &ScanMetrics| publications.lock().unwrap().push(metrics.clone()))
    }

    pub fn publications(&self) -> Vec<ScanMetrics> {
        self.publications.lock().unwrap().clone()
    }
}

/// Swift `AtomicSummaryProgressClock`: a settable clock.
#[derive(Debug)]
pub struct TestClock {
    origin: Instant,
    offset: Mutex<Duration>,
}

impl TestClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            origin: Instant::now(),
            offset: Mutex::new(Duration::ZERO),
        })
    }

    pub fn now(&self) -> Instant {
        self.origin + *self.offset.lock().unwrap()
    }

    pub fn advance(&self, by: Duration) {
        *self.offset.lock().unwrap() += by;
    }
}

/// Descriptors this process holds open on `path` (Linux `/proc/self/fd`;
/// Swift `fixtureDescriptorCount`).
#[cfg(target_os = "linux")]
pub fn fixture_descriptor_count(path: &str) -> usize {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| std::fs::read_link(entry.path()).is_ok_and(|target| target.to_str() == Some(path)))
        .count()
}

#[cfg(not(target_os = "linux"))]
pub fn fixture_descriptor_count(_path: &str) -> usize {
    0
}

/// Whether a mode-000 directory under `scratch` is unreadable (false when
/// running as root, where permission fixtures do not apply).
pub fn permissions_are_enforced(scratch: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let probe = format!("{scratch}/permission-probe");
    std::fs::create_dir_all(&probe).unwrap();
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o000)).unwrap();
    let enforced = std::fs::read_dir(&probe).is_err();
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::remove_dir(&probe).unwrap();
    enforced
}
