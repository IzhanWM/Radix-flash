//! Whole-scan search (Swift `FileSearchService` and `SearchNormalizer`).
//!
//! Text matches the normalized name and kind of a node, and, when the query
//! contains `/` or `\`, its path. The normalized names are one block of text
//! that all cores search at once. Paths are never materialized per node: each
//! entry refers to its parent's path, and path matching carries
//! Knuth-Morris-Pratt state down the directory topology. Both parts of the
//! index are built when a search first needs them. A tree never changes, so
//! they stay valid.
//!
//! Normalization folds case (full Unicode case folding) and removes
//! combining marks after canonical decomposition, the counterpart of
//! Foundation's `folding(options: [.caseInsensitive, .diacriticInsensitive])`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use memchr::memmem;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

use crate::browser::query::{FileBrowserQuery, ItemKindFilter, PreparedQuery};
use crate::browser::results::{TableOrder, sorted};
use crate::cancel::{Cancelled, check_every_256};
use crate::folding::fold;
use crate::labels::{ItemKind, KindTitles, display_name};
use crate::path::{has_character_prefix, is_grapheme_boundary};
use crate::record::FileNodeRecord;
use crate::store::FileTreeStore;
use crate::tree::NodeIndex;

const NO_SLOT: u32 = u32::MAX;

type Check<'a> = &'a mut dyn FnMut() -> Result<(), Cancelled>;

/// Case- and diacritic-insensitive form used for matching, in one spelling of
/// the accents that remain, because Swift compares characters and not code points.
#[must_use]
pub fn normalize(value: &str) -> String {
    if value.is_ascii() {
        return value.to_ascii_lowercase();
    }
    fold(value).nfc().collect()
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

/// Whether a query also matches paths: whether it has a separator, which joins
/// some characters after it, such as a variation selector, and is none then.
#[must_use]
pub fn query_includes_path(query: &str) -> bool {
    contains_characters(query, "/") || contains_characters(query, "\\")
}

/// Whether a kind called `title` matches the query, given whether the name does not.
/// Swift searches the name and the kind as two lines of one text, which only
/// matters for a query with a line break.
fn name_or_kind_contains(normalized_name: &str, normalized_title: &str, query: &str) -> bool {
    if query.contains('\n') {
        return contains_characters(&format!("{normalized_name}\n{normalized_title}"), query);
    }
    contains_characters(normalized_name, query) || contains_characters(normalized_title, query)
}

/// Whether `node`'s name or kind (or path, for path queries) contains the query.
#[must_use]
pub fn node_matches(
    node: &FileNodeRecord,
    kind_titles: &KindTitles,
    normalized_query: &str,
    normalized_path_query: &str,
    includes_path: bool,
) -> bool {
    name_or_kind_contains(
        &normalize(display_name(node)),
        &normalize(kind_titles.title(ItemKind::of(node))),
        normalized_query,
    ) || (includes_path && contains_characters(&normalize(&node.path), normalized_path_query))
}

/// `directory_path` without one trailing `/`.
fn child_path_prefix(directory_path: &str) -> &str {
    directory_path.strip_suffix('/').unwrap_or(directory_path)
}

/// Threads for work that can be split; small amounts are not worth one.
fn part_count(items: usize) -> usize {
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    (items / 20_000).clamp(1, cores)
}

/// `count` items as `parts` ranges of about the same length.
fn ranges(count: usize, parts: usize) -> impl Iterator<Item = Range<usize>> {
    (0..parts).map(move |part| count * part / parts..count * (part + 1) / parts)
}

/// The normalized names of a tree's nodes.
#[derive(Debug, Default)]
struct NameIndex {
    /// All nodes but the root of the scope, which is never a result, in display order.
    nodes: Vec<NodeIndex>,
    kinds: Vec<ItemKind>,
    /// Each name ends with a line feed, so no match spans two of them.
    text: String,
    /// Where each name's line feed is.
    ends: Vec<usize>,
}

impl NameIndex {
    fn build(store: &FileTreeStore, check: Check<'_>) -> Result<Self, Cancelled> {
        /// Between checks for cancellation.
        const NODES_PER_STEP: usize = 400_000;
        let mut index = Self::default();
        let all = store.indexed_node_indices();
        index.nodes.reserve_exact(all.len().saturating_sub(1));
        index.kinds.reserve_exact(all.len().saturating_sub(1));
        index.ends.reserve_exact(all.len().saturating_sub(1));
        for step in all.chunks(NODES_PER_STEP) {
            check()?;
            let parts: Vec<Self> = std::thread::scope(|scope| {
                let workers: Vec<_> = ranges(step.len(), part_count(step.len()))
                    .map(|range| scope.spawn(|| Self::part(store, &step[range])))
                    .collect();
                workers
                    .into_iter()
                    .map(|worker| worker.join().expect("folding names does not fail"))
                    .collect()
            });
            for part in parts {
                let start = index.text.len();
                index.nodes.extend(part.nodes);
                index.kinds.extend(part.kinds);
                index.text.push_str(&part.text);
                index.ends.extend(part.ends.into_iter().map(|end| start + end));
            }
        }
        check()?;
        Ok(index)
    }

    fn part(store: &FileTreeStore, nodes: &[NodeIndex]) -> Self {
        let mut part = Self::default();
        for &index in nodes {
            let Some(node) = store.node(index).filter(|_| store.parent_index(index).is_some()) else {
                continue;
            };
            part.nodes.push(index);
            part.kinds.push(ItemKind::of(node));
            part.text.push_str(&normalize_path_component(display_name(node)));
            part.ends.push(part.text.len());
            part.text.push('\n');
        }
        part
    }

    fn name(&self, entry: usize) -> &str {
        let start = if entry == 0 { 0 } else { self.ends[entry - 1] + 1 };
        &self.text[start..self.ends[entry]]
    }

    /// Which entries have a name or kind that contains `query`.
    fn matches(&self, query: &str, kind_titles: &KindTitles) -> Vec<bool> {
        let titles = kind_titles.0.each_ref().map(|title| normalize(title));
        let mut matches = vec![false; self.nodes.len()];
        let parts = part_count(self.nodes.len());
        std::thread::scope(|scope| {
            let mut remaining = matches.as_mut_slice();
            for range in ranges(self.nodes.len(), parts) {
                let (part, rest) = remaining.split_at_mut(range.len());
                remaining = rest;
                let titles = &titles;
                scope.spawn(move || self.mark(range, query, titles, part));
            }
        });
        matches
    }

    fn mark(
        &self,
        range: Range<usize>,
        query: &str,
        titles: &[String; ItemKind::COUNT],
        matches: &mut [bool],
    ) {
        if range.is_empty() {
            return;
        }
        if query.contains('\n') {
            for (entry, is_match) in range.zip(matches) {
                *is_match =
                    name_or_kind_contains(self.name(entry), &titles[self.kinds[entry] as usize], query);
            }
            return;
        }
        let kind_matches = titles.each_ref().map(|title| contains_characters(title, query));
        for (entry, is_match) in range.clone().zip(matches.iter_mut()) {
            *is_match = kind_matches[self.kinds[entry] as usize];
        }
        let finder = memmem::Finder::new(query);
        let end = self.ends[range.end - 1];
        let mut entry = range.start;
        let mut from = if entry == 0 { 0 } else { self.ends[entry - 1] + 1 };
        while let Some(offset) = finder.find(&self.text.as_bytes()[from..end]) {
            let hit = from + offset;
            entry += self.ends[entry..range.end].partition_point(|&end| end < hit);
            // A hit can start or end inside a character.
            matches[entry - range.start] |= contains_characters(self.name(entry), query);
            from = self.ends[entry] + 1;
            if from >= end {
                break;
            }
        }
    }
}

/// How an entry's path relates to that of its parent.
#[derive(Debug)]
enum PathComponent {
    /// The path is the parent's with the normalized name after it.
    Name,
    /// As [`Self::Name`], but the path's last component differs from the name.
    Other(Box<str>),
    /// The path has to be read as a whole.
    WholePath,
}

#[derive(Debug)]
struct PathEntry {
    parent_slot: u32,
    component: PathComponent,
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

/// Where the entries of a [`NameIndex`] are.
#[derive(Debug)]
struct PathIndex {
    entries: Vec<PathEntry>,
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

impl PathIndex {
    fn build(store: &FileTreeStore, names: &NameIndex, check: Check<'_>) -> Result<Self, Cancelled> {
        let indexed = &names.nodes;
        let mut entries = Vec::with_capacity(indexed.len());
        let mut parent_groups = Vec::new();
        let mut has_canonical_path = Vec::with_capacity(indexed.len());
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
            let parent_index = store.parent_index(node_index).expect("entries have a parent");
            let (Some(node), Some(parent)) = (store.node(node_index), store.node(parent_index)) else {
                unreachable!("entries are nodes of the store");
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
            let component = match component {
                None => PathComponent::WholePath,
                Some(component) if component == display_name(node) => PathComponent::Name,
                Some(component) => PathComponent::Other(normalize_path_component(component).into()),
            };
            entries.push(PathEntry {
                parent_slot: slot,
                component,
            });
        }

        for (offset, entry) in entries.iter().enumerate() {
            check_every_256(offset, &mut *check)?;
            if entry.parent_slot == NO_SLOT
                || matches!(entry.component, PathComponent::WholePath)
                || !has_canonical_path[offset]
            {
                continue;
            }
            if let Some(slot) = slot_of(&dense, &sparse, indexed[offset]) {
                parent_groups[slot as usize] =
                    ParentGroup::Entry(u32::try_from(offset).expect("entries fit in u32"));
            }
        }
        Ok(Self {
            entries,
            parent_groups,
        })
    }

    /// The entry's own part of its path, unless the path has to be read as a whole.
    fn component<'a>(&'a self, entry: usize, names: &'a NameIndex) -> Option<&'a str> {
        match &self.entries[entry].component {
            PathComponent::Name => Some(names.name(entry)),
            PathComponent::Other(component) => Some(component),
            PathComponent::WholePath => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn parent_match_state(
        &self,
        names: &NameIndex,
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
                    if entry.parent_slot == NO_SLOT {
                        state = query.match_state("");
                        states[current] = state;
                        break;
                    }
                    unresolved.push(current);
                    if unresolved.len().is_multiple_of(256) {
                        check()?;
                    }
                    current = entry.parent_slot as usize;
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
            let Some(component) = self.component(entry_offset as usize, names) else {
                continue;
            };
            state = query.advancing(state, component);
            states[pending] = state;
        }
        Ok(state)
    }
}

/// Search in one tree, with the index that makes the next one faster.
#[derive(Debug, Default)]
pub struct FileSearchService {
    names: Option<NameIndex>,
    paths: Option<PathIndex>,
}

impl FileSearchService {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Matching nodes, sorted by `order`, without the subtrees rooted at
    /// `hidden_node_ids`. The scope's root itself never matches. `store` must be
    /// the same each time.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does; the service stays usable.
    pub fn search(
        &mut self,
        store: &FileTreeStore,
        query: &FileBrowserQuery,
        order: TableOrder<'_>,
        hidden_node_ids: &HashSet<String>,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Vec<NodeIndex>, Cancelled> {
        if !query.is_active() {
            return Ok(Vec::new());
        }
        check()?;
        let mut matched = self.matching_nodes(store, &query.prepared(), order.kind_titles, &mut check)?;
        if !hidden_node_ids.is_empty() {
            let hidden_ids: Vec<&str> = hidden_node_ids.iter().map(String::as_str).collect();
            let hidden = store.subtree_membership(&hidden_ids, &mut check)?;
            matched.retain(|&index| !hidden.contains(index));
        }
        sorted(store, matched, order, check)
    }

    fn matching_nodes(
        &mut self,
        store: &FileTreeStore,
        query: &PreparedQuery,
        kind_titles: &KindTitles,
        check: Check<'_>,
    ) -> Result<Vec<NodeIndex>, Cancelled> {
        let mut matched = Vec::new();
        let matches_metadata = |index: NodeIndex| {
            store.node(index).is_some_and(|node| {
                query.matches_metadata(node.allocated_size, ItemKindFilter::classification(node))
            })
        };
        // The names are not needed just to filter metadata.
        if !query.has_text() {
            for (offset, &index) in store.indexed_node_indices().iter().enumerate() {
                check_every_256(offset, &mut *check)?;
                if store.parent_index(index).is_some() && matches_metadata(index) {
                    matched.push(index);
                }
            }
            check()?;
            return Ok(matched);
        }

        let names = match &mut self.names {
            Some(names) => &*names,
            names => names.insert(NameIndex::build(store, &mut *check)?),
        };
        let text_matches = names.matches(&query.normalized_text, kind_titles);
        check()?;
        let path_query = if query.includes_path {
            PathQuery::new(&query.normalized_path_text)
        } else {
            None
        };
        let Some(path_query) = path_query else {
            for (offset, &index) in names.nodes.iter().enumerate() {
                check_every_256(offset, &mut *check)?;
                if text_matches[offset] && matches_metadata(index) {
                    matched.push(index);
                }
            }
            return Ok(matched);
        };

        let paths = match &mut self.paths {
            Some(paths) => &*paths,
            paths => paths.insert(PathIndex::build(store, names, &mut *check)?),
        };
        let mut states = vec![MatchState::default(); paths.parent_groups.len()];
        let mut unresolved = Vec::with_capacity(paths.parent_groups.len().min(64));
        for (offset, &index) in names.nodes.iter().enumerate() {
            check_every_256(offset, &mut *check)?;
            if !matches_metadata(index) {
                continue;
            }
            if text_matches[offset] {
                matched.push(index);
                continue;
            }
            let slot = paths.entries[offset].parent_slot;
            if slot == NO_SLOT {
                continue;
            }
            let Some(component) = paths.component(offset, names) else {
                if store.node(index).is_some_and(|node| {
                    contains_characters(&normalize(&node.path), &query.normalized_path_text)
                }) {
                    matched.push(index);
                }
                continue;
            };
            let slot = slot as usize;
            let parent_state = if states[slot].resolved {
                states[slot]
            } else {
                paths.parent_match_state(
                    names,
                    slot,
                    &path_query,
                    &mut states,
                    &mut unresolved,
                    store,
                    &mut *check,
                )?
            };
            if path_query.contains_whole_path(parent_state)
                || (path_query.parent_suffix.is_full_match(parent_state.parent_suffix)
                    && has_character_prefix(component, &path_query.component_prefix))
            {
                matched.push(index);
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
    fn only_separators_make_a_query_match_paths() {
        assert!(query_includes_path("a/b"));
        assert!(query_includes_path("a\\"));
        assert!(!query_includes_path("ab"));
        assert!(!query_includes_path("/\u{fe0f}"));
    }

    #[test]
    fn normalization_folds_case_and_diacritics() {
        assert_eq!(normalize("Résumé.PDF"), "resume.pdf");
        assert_eq!(normalize("Straße"), "strasse");
        assert_eq!(normalize("ABC"), "abc");
        assert_eq!(normalize("\u{1112}\u{1161}\u{11ab}"), "\u{d55c}");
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
