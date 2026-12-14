//! Port of `ScanPathIndex.swift`: rejects duplicate discoveries during a
//! scan and maps node IDs to their final store offsets.
//!
//! Swift's `String` keys compare by canonical equivalence, so the scan
//! treats `/café` and `/cafe\u{301}` as one path. Here a path's key is the
//! path itself when it is ASCII and its NFC form otherwise, which gives the
//! same equality.
//!
//! ASCII paths keep one full-path map. Once a directory with a non-ASCII
//! path may have children, the index switches to compact keys: a non-ASCII
//! parent directory becomes a namespace and its children are keyed by
//! `(namespace, name)`, so long Unicode prefixes are not normalized again
//! for every child. Parent keys are hints: a path that is not directly
//! inside the hinted parent resolves its own namespace.

use foldhash::{HashMap, HashSet};
use foldhash::{HashMapExt, HashSetExt};
use std::borrow::Cow;

use radix_core::Cancelled;
use radix_core::record::FileNodeRecord;
use radix_core::store::NodeIdIndex;
use radix_core::tree::NodeIndex;
use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Copy, Debug)]
struct Namespace {
    id: usize,
    uses_parent_keys: bool,
}

#[derive(Debug)]
enum Parent {
    Pending(String),
    /// The namespace and the parent's raw path with a trailing `/`.
    Indexed(Namespace, String),
}

/// Swift `ScanPathIndex`.
#[derive(Debug, Default)]
pub struct ScanPathIndex {
    keys: HashSet<(usize, Box<str>)>,
    directory_namespaces: HashMap<String, Namespace>,
    parents: HashMap<usize, Parent>,
    full_path_keys: HashMap<String, usize>,
    compact_scan_keys: Vec<usize>,
    uses_compact_keys: bool,
}

/// The key under which Swift's `String` hashing would file `value`.
fn swift_key(value: &str) -> Cow<'_, str> {
    if value.is_ascii() {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(value.nfc().collect())
    }
}

impl ScanPathIndex {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the discovery of `path` under scan key `scan_key`; `false`
    /// when the path was already discovered. `parent_key` is the scan key of
    /// the directory it was listed in (a hint), and `may_have_children`
    /// marks directories whose children will be inserted later.
    ///
    /// # Errors
    /// [`Cancelled`] when `check` cancels while switching to compact keys.
    pub fn insert(
        &mut self,
        path: &str,
        parent_key: Option<usize>,
        scan_key: usize,
        may_have_children: bool,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<bool, Cancelled> {
        if !self.uses_compact_keys && may_have_children && !path.is_ascii() {
            self.activate_compact_keys(check)?;
        }
        let key = if self.uses_compact_keys {
            self.discovery_key(path, parent_key)
        } else {
            None
        };
        if let Some(key) = key {
            if !self.keys.insert(key) {
                return Ok(false);
            }
            self.compact_scan_keys.push(scan_key);
        } else {
            let key = swift_key(path);
            if self.full_path_keys.contains_key(key.as_ref()) {
                return Ok(false);
            }
            self.full_path_keys.insert(key.into_owned(), scan_key);
        }
        if may_have_children {
            self.parents.insert(scan_key, Parent::Pending(path.to_owned()));
        }
        Ok(true)
    }

    fn activate_compact_keys(
        &mut self,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<(), Cancelled> {
        check()?;
        self.uses_compact_keys = true;
        // Unexpected Unicode paths may precede their directory. Migrate those
        // discoveries so changing routes preserves global duplicate equality.
        let mut unicode_paths: Vec<(String, usize)> = Vec::new();
        for (offset, (path, scan_key)) in self.full_path_keys.iter().enumerate() {
            if offset.is_multiple_of(256) {
                check()?;
            }
            if !path.is_ascii() {
                unicode_paths.push((path.clone(), *scan_key));
            }
        }
        // Discovery order, so namespace IDs do not depend on hash order.
        unicode_paths.sort_unstable_by_key(|(_, scan_key)| *scan_key);
        for (offset, (path, scan_key)) in unicode_paths.into_iter().enumerate() {
            if offset.is_multiple_of(256) {
                check()?;
            }
            if let Some(key) = self.discovery_key(&path, None) {
                self.keys.insert(key);
                self.compact_scan_keys.push(scan_key);
                self.full_path_keys.remove(&path);
            }
        }
        Ok(())
    }

    fn resolve_parent(&mut self, scan_key: usize) {
        let Some(Parent::Pending(path)) = self.parents.get(&scan_key) else {
            return;
        };
        let mut prefix = path.clone();
        if !prefix.ends_with('/') {
            prefix.push('/');
        }
        let namespace = self.namespace(&prefix);
        self.parents.insert(scan_key, Parent::Indexed(namespace, prefix));
    }

    fn discovery_key(&mut self, path: &str, parent_key: Option<usize>) -> Option<(usize, Box<str>)> {
        if let Some(parent_key) = parent_key {
            self.resolve_parent(parent_key);
            if let Some(Parent::Indexed(namespace, prefix)) = self.parents.get(&parent_key)
                && path.as_bytes().starts_with(prefix.as_bytes())
                && !path[prefix.len()..].contains('/')
            {
                return namespace
                    .uses_parent_keys
                    .then(|| (namespace.id, swift_key(&path[prefix.len()..]).into()));
            }
        }
        // Unexpected entries and canonically equivalent parent spellings
        // resolve their namespace from their own path.
        let name_start = path.rfind('/').map_or(0, |slash| slash + 1);
        let namespace = self.namespace(&path[..name_start]);
        namespace
            .uses_parent_keys
            .then(|| (namespace.id, swift_key(&path[name_start..]).into()))
    }

    fn namespace(&mut self, prefix: &str) -> Namespace {
        let key = swift_key(prefix);
        if let Some(existing) = self.directory_namespaces.get(key.as_ref()) {
            return *existing;
        }
        // Canonically ASCII prefixes (including the Kelvin sign) keep
        // full-path keys, so earlier ASCII discoveries need no migration.
        let namespace = Namespace {
            id: self.directory_namespaces.len(),
            uses_parent_keys: !key.is_ascii(),
        };
        self.directory_namespaces.insert(key.into_owned(), namespace);
        namespace
    }

    /// Frees the state only discovery needs. Call [`Self::node_index`] afterwards;
    /// further inserts are not supported.
    pub fn release_discovery_state(&mut self) {
        self.keys = HashSet::new();
        self.directory_namespaces = HashMap::new();
        self.parents = HashMap::new();
    }

    /// The store offset of every discovered node, keyed by node ID. `nodes`
    /// holds the records in reverse scan-key order (scan key `k` is at
    /// `nodes.len() - k - 1`). `progress` receives the indexed count every
    /// `progress_interval` items and at the end.
    ///
    /// # Errors
    /// [`Cancelled`] when `check` cancels (checked every 256 items).
    ///
    /// # Panics
    /// If a scan key is not below `nodes.len()` or an offset exceeds `u32::MAX`.
    pub fn node_index(
        &self,
        nodes: &[FileNodeRecord],
        progress_interval: usize,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
        progress: &mut dyn FnMut(usize),
    ) -> Result<NodeIdIndex, Cancelled> {
        check()?;
        let mut indexed_items = 0usize;
        let mut index =
            NodeIdIndex::with_capacity_and_hasher(nodes.len(), foldhash::fast::RandomState::default());
        let mut add = |scan_key: usize,
                       index: &mut NodeIdIndex,
                       check: &mut dyn FnMut() -> Result<(), Cancelled>|
         -> Result<(), Cancelled> {
            let offset = nodes.len() - scan_key - 1;
            let raw = u32::try_from(offset).expect("scan tree exceeds u32::MAX nodes");
            index.insert(nodes[offset].id.clone(), NodeIndex::from_raw(raw));
            indexed_items += 1;
            if indexed_items.is_multiple_of(256) {
                check()?;
            }
            if indexed_items.is_multiple_of(progress_interval) || indexed_items == nodes.len() {
                progress(indexed_items);
            }
            Ok(())
        };
        for &scan_key in self.full_path_keys.values() {
            add(scan_key, &mut index, check)?;
        }
        if !self.compact_scan_keys.is_empty() {
            check()?;
            for &scan_key in &self.compact_scan_keys {
                add(scan_key, &mut index, check)?;
            }
        }
        check()?;
        debug_assert_eq!(index.len(), nodes.len());
        Ok(index)
    }
}
