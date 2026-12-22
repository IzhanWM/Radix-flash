//! Port of `ScanExclusionMatcher` (Swift reference `ab8568d`).
//!
//! Patterns without `/` match a node's basename; patterns with `/` match its
//! path relative to the scan root. `*` matches any run (in path patterns it
//! stops at `/`, and `**` crosses it), `?` matches one character, and a
//! trailing `/` limits a pattern to directories.
//!
//! # Text semantics
//!
//! Swift matches `Character`s (extended grapheme clusters) with canonical
//! equivalence, and folds case with Foundation when the volume is
//! case-insensitive. Here:
//!
//! * a "character" is an extended grapheme cluster (`unicode-segmentation`);
//! * case-sensitive comparison is NFC equality;
//! * case-insensitive comparison is NFC of the full Unicode case fold of the
//!   NFD form (`caseless`), so `ß` matches `SS` and `ς` matches `Σ`, but `İ`
//!   does not match `i` and accents are never ignored;
//! * a literal must end on a character boundary of the value, so `S?` does
//!   not match `ßx` (one character), while `SS?` does.
//!
//! When both the pattern part and the value are ASCII without `\r` (CR LF is
//! one character), matching runs on bytes with ASCII case folding. That is
//! exact, because ASCII folds one byte to one byte. Names are mostly ASCII,
//! so the scanner's hot path never allocates for basename rules.
//!
//! Volume case sensitivity is a parameter: the core crate cannot query the
//! file system. The macOS layer passes the volume's
//! `volumeSupportsCaseSensitiveNames` value (M2); `None` means unknown and
//! keeps case-sensitive matching, as in Swift.

use std::collections::{BTreeSet, HashSet};

use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

use crate::path::{has_character_prefix, remainder_below, standardized_path};

/// Patterns offered as presets in Settings.
pub const COMMON_PRESET_PATTERNS: [&str; 5] =
    ["node_modules/", "*.log", ".DS_Store", "build/", "DerivedData/"];

/// Compiled exclusion rules for one scan root.
#[derive(Debug, Clone)]
pub struct ScanExclusionMatcher {
    root_path: String,
    root: Literal,
    root_prefix: Literal,
    case_sensitive: bool,
    basename_patterns: Vec<CompiledPattern>,
    path_patterns: Vec<CompiledPattern>,
}

impl ScanExclusionMatcher {
    /// Compiles `patterns` for `root_path`.
    ///
    /// `volume_case_sensitive` is the volume's case policy; `None` (unknown)
    /// matches case-sensitively.
    pub fn new<S: AsRef<str>>(patterns: &[S], root_path: &str, volume_case_sensitive: Option<bool>) -> Self {
        let root_path = Self::normalized_root_path(root_path);
        let normalized = Self::normalized_patterns(patterns);
        let case_sensitive = normalized.is_empty() || volume_case_sensitive.unwrap_or(true);
        let (basename_patterns, path_patterns) = normalized
            .iter()
            .filter_map(|pattern| CompiledPattern::new(pattern, case_sensitive))
            .partition(|pattern| pattern.matches_basename);
        let root_prefix = if root_path.ends_with('/') {
            root_path.clone()
        } else {
            format!("{root_path}/")
        };
        Self {
            root: Literal::new(&root_path, case_sensitive),
            root_prefix: Literal::new(&root_prefix, case_sensitive),
            root_path,
            case_sensitive,
            basename_patterns,
            path_patterns,
        }
    }

    /// Whether no rule is active.
    pub fn is_empty(&self) -> bool {
        self.basename_patterns.is_empty() && self.path_patterns.is_empty()
    }

    /// Matches a path already in the scan's namespace (no re-standardization,
    /// which could rewrite `/private/var` to `/var`).
    pub fn excludes_known_normalized_path(&self, path: &str, is_directory: bool) -> bool {
        if self.is_empty() {
            return false;
        }
        self.excludes_basename(basename(path), is_directory) || self.excludes_path_rules(path, is_directory)
    }

    /// Whether `path` or any ancestor below `scan_root_path` is excluded, or
    /// (when hidden files are skipped) hidden. `is_directory` of `None` skips
    /// the rule check for `path` itself; ancestors are directories.
    pub fn excludes_known_normalized_path_or_ancestor(
        &self,
        path: &str,
        scan_root_path: &str,
        is_directory: Option<bool>,
        include_hidden_files: bool,
    ) -> bool {
        if self.is_empty() && include_hidden_files {
            return false;
        }
        let Some(remainder) = remainder_below(path, scan_root_path) else {
            return false;
        };
        let components: Vec<&str> = remainder.split('/').filter(|c| !c.is_empty()).collect();
        let mut component_path = scan_root_path.to_owned();
        for (index, component) in components.iter().enumerate() {
            if !include_hidden_files && has_character_prefix(component, ".") {
                return true;
            }
            if component_path != "/" {
                component_path.push('/');
            }
            component_path.push_str(component);
            let component_is_directory = if index + 1 < components.len() {
                Some(true)
            } else {
                is_directory
            };
            if let Some(is_directory) = component_is_directory
                && self.excludes_known_normalized_path(&component_path, is_directory)
            {
                return true;
            }
        }
        false
    }

    /// Matches a child entry without building its path when every active
    /// rule is basename-only.
    pub fn excludes_known_normalized_child(&self, name: &str, parent_path: &str, is_directory: bool) -> bool {
        if self.is_empty() {
            return false;
        }
        if self.excludes_basename(name, is_directory) {
            return true;
        }
        if self.path_patterns.is_empty() {
            return false;
        }
        let mut child_path = String::with_capacity(parent_path.len() + 1 + name.len());
        child_path.push_str(parent_path);
        if parent_path != "/" {
            child_path.push('/');
        }
        child_path.push_str(name);
        self.excludes_path_rules(&child_path, is_directory)
    }

    fn excludes_basename(&self, name: &str, is_directory: bool) -> bool {
        self.basename_patterns
            .iter()
            .any(|pattern| pattern.matches(name, is_directory))
    }

    fn excludes_path_rules(&self, path: &str, is_directory: bool) -> bool {
        if self.path_patterns.is_empty() {
            return false;
        }
        match self.relative_path(path) {
            Some(relative) if !relative.is_empty() => self
                .path_patterns
                .iter()
                .any(|pattern| pattern.matches(relative, is_directory)),
            _ => false,
        }
    }

    fn relative_path<'a>(&self, path: &'a str) -> Option<&'a str> {
        if self.case_sensitive {
            if path == self.root_path {
                return Some("");
            }
        } else if self.root.matches_whole(path) {
            return Some("");
        }
        if let Some(remainder) = remainder_below(path, &self.root_path) {
            return Some(remainder);
        }
        if self.root_path == "/" {
            return Some(path);
        }
        if self.case_sensitive {
            return None;
        }
        self.root_prefix.matched_prefix_len(path).map(|end| &path[end..])
    }

    /// Trims, converts `\` to `/`, strips leading `./` and `/`, collapses
    /// `//`, keeps one trailing `/` for directory-only rules, and drops empty
    /// and repeated patterns (first occurrence wins).
    pub fn normalized_patterns<S: AsRef<str>>(patterns: &[S]) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for pattern in patterns {
            if let Some(normalized) = normalized_pattern(pattern.as_ref())
                && seen.insert(normalized.clone())
            {
                out.push(normalized);
            }
        }
        out
    }

    /// Whether any pattern is path-scoped (contains `/` before its directory marker).
    pub fn patterns_require_path_scoped_root<S: AsRef<str>>(patterns: &[S]) -> bool {
        Self::normalized_patterns(patterns).iter().any(|pattern| {
            let portion = pattern.strip_suffix('/').unwrap_or(pattern);
            portion.contains('/')
        })
    }

    /// Lexical standardization of the scan root; see [`standardized_path`].
    pub fn normalized_root_path(path: &str) -> String {
        standardized_path(path)
    }
}

fn normalized_pattern(pattern: &str) -> Option<String> {
    let mut normalized = pattern.trim().replace('\\', "/");
    let mut start = 0;
    while normalized[start..].starts_with("./") {
        start += 2;
    }
    while normalized[start..].starts_with('/') {
        start += 1;
    }
    normalized.drain(..start);
    while normalized.contains("//") {
        normalized = normalized.replace("//", "/");
    }
    let mut directory_only = false;
    while normalized.ends_with('/') {
        directory_only = true;
        normalized.pop();
    }
    if normalized.is_empty() {
        return None;
    }
    if directory_only {
        normalized.push('/');
    }
    Some(normalized)
}

/// Last component, ignoring one trailing `/`. A `/` only separates when it
/// is a whole character (not followed by a combining mark).
fn basename(path: &str) -> &str {
    let end = if path.len() > 1 && path.ends_with('/') {
        path.len() - 1
    } else {
        path.len()
    };
    let trimmed = &path[..end];
    trimmed.rfind('/').map_or(trimmed, |index| &trimmed[index + 1..])
}

#[derive(Debug, Clone)]
struct CompiledPattern {
    matches_basename: bool,
    directory_only: bool,
    matchers: Vec<Matcher>,
    directory_prefix_patterns: Vec<Glob>,
}

impl CompiledPattern {
    fn new(raw: &str, case_sensitive: bool) -> Option<Self> {
        let (pattern, directory_only) = match raw.strip_suffix('/') {
            Some(stripped) => (stripped, true),
            None => (raw, false),
        };
        if pattern.is_empty() {
            return None;
        }
        let matches_basename = !pattern.contains('/');
        let mut directory_prefix_patterns = Vec::new();
        let matchers = if pattern.contains('*') || pattern.contains('?') {
            if !matches_basename && let Some(prefix) = pattern.strip_suffix("/**") {
                directory_prefix_patterns = globstar_slash_variants(prefix)
                    .iter()
                    .map(|variant| Glob::new(variant, true, case_sensitive))
                    .collect();
            }
            globstar_slash_variants(pattern)
                .iter()
                .map(|variant| Matcher::new(variant, !matches_basename, case_sensitive))
                .collect()
        } else {
            vec![Matcher::Exact(Literal::new(pattern, case_sensitive))]
        };
        Some(Self {
            matches_basename,
            directory_only,
            matchers,
            directory_prefix_patterns,
        })
    }

    fn matches(&self, value: &str, is_directory: bool) -> bool {
        if self.directory_only && !is_directory {
            return false;
        }
        if self.matchers.iter().any(|matcher| matcher.matches(value)) {
            return true;
        }
        is_directory
            && self
                .directory_prefix_patterns
                .iter()
                .any(|glob| glob.matches(value))
    }
}

/// `**/x` also matches `x`, and `a/**/b` also matches `a/b`, repeated to a fixed point.
fn globstar_slash_variants(pattern: &str) -> BTreeSet<String> {
    let mut variants = BTreeSet::from([pattern.to_owned()]);
    loop {
        let mut additions = Vec::new();
        for variant in &variants {
            if let Some(rest) = variant.strip_prefix("**/") {
                additions.push(rest.to_owned());
            }
            let mut search_start = 0;
            while let Some(offset) = variant[search_start..].find("/**/") {
                let start = search_start + offset;
                additions.push(format!("{}/{}", &variant[..start], &variant[start + 4..]));
                search_start = start + 4;
            }
        }
        let before = variants.len();
        variants.extend(additions);
        if variants.len() == before {
            return variants;
        }
    }
}

/// Bytes that are a whole character on their own: ASCII except CR (CR LF is one character).
fn is_single_character_ascii(bytes: &[u8]) -> bool {
    bytes.iter().all(|&byte| byte < 0x80 && byte != b'\r')
}

/// Comparison key: NFC, or NFC of the full case fold of NFD when case-insensitive.
fn comparison_key(text: &str, case_sensitive: bool) -> String {
    if is_single_character_ascii(text.as_bytes()) {
        return if case_sensitive {
            text.to_owned()
        } else {
            text.to_ascii_lowercase()
        };
    }
    if case_sensitive {
        text.nfc().collect()
    } else {
        let decomposed: String = text.nfd().collect();
        caseless::default_case_fold_str(&decomposed).nfc().collect()
    }
}

/// A literal pattern part, prepared for both the byte and the Unicode path.
#[derive(Debug, Clone)]
struct Literal {
    text: String,
    /// Single-character ASCII bytes, lowercased when case-insensitive.
    ascii: Option<Box<[u8]>>,
    key: String,
    case_sensitive: bool,
}

impl Literal {
    fn new(text: &str, case_sensitive: bool) -> Self {
        let ascii = is_single_character_ascii(text.as_bytes()).then(|| {
            let mut bytes = text.as_bytes().to_vec();
            if !case_sensitive {
                bytes.make_ascii_lowercase();
            }
            bytes.into_boxed_slice()
        });
        Self {
            text: text.to_owned(),
            ascii,
            key: comparison_key(text, case_sensitive),
            case_sensitive,
        }
    }

    /// The literal's bytes when both it and `value` are single-character ASCII.
    fn ascii_with<'a>(&'a self, value: &str) -> Option<&'a [u8]> {
        self.ascii
            .as_deref()
            .filter(|_| is_single_character_ascii(value.as_bytes()))
    }

    fn bytes_equal(&self, literal: &[u8], value: &[u8]) -> bool {
        if self.case_sensitive {
            literal == value
        } else {
            literal.eq_ignore_ascii_case(value)
        }
    }

    fn matches_whole(&self, value: &str) -> bool {
        if self.case_sensitive && value == self.text {
            return true;
        }
        if let Some(literal) = self.ascii_with(value) {
            return self.bytes_equal(literal, value.as_bytes());
        }
        let units = Units::new(value, self.case_sensitive);
        units.literal_end(0, &self.key) == Some(units.len())
    }

    /// Byte length of the shortest whole-character prefix of `value` equal to the literal.
    fn matched_prefix_len(&self, value: &str) -> Option<usize> {
        if let Some(literal) = self.ascii_with(value) {
            let bytes = value.as_bytes();
            return (bytes.len() >= literal.len() && self.bytes_equal(literal, &bytes[..literal.len()]))
                .then_some(literal.len());
        }
        let units = Units::new(value, self.case_sensitive);
        units.literal_end(0, &self.key).map(|end| units.bounds[end])
    }

    fn matches_prefix(&self, value: &str) -> bool {
        self.matched_prefix_len(value).is_some()
    }

    fn matches_suffix(&self, value: &str) -> bool {
        if let Some(literal) = self.ascii_with(value) {
            let bytes = value.as_bytes();
            return bytes.len() >= literal.len()
                && self.bytes_equal(literal, &bytes[bytes.len() - literal.len()..]);
        }
        let units = Units::new(value, self.case_sensitive);
        (0..=units.len()).any(|start| units.literal_end(start, &self.key) == Some(units.len()))
    }

    fn matches_contained(&self, value: &str) -> bool {
        if let Some(literal) = self.ascii_with(value) {
            if self.case_sensitive {
                return value.contains(self.text.as_str());
            }
            return literal.is_empty()
                || value
                    .as_bytes()
                    .windows(literal.len())
                    .any(|window| window.eq_ignore_ascii_case(literal));
        }
        let units = Units::new(value, self.case_sensitive);
        (0..=units.len()).any(|start| units.literal_end(start, &self.key).is_some())
    }
}

/// A value split into characters with their comparison keys (Unicode path).
struct Units<'a> {
    value: &'a str,
    /// Byte offset of each character start, plus the end.
    bounds: Vec<usize>,
    keys: Vec<String>,
}

impl<'a> Units<'a> {
    fn new(value: &'a str, case_sensitive: bool) -> Self {
        let mut bounds = Vec::with_capacity(value.len() + 1);
        let mut keys = Vec::with_capacity(value.len());
        for (offset, character) in value.grapheme_indices(true) {
            bounds.push(offset);
            keys.push(comparison_key(character, case_sensitive));
        }
        bounds.push(value.len());
        Self { value, bounds, keys }
    }

    fn len(&self) -> usize {
        self.keys.len()
    }

    fn is_slash(&self, index: usize) -> bool {
        &self.value[self.bounds[index]..self.bounds[index + 1]] == "/"
    }

    /// End character index when whole characters from `start` concatenate to `key`.
    fn literal_end(&self, start: usize, key: &str) -> Option<usize> {
        let mut rest = key;
        let mut index = start;
        while !rest.is_empty() {
            rest = rest.strip_prefix(self.keys.get(index)?.as_str())?;
            index += 1;
        }
        Some(index)
    }
}

/// Basename rules with one leading or trailing `*`, or one on each side,
/// skip the general glob engine.
#[derive(Debug, Clone)]
enum Matcher {
    Exact(Literal),
    Prefix(Literal),
    Suffix(Literal),
    Contains(Literal),
    Glob(Glob),
}

impl Matcher {
    fn new(pattern: &str, matches_path: bool, case_sensitive: bool) -> Self {
        let characters: Vec<&str> = pattern.graphemes(true).collect();
        let glob = || Self::Glob(Glob::new(pattern, matches_path, case_sensitive));
        if matches_path || characters.contains(&"?") || characters.iter().all(|c| *c == "*") {
            return glob();
        }
        let star_count = characters.iter().filter(|c| **c == "*").count();
        let first_is_star = characters.first() == Some(&"*");
        let last_is_star = characters.last() == Some(&"*");
        let inner = |drop_first: usize, drop_last: usize| {
            Literal::new(
                &characters[drop_first..characters.len() - drop_last].concat(),
                case_sensitive,
            )
        };
        match (star_count, first_is_star, last_is_star) {
            (1, true, _) => Self::Suffix(inner(1, 0)),
            (1, _, true) => Self::Prefix(inner(0, 1)),
            (2, true, true) => Self::Contains(inner(1, 1)),
            _ => glob(),
        }
    }

    fn matches(&self, value: &str) -> bool {
        match self {
            Self::Exact(literal) => literal.matches_whole(value),
            Self::Prefix(literal) => literal.matches_prefix(value),
            Self::Suffix(literal) => literal.matches_suffix(value),
            Self::Contains(literal) => literal.matches_contained(value),
            Self::Glob(glob) => glob.matches(value),
        }
    }
}

#[derive(Debug, Clone)]
enum Token {
    Literal(Literal),
    AnySingle { allows_slash: bool },
    AnyRun { allows_slash: bool },
}

/// General glob matcher: a set-of-positions DP, linear in pattern × value.
#[derive(Debug, Clone)]
struct Glob {
    tokens: Vec<Token>,
    all_ascii: bool,
    case_sensitive: bool,
}

impl Glob {
    fn new(pattern: &str, matches_path: bool, case_sensitive: bool) -> Self {
        let characters: Vec<&str> = pattern.graphemes(true).collect();
        let mut tokens = Vec::new();
        let mut index = 0;
        while index < characters.len() {
            match characters[index] {
                "*" if matches_path && characters.get(index + 1) == Some(&"*") => {
                    tokens.push(Token::AnyRun { allows_slash: true });
                    index += 2;
                }
                "*" => {
                    tokens.push(Token::AnyRun {
                        allows_slash: !matches_path,
                    });
                    index += 1;
                }
                "?" => {
                    tokens.push(Token::AnySingle {
                        allows_slash: !matches_path,
                    });
                    index += 1;
                }
                _ => {
                    let start = index;
                    while index < characters.len() && characters[index] != "*" && characters[index] != "?" {
                        index += 1;
                    }
                    tokens.push(Token::Literal(Literal::new(
                        &characters[start..index].concat(),
                        case_sensitive,
                    )));
                }
            }
        }
        let all_ascii = tokens
            .iter()
            .all(|token| !matches!(token, Token::Literal(literal) if literal.ascii.is_none()));
        Self {
            tokens,
            all_ascii,
            case_sensitive,
        }
    }

    fn matches(&self, value: &str) -> bool {
        if self.all_ascii && is_single_character_ascii(value.as_bytes()) {
            return self.matches_ascii(value.as_bytes());
        }
        self.matches_units(&Units::new(value, self.case_sensitive))
    }

    fn matches_ascii(&self, value: &[u8]) -> bool {
        let count = value.len();
        with_dp_rows(count + 1, |mut previous, mut current| {
            previous[0] = true;
            for token in &self.tokens {
                current.fill(false);
                match token {
                    Token::Literal(literal) => {
                        let literal = literal.ascii.as_deref().unwrap_or_default();
                        if literal.len() > count {
                            return false;
                        }
                        for start in 0..=count - literal.len() {
                            if previous[start] {
                                let window = &value[start..start + literal.len()];
                                current[start + literal.len()] = if self.case_sensitive {
                                    window == literal
                                } else {
                                    window.eq_ignore_ascii_case(literal)
                                };
                            }
                        }
                    }
                    Token::AnySingle { allows_slash } => {
                        for index in 0..count {
                            if previous[index] {
                                current[index + 1] = *allows_slash || value[index] != b'/';
                            }
                        }
                    }
                    Token::AnyRun { allows_slash } => {
                        current[0] = previous[0];
                        for index in 0..count {
                            current[index + 1] = previous[index + 1]
                                || (current[index] && (*allows_slash || value[index] != b'/'));
                        }
                    }
                }
                std::mem::swap(&mut previous, &mut current);
            }
            previous[count]
        })
    }

    fn matches_units(&self, units: &Units<'_>) -> bool {
        let count = units.len();
        with_dp_rows(count + 1, |mut previous, mut current| {
            previous[0] = true;
            for token in &self.tokens {
                current.fill(false);
                match token {
                    Token::Literal(literal) => {
                        for (start, _) in previous[..count]
                            .iter()
                            .enumerate()
                            .filter(|(_, reached)| **reached)
                        {
                            if let Some(end) = units.literal_end(start, &literal.key) {
                                current[end] = true;
                            }
                        }
                    }
                    Token::AnySingle { allows_slash } => {
                        for index in 0..count {
                            if previous[index] {
                                current[index + 1] = *allows_slash || !units.is_slash(index);
                            }
                        }
                    }
                    Token::AnyRun { allows_slash } => {
                        current[0] = previous[0];
                        for index in 0..count {
                            current[index + 1] = previous[index + 1]
                                || (current[index] && (*allows_slash || !units.is_slash(index)));
                        }
                    }
                }
                std::mem::swap(&mut previous, &mut current);
            }
            previous[count]
        })
    }
}

/// Runs `body` with two zeroed rows of `len` flags, on the stack for typical name lengths.
fn with_dp_rows<R>(len: usize, body: impl for<'a> FnOnce(&'a mut [bool], &'a mut [bool]) -> R) -> R {
    const STACK_ROW: usize = 256;
    let mut stack = [false; 2 * STACK_ROW];
    let mut heap = Vec::new();
    let storage: &mut [bool] = if len <= STACK_ROW {
        &mut stack[..2 * len]
    } else {
        heap.resize(2 * len, false);
        &mut heap
    };
    let (first, second) = storage.split_at_mut(len);
    body(first, second)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matcher(patterns: &[&str], root: &str, case_sensitive: Option<bool>) -> ScanExclusionMatcher {
        ScanExclusionMatcher::new(patterns, root, case_sensitive)
    }

    /// Splits like `URL.lastPathComponent` / `deletingLastPathComponent().path` for the test paths.
    fn split_child(path: &str) -> (&str, &str) {
        let index = path.rfind('/').expect("absolute path");
        let parent = if index == 0 { "/" } else { &path[..index] };
        (parent, &path[index + 1..])
    }

    #[test]
    fn pattern_normalization_preserves_path_and_directory_semantics() {
        let cases = [
            (" \n ./cache///\t", "cache/", "cache", true),
            (
                r".\.\Sources\\generated.swift",
                "Sources/generated.swift",
                "Sources/generated.swift",
                false,
            ),
            (
                "///Sources//generated.swift",
                "Sources/generated.swift",
                "Sources/generated.swift",
                false,
            ),
            ("././*.log", "*.log", "nested/debug.log", false),
        ];
        for (raw, normalized, relative, directory_only) in cases {
            assert_eq!(
                ScanExclusionMatcher::normalized_patterns(&[raw]),
                vec![normalized.to_owned()]
            );
            let m = matcher(&[raw], "/project", Some(true));
            let path = format!("/project/{relative}");
            assert!(m.excludes_known_normalized_path(&path, true), "{raw}");
            assert_eq!(
                m.excludes_known_normalized_path(&path, false),
                !directory_only,
                "{raw}"
            );
            assert!(!m.excludes_known_normalized_path("/project/unrelated.txt", false));
        }
    }

    #[test]
    fn pattern_normalization_drops_empty_and_duplicate_patterns_in_first_seen_order() {
        let empty = ["", " \t\n ", "./", "/", "///"];
        let mut patterns: Vec<&str> = empty.to_vec();
        patterns.extend([
            " cache// ",
            "./cache/",
            "/Sources\\generated.swift",
            "Sources/generated.swift",
            "second",
        ]);
        assert_eq!(
            ScanExclusionMatcher::normalized_patterns(&patterns),
            vec!["cache/", "Sources/generated.swift", "second"]
        );
        assert!(ScanExclusionMatcher::normalized_patterns(&empty).is_empty());
        let m = matcher(&empty, "/project", None);
        assert!(m.is_empty());
        assert!(!m.excludes_known_normalized_path("/project/cache", true));
    }

    #[test]
    fn wildcard_only_patterns_match_original_names() {
        for case_sensitive in [true, false] {
            for pattern in ["*", "**", "*/", "**/"] {
                let m = matcher(&[pattern], "/RadixProject", Some(case_sensitive));
                for parent in ["/RadixProject", "/RadixProject/Nested"] {
                    for is_directory in [false, true] {
                        let expected = is_directory || !pattern.ends_with('/');
                        let path = format!("{parent}/Äß.txt");
                        assert_eq!(
                            m.excludes_known_normalized_path(&path, is_directory),
                            expected,
                            "{pattern}"
                        );
                        assert_eq!(
                            m.excludes_known_normalized_child("Äß.txt", parent, is_directory),
                            expected,
                            "{pattern} child"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn every_matcher_strategy_uses_volume_case_policy() {
        let root = "/RadixProject";
        let cases = [
            ("node_modules/", "Node_Modules", true, true),
            ("node_modules/", "Node_Modules", false, false),
            (".DS_Store", ".ds_store", false, true),
            ("debug-*", "DEBUG-output", false, true),
            ("*-cache", "image-CACHE", false, true),
            ("*temporary*", "my-TEMPORARY-file", false, true),
            ("file?.txt", "FILEß.TXT", false, true),
            ("file?.txt", "FILESS.TXT", false, false),
            ("foo*bar*baz", "FOO-middle-BAR-end-BAZ", false, true),
            ("Sources/generated.swift", "SOURCES/Generated.Swift", false, true),
            ("Library/*", "LIBRARY/Caches", true, true),
            ("Library/*", "LIBRARY/Caches/file.bin", false, false),
            ("Library/?", "LIBRARY/ß", false, true),
            ("Library/?", "LIBRARY/a/b", false, false),
            (
                "**/cache/**/file?.txt",
                "SOURCES/CACHE/nested/FILEß.TXT",
                false,
                true,
            ),
            ("Sources/**", "SOURCES", true, true),
            ("Sources/**", "SOURCES", false, false),
            ("foo/**/bar", "FOO/BAR", false, true),
        ];
        for case_sensitive in [true, false] {
            for (pattern, relative, is_directory, matches_insensitive) in cases {
                let m = matcher(&[pattern], root, Some(case_sensitive));
                let path = format!("{root}/{relative}");
                let expected = !case_sensitive && matches_insensitive;
                assert_eq!(
                    m.excludes_known_normalized_path(&path, is_directory),
                    expected,
                    "{pattern} matching {relative} (case-sensitive {case_sensitive})"
                );
                let (parent, name) = split_child(&path);
                assert_eq!(
                    m.excludes_known_normalized_child(name, parent, is_directory),
                    expected,
                    "{pattern} matching child {relative} (case-sensitive {case_sensitive})"
                );
            }
        }
    }

    /// Swift `testExclusionSeparatesNamesStartingWithCombiningMark`.
    #[test]
    fn names_starting_with_a_combining_mark_are_separate_components() {
        let matcher = ScanExclusionMatcher::new(&["p*x"], "/scan", None);
        let excludes =
            |path| matcher.excludes_known_normalized_path_or_ancestor(path, "/scan", Some(true), true);
        assert!(!excludes("/scan/p/\u{301}x"));
        assert!(excludes("/scan/a/pqx"));
        assert!(excludes("/scan/pax/\u{301}y"));
        for case_sensitive in [true, false] {
            let matcher = ScanExclusionMatcher::new(&["*/x"], "/scan", Some(case_sensitive));
            assert!(matcher.excludes_known_normalized_path("/scan/\u{301}d/x", false));
            assert!(matcher.excludes_known_normalized_path("/scan/d/x", false));
            assert!(!matcher.excludes_known_normalized_path("/other/d/x", false));
        }
    }

    #[test]
    fn unicode_matching_preserves_original_wildcard_characters() {
        let cases = [
            ("Ä.txt", "ä.txt", false, true),
            ("É.txt", "e\u{301}.txt", false, true),
            ("?.txt", "e\u{301}.txt", true, true),
            ("a?b.txt", "a\r\nb.txt", true, true),
            ("SS.txt", "ß.txt", false, true),
            ("SS*", "ßeta", false, true),
            ("*SS", "prefixß", false, true),
            ("*SS*", "prefixßsuffix", false, true),
            ("?.txt", "ß.txt", true, true),
            ("?.txt", "SS.txt", false, false),
            ("SS?.txt", "ßx.txt", false, true),
            ("ß?.txt", "SSx.txt", false, true),
            ("SS?.txt", "ß.txt", false, false),
            ("S?.txt", "ßx.txt", false, false),
            ("Σ.txt", "ς.txt", false, true),
            ("É.txt", "E.txt", false, false),
            ("İ.txt", "i.txt", false, false),
            ("É?.txt", "Ex.txt", false, false),
            ("İ?.txt", "ix.txt", false, false),
        ];
        for case_sensitive in [true, false] {
            for (pattern, name, matches_sensitive, matches_insensitive) in cases {
                let m = matcher(&[pattern], "/RadixProject", Some(case_sensitive));
                let expected = if case_sensitive {
                    matches_sensitive
                } else {
                    matches_insensitive
                };
                let path = format!("/RadixProject/{name}");
                assert_eq!(
                    m.excludes_known_normalized_path(&path, false),
                    expected,
                    "{pattern} matching {name:?} (case-sensitive {case_sensitive})"
                );
                assert_eq!(
                    m.excludes_known_normalized_child(name, "/RadixProject", false),
                    expected,
                    "{pattern} matching child {name:?} (case-sensitive {case_sensitive})"
                );
            }
        }
    }

    #[test]
    fn root_prefix_uses_volume_policy_and_original_matched_range() {
        for case_sensitive in [true, false] {
            let m = matcher(&["Sources/generated.swift"], "/RadixSS", Some(case_sensitive));
            assert_eq!(
                m.excludes_known_normalized_path("/radixß/Sources/generated.swift", false),
                !case_sensitive
            );
            assert_eq!(
                m.excludes_known_normalized_child("generated.swift", "/radixß/Sources", false),
                !case_sensitive
            );
            assert!(!m.excludes_known_normalized_path("/RadixSS-other/Sources/generated.swift", false));
            assert!(!m.excludes_known_normalized_path("/RadixSS", true));
        }
    }

    #[test]
    fn unknown_volume_capability_keeps_case_sensitive_matching() {
        let m = matcher(&["node_modules/"], "/RadixMissingVolume", None);
        assert!(!m.excludes_known_normalized_child("Node_Modules", "/RadixMissingVolume", true));
        assert!(m.excludes_known_normalized_child("node_modules", "/RadixMissingVolume", true));
    }

    #[test]
    fn common_basename_patterns_preserve_exact_and_simple_glob_semantics() {
        let root = "/tmp/RadixProject";
        let m = matcher(&COMMON_PRESET_PATTERNS, root, None);
        let check = |relative: &str, is_directory: bool| {
            m.excludes_known_normalized_path(&format!("{root}/{relative}"), is_directory)
        };
        assert!(check("Packages/node_modules", true));
        assert!(!check("Packages/node_modules", false));
        assert!(check("Logs/debug.log", false));
        assert!(!check("Logs/debug.log.1", false));
        assert!(check(".DS_Store", false));
        assert!(check("Project/build", true));
        assert!(!check("Project/build", false));
        assert!(check("Project/DerivedData", true));
        assert!(!check("Sources/App.swift", false));
    }

    #[test]
    fn known_child_matching_preserves_basename_and_path_rules() {
        let m = matcher(&["*.log", "Sources/**/generated.swift"], "/Users/alex", None);
        let cases = [
            ("debug.log", "/Users/alex/Logs", false, true),
            ("generated.swift", "/Users/alex/Sources/Module", false, true),
            ("App.swift", "/Users/alex/Sources", false, false),
        ];
        for (name, parent, is_directory, expected) in cases {
            assert_eq!(
                m.excludes_known_normalized_child(name, parent, is_directory),
                expected,
                "{parent}/{name}"
            );
        }
        let root_matcher = matcher(&["System/**"], "/", None);
        assert!(root_matcher.excludes_known_normalized_child("System", "/", true));
    }

    #[test]
    fn simple_basename_glob_strategies_preserve_wildcard_semantics() {
        let root = "/tmp/RadixProject";
        let m = matcher(&["debug-*", "*-cache", "*temporary*", "file?.txt"], root, None);
        let check = |name: &str| m.excludes_known_normalized_path(&format!("{root}/{name}"), false);
        assert!(check("debug-output"));
        assert!(check("image-cache"));
        assert!(check("my-temporary-file"));
        assert!(check("file1.txt"));
        assert!(!check("file10.txt"));
    }

    #[test]
    fn path_glob_single_star_still_does_not_cross_directory_separators() {
        let root = "/tmp/RadixProject";
        let m = matcher(&["Library/*"], root, None);
        assert!(m.excludes_known_normalized_path(&format!("{root}/Library/Caches"), true));
        assert!(!m.excludes_known_normalized_path(&format!("{root}/Library/Caches/file.bin"), false));
    }

    #[test]
    fn complex_glob_uses_bounded_matching_and_preserves_globstar_semantics() {
        let root = "/tmp/RadixProject";
        let m = matcher(&["**/cache/**/file?.txt", "*a*a*a*a*a*a*a*a*b"], root, None);
        assert!(m.excludes_known_normalized_path(&format!("{root}/Sources/cache/nested/file1.txt"), false));
        assert!(!m.excludes_known_normalized_path(&format!("{root}/Sources/cache/nested/file10.txt"), false));
        let long = "a".repeat(32);
        assert!(!m.excludes_known_normalized_path(&format!("{root}/{long}"), false));
        // Values past the stack DP rows take the heap path.
        let longer = format!("{}b", "a".repeat(600));
        assert!(m.excludes_known_normalized_path(&format!("{root}/{longer}"), false));
    }

    #[test]
    fn ancestor_check_covers_rules_and_hidden_components() {
        let m = matcher(&["node_modules/"], "/p", Some(true));
        assert!(m.excludes_known_normalized_path_or_ancestor(
            "/p/a/node_modules/x/y.js",
            "/p",
            Some(false),
            true
        ));
        assert!(!m.excludes_known_normalized_path_or_ancestor("/p/a/b.js", "/p", Some(false), true));
        // The last component is only rule-checked when its kind is known.
        assert!(!m.excludes_known_normalized_path_or_ancestor("/p/a/node_modules", "/p", None, true));
        assert!(m.excludes_known_normalized_path_or_ancestor("/p/a/node_modules", "/p", Some(true), true));
        // Hidden components are excluded only when hidden files are skipped.
        let empty = matcher(&[], "/p", None);
        assert!(!empty.excludes_known_normalized_path_or_ancestor("/p/.git/config", "/p", Some(false), true));
        assert!(empty.excludes_known_normalized_path_or_ancestor("/p/.git/config", "/p", Some(false), false));
        assert!(empty.excludes_known_normalized_path_or_ancestor("/.hidden", "/", None, false));
        assert!(!empty.excludes_known_normalized_path_or_ancestor("/q/.git", "/p", None, false));
    }

    #[test]
    fn path_scoped_root_detection() {
        assert!(!ScanExclusionMatcher::patterns_require_path_scoped_root(&[
            "node_modules/",
            "*.log"
        ]));
        assert!(ScanExclusionMatcher::patterns_require_path_scoped_root(&[
            "./Sources/gen/"
        ]));
        assert!(!ScanExclusionMatcher::patterns_require_path_scoped_root(&[
            "/build//"
        ]));
    }

    #[test]
    fn basename_ignores_trailing_slash_and_splits_by_byte() {
        assert_eq!(basename("/a/b"), "b");
        assert_eq!(basename("/a/b/"), "b");
        assert_eq!(basename("/"), "");
        assert_eq!(basename("name"), "name");
        assert_eq!(basename("/a/b/\u{301}c"), "\u{301}c");
    }

    #[test]
    fn globstar_variants_reach_a_fixed_point() {
        let variants: Vec<String> = globstar_slash_variants("**/a/**/b/**/c").into_iter().collect();
        assert!(variants.contains(&"a/b/c".to_owned()));
        assert!(variants.contains(&"**/a/b/**/c".to_owned()));
        assert_eq!(variants.len(), 8);
    }
}
