//! Port of `ScanPathResolver.swift` (Go to Path resolution and completion
//! over a scanned tree) and of `DirectoryNamespaceResolver` from the top of
//! `ScanEngine.swift`.

use std::cmp::Ordering;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use caseless::Caseless;
use radix_core::Cancelled;
use radix_core::collation::localized_standard_compare;
use radix_core::path::has_character_prefix;
use radix_core::record::FileNodeRecord;
use radix_core::store::{FileTreeStore, PreparedNodeSet};
use radix_core::text::swift_string_cmp;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

use crate::{last_path_component, parent_path};

// MARK: - Foundation case-insensitive matching

/// The canonical caseless form: NFD, full case folding, NFD again.
fn caseless_key(value: &str) -> String {
    value.nfd().default_case_fold().nfd().collect()
}

/// Foundation `caseInsensitiveCompare(_:) == .orderedSame`.
fn case_insensitive_equal(lhs: &str, rhs: &str) -> bool {
    if lhs.is_ascii() && rhs.is_ascii() {
        return lhs.eq_ignore_ascii_case(rhs);
    }
    caseless_key(lhs) == caseless_key(rhs)
}

/// Foundation `candidate.range(of: prefix, options: [.anchored, .caseInsensitive])`:
/// the number of candidate characters (grapheme clusters) the match covers.
fn case_insensitive_prefix_match(candidate: &str, prefix: &str) -> Option<usize> {
    let target = caseless_key(prefix);
    if target.is_empty() {
        return None;
    }
    let mut folded = String::new();
    for (count, grapheme) in candidate.graphemes(true).enumerate() {
        folded.extend(grapheme.nfd().default_case_fold().nfd());
        if folded == target {
            return Some(count + 1);
        }
        if !target.starts_with(&folded) {
            return None;
        }
    }
    None
}

fn components(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|component| !component.is_empty())
}

/// Resolves `.` and `..` lexically and rejoins as an absolute path.
fn normalized_path(path: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    for component in components(path) {
        match component {
            "." => {}
            ".." => {
                kept.pop();
            }
            other => kept.push(other),
        }
    }
    format!("/{}", kept.join("/"))
}

// MARK: - Resolver

/// Which component of a completion matched the typed prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompletionMatch {
    pub component_index: usize,
    /// Characters (grapheme clusters) of the candidate's component.
    pub matched_character_count: usize,
}

struct CompletionQuery {
    path: String,
    components: Vec<String>,
    lists_children: bool,
}

impl CompletionQuery {
    fn prefix(&self) -> &str {
        if self.lists_children {
            ""
        } else {
            self.components.last().map_or("", String::as_str)
        }
    }

    fn parent_path(&self) -> String {
        if self.lists_children {
            self.path.clone()
        } else {
            let parent = &self.components[..self.components.len().saturating_sub(1)];
            format!("/{}", parent.join("/"))
        }
    }
}

/// Swift `ScanPathResolver`: resolves typed paths to scanned nodes, case
/// insensitively but preferring exact spellings, and completes them.
pub struct ScanPathResolver<'a> {
    tree_store: &'a FileTreeStore,
    base_directory_id: Option<String>,
    hidden_nodes: PreparedNodeSet,
    home_directory: String,
}

impl fmt::Debug for ScanPathResolver<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScanPathResolver")
            .field("base_directory_id", &self.base_directory_id)
            .field("home_directory", &self.home_directory)
            .finish_non_exhaustive()
    }
}

impl<'a> ScanPathResolver<'a> {
    /// A resolver for `tree_store` that hides `hidden_node_ids` and their
    /// descendants and resolves relative input against `base_directory_id`
    /// (the root when `None`). `~` is the current user's home (`$HOME`).
    #[must_use]
    pub fn new<S: AsRef<str>>(
        tree_store: &'a FileTreeStore,
        hidden_node_ids: impl IntoIterator<Item = S>,
        base_directory_id: Option<&str>,
    ) -> Self {
        Self {
            tree_store,
            base_directory_id: base_directory_id.map(str::to_owned),
            hidden_nodes: tree_store.prepared_node_set(hidden_node_ids),
            home_directory: std::env::var("HOME").unwrap_or_else(|_| "/".to_owned()),
        }
    }

    /// Replaces the home directory `~` expands to.
    #[must_use]
    pub fn with_home_directory(mut self, home_directory: impl Into<String>) -> Self {
        self.home_directory = home_directory.into();
        self
    }

    fn base(&self) -> &'a FileNodeRecord {
        self.base_directory_id
            .as_deref()
            .and_then(|id| self.tree_store.node_by_id(id))
            .unwrap_or_else(|| self.tree_store.root())
    }

    /// The base directory's path with a trailing `/`.
    #[must_use]
    pub fn initial_path(&self) -> String {
        let path = &self.base().path;
        if path.ends_with('/') {
            path.clone()
        } else {
            format!("{path}/")
        }
    }

    /// The visible node at `input`. Input ending in `/` must name a directory.
    ///
    /// # Errors
    /// [`Cancelled`] when `check` cancels.
    pub fn resolve(
        &self,
        input: &str,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<Option<&'a FileNodeRecord>, Cancelled> {
        let Some(path) = self.absolute_path(input) else {
            return Ok(None);
        };
        Ok(self
            .node_at(&path, check)?
            .filter(|node| !input.ends_with('/') || node.is_directory))
    }

    /// Up to `limit` completions for `input`. Listing input (`dir/`, `~`,
    /// `.`, `..`) yields the directory itself followed by its children;
    /// otherwise children matching the last component's prefix, exact names
    /// first, then in Finder order. An ancestor of the scan root completes
    /// to the root.
    ///
    /// # Errors
    /// [`Cancelled`] when `check` cancels.
    pub fn completions(
        &self,
        input: &str,
        limit: usize,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<Vec<&'a FileNodeRecord>, Cancelled> {
        let Some(query) = (limit > 0).then(|| self.completion_query(input)).flatten() else {
            return Ok(Vec::new());
        };
        let root = self.tree_store.root();
        let root_path = normalized_path(&root.path);
        if (!case_insensitive_equal(&query.path, &root_path) || !query.lists_children)
            && case_insensitive_prefix_match(&root_path, &query.path).is_some()
            && self.is_visible(root)
        {
            return Ok(vec![root]);
        }

        let prefix = query.prefix();
        let Some(parent) = self
            .node_at(&query.parent_path(), check)?
            .filter(|parent| parent.is_directory)
        else {
            return Ok(Vec::new());
        };
        if query.lists_children && limit == 1 {
            return Ok(vec![parent]);
        }
        let child_limit = if query.lists_children { limit - 1 } else { limit };
        let mut matches: Vec<&'a FileNodeRecord> = Vec::new();
        for child in self.tree_store.children_checked(Some(&parent.id), &mut *check)? {
            check()?;
            if !self.is_visible(child)
                || !(prefix.is_empty()
                    || case_insensitive_prefix_match(last_path_component(&child.path), prefix).is_some())
            {
                continue;
            }
            let insertion = matches
                .iter()
                .position(|existing| precedes(child, existing, prefix))
                .unwrap_or(matches.len());
            if insertion < child_limit {
                matches.insert(insertion, child);
                matches.truncate(child_limit);
            }
        }
        if query.lists_children {
            matches.insert(0, parent);
        }
        Ok(matches)
    }

    /// Which component of `node`'s path the last typed component matches.
    #[must_use]
    pub fn completion_match(&self, input: &str, node: &FileNodeRecord) -> Option<CompletionMatch> {
        let query = self.completion_query(input)?;
        let prefix = query.prefix();
        if prefix.is_empty() {
            return None;
        }
        let component_index = query.components.len() - 1;
        let component = components(&node.path).nth(component_index)?;
        let matched_character_count = case_insensitive_prefix_match(component, prefix)?;
        Some(CompletionMatch {
            component_index,
            matched_character_count,
        })
    }

    /// The text a completion inserts: directories end in `/`.
    #[must_use]
    pub fn completion_path(node: &FileNodeRecord) -> String {
        if node.is_directory && !node.path.ends_with('/') {
            format!("{}/", node.path)
        } else {
            node.path.clone()
        }
    }

    fn node_at(
        &self,
        path: &str,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<Option<&'a FileNodeRecord>, Cancelled> {
        check()?;
        let root = self.tree_store.root();
        let root_path = normalized_path(&root.path);
        let root_components: Vec<&str> = components(&root_path).collect();
        let path_components: Vec<&str> = components(path).collect();
        if path_components.len() < root_components.len()
            || !root_components
                .iter()
                .zip(&path_components)
                .all(|(root_component, component)| case_insensitive_equal(component, root_component))
            || !self.is_visible(root)
        {
            return Ok(None);
        }
        let mut current = root;
        for requested_name in &path_components[root_components.len()..] {
            if !current.is_directory {
                return Ok(None);
            }
            let children = self.tree_store.children_checked(Some(&current.id), &mut *check)?;
            let mut found: Option<&'a FileNodeRecord> = None;
            let mut is_ambiguous = false;
            for child in children {
                check()?;
                if !self.is_visible(child) {
                    continue;
                }
                let name = last_path_component(&child.path);
                if swift_string_cmp(name, requested_name).is_eq() {
                    found = Some(child);
                    is_ambiguous = false;
                    break;
                }
                if case_insensitive_equal(name, requested_name) {
                    if found.is_some() {
                        is_ambiguous = true;
                    }
                    found = Some(child);
                }
            }
            match found {
                Some(child) if !is_ambiguous => current = child,
                _ => return Ok(None),
            }
        }
        Ok(Some(current))
    }

    fn is_visible(&self, node: &FileNodeRecord) -> bool {
        !node.is_synthetic
            && !self
                .tree_store
                .is_node_or_descendant(&node.id, &self.hidden_nodes)
    }

    fn completion_query(&self, input: &str) -> Option<CompletionQuery> {
        let path = self.absolute_path(input)?;
        let lists_children =
            input.ends_with('/') || input == "~" || matches!(components(input).last(), Some("." | ".."));
        Some(CompletionQuery {
            components: components(&path).map(str::to_owned).collect(),
            path,
            lists_children,
        })
    }

    fn absolute_path(&self, input: &str) -> Option<String> {
        if input.is_empty() || input.contains('\0') {
            return None;
        }
        let expanded = if input == "~" || input.starts_with("~/") {
            format!("{}{}", self.home_directory, &input[1..])
        } else if input.starts_with('~') {
            return None;
        } else {
            input.to_owned()
        };
        if expanded.starts_with('/') {
            Some(normalized_path(&expanded))
        } else {
            Some(normalized_path(&format!("{}/{expanded}", self.base().path)))
        }
    }
}

fn precedes(lhs: &FileNodeRecord, rhs: &FileNodeRecord, prefix: &str) -> bool {
    let lhs_name = last_path_component(&lhs.path);
    let rhs_name = last_path_component(&rhs.path);
    let lhs_is_exact = swift_string_cmp(lhs_name, prefix).is_eq();
    let rhs_is_exact = swift_string_cmp(rhs_name, prefix).is_eq();
    if lhs_is_exact != rhs_is_exact {
        return lhs_is_exact;
    }
    match localized_standard_compare(lhs_name, rhs_name) {
        Ordering::Equal => swift_string_cmp(&lhs.path, &rhs.path).is_lt(),
        order => order.is_lt(),
    }
}

// MARK: - Directory namespace

/// Resolves a directory path to its real path (`realpath`).
pub type RealPathProvider = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Swift `DirectoryNamespaceResolver`: keeps children of a directory in the
/// namespace the scan presented it in.
///
/// Path-based enumeration can report children under the directory's
/// resolved path (`/private/var/...` for `/var/...`). Children are moved back
/// under the presented parent, and each discovered presented/resolved root
/// pair is cached so descendants map without another `realpath`.
///
/// Descriptor-relative enumeration builds child paths from the parent's
/// path, so the engine only needs this on path-based fallbacks.
pub struct DirectoryNamespaceResolver {
    mappings: Mutex<Vec<(String, String)>>,
    real_path: RealPathProvider,
}

impl fmt::Debug for DirectoryNamespaceResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectoryNamespaceResolver")
            .field("mappings", &self.mappings)
            .finish_non_exhaustive()
    }
}

impl Default for DirectoryNamespaceResolver {
    fn default() -> Self {
        Self::new(Arc::new(|path| {
            std::fs::canonicalize(path)
                .ok()
                .and_then(|resolved| resolved.to_str().map(str::to_owned))
        }))
    }
}

impl DirectoryNamespaceResolver {
    /// A resolver using `real_path`; the default uses `std::fs::canonicalize`.
    #[must_use]
    pub fn new(real_path: RealPathProvider) -> Self {
        Self {
            mappings: Mutex::new(Vec::new()),
            real_path,
        }
    }

    /// Swift `preservingParentNamespace(_:under:)`. Every path in `contents`
    /// is a child listed for `parent_path`.
    #[must_use]
    pub fn preserving_parent_namespace(&self, contents: Vec<String>, parent: &str) -> Vec<String> {
        // Every path in one listing shares the parent of the first.
        let Some(enumerated_parent) = contents.first().map(|first| parent_path(first).to_owned()) else {
            return contents;
        };
        if enumerated_parent == parent {
            return contents;
        }
        if let Some(resolved) = self.cached_resolved_path(parent, &enumerated_parent) {
            return replacing_parent_namespace(contents, &resolved, parent);
        }
        let Some(resolved) = (self.real_path)(parent) else {
            return contents;
        };
        if resolved == parent || enumerated_parent != resolved {
            return contents;
        }
        self.cache_mapping(parent, &resolved);
        replacing_parent_namespace(contents, &resolved, parent)
    }

    fn cached_resolved_path(&self, presented_path: &str, candidate: &str) -> Option<String> {
        let mappings = self.mappings.lock().unwrap_or_else(PoisonError::into_inner);
        mappings.iter().find_map(|(presented_root, resolved_root)| {
            let suffix = path_suffix(presented_path, presented_root)?;
            let resolved = format!("{resolved_root}{suffix}");
            (resolved == candidate).then_some(resolved)
        })
    }

    fn cache_mapping(&self, presented_root: &str, resolved_root: &str) {
        let mut mappings = self.mappings.lock().unwrap_or_else(PoisonError::into_inner);
        if !mappings
            .iter()
            .any(|(presented, resolved)| presented == presented_root && resolved == resolved_root)
        {
            mappings.push((presented_root.to_owned(), resolved_root.to_owned()));
        }
    }
}

fn path_suffix<'p>(path: &'p str, root: &str) -> Option<&'p str> {
    if path == root {
        return Some("");
    }
    let prefix = if root.ends_with('/') {
        root.to_owned()
    } else {
        format!("{root}/")
    };
    has_character_prefix(path, &prefix).then(|| &path[root.len()..])
}

fn replacing_parent_namespace(
    contents: Vec<String>,
    resolved_parent: &str,
    presented_parent: &str,
) -> Vec<String> {
    contents
        .into_iter()
        .map(|child| {
            if parent_path(&child) != resolved_parent {
                return child;
            }
            crate::child_path(presented_parent, last_path_component(&child))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_insensitive_prefixes_count_candidate_graphemes() {
        assert_eq!(case_insensitive_prefix_match("ßeta.txt", "SS"), Some(1));
        assert_eq!(case_insensitive_prefix_match("Straße.txt", "STRASS"), Some(5));
        assert_eq!(
            case_insensitive_prefix_match("e\u{301}clair.txt", "\u{e9}"),
            Some(1)
        );
        assert_eq!(case_insensitive_prefix_match("Reports", "rep"), Some(3));
        assert_eq!(case_insensitive_prefix_match("Reports", "x"), None);
        assert_eq!(case_insensitive_prefix_match("Reports", ""), None);
        assert!(case_insensitive_equal("Straße", "STRASSE"));
    }

    #[test]
    fn namespace_resolver_restores_the_presented_parent() {
        let resolver = DirectoryNamespaceResolver::new(Arc::new(|path| {
            path.strip_prefix("/var")
                .map(|rest| format!("/private/var{rest}"))
        }));
        let listed = vec!["/private/var/log/a".to_owned(), "/private/var/log/b".to_owned()];
        assert_eq!(
            resolver.preserving_parent_namespace(listed, "/var/log"),
            ["/var/log/a", "/var/log/b"]
        );
        // Descendants map through the cached root without realpath.
        let resolver_no_realpath = &resolver;
        let nested = vec!["/private/var/log/sub/c".to_owned()];
        assert_eq!(
            resolver_no_realpath.preserving_parent_namespace(nested, "/var/log/sub"),
            ["/var/log/sub/c"]
        );
        let unchanged = vec!["/x/y".to_owned()];
        assert_eq!(resolver.preserving_parent_namespace(unchanged, "/x"), ["/x/y"]);
    }
}
