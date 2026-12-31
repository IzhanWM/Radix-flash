//! Finder name order: the Rust form of Foundation's `localizedStandardCompare`.
//!
//! Foundation compares with ICU collation, case- and width-insensitive and
//! numeric-aware (`file2` < `file10`), then forces an order between names
//! that are equivalent but not identical. Here:
//!
//! 1. ICU4X root collation at secondary strength with numeric ordering
//!    (case and width differences are tertiary, so they are ignored; accents
//!    are secondary and count);
//! 2. on a tie, the first difference decides: a number with fewer leading
//!    zeros comes first, and other text follows the same collation at tertiary
//!    strength;
//! 3. on a tie, UTF-16 code unit order, as CoreFoundation's forced ordering
//!    (`"aaa" > "AAA"`).
//!
//! Foundation compares only what follows the first difference, which makes it
//! contradict itself for a few characters, such as the ligature "ﬁ". This is
//! a total order, so sorting with it is safe.
//!
//! The root collation equals `en`, the locale the parity fixtures use.
//! Golden fixtures exported from the Swift app check the order (M0).

use std::cmp::Ordering;
use std::sync::OnceLock;

use icu_collator::options::{CaseLevel, CollatorOptions, Strength};
use icu_collator::preferences::CollationNumericOrdering;
use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};

use crate::record::FileNodeRecord;

fn collator(strength: Strength) -> CollatorBorrowed<'static> {
    let mut options = CollatorOptions::default();
    options.strength = Some(strength);
    // Case counts before other small differences, such as width.
    if strength == Strength::Tertiary {
        options.case_level = Some(CaseLevel::On);
    }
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
    if let Some(order) = ascii_compare(lhs.as_bytes(), rhs.as_bytes()) {
        return order;
    }
    icu_compare(lhs, rhs)
}

/// The order through ICU alone, without the ASCII fast path.
fn icu_compare(lhs: &str, rhs: &str) -> Ordering {
    secondary().compare(lhs, rhs).then_with(|| tie_break(lhs, rhs))
}

/// The order of two names that differ at most in case, width and leading zeros.
/// It compares lists of parts of each name, so it is a total order.
fn tie_break(lhs: &str, rhs: &str) -> Ordering {
    let (mut lhs_rest, mut rhs_rest) = (lhs, rhs);
    while !lhs_rest.is_empty() && !rhs_rest.is_empty() {
        let (lhs_text, lhs_digits, lhs_end) = split_at_number(lhs_rest);
        let (rhs_text, rhs_digits, rhs_end) = split_at_number(rhs_rest);
        let order = tertiary()
            .compare(lhs_text, rhs_text)
            .then_with(|| lhs_digits.len().cmp(&rhs_digits.len()));
        if order != Ordering::Equal {
            return order;
        }
        (lhs_rest, rhs_rest) = (lhs_end, rhs_end);
    }
    lhs_rest
        .len()
        .min(1)
        .cmp(&rhs_rest.len().min(1))
        .then_with(|| lhs.encode_utf16().cmp(rhs.encode_utf16()))
}

/// The text before the first ASCII number, that number, and the rest.
fn split_at_number(text: &str) -> (&str, &str, &str) {
    let start = text.find(|c: char| c.is_ascii_digit()).unwrap_or(text.len());
    let (before, rest) = text.split_at(start);
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    let (digits, rest) = rest.split_at(end);
    (before, digits, rest)
}

/// Whether [`localized_standard_compare`] orders `name` against any other
/// such name without ICU: printable ASCII with short digit runs, as most
/// file names are. Sorting such names by comparison is cheaper than
/// building [`name_sort_key`]s.
#[must_use]
pub fn has_fast_order(name: &str) -> bool {
    has_fast_order_bytes(name.as_bytes())
}

fn has_fast_order_bytes(name: &[u8]) -> bool {
    let table = ascii_table();
    let mut digits = 0;
    for &byte in name {
        let Some(&rank) = table.primary.get(usize::from(byte)) else {
            return false;
        };
        if rank == 0 {
            return false;
        }
        if byte.is_ascii_digit() {
            digits += 1;
            if digits > MAX_FAST_DIGITS {
                return false;
            }
        } else {
            digits = 0;
        }
    }
    true
}

/// Longest digit run the fast path compares; ICU splits very long numbers
/// into several collation elements, which the fast path does not model.
const MAX_FAST_DIGITS: usize = 32;

/// Per-byte collation weights of printable ASCII, read from ICU itself.
struct AsciiTable {
    /// Primary rank, 1-based; 0 marks bytes the fast path does not handle.
    /// All digits share the rank of the digit block (numeric ordering).
    primary: [u8; 128],
    /// Tertiary rank within a primary group (`a` before `A`).
    tertiary: [u8; 128],
}

fn ascii_table() -> &'static AsciiTable {
    static TABLE: OnceLock<AsciiTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        let primary_collator = collator(Strength::Primary);
        let tertiary_collator = tertiary();
        // Printable ASCII; digits are represented by "0".
        let mut chars: Vec<u8> = (0x20u8..0x7F)
            .filter(|byte| !byte.is_ascii_digit() || *byte == b'0')
            .collect();
        // Bytes that are ignorable at primary strength would need ICU.
        chars.retain(|&byte| {
            let text = [byte];
            let text = std::str::from_utf8(&text).expect("ASCII");
            primary_collator.compare(text, "") != Ordering::Equal
        });
        let as_str = |byte: &u8| char::from(*byte).to_string();
        chars.sort_by(|lhs, rhs| {
            primary_collator
                .compare(&as_str(lhs), &as_str(rhs))
                .then_with(|| tertiary_collator.compare(&as_str(lhs), &as_str(rhs)))
        });
        let mut table = AsciiTable {
            primary: [0; 128],
            tertiary: [0; 128],
        };
        let mut rank = 0u8;
        let mut tertiary_rank = 0u8;
        let mut previous: Option<u8> = None;
        for &byte in &chars {
            match previous {
                Some(prev) if primary_collator.compare(&as_str(&prev), &as_str(&byte)) == Ordering::Equal => {
                    if tertiary_collator.compare(&as_str(&prev), &as_str(&byte)) != Ordering::Equal {
                        tertiary_rank += 1;
                    }
                }
                _ => {
                    rank += 1;
                    tertiary_rank = 0;
                }
            }
            table.primary[usize::from(byte)] = rank;
            table.tertiary[usize::from(byte)] = tertiary_rank;
            previous = Some(byte);
        }
        for digit in b'1'..=b'9' {
            table.primary[usize::from(digit)] = table.primary[usize::from(b'0')];
        }
        table
    })
}

/// [`localized_standard_compare`] for two names that both
/// [`has_fast_order`], or `None` when either needs ICU.
///
/// For printable ASCII the root collation gives each byte one collation
/// element with a common secondary weight, except that a run of digits is
/// one number (numeric ordering, leading zeros ignored). So: compare the
/// primaries token by token (numbers by value), then the first difference in
/// tertiary weight or leading zeros, then the bytes (UTF-16 order equals byte
/// order for ASCII).
fn ascii_compare(lhs: &[u8], rhs: &[u8]) -> Option<Ordering> {
    if !has_fast_order_bytes(lhs) || !has_fast_order_bytes(rhs) {
        return None;
    }
    Some(fast_order(lhs, rhs))
}

/// [`localized_standard_compare`] for two names already known to
/// [`has_fast_order`]; checking each name once before a sort saves
/// checking it in every comparison.
#[must_use]
pub fn compare_fast_ordered(lhs: &str, rhs: &str) -> Ordering {
    debug_assert!(has_fast_order(lhs) && has_fast_order(rhs));
    fast_order(lhs.as_bytes(), rhs.as_bytes())
}

fn fast_order(lhs: &[u8], rhs: &[u8]) -> Ordering {
    let table = ascii_table();
    let digit_run = |text: &[u8], start: usize| -> (usize, usize) {
        let mut end = start;
        while end < text.len() && text[end].is_ascii_digit() {
            end += 1;
        }
        let mut significant = start;
        while significant + 1 < end && text[significant] == b'0' {
            significant += 1;
        }
        (significant, end)
    };
    let (mut i, mut j) = (0, 0);
    let mut tie = Ordering::Equal;
    while i < lhs.len() && j < rhs.len() {
        let (a, b) = (lhs[i], rhs[j]);
        if a.is_ascii_digit() && b.is_ascii_digit() {
            let (start_a, end_a) = digit_run(lhs, i);
            let (start_b, end_b) = digit_run(rhs, j);
            let order = (end_a - start_a)
                .cmp(&(end_b - start_b))
                .then_with(|| lhs[start_a..end_a].cmp(&rhs[start_b..end_b]));
            if order != Ordering::Equal {
                return order;
            }
            if tie == Ordering::Equal {
                tie = (end_a - i).cmp(&(end_b - j));
            }
            i = end_a;
            j = end_b;
            continue;
        }
        let (rank_a, rank_b) = (table.primary[usize::from(a)], table.primary[usize::from(b)]);
        if rank_a != rank_b {
            return rank_a.cmp(&rank_b);
        }
        if tie == Ordering::Equal {
            tie = table.tertiary[usize::from(a)].cmp(&table.tertiary[usize::from(b)]);
        }
        i += 1;
        j += 1;
    }
    let primary = (i < lhs.len()).cmp(&(j < rhs.len()));
    primary.then(tie).then_with(|| lhs.cmp(rhs))
}

/// A precomputed Finder-order key for a name: the tertiary-strength ICU
/// sort key, whose byte order equals collation order at that strength.
/// Tertiary order refines secondary order, so nearly all comparisons need
/// only the keys, and the collation work is done once per name.
#[must_use]
pub fn name_sort_key(name: &str) -> Box<[u8]> {
    let mut key = Vec::with_capacity(name.len() * 3 + 8);
    let Ok(()) = tertiary().write_sort_key_to(name, &mut key);
    key.into_boxed_slice()
}

/// [`localized_standard_compare`] for names with their [`name_sort_key`]s.
#[must_use]
pub fn compare_with_sort_keys(lhs: &str, lhs_key: &[u8], rhs: &str, rhs_key: &[u8]) -> Ordering {
    if lhs == rhs {
        return Ordering::Equal;
    }
    // A separator of one ends the part of a key for each strength.
    let mut level = 0;
    for (lhs_byte, rhs_byte) in lhs_key.iter().zip(rhs_key) {
        if lhs_byte != rhs_byte {
            return lhs_byte.cmp(rhs_byte);
        }
        level += u8::from(*lhs_byte == 1);
        if level == 2 {
            return tie_break(lhs, rhs);
        }
    }
    lhs_key
        .len()
        .cmp(&rhs_key.len())
        .then_with(|| tie_break(lhs, rhs))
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

    /// The orders are Foundation's.
    #[test]
    fn fewer_leading_zeros_come_first_unless_the_case_differs_before() {
        for (lhs, rhs) in [
            ("file2", "file02"),
            ("file02", "file002"),
            ("file02", "File2"),
            ("item-1.dat", "item-0001.dat"),
            ("file2B", "file02b"),
            ("file02a", "file2b"),
            ("é2B", "é02b"),
            ("é02", "É2"),
        ] {
            assert_eq!(
                localized_standard_compare(lhs, rhs),
                Ordering::Less,
                "{lhs} {rhs}"
            );
            assert_eq!(
                localized_standard_compare(rhs, lhs),
                Ordering::Greater,
                "{lhs} {rhs}"
            );
        }
    }

    #[test]
    fn accents_count_and_identical_names_are_equal() {
        assert_eq!(localized_standard_compare("e", "é"), Ordering::Less);
        assert_eq!(localized_standard_compare("é", "f"), Ordering::Less);
        assert_eq!(localized_standard_compare("same", "same"), Ordering::Equal);
    }

    #[test]
    fn sort_keys_order_exactly_like_comparison() {
        let names = [
            "",
            "a",
            "A",
            "aa",
            "aA",
            "AA",
            "aaa",
            "AAA",
            "b",
            "B",
            "z",
            "Z",
            "file1",
            "file2",
            "file10",
            "file02",
            "file002",
            "File10",
            "v2.9",
            "v2.10",
            "1",
            "01",
            "10",
            "9",
            "e",
            "é",
            "É",
            "e\u{301}",
            "f",
            "ß",
            "ss",
            "SS",
            "æ",
            "ae",
            "Ångström",
            "angstrom",
            "ı",
            "i",
            "İ",
            "ﬁ",
            "fi",
            "ｆｕｌｌ",
            "full",
            "_a",
            "-a",
            ".a",
            "a.b",
            "a-b",
            "a b",
            "a_b",
            "#1",
            "@x",
            "中文",
            "日本",
            "한국",
            "😀",
            "😀😀",
            "a😀",
            "Ω",
            "ω",
            "Ω",
            "ﾃｽﾄ",
            "テスト",
            "Ａ",
            "x\u{200D}y",
            "xy",
            "\u{0}",
            "tab\tname",
            "zz9",
            "zz10",
        ];
        let keys: Vec<Box<[u8]>> = names.iter().map(|name| name_sort_key(name)).collect();
        for (i, lhs) in names.iter().enumerate() {
            for (j, rhs) in names.iter().enumerate() {
                assert_eq!(
                    compare_with_sort_keys(lhs, &keys[i], rhs, &keys[j]),
                    localized_standard_compare(lhs, rhs),
                    "{lhs:?} vs {rhs:?}"
                );
            }
        }
    }

    /// The ASCII fast path against ICU over many random names drawn from
    /// every printable ASCII byte, weighted towards digits, case pairs and
    /// common punctuation so that near-ties are frequent.
    #[test]
    fn ascii_fast_path_matches_icu() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let common = b"0001123456789aAbBzZ._- ";
        let name = |next: &mut dyn FnMut() -> u64| -> String {
            let length = usize::try_from(next() % 7).unwrap();
            (0..length)
                .map(|_| {
                    let pick = next();
                    if pick.is_multiple_of(3) {
                        char::from(u8::try_from(0x20 + (pick >> 8) % 95).unwrap())
                    } else {
                        char::from(common[usize::try_from((pick >> 8) % common.len() as u64).unwrap()])
                    }
                })
                .collect()
        };
        let printable: Vec<String> = (0x20u8..0x7F).map(|byte| char::from(byte).to_string()).collect();
        for lhs in &printable {
            for rhs in &printable {
                assert_eq!(
                    localized_standard_compare(lhs, rhs),
                    icu_compare(lhs, rhs),
                    "{lhs:?} vs {rhs:?}"
                );
            }
        }
        let mut checked = 0;
        for _ in 0..60_000 {
            let lhs = name(&mut next);
            let rhs = name(&mut next);
            assert!(has_fast_order(&lhs) && has_fast_order(&rhs));
            if lhs != rhs {
                assert_eq!(
                    localized_standard_compare(&lhs, &rhs),
                    icu_compare(&lhs, &rhs),
                    "{lhs:?} vs {rhs:?}"
                );
                checked += 1;
            }
        }
        assert!(checked > 50_000);
        assert!(!has_fast_order("é"));
        assert!(!has_fast_order("tab\tname"));
        assert!(!has_fast_order(&"9".repeat(MAX_FAST_DIGITS + 1)));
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
