//! Finder name order: the Rust form of Foundation's `localizedStandardCompare`.
//!
//! Foundation compares with ICU collation, case- and width-insensitive and
//! numeric-aware (`file2` < `file10`), then forces an order between names
//! that are equivalent but not identical. Here:
//!
//! 1. ICU4X root collation at secondary strength with numeric ordering
//!    (case and width differences are tertiary, so they are ignored; accents
//!    are secondary and count);
//! 2. on a tie, the same collation at tertiary strength;
//! 3. on a tie, UTF-16 code unit order, as CoreFoundation's forced ordering
//!    (`"aaa" > "AAA"`).
//!
//! The root collation equals `en`, the locale the parity fixtures use.
//! Golden fixtures exported from the Swift app check the order (M0).

use std::cmp::Ordering;
use std::sync::OnceLock;

use icu_collator::options::{CollatorOptions, Strength};
use icu_collator::preferences::CollationNumericOrdering;
use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};

use crate::record::FileNodeRecord;

fn collator(strength: Strength) -> CollatorBorrowed<'static> {
    let mut options = CollatorOptions::default();
    options.strength = Some(strength);
    let mut preferences = CollatorPreferences::default();
    preferences.numeric_ordering = Some(CollationNumericOrdering::True);
    Collator::try_new(preferences, options).expect("compiled root collation data is present")
}

fn secondary() -> &'static CollatorBorrowed<'static> {
    static COLLATOR: OnceLock<CollatorBorrowed<'static>> = OnceLock::new();
    COLLATOR.get_or_init(|| collator(Strength::Secondary))
}

fn tertiary() -> &'static CollatorBorrowed<'static> {
    static COLLATOR: OnceLock<CollatorBorrowed<'static>> = OnceLock::new();
    COLLATOR.get_or_init(|| collator(Strength::Tertiary))
}

/// `lhs.localizedStandardCompare(rhs)`. Only identical strings compare equal.
#[must_use]
pub fn localized_standard_compare(lhs: &str, rhs: &str) -> Ordering {
    if lhs == rhs {
        return Ordering::Equal;
    }
    secondary()
        .compare(lhs, rhs)
        .then_with(|| tertiary().compare(lhs, rhs))
        .then_with(|| lhs.encode_utf16().cmp(rhs.encode_utf16()))
}

/// `FileTreeStore.areInDisplayOrder`: larger allocation first, then Finder name order.
#[must_use]
pub fn are_in_display_order(lhs: &FileNodeRecord, rhs: &FileNodeRecord) -> bool {
    display_order(lhs, rhs) == Ordering::Less
}

/// Display order as an [`Ordering`]: larger allocation first, then Finder name order.
#[must_use]
pub fn display_order(lhs: &FileNodeRecord, rhs: &FileNodeRecord) -> Ordering {
    rhs.allocated_size
        .cmp(&lhs.allocated_size)
        .then_with(|| localized_standard_compare(&lhs.name, &rhs.name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(names: &[&str]) -> Vec<String> {
        let mut names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
        names.sort_by(|lhs, rhs| localized_standard_compare(lhs, rhs));
        names
    }

    #[test]
    fn numbers_compare_by_value() {
        assert_eq!(
            sorted(&["file10", "file2", "file1"]),
            ["file1", "file2", "file10"]
        );
        assert_eq!(localized_standard_compare("v2.10", "v2.9"), Ordering::Greater);
    }

    #[test]
    fn case_is_ignored_until_forced_ordering() {
        assert_eq!(
            sorted(&["b", "A", "a", "B"])[..2]
                .iter()
                .map(|s| s.to_lowercase())
                .collect::<Vec<_>>(),
            ["a", "a"]
        );
        assert_ne!(localized_standard_compare("aaa", "AAA"), Ordering::Equal);
        assert_eq!(localized_standard_compare("Zebra", "apple"), Ordering::Greater);
    }

    #[test]
    fn accents_count_and_identical_names_are_equal() {
        assert_eq!(localized_standard_compare("e", "é"), Ordering::Less);
        assert_eq!(localized_standard_compare("é", "f"), Ordering::Less);
        assert_eq!(localized_standard_compare("same", "same"), Ordering::Equal);
    }

    #[test]
    fn display_order_prefers_size_then_name() {
        use crate::record::RecordSpec;
        let node = |name: &str, size: i64| {
            FileNodeRecord::new(RecordSpec {
                name: name.to_owned(),
                allocated_size: size,
                ..RecordSpec::default()
            })
        };
        assert!(are_in_display_order(&node("z", 10), &node("a", 5)));
        assert!(are_in_display_order(&node("a", 5), &node("B", 5)));
        assert!(!are_in_display_order(&node("a", 5), &node("a", 5)));
    }
}
