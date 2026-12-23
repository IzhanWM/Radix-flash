//! A POSIX file system whose folders a test can fail, change or block at the
//! moment a scan opens or reads them (Swift's injected `directoryContents`
//! and descriptor pool system calls).

#![allow(dead_code)]

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use radix_core::Cancelled;
use radix_core::record::{FileIdentity, FileNodeRecord};
use radix_core::snapshot::{ScanOptions, ScanSnapshot, ScanTarget, ScanTargetKind};
use radix_core::store::FileTreeStore;
use radix_fs::posix::{PosixDirectory, PosixFileSystem};
use radix_fs::{Batch, ChildName, Directory, EntryMetadata, FileSystem, VolumeCapacity};
use radix_scan::engine::ScanEngine;
use radix_scan::metadata::ScanMetadataLoader;
use radix_scan::package::PackageClassifier;

use crate::common::TempDir;

/// What a scan is about to do with a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moment {
    /// Open it relative to its open parent.
    OpenChild,
    /// Open it by path.
    OpenPath,
}

type OpenHook = Box<dyn Fn(&str, Moment) -> io::Result<()> + Send + Sync>;
/// Gets the folder, which opening of it this is, how many batches it already
/// returned, and the next batch, if there is one.
type ReadHook = Box<dyn Fn(&str, usize, usize, Option<&mut Batch>) -> io::Result<()> + Send + Sync>;

struct Hooks {
    open: OpenHook,
    read: ReadHook,
    opened: Mutex<HashMap<String, usize>>,
    open_count: AtomicUsize,
    peak_count: AtomicUsize,
}

/// Cheap to clone; clones share everything.
#[derive(Clone)]
pub struct HookFs(Arc<Hooks>);

impl HookFs {
    pub fn new(
        open: impl Fn(&str, Moment) -> io::Result<()> + Send + Sync + 'static,
        read: impl Fn(&str, usize, usize, Option<&mut Batch>) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(Hooks {
            open: Box::new(open),
            read: Box::new(read),
            opened: Mutex::default(),
            open_count: AtomicUsize::new(0),
            peak_count: AtomicUsize::new(0),
        }))
    }

    pub fn on_open(open: impl Fn(&str, Moment) -> io::Result<()> + Send + Sync + 'static) -> Self {
        Self::new(open, |_, _, _, _| Ok(()))
    }

    pub fn on_read(
        read: impl Fn(&str, usize, usize, Option<&mut Batch>) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self::new(|_, _| Ok(()), read)
    }

    /// How often a folder was opened.
    pub fn visits(&self, path: &str) -> usize {
        self.0.opened.lock().unwrap().get(path).copied().unwrap_or(0)
    }

    pub fn open_count(&self) -> usize {
        self.0.open_count.load(Ordering::SeqCst)
    }

    pub fn peak_count(&self) -> usize {
        self.0.peak_count.load(Ordering::SeqCst)
    }

    fn opened(&self, inner: PosixDirectory, path: String) -> HookDir {
        let visit = {
            let mut opened = self.0.opened.lock().unwrap();
            let visit = opened.entry(path.clone()).or_default();
            *visit += 1;
            *visit
        };
        let count = self.0.open_count.fetch_add(1, Ordering::SeqCst) + 1;
        self.0.peak_count.fetch_max(count, Ordering::SeqCst);
        HookDir {
            inner,
            path,
            visit,
            batch_count: 0,
            fs: self.clone(),
        }
    }
}

pub struct HookDir {
    inner: PosixDirectory,
    path: String,
    visit: usize,
    batch_count: usize,
    fs: HookFs,
}

impl Drop for HookDir {
    fn drop(&mut self) {
        self.fs.0.open_count.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Directory for HookDir {
    fn identity(&self) -> io::Result<FileIdentity> {
        self.inner.identity()
    }

    fn device(&self) -> io::Result<u64> {
        self.inner.device()
    }

    fn open_child(&self, name: &ChildName, expected_identity: Option<&FileIdentity>) -> io::Result<Self> {
        let path = format!("{}/{}", self.path, name.as_str());
        (self.fs.0.open)(&path, Moment::OpenChild)?;
        let inner = self.inner.open_child(name, expected_identity)?;
        Ok(self.fs.opened(inner, path))
    }

    fn read_batch(&mut self) -> io::Result<Option<Batch>> {
        let mut batch = self.inner.read_batch()?;
        (self.fs.0.read)(&self.path, self.visit, self.batch_count, batch.as_mut())?;
        self.batch_count += 1;
        Ok(batch)
    }

    fn child_metadata(&self, name: &ChildName) -> io::Result<EntryMetadata> {
        self.inner.child_metadata(name)
    }
}

impl FileSystem for HookFs {
    type Dir = HookDir;

    fn open_directory(&self, path: &str) -> io::Result<HookDir> {
        (self.0.open)(path, Moment::OpenPath)?;
        let inner = PosixFileSystem.open_directory(path)?;
        Ok(self.opened(inner, path.to_owned()))
    }

    fn metadata(&self, path: &str) -> io::Result<EntryMetadata> {
        PosixFileSystem.metadata(path)
    }

    fn volume_capacity(&self, path: &str) -> io::Result<VolumeCapacity> {
        PosixFileSystem.volume_capacity(path)
    }
}

/// An engine that takes `.app` folders for packages.
pub fn engine<F: FileSystem>(fs: F) -> ScanEngine<F> {
    let classifier = PackageClassifier::new(Arc::new(|path: &str| Some(path.ends_with(".app"))));
    ScanEngine::new(Arc::new(fs))
        .with_metadata_loader(ScanMetadataLoader::new().with_package_classifier(classifier))
}

pub fn options() -> ScanOptions {
    let mut options = ScanOptions::default();
    options.include_hidden_files = true;
    options
}

pub fn target(root: &TempDir) -> ScanTarget {
    ScanTarget::new(root.str(), root.str(), "root", ScanTargetKind::Folder)
}

pub fn scan<F: FileSystem>(engine: &ScanEngine<F>, root: &TempDir, options: &ScanOptions) -> ScanSnapshot {
    engine.scan(&target(root), options, |_| {}, || Ok(())).unwrap()
}

/// What a healthy file system would give.
pub fn healthy_scan(root: &TempDir, options: &ScanOptions) -> ScanSnapshot {
    scan(&engine(PosixFileSystem), root, options)
}

pub fn write(root: &TempDir, path: &str, size: usize) {
    let path = std::path::PathBuf::from(root.join(path));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, vec![1; size]).unwrap();
}

pub fn os_error(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}

pub fn node<'a>(tree: &'a FileTreeStore, path: &str) -> &'a FileNodeRecord {
    tree.node_by_id(path).unwrap_or_else(|| panic!("missing {path}"))
}

pub fn describe(tree: &FileTreeStore) -> Vec<String> {
    tree.indexed_node_indices()
        .iter()
        .filter_map(|&index| tree.node(index))
        .map(|node| format!("{node:?} {:?}", tree.child_ids(Some(&node.id))))
        .collect()
}

pub fn assert_same_tree(tree: &FileTreeStore, expected: &FileTreeStore) {
    for (found, expected) in describe(tree).iter().zip(&describe(expected)) {
        assert_eq!(found, expected);
    }
    assert_eq!(tree.node_count(), expected.node_count());
    assert_eq!(tree.aggregate_stats(), expected.aggregate_stats());
}

/// A cancellation that a hook can trigger.
#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn check(&self) -> impl Fn() -> Result<(), Cancelled> + Send + Sync + 'static {
        let flag = Arc::clone(&self.0);
        move || {
            if flag.load(Ordering::SeqCst) {
                Err(Cancelled)
            } else {
                Ok(())
            }
        }
    }
}
