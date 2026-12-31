//! Finds nodes by their ID without a copy of the IDs, which are paths and
//! would take a good part of a scan's memory again.

use std::hash::{BuildHasher, Hasher};

use hashbrown::HashTable;
use unicode_normalization::UnicodeNormalization;

use crate::record::FileNodeRecord;
use crate::text::swift_string_cmp;
use crate::tree::NodeIndex;

/// Node indices by the hash of the node's ID. The nodes themselves are passed
/// to each call and must be the same every time.
///
/// As with Swift's `String`, an ID can be looked up in another spelling of its
/// accents. Two nodes may still differ only in that, as they can on file
/// systems that allow such names side by side.
#[derive(Clone, Default)]
pub struct NodeIdIndex {
    table: HashTable<NodeIndex>,
}

impl std::fmt::Debug for NodeIdIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeIdIndex").field("len", &self.len()).finish()
    }
}

/// Equal for all spellings of an ID.
fn hash(id: &str) -> u64 {
    let mut hasher = foldhash::fast::FixedState::with_seed(0).build_hasher();
    if id.is_ascii() {
        hasher.write(id.as_bytes());
    } else {
        hasher.write(id.nfc().collect::<String>().as_bytes());
    }
    hasher.finish()
}

impl NodeIdIndex {
    /// With room for `count` nodes.
    #[must_use]
    pub fn with_capacity(count: usize) -> Self {
        Self {
            table: HashTable::with_capacity(count),
        }
    }

    /// Adds the node at `index`, or returns `false` if another one has its ID.
    pub fn insert(&mut self, index: NodeIndex, nodes: &[FileNodeRecord]) -> bool {
        let id = |index: NodeIndex| nodes[index.as_usize()].id.as_str();
        let new_id = id(index);
        let hash_of_new = hash(new_id);
        if self
            .table
            .find(hash_of_new, |&other| id(other) == new_id)
            .is_some()
        {
            return false;
        }
        self.table
            .insert_unique(hash_of_new, index, |&index| hash(id(index)));
        true
    }

    /// The node with exactly this ID, or one whose ID only spells accents differently.
    #[must_use]
    pub fn find(&self, id: &str, nodes: &[FileNodeRecord]) -> Option<NodeIndex> {
        let id_of = |index: NodeIndex| nodes[index.as_usize()].id.as_str();
        let hash = hash(id);
        self.table
            .find(hash, |&index| id_of(index) == id)
            .or_else(|| {
                self.table
                    .find(hash, |&index| swift_string_cmp(id_of(index), id).is_eq())
            })
            .copied()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.table.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::RecordSpec;

    fn nodes(ids: &[&str]) -> Vec<FileNodeRecord> {
        ids.iter()
            .map(|id| {
                FileNodeRecord::new(RecordSpec {
                    id: (*id).to_owned(),
                    ..RecordSpec::default()
                })
            })
            .collect()
    }

    #[test]
    fn ids_are_found_in_any_spelling_and_the_exact_one_wins() {
        let ids = [
            "/a",
            "/\u{e9}/e\u{301}",
            "/K",
            "/\u{212a}/x",
            "/e\u{301}",
            "/\u{e9}",
        ];
        let nodes = nodes(&ids);
        // Too small on purpose, so that it has to grow.
        let mut index = NodeIdIndex::with_capacity(1);
        for offset in 0..6 {
            assert!(index.insert(NodeIndex::from_raw(offset), &nodes));
        }
        assert_eq!(index.len(), 6);
        for (offset, id) in (0..).zip(ids) {
            assert_eq!(index.find(id, &nodes), Some(NodeIndex::from_raw(offset)));
        }
        for (id, offset) in [
            ("/e\u{301}/\u{e9}", 1),
            ("/\u{e9}/\u{e9}", 1),
            ("/\u{212a}", 2),
            ("/K/x", 3),
        ] {
            assert_eq!(index.find(id, &nodes), Some(NodeIndex::from_raw(offset)), "{id}");
        }
        assert_eq!(index.find("/e", &nodes), None);
    }

    #[test]
    fn an_id_is_only_added_once() {
        let nodes = nodes(&["/a", "/a"]);
        let mut index = NodeIdIndex::default();
        assert!(index.insert(NodeIndex::from_raw(0), &nodes));
        assert!(!index.insert(NodeIndex::from_raw(1), &nodes));
        assert_eq!(index.len(), 1);
    }
}
