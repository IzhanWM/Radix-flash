//! Shared fixtures for the radix-charts integration tests (Swift
//! `TestFixtures.swift` and `ChartGeometryTestSupport.swift`).

#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use radix_charts::color::ColorComponents;
use radix_charts::geometry::Rect;
use radix_charts::source::DiskMapTreeReading;
use radix_core::cancel::Cancelled;
use radix_core::store::FileTreeStore;
use radix_core::{DirectorySpec, FileNodeRecord, RecordSpec, Timestamp};

/// Swift `Date.distantPast` (seconds since the reference date).
pub const DISTANT_PAST: Timestamp = Timestamp::from_reference_seconds(-63_114_076_800.0);

/// Swift `makeTestFileNode(id:name:size:)`.
pub fn make_test_file_node(id: &str, name: &str, size: i64) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: name.to_owned(),
        allocated_size: size,
        logical_size: size,
        descendant_file_count: 1,
        ..RecordSpec::default()
    })
}

/// Swift `makeTestDirectoryNode(id:name:children:)`.
pub fn make_test_directory_node(id: &str, name: &str, children: &[&FileNodeRecord]) -> FileNodeRecord {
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

/// Swift `FileTreeStore(root:childrenByID:)`.
pub fn make_store(root: &FileNodeRecord, entries: &[(&FileNodeRecord, &[FileNodeRecord])]) -> FileTreeStore {
    let children_by_id: HashMap<String, Vec<FileNodeRecord>> = entries
        .iter()
        .map(|(parent, children)| (parent.id.clone(), children.to_vec()))
        .collect();
    FileTreeStore::from_children(root.clone(), &children_by_id)
}

/// A cancellation check that never cancels.
#[allow(clippy::unnecessary_wraps)]
pub const fn never() -> Result<(), Cancelled> {
    Ok(())
}

/// Swift `CancellationProbe`: counts checks and cancels from the
/// `throw_on_check`-th one on.
#[derive(Debug)]
pub struct CancellationProbe {
    throw_on_check: usize,
    checks: Cell<usize>,
}

impl CancellationProbe {
    pub const fn new(throw_on_check: usize) -> Self {
        Self {
            throw_on_check,
            checks: Cell::new(0),
        }
    }

    pub const fn check_count(&self) -> usize {
        self.checks.get()
    }

    pub fn check(&self) -> Result<(), Cancelled> {
        self.checks.set(self.checks.get() + 1);
        if self.checks.get() >= self.throw_on_check {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Swift `ChartReadProbe`: counts projection work at the tree boundary.
#[derive(Debug)]
pub struct ChartReadProbe {
    pub store: FileTreeStore,
    reads_by_id: RefCell<HashMap<String, usize>>,
    projected_count: Cell<usize>,
}

impl ChartReadProbe {
    pub fn new(store: FileTreeStore) -> Self {
        Self {
            store,
            reads_by_id: RefCell::new(HashMap::new()),
            projected_count: Cell::new(0),
        }
    }

    pub const fn projected_node_count(&self) -> usize {
        self.projected_count.get()
    }

    pub fn child_read_count(&self, id: &str) -> usize {
        self.reads_by_id.borrow().get(id).copied().unwrap_or(0)
    }
}

impl DiskMapTreeReading for ChartReadProbe {
    fn root_id(&self) -> &str {
        self.store.root_id()
    }

    fn node(&self, id: &str) -> Option<FileNodeRecord> {
        DiskMapTreeReading::node(&self.store, id)
    }

    fn parent_id(&self, id: &str) -> Option<String> {
        DiskMapTreeReading::parent_id(&self.store, id)
    }

    fn children(
        &self,
        id: &str,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<Vec<FileNodeRecord>, Cancelled> {
        let result = DiskMapTreeReading::children(&self.store, id, check)?;
        *self.reads_by_id.borrow_mut().entry(id.to_owned()).or_default() += 1;
        self.projected_count
            .set(self.projected_count.get() + result.len());
        Ok(result)
    }

    fn path_to(&self, id: &str) -> Vec<FileNodeRecord> {
        DiskMapTreeReading::path_to(&self.store, id)
    }
}

/// `CGRect` area (zero for empty rectangles).
pub fn area(rect: Rect) -> f64 {
    rect.width.max(0.0) * rect.height.max(0.0)
}

/// `CGRect.intersection(_:)`, as a zero-size rectangle when disjoint.
pub fn intersection(lhs: Rect, rhs: Rect) -> Rect {
    let min_x = lhs.min_x().max(rhs.min_x());
    let min_y = lhs.min_y().max(rhs.min_y());
    let max_x = lhs.max_x().min(rhs.max_x());
    let max_y = lhs.max_y().min(rhs.max_y());
    if max_x < min_x || max_y < min_y {
        return Rect::default();
    }
    Rect::new(min_x, min_y, max_x - min_x, max_y - min_y)
}

/// `CGRect.contains(_: CGRect)`.
pub fn contains_rect(outer: Rect, inner: Rect) -> bool {
    inner.min_x() >= outer.min_x()
        && inner.min_y() >= outer.min_y()
        && inner.max_x() <= outer.max_x()
        && inner.max_y() <= outer.max_y()
}

pub fn mid_x(rect: Rect) -> f64 {
    rect.x + rect.width / 2.0
}

pub fn mid_y(rect: Rect) -> f64 {
    rect.y + rect.height / 2.0
}

/// The number of distinct colours (Swift `Set(colors).count`).
pub fn distinct_count(colors: &[ColorComponents]) -> usize {
    let mut keys: Vec<(u64, u64, u64)> = colors
        .iter()
        .map(|c| (c.hue.to_bits(), c.saturation.to_bits(), c.brightness.to_bits()))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys.len()
}
