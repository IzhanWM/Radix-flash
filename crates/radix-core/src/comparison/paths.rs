//! Relative-path helpers with Swift `Character` semantics.
//!
//! Swift splits and searches these paths by `Character` (extended grapheme
//! cluster), so a `/` only counts as a separator when it is a cluster of its
//! own. For ASCII paths every `/` is one.

use crate::path::{has_character_prefix, is_grapheme_boundary};

/// Whether the `/` byte at `offset` is a whole `Character`.
fn is_slash_character(s: &str, offset: usize) -> bool {
    s.is_ascii() || (is_grapheme_boundary(s, offset) && is_grapheme_boundary(s, offset + 1))
}

/// Byte offsets of the `/` characters of `s`, in order.
pub(crate) fn slash_offsets(s: &str) -> impl Iterator<Item = usize> + '_ {
    s.match_indices('/')
        .map(|(offset, _)| offset)
        .filter(move |&offset| is_slash_character(s, offset))
}

/// The byte offset of the last `/` character (Swift `lastIndex(of: "/")`).
pub(crate) fn last_slash_offset(s: &str) -> Option<usize> {
    s.rmatch_indices('/')
        .map(|(offset, _)| offset)
        .find(|&offset| is_slash_character(s, offset))
}

/// Swift `split(separator: "/", omittingEmptySubsequences: true)`.
pub(crate) fn components(s: &str) -> impl Iterator<Item = &str> + '_ {
    let mut start = 0;
    let mut offsets = slash_offsets(s);
    std::iter::from_fn(move || {
        loop {
            if start > s.len() {
                return None;
            }
            let end = offsets.next().unwrap_or(s.len());
            let component = &s[start..end];
            start = end + 1;
            if !component.is_empty() {
                return Some(component);
            }
        }
    })
}

/// Swift `hasSuffix("/")`.
fn has_slash_suffix(s: &str) -> bool {
    s.ends_with('/') && is_slash_character(s, s.len() - 1)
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
    let relative = if root_id == "/" {
        if has_character_prefix(node_id, "/") {
            &node_id[1..]
        } else {
            node_id
        }
    } else if has_slash_suffix(root_id) {
        if !has_character_prefix(node_id, root_id) {
            return None;
        }
        &node_id[root_id.len()..]
    } else {
        let prefix_length = root_id.len() + 1;
        if !(node_id.starts_with(root_id)
            && node_id.as_bytes().get(root_id.len()) == Some(&b'/')
            && is_grapheme_boundary(node_id, prefix_length))
        {
            return None;
        }
        &node_id[prefix_length..]
    };
    (!relative.is_empty()).then_some(relative)
}

/// The node ID of `relative_path` below `root_id`.
pub(crate) fn node_id(relative_path: &str, root_id: &str) -> String {
    if root_id == "/" {
        return format!("/{relative_path}");
    }
    let separator = if has_slash_suffix(root_id) { "" } else { "/" };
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
    fn slash_with_combining_mark_is_not_a_separator() {
        assert_eq!(
            components("a/\u{301}b/c").collect::<Vec<_>>(),
            ["a/\u{301}b", "c"]
        );
        assert_eq!(last_slash_offset("a/b/\u{301}"), Some(1));
    }

    #[test]
    fn relative_paths() {
        assert_eq!(relative_path("/root/a/b", "/root"), Some("a/b"));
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
