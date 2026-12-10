//! String comparison helpers that reproduce Swift `String` semantics.

use std::cmp::Ordering;

use unicode_normalization::UnicodeNormalization;

/// Orders strings the way Swift's `String` `<` and `==` do: by the Unicode
/// scalar values of their NFC-normalised forms, so canonically equivalent
/// strings compare equal.
///
/// UTF-8 byte order equals scalar order, so ASCII-only input needs no
/// normalisation.
#[must_use]
pub fn swift_string_cmp(lhs: &str, rhs: &str) -> Ordering {
    if lhs.is_ascii() && rhs.is_ascii() {
        return lhs.cmp(rhs);
    }
    lhs.nfc().cmp(rhs.nfc())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_uses_byte_order() {
        assert_eq!(swift_string_cmp("/a", "/b"), Ordering::Less);
        assert_eq!(swift_string_cmp("B", "a"), Ordering::Less);
    }

    #[test]
    fn canonically_equivalent_strings_are_equal() {
        // "é" precomposed (U+00E9) vs "e" + combining acute (U+0301).
        assert_eq!(swift_string_cmp("caf\u{e9}", "cafe\u{301}"), Ordering::Equal);
    }
}
