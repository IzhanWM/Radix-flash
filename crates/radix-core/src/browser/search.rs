//! Whole-scan search (Swift `FileSearchService` and `SearchNormalizer`).
//!
//! Text matches the normalized name and kind of a node, and, when the query
//! contains `/` or `\`, its path. Paths are never materialized per node: each
//! entry keeps its normalized last component and a slot for its parent's
//! path, and path matching carries Knuth-Morris-Pratt state down the
//! directory topology. The index is built on the first text search and
//! reused while the snapshot and tree content stay the same.
//!
//! Normalization folds case (full Unicode case folding) and removes
//! combining marks after canonical decomposition, the counterpart of
//! Foundation's `folding(options: [.caseInsensitive, .diacriticInsensitive])`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;
use unicode_segmentation::UnicodeSegmentation;

use crate::browser::query::{FileBrowserQuery, ItemKindFilter, PreparedQuery};
use crate::browser::results::sorted;
use crate::browser::sorting::FileNodeTableComparator;
use crate::cancel::{Cancelled, check_every_256};
use crate::labels::{display_name, item_kind};
use crate::path::{has_character_prefix, is_grapheme_boundary};
use crate::record::FileNodeRecord;
use crate::store::FileTreeStore;
use crate::tree::NodeIndex;

/// Identifies the scan snapshot an index belongs to.
pub type SnapshotId = u128;

const NO_SLOT: u32 = u32::MAX;

type Check<'a> = &'a mut dyn FnMut() -> Result<(), Cancelled>;

/// Case- and diacritic-insensitive form used for matching.
#[must_use]
pub fn normalize(value: &str) -> String {
    if value.is_ascii() {
        return value.to_ascii_lowercase();
    }
    let stripped: String = value.nfd().filter(|c| !is_combining_mark(*c)).collect();
    caseless::default_case_fold_str(&stripped).nfc().collect()
}

/// [`normalize`], skipping the work for ASCII without capitals.
#[must_use]
pub fn normalize_path_component(value: &str) -> Cow<'_, str> {
    if value
        .bytes()
        .all(|byte| byte < 0x80 && !byte.is_ascii_uppercase())
    {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(normalize(value))
    }
}

/// Whether a query also matches paths.
#[must_use]
pub fn query_includes_path(query: &str) -> bool {
    query.contains('/') || query.contains('\\')
}

fn name_kind_haystack(node: &FileNodeRecord) -> String {
    normalize(&format!("{}\n{}", display_name(node), item_kind(node)))
}

/// Whether `node`'s name or kind (or path, for path queries) contains the query.
#[must_use]
pub fn node_matches(
    node: &FileNodeRecord,
    normalized_query: &str,
    normalized_path_query: &str,
    includes_path: bool,
) -> bool {
    contains_characters(&name_kind_haystack(node), normalized_query)
        || (includes_path && contains_characters(&normalize(&node.path), normalized_path_query))
}

/// `directory_path` without one trailing `/`.
fn child_path_prefix(directory_path: &str) -> &str {
    directory_path.strip_suffix('/').unwrap_or(directory_path)
}

#[derive(Debug)]
struct Entry {
    node_index: NodeIndex,
    parent_path_slot: u32,
    normalized_path_component: Option<String>,
    haystack: String,
    allocated_size: i64,
    item_kind: Option<ItemKindFilter>,
}

#[derive(Clone, Copy, Debug)]
enum ParentGroup {
    /// The parent is itself an entry with a canonical path.
    Entry(u32),
    /// The parent's path comes from its node ID.
    Node(NodeIndex),
    /// An exceptional containing path, read from this node's own path.
    ContainingDirectory(NodeIndex),
}

#[derive(Debug)]
struct SearchIndex {
    entries: Vec<Entry>,
    parent_groups: Vec<ParentGroup>,
}

/// The characters (extended grapheme clusters) of `text`, as Swift iterates a `String`.
fn characters(text: &str) -> Vec<&str> {
    if text.bytes().all(|byte| byte < 0x80 && byte != b'\r') {
        return (0..text.len()).map(|offset| &text[offset..=offset]).collect();
    }
    text.graphemes(true).collect()
}

/// Swift `String.contains(_:)`: a substring match that starts and ends on
/// character boundaries of `haystack`.
fn contains_characters(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let mut from = 0;
    while let Some(offset) = haystack[from..].find(needle) {
        let start = from + offset;
        if is_grapheme_boundary(haystack, start) && is_grapheme_boundary(haystack, start + needle.len()) {
            return true;
        }
        from = start + haystack[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// Incremental substring matcher (Knuth-Morris-Pratt) over characters.
#[derive(Debug)]
struct Kmp {
    pattern: Vec<Box<str>>,
    failure: Vec<usize>,
}

impl Kmp {
    fn new(pattern: &str) -> Self {
        let pattern: Vec<Box<str>> = characters(pattern).into_iter().map(Box::from).collect();
        let mut failure = vec![0; pattern.len()];
        let mut prefix = 0;
        for offset in 1..pattern.len() {
            while prefix > 0 && pattern[prefix] != pattern[offset] {
                prefix = failure[prefix - 1];
            }
            if pattern[prefix] == pattern[offset] {
                prefix += 1;
            }
            failure[offset] = prefix;
        }
        Self { pattern, failure }
    }

    fn advance(&self, state: &mut usize, character: &str) -> bool {
        if self.pattern.is_empty() {
            return false;
        }
        while *state > 0 && (*state == self.pattern.len() || &*self.pattern[*state] != character) {
            *state = self.failure[*state - 1];
        }
        if &*self.pattern[*state] == character {
            *state += 1;
        }
        *state == self.pattern.len()
    }

    fn is_full_match(&self, state: usize) -> bool {
        self.pattern.is_empty() || state == self.pattern.len()
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct MatchState {
    resolved: bool,
    whole: usize,
    parent_suffix: usize,
}

/// A path query split at its last `/`: a child matches when its parent path
/// already contains the whole query, or ends with the part before the last
/// `/` while the child's name starts with the part after it.
#[derive(Debug)]
struct PathQuery {
    whole: Kmp,
    parent_suffix: Kmp,
    component_prefix: String,
}

impl PathQuery {
    fn new(normalized_path_text: &str) -> Option<Self> {
        let final_slash = normalized_path_text.rfind('/')?;
        Some(Self {
            whole: Kmp::new(normalized_path_text),
            parent_suffix: Kmp::new(&normalized_path_text[..final_slash]),
            component_prefix: normalized_path_text[final_slash + 1..].to_owned(),
        })
    }

    fn advance(&self, state: &mut MatchState, character: &str) {
        if !self.whole.advance(&mut state.whole, character) {
            self.parent_suffix.advance(&mut state.parent_suffix, character);
        }
    }

    fn contains_whole_path(&self, state: MatchState) -> bool {
        self.whole.is_full_match(state.whole)
    }

    fn match_state(&self, path: &str) -> MatchState {
        let mut state = MatchState {
            resolved: true,
            ..MatchState::default()
        };
        let normalized = normalize_path_component(path);
        for character in characters(&normalized) {
            self.advance(&mut state, character);
            if self.contains_whole_path(state) {
                break;
            }
        }
        state
    }

    fn advancing(&self, state: MatchState, component: &str) -> MatchState {
        if self.contains_whole_path(state) {
            return state;
        }
        let mut result = state;
        self.advance(&mut result, "/");
        if self.contains_whole_path(result) {
            return result;
        }
        for character in characters(component) {
            self.advance(&mut result, character);
            if self.contains_whole_path(result) {
                break;
            }
        }
        result
    }
}

impl SearchIndex {
    fn build(store: &FileTreeStore, check: Check<'_>) -> Result<Self, Cancelled> {
        let indexed = store.indexed_node_indices();
        let mut entries = Vec::with_capacity(indexed.len().saturating_sub(1));
        let mut parent_groups = Vec::new();
        let mut has_canonical_path = Vec::with_capacity(indexed.len().saturating_sub(1));
        // Full stores index parents densely; small logical scopes must not
        // allocate per node of their backing arena.
        let uses_dense = store.backing_node_capacity() <= (indexed.len() * 4).max(4_096);
        let mut dense = if uses_dense {
            vec![NO_SLOT; store.backing_node_capacity()]
        } else {
            Vec::new()
        };
        let mut sparse: HashMap<NodeIndex, u32> = HashMap::new();
        let mut exceptional: HashMap<String, u32> = HashMap::new();
        let slot_of = |dense: &[u32], sparse: &HashMap<NodeIndex, u32>, index: NodeIndex| -> Option<u32> {
            if uses_dense {
                Some(dense[index.as_usize()]).filter(|&slot| slot != NO_SLOT)
            } else {
                sparse.get(&index).copied()
            }
        };

        for (offset, &node_index) in indexed.iter().enumerate() {
            check_every_256(offset, &mut *check)?;
            let Some(parent_index) = store.parent_index(node_index) else {
                continue;
            };
            let (Some(node), Some(parent)) = (store.node(node_index), store.node(parent_index)) else {
                continue;
            };
            let path = node.path.as_str();
            let final_separator = path.rfind('/');
            let (component, containing) = match final_separator {
                Some(separator) => {
                    // Folding and grapheme segmentation can cross a separator.
                    let component = (is_grapheme_boundary(path, separator)
                        && is_grapheme_boundary(path, separator + 1))
                    .then(|| &path[separator + 1..]);
                    (component, &path[..separator])
                }
                None => (Some(path), ""),
            };

            let slot = if final_separator.is_none() {
                NO_SLOT
            } else if containing == child_path_prefix(&parent.id) {
                if let Some(slot) = slot_of(&dense, &sparse, parent_index) {
                    slot
                } else {
                    let slot = u32::try_from(parent_groups.len()).expect("parent groups fit in u32");
                    if uses_dense {
                        dense[parent_index.as_usize()] = slot;
                    } else {
                        sparse.insert(parent_index, slot);
                    }
                    parent_groups.push(ParentGroup::Node(parent_index));
                    slot
                }
            } else if let Some(&slot) = exceptional.get(containing) {
                slot
            } else {
                // Synthetic or imported records may not follow the ID
                // topology: share their exact containing path.
                let slot = u32::try_from(parent_groups.len()).expect("parent groups fit in u32");
                exceptional.insert(containing.to_owned(), slot);
                parent_groups.push(ParentGroup::ContainingDirectory(node_index));
                slot
            };

            has_canonical_path.push(path == child_path_prefix(&node.id));
            entries.push(Entry {
                node_index,
                parent_path_slot: slot,
                normalized_path_component: component.map(|c| normalize_path_component(c).into_owned()),
                haystack: name_kind_haystack(node),
                allocated_size: node.allocated_size,
                item_kind: ItemKindFilter::classification(node),
            });
        }

        for (offset, entry) in entries.iter().enumerate() {
            check_every_256(offset, &mut *check)?;
            if entry.parent_path_slot == NO_SLOT
                || entry.normalized_path_component.is_none()
                || !has_canonical_path[offset]
            {
                continue;
            }
            if let Some(slot) = slot_of(&dense, &sparse, entry.node_index) {
                parent_groups[slot as usize] =
                    ParentGroup::Entry(u32::try_from(offset).expect("entries fit in u32"));
            }
        }
        Ok(Self {
            entries,
            parent_groups,
        })
    }

    fn parent_path_match_state(
        &self,
        offset: usize,
        query: &PathQuery,
        states: &mut [MatchState],
        unresolved: &mut Vec<usize>,
        store: &FileTreeStore,
        check: Check<'_>,
    ) -> Result<MatchState, Cancelled> {
        if states[offset].resolved {
            return Ok(states[offset]);
        }
        unresolved.clear();
        let mut current = offset;
        let mut state;
        loop {
            if states[current].resolved {
                state = states[current];
                break;
            }
            match self.parent_groups[current] {
                ParentGroup::Entry(entry_offset) => {
                    let entry = &self.entries[entry_offset as usize];
                    if entry.parent_path_slot == NO_SLOT {
                        state = query.match_state("");
                        states[current] = state;
                        break;
                    }
                    unresolved.push(current);
                    if unresolved.len().is_multiple_of(256) {
                        check()?;
                    }
                    current = entry.parent_path_slot as usize;
                }
                ParentGroup::Node(index) => {
                    let path = store.node(index).map_or("", |node| child_path_prefix(&node.id));
                    state = query.match_state(path);
                    states[current] = state;
                    break;
                }
                ParentGroup::ContainingDirectory(index) => {
                    let path = store
                        .node(index)
                        .and_then(|node| node.path.rfind('/').map(|separator| &node.path[..separator]))
                        .unwrap_or("");
                    state = query.match_state(path);
                    states[current] = state;
                    break;
                }
            }
        }
        for &pending in unresolved.iter().rev() {
            let ParentGroup::Entry(entry_offset) = self.parent_groups[pending] else {
                continue;
            };
            let Some(component) = &self.entries[entry_offset as usize].normalized_path_component else {
                continue;
            };
            state = query.advancing(state, component);
            states[pending] = state;
        }
        Ok(state)
    }
}

#[derive(Debug)]
struct CachedIndex {
    snapshot_id: SnapshotId,
    content_id: u64,
    index: SearchIndex,
}

/// Whole-scan search with one cached text index.
#[derive(Debug, Default)]
pub struct FileSearchService {
    cached: Option<CachedIndex>,
}

impl FileSearchService {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Matching records (at most one per node), sorted by `sort_order`,
    /// excluding the subtrees rooted at `hidden_node_ids`. The scope's root
    /// itself never matches.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does; the service stays usable.
    pub fn search(
        &mut self,
        snapshot_id: SnapshotId,
        store: &FileTreeStore,
        query: &FileBrowserQuery,
        sort_order: &[FileNodeTableComparator],
        hidden_node_ids: &HashSet<String>,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Vec<FileNodeRecord>, Cancelled> {
        if !query.is_active() {
            return Ok(Vec::new());
        }
        check()?;
        let matched = self.matching_node_indices(snapshot_id, store, &query.prepared(), &mut check)?;
        let hidden_ids: Vec<&str> = hidden_node_ids.iter().map(String::as_str).collect();
        let hidden = store.subtree_membership(&hidden_ids, &mut check)?;
        let mut nodes = Vec::with_capacity(matched.len());
        for (offset, index) in matched.into_iter().enumerate() {
            check_every_256(offset, &mut check)?;
            if !hidden.contains(index)
                && let Some(node) = store.node(index)
            {
                nodes.push(node.clone());
            }
        }
        sorted(nodes, sort_order, Some(store), check)
    }

    /// Drops the cached index unless it belongs to `keeping`.
    pub fn prune_indexes(&mut self, keeping: Option<SnapshotId>) {
        if self
            .cached
            .as_ref()
            .is_some_and(|cached| Some(cached.snapshot_id) != keeping)
        {
            self.cached = None;
        }
    }

    fn matching_node_indices(
        &mut self,
        snapshot_id: SnapshotId,
        store: &FileTreeStore,
        query: &PreparedQuery,
        check: Check<'_>,
    ) -> Result<Vec<NodeIndex>, Cancelled> {
        if self.cached.as_ref().is_some_and(|cached| {
            cached.snapshot_id != snapshot_id || cached.content_id != store.content_id()
        }) {
            self.cached = None;
        }
        let mut matched = Vec::with_capacity(store.node_count().min(256));

        // Reuse a valid text index, but do not build one just to filter metadata.
        if !query.has_text() && self.cached.is_none() {
            for (offset, &index) in store.indexed_node_indices().iter().enumerate() {
                check_every_256(offset, &mut *check)?;
                // Same membership as the text index: the scope root is excluded.
                if store.parent_index(index).is_none() {
                    continue;
                }
                let Some(node) = store.node(index) else { continue };
                if query.matches_metadata(node.allocated_size, ItemKindFilter::classification(node)) {
                    matched.push(index);
                }
            }
            check()?;
            return Ok(matched);
        }

        if self.cached.is_none() {
            let index = SearchIndex::build(store, &mut *check)?;
            self.cached = Some(CachedIndex {
                snapshot_id,
                content_id: store.content_id(),
                index,
            });
        }
        let index = &self.cached.as_ref().expect("index was just cached").index;
        let path_query = if query.includes_path {
            PathQuery::new(&query.normalized_path_text)
        } else {
            None
        };
        let mut states = if path_query.is_some() {
            vec![MatchState::default(); index.parent_groups.len()]
        } else {
            Vec::new()
        };
        let mut unresolved = Vec::with_capacity(index.parent_groups.len().min(64));

        for (offset, entry) in index.entries.iter().enumerate() {
            check_every_256(offset, &mut *check)?;
            if !query.matches_metadata(entry.allocated_size, entry.item_kind) {
                continue;
            }
            if !query.has_text()
                || (entry.haystack.len() >= query.normalized_text.len()
                    && contains_characters(&entry.haystack, &query.normalized_text))
            {
                matched.push(entry.node_index);
                continue;
            }
            let Some(path_query) = &path_query else { continue };
            if entry.parent_path_slot == NO_SLOT {
                continue;
            }
            let Some(component) = &entry.normalized_path_component else {
                if store.node(entry.node_index).is_some_and(|node| {
                    contains_characters(&normalize(&node.path), &query.normalized_path_text)
                }) {
                    matched.push(entry.node_index);
                }
                continue;
            };
            let slot = entry.parent_path_slot as usize;
            let parent_state = if states[slot].resolved {
                states[slot]
            } else {
                index.parent_path_match_state(
                    slot,
                    path_query,
                    &mut states,
                    &mut unresolved,
                    store,
                    &mut *check,
                )?
            };
            let matches_path = path_query.contains_whole_path(parent_state)
                || (path_query.parent_suffix.is_full_match(parent_state.parent_suffix)
                    && has_character_prefix(component, &path_query.component_prefix));
            if matches_path {
                matched.push(entry.node_index);
            }
        }
        check()?;
        Ok(matched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_folds_case_and_diacritics() {
        assert_eq!(normalize("Résumé.PDF"), "resume.pdf");
        assert_eq!(normalize("Straße"), "strasse");
        assert_eq!(normalize("ABC"), "abc");
        assert_eq!(normalize_path_component("lower/case"), "lower/case");
        assert_eq!(normalize_path_component("Upper"), "upper");
    }

    #[test]
    fn kmp_finds_substrings_incrementally() {
        let kmp = Kmp::new("aab");
        let mut state = 0;
        let found = characters("aaab")
            .into_iter()
            .any(|character| kmp.advance(&mut state, character));
        assert!(found);
        let empty = Kmp::new("");
        assert!(empty.is_full_match(0));
    }
}
