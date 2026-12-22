//! Path helpers shared by the scanner, the archive reader and the matcher.
//!
//! Swift's `String.hasPrefix` compares `Character`s (extended grapheme
//! clusters), so a byte prefix only counts when it ends on a grapheme
//! boundary. [`has_character_prefix`] reproduces that for the ASCII prefixes
//! used here. Containment is different: [`remainder_below`] separates
//! components by byte, as Swift does since upstream `b03c380`.

use std::cmp::Ordering;

use unicode_segmentation::GraphemeCursor;

use crate::text::swift_string_cmp;

/// Whether `offset` (a char boundary of `s`) is an extended grapheme cluster boundary.
pub(crate) fn is_grapheme_boundary(s: &str, offset: usize) -> bool {
    if offset == 0 || offset >= s.len() {
        return true;
    }
    let bytes = s.as_bytes();
    let (before, after) = (bytes[offset - 1], bytes[offset]);
    if before < 0x80 && after < 0x80 {
        // ASCII pairs always break, except CR LF.
        return !(before == b'\r' && after == b'\n');
    }
    GraphemeCursor::new(offset, s.len(), true)
        .is_boundary(s, 0)
        .unwrap_or(true)
}

/// Swift `String.hasPrefix` for a prefix that is itself whole characters.
///
/// Byte equality plus a grapheme boundary after the prefix. Canonically
/// equivalent but byte-different spellings are not treated as equal; the
/// callers only pass prefixes taken from the same path namespace.
pub fn has_character_prefix(s: &str, prefix: &str) -> bool {
    s.starts_with(prefix) && is_grapheme_boundary(s, prefix.len())
}

/// The part of `path` below `root_path`, or `None` when it lies elsewhere
/// (Swift `FilePathContainment.remainder(of:below:)`; empty when `path` is
/// the root plus a slash).
///
/// Separators are bytes, not `Character`s: a slash followed by a combining
/// mark forms one `Character`, which would hide a file whose name starts
/// with that mark from its own folder. The two may spell the root
/// differently, as long as the spellings are canonically equivalent.
#[must_use]
pub fn remainder_below<'a>(path: &'a str, root_path: &str) -> Option<&'a str> {
    let root = root_path.strip_suffix('/').unwrap_or(root_path);
    if let Some(remainder) = path.strip_prefix(root).and_then(|rest| rest.strip_prefix('/')) {
        return Some(remainder);
    }
    if path.is_ascii() && root.is_ascii() {
        // ASCII text has only one spelling.
        return None;
    }
    let depth = root.bytes().filter(|&byte| byte == b'/').count();
    let (separator, _) = path.match_indices('/').nth(depth)?;
    (swift_string_cmp(&path[..separator], root) == Ordering::Equal).then(|| &path[separator + 1..])
}

/// Port of `FilePathContainment.isSafeSubpath(_:of:)`.
///
/// `path` is `root_path` itself, or lies below it with every remaining
/// component non-empty and not `.` or `..`.
pub fn is_safe_subpath(path: &str, root_path: &str) -> bool {
    if path == root_path {
        return true;
    }
    let Some(remainder) = remainder_below(path, root_path) else {
        return false;
    };
    remainder.split('/').all(|component| {
        let length = component.len();
        length > 0 && !(length <= 2 && component.bytes().all(|byte| byte == b'.'))
    })
}

/// Lexical stand-in for `URL(fileURLWithPath:isDirectory:).standardizedFileURL.path`.
///
/// Makes the path absolute against the current directory, drops empty and
/// `.` components and resolves `..`. Foundation can also rewrite a
/// `/private/...` prefix; that rewrite needs the file system and belongs to
/// the macOS layer (M2).
pub fn standardized_path(path: &str) -> String {
    let absolute = if path.starts_with('/') {
        path.to_owned()
    } else {
        let current = std::env::current_dir().map(|dir| dir.to_string_lossy().into_owned());
        format!("{}/{path}", current.unwrap_or_else(|_| "/".to_owned()))
    };
    let mut components: Vec<&str> = Vec::new();
    for component in absolute.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            other => components.push(other),
        }
    }
    let mut out = String::with_capacity(absolute.len());
    for component in &components {
        out.push('/');
        out.push_str(component);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_subpath_matches_swift_cases() {
        let cases = [
            ("/scan", "/scan", true),
            ("/scan/a/b", "/scan", true),
            ("/scan/a", "/scan/", true),
            ("/a", "/", true),
            ("/", "/", true),
            ("/scan/...", "/scan", true),
            ("/scan/.hidden/..x", "/scan", true),
            ("/scanner", "/scan", false),
            ("/other", "/scan", false),
            ("/scan/..", "/scan", false),
            ("/scan/../etc", "/scan", false),
            ("/scan/a/../../etc", "/scan", false),
            ("/scan/./a", "/scan", false),
            ("/scan//a", "/scan", false),
            ("/scan/a/", "/scan", false),
            ("//a", "/", false),
            ("/..", "/", false),
        ];
        for (path, root, expected) in cases {
            assert_eq!(is_safe_subpath(path, root), expected, "{path} under {root}");
        }
    }

    #[test]
    fn remainder_separates_components_by_byte() {
        assert_eq!(remainder_below("/scan/a/b", "/scan"), Some("a/b"));
        assert_eq!(remainder_below("/scan/a/b", "/scan/"), Some("a/b"));
        assert_eq!(remainder_below("/a", "/"), Some("a"));
        assert_eq!(remainder_below("/scan", "/scan"), None);
        assert_eq!(remainder_below("/scanned/a", "/scan"), None);
        assert_eq!(remainder_below("/other/a", "/scan"), None);
        assert_eq!(remainder_below("/scan/\u{301}a", "/scan"), Some("\u{301}a"));
        assert!(is_safe_subpath("/scan/\u{301}a", "/scan"));
    }

    #[test]
    fn remainder_accepts_an_equivalent_spelling_of_the_root() {
        assert_eq!(remainder_below("/caf\u{e9}/x", "/cafe\u{301}"), Some("x"));
        assert_eq!(remainder_below("/cafe\u{301}/x/y", "/caf\u{e9}/"), Some("x/y"));
        assert_eq!(remainder_below("/caf\u{e9}s/x", "/cafe\u{301}"), None);
        assert_eq!(remainder_below("/caf\u{e9}", "/cafe\u{301}"), None);
    }

    #[test]
    fn character_prefix_respects_grapheme_boundaries() {
        assert!(has_character_prefix("/scan/a", "/scan/"));
        assert!(!has_character_prefix("/scan/\u{301}a", "/scan/"));
        assert!(!has_character_prefix("a\r\nb", "a\r"));
        assert!(has_character_prefix(".hidden", "."));
        assert!(!has_character_prefix(".\u{301}x", "."));
    }

    #[test]
    fn standardized_path_is_lexical() {
        assert_eq!(standardized_path("/"), "/");
        assert_eq!(standardized_path("/a/./b/../c/"), "/a/c");
        assert_eq!(standardized_path("//a//b"), "/a/b");
        assert_eq!(standardized_path("/.."), "/");
        assert!(standardized_path("rel").ends_with("/rel"));
    }
}
