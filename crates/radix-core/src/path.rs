//! Path helpers shared by the scanner, the archive reader and the matcher.
//!
//! Swift's `String.hasPrefix` compares `Character`s (extended grapheme
//! clusters), so a byte prefix only counts when it ends on a grapheme
//! boundary. [`has_character_prefix`] reproduces that for the ASCII prefixes
//! used here (`"/"`-terminated roots and `"."`).

use unicode_segmentation::GraphemeCursor;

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

/// Port of `FilePathContainment.isSafeSubpath(_:of:)`.
///
/// `path` is `root_path` itself, or lies below it with every remaining
/// component non-empty and not `.` or `..`.
pub fn is_safe_subpath(path: &str, root_path: &str) -> bool {
    if path == root_path {
        return true;
    }
    let owned_prefix;
    let root_prefix = if root_path.ends_with('/') {
        root_path
    } else {
        owned_prefix = format!("{root_path}/");
        &owned_prefix
    };
    if !has_character_prefix(path, root_prefix) {
        return false;
    }
    path[root_prefix.len()..].split('/').all(|component| {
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
