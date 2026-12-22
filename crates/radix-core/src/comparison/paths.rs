//! Relative-path helpers. Paths are split at `/` bytes (Swift
//! `FilePathContainment` and `String.pathComponents`), so a file whose name
//! starts with a combining mark is not joined to its folder.

use crate::path::remainder_below;

/// Byte offsets of the separators of `s`, in order.
pub(crate) fn slash_offsets(s: &str) -> impl Iterator<Item = usize> + '_ {
    s.match_indices('/').map(|(offset, _)| offset)
}

/// The byte offset of the last separator.
pub(crate) fn last_slash_offset(s: &str) -> Option<usize> {
    s.rfind('/')
}

/// The non-empty components of `s`.
pub(crate) fn components(s: &str) -> impl Iterator<Item = &str> + '_ {
    s.split('/').filter(|component| !component.is_empty())
}

/// `URL(filePath: path).lastPathComponent` for a relative path.
pub(crate) fn last_path_component(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return if path.is_empty() {
            String::new()
        } else {
            "/".to_owned()
        };
    }
    match last_slash_offset(trimmed) {
        Some(offset) => trimmed[offset + 1..].to_owned(),
        None => trimmed.to_owned(),
    }
}

/// The path of `node_id` below `root_id`, or `None` for the root itself and
/// for nodes outside it (Swift `ScanComparisonService.relativePath(for:rootID:)`).
#[must_use]
pub fn relative_path<'a>(node_id: &'a str, root_id: &str) -> Option<&'a str> {
    if node_id == root_id {
        return None;
    }
    remainder_below(node_id, root_id).filter(|relative| !relative.is_empty())
}

/// The node ID of `relative_path` below `root_id`.
pub(crate) fn node_id(relative_path: &str, root_id: &str) -> String {
    if root_id == "/" {
        return format!("/{relative_path}");
    }
    let separator = if root_id.ends_with('/') { "" } else { "/" };
    format!("{root_id}{separator}{relative_path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components_omit_empty_parts() {
        assert_eq!(components("a//b/").collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(components("").count(), 0);
        assert_eq!(components("/").count(), 0);
        assert_eq!(components("abc").collect::<Vec<_>>(), ["abc"]);
    }

    #[test]
    fn slash_before_a_combining_mark_is_a_separator() {
        assert_eq!(
            components("a/\u{301}b/c").collect::<Vec<_>>(),
            ["a", "\u{301}b", "c"]
        );
        assert_eq!(last_slash_offset("a/b/\u{301}"), Some(3));
    }

    #[test]
    fn relative_paths() {
        assert_eq!(relative_path("/root/a/b", "/root"), Some("a/b"));
        assert_eq!(relative_path("/root/\u{301}a", "/root"), Some("\u{301}a"));
        assert_eq!(relative_path("/root", "/root"), None);
        assert_eq!(relative_path("/rootx/a", "/root"), None);
        assert_eq!(relative_path("/a/b", "/"), Some("a/b"));
        assert_eq!(relative_path("/root/a", "/root/"), Some("a"));
        assert_eq!(node_id("a/b", "/"), "/a/b");
        assert_eq!(node_id("a", "/root"), "/root/a");
        assert_eq!(node_id("a", "/root/"), "/root/a");
        assert_eq!(last_path_component("a/b"), "b");
        assert_eq!(last_path_component("b"), "b");
    }
}
