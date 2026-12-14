//! JSON output that matches Foundation byte for byte.
//!
//! The archive hashes the bytes it writes, and the scan-options fingerprint
//! hashes Apple's pretty-printed form, so the writer reproduces Swift's
//! `JSONEncoder` exactly:
//!
//! - keys in encoding order, or sorted the way `.sortedKeys` sorts them;
//! - `.withoutEscapingSlashes` (every archive encoder sets it), so `/` is
//!   written as is; `"` and `\` are escaped, `\b \f \n \r \t` use their short
//!   forms and other control characters `\u00xx` with lowercase hex;
//! - `.prettyPrinted`: two-space indentation, `" : "` between key and value,
//!   and Foundation's layout for empty collections (`[\n\n  ]`);
//! - `Double` values as Swift's `description` without a trailing `.0`;
//! - dates as ISO 8601 without fractional seconds;
//! - UUIDs as uppercase strings.

use std::cmp::Ordering;
use std::fmt::Write as _;

use radix_core::Timestamp;
use radix_core::record::UNIX_TO_REFERENCE_DATE_SECONDS;

/// A JSON value with ordered object keys.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Json {
    Bool(bool),
    Int(i64),
    UInt(u64),
    String(String),
    Array(Vec<Self>),
    Object(Vec<(&'static str, Self)>),
}

/// An object under construction; `Option` members are skipped when `None`,
/// as the synthesized `encodeIfPresent` does.
#[derive(Debug, Default)]
pub(crate) struct ObjectBuilder(Vec<(&'static str, Json)>);

impl ObjectBuilder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn field(mut self, key: &'static str, value: impl Into<Json>) -> Self {
        self.0.push((key, value.into()));
        self
    }

    pub(crate) fn optional(mut self, key: &'static str, value: Option<impl Into<Json>>) -> Self {
        if let Some(value) = value {
            self.0.push((key, value.into()));
        }
        self
    }

    pub(crate) fn build(self) -> Json {
        Json::Object(self.0)
    }
}

impl From<bool> for Json {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i64> for Json {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<u64> for Json {
    fn from(value: u64) -> Self {
        Self::UInt(value)
    }
}

impl From<&str> for Json {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<String> for Json {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<&String> for Json {
    fn from(value: &String) -> Self {
        Self::String(value.clone())
    }
}

impl From<Vec<Self>> for Json {
    fn from(value: Vec<Self>) -> Self {
        Self::Array(value)
    }
}

/// Output layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    /// `[.withoutEscapingSlashes]`.
    Compact,
    /// `[.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]`.
    PrettySorted,
}

impl Json {
    pub(crate) fn to_bytes(&self, layout: Layout) -> Vec<u8> {
        let mut out = Vec::new();
        match layout {
            Layout::Compact => self.write_compact(&mut out),
            Layout::PrettySorted => self.write_pretty(&mut out, 0),
        }
        out
    }

    fn write_compact(&self, out: &mut Vec<u8>) {
        match self {
            Self::Array(items) => {
                out.push(b'[');
                for (offset, item) in items.iter().enumerate() {
                    if offset > 0 {
                        out.push(b',');
                    }
                    item.write_compact(out);
                }
                out.push(b']');
            }
            Self::Object(members) => {
                out.push(b'{');
                for (offset, (key, value)) in members.iter().enumerate() {
                    if offset > 0 {
                        out.push(b',');
                    }
                    write_string(out, key);
                    out.push(b':');
                    value.write_compact(out);
                }
                out.push(b'}');
            }
            scalar => scalar.write_scalar(out),
        }
    }

    fn write_pretty(&self, out: &mut Vec<u8>, depth: usize) {
        match self {
            Self::Array(items) => {
                out.extend_from_slice(b"[\n");
                for (offset, item) in items.iter().enumerate() {
                    if offset > 0 {
                        out.extend_from_slice(b",\n");
                    }
                    write_indent(out, depth + 1);
                    item.write_pretty(out, depth + 1);
                }
                out.push(b'\n');
                write_indent(out, depth);
                out.push(b']');
            }
            Self::Object(members) => {
                let mut sorted: Vec<&(&'static str, Self)> = members.iter().collect();
                sorted.sort_by(|lhs, rhs| sorted_key_order(lhs.0, rhs.0));
                out.extend_from_slice(b"{\n");
                for (offset, (key, value)) in sorted.into_iter().enumerate() {
                    if offset > 0 {
                        out.extend_from_slice(b",\n");
                    }
                    write_indent(out, depth + 1);
                    write_string(out, key);
                    out.extend_from_slice(b" : ");
                    value.write_pretty(out, depth + 1);
                }
                out.push(b'\n');
                write_indent(out, depth);
                out.push(b'}');
            }
            scalar => scalar.write_scalar(out),
        }
    }

    fn write_scalar(&self, out: &mut Vec<u8>) {
        match self {
            Self::Bool(true) => out.extend_from_slice(b"true"),
            Self::Bool(false) => out.extend_from_slice(b"false"),
            Self::Int(value) => write_display(out, value),
            Self::UInt(value) => write_display(out, value),
            Self::String(text) => write_string(out, text),
            Self::Array(_) | Self::Object(_) => unreachable!("collections are not scalars"),
        }
    }
}

fn write_display(out: &mut Vec<u8>, value: impl std::fmt::Display) {
    let mut text = String::new();
    let _ = write!(text, "{value}");
    out.extend_from_slice(text.as_bytes());
}

fn write_indent(out: &mut Vec<u8>, depth: usize) {
    for _ in 0..depth {
        out.extend_from_slice(b"  ");
    }
}

/// Foundation's `.sortedKeys` order: `String.compare` with `.numeric`,
/// `.caseInsensitive` and `.forcedOrdering`. The archive only sorts its own
/// ASCII keys; for those this is a case-insensitive comparison with digit
/// runs compared by value, ties broken by the raw bytes.
fn sorted_key_order(lhs: &str, rhs: &str) -> Ordering {
    let (lhs_bytes, rhs_bytes) = (lhs.as_bytes(), rhs.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < lhs_bytes.len() && j < rhs_bytes.len() {
        let (a, b) = (lhs_bytes[i], rhs_bytes[j]);
        if a.is_ascii_digit() && b.is_ascii_digit() {
            let start_a = i;
            while i < lhs_bytes.len() && lhs_bytes[i].is_ascii_digit() {
                i += 1;
            }
            let start_b = j;
            while j < rhs_bytes.len() && rhs_bytes[j].is_ascii_digit() {
                j += 1;
            }
            let digits_a = trim_leading_zeros(&lhs_bytes[start_a..i]);
            let digits_b = trim_leading_zeros(&rhs_bytes[start_b..j]);
            let order = digits_a
                .len()
                .cmp(&digits_b.len())
                .then_with(|| digits_a.cmp(digits_b));
            if order != Ordering::Equal {
                return order;
            }
            continue;
        }
        let order = a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase());
        if order != Ordering::Equal {
            return order;
        }
        i += 1;
        j += 1;
    }
    (lhs_bytes.len() - i)
        .cmp(&(rhs_bytes.len() - j))
        .then_with(|| lhs_bytes.cmp(rhs_bytes))
}

fn trim_leading_zeros(digits: &[u8]) -> &[u8] {
    let zeros = digits.iter().take_while(|&&digit| digit == b'0').count();
    &digits[zeros.min(digits.len().saturating_sub(1))..]
}

/// Writes a JSON string literal with Foundation's escaping (slashes unescaped).
pub(crate) fn write_string(out: &mut Vec<u8>, text: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push(b'"');
    let bytes = text.as_bytes();
    let mut run_start = 0;
    for (offset, &byte) in bytes.iter().enumerate() {
        let escape: &[u8] = match byte {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            b'\t' => b"\\t",
            0x08 => b"\\b",
            0x0C => b"\\f",
            0x00..=0x1F => b"",
            _ => continue,
        };
        out.extend_from_slice(&bytes[run_start..offset]);
        if escape.is_empty() {
            out.extend_from_slice(b"\\u00");
            out.push(HEX[usize::from(byte >> 4)]);
            out.push(HEX[usize::from(byte & 0x0F)]);
        } else {
            out.extend_from_slice(escape);
        }
        run_start = offset + 1;
    }
    out.extend_from_slice(&bytes[run_start..]);
    out.push(b'"');
}

/// `JSONEncoder`'s text for a finite `Double`: Swift's `description` with a
/// trailing `.0` removed. `None` for NaN and infinities, which
/// `JSONEncoder` refuses to encode.
///
/// Swift prints the shortest round-trip digits, in exponential form
/// (`1e-05`, `1.5e+20`) when the decimal exponent is below -4 or the
/// magnitude exceeds 2^53.
pub(crate) fn swift_double_text(value: f64) -> Option<String> {
    if !value.is_finite() {
        return None;
    }
    if value == 0.0 {
        return Some(if value.is_sign_negative() { "-0" } else { "0" }.to_owned());
    }
    // Rust's `{:e}` prints the shortest round-trip digits: `d.ddddde[-]x`.
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e')?;
    let exponent: i32 = exponent.parse().ok()?;
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let digit_count = i32::try_from(digits.len()).ok()?;
    let mut text = String::new();
    if value.is_sign_negative() {
        text.push('-');
    }
    if exponent < -4 || value.abs() > 9_007_199_254_740_992.0 {
        text.push_str(&digits[..1]);
        if digits.len() > 1 {
            text.push('.');
            text.push_str(&digits[1..]);
        }
        let sign = if exponent < 0 { '-' } else { '+' };
        let _ = write!(text, "e{sign}{:02}", exponent.unsigned_abs());
        return Some(text);
    }
    // Decimal form; `point` is the number of digits before the decimal point.
    let point = exponent + 1;
    if point <= 0 {
        text.push_str("0.");
        for _ in 0..-point {
            text.push('0');
        }
        text.push_str(&digits);
    } else if point >= digit_count {
        text.push_str(&digits);
        for _ in 0..point - digit_count {
            text.push('0');
        }
        // Swift would append ".0", which JSONEncoder removes again.
    } else {
        let split = usize::try_from(point).ok()?;
        text.push_str(&digits[..split]);
        text.push('.');
        text.push_str(&digits[split..]);
    }
    Some(text)
}

/// Seconds since 1970 for a timestamp, computed as Foundation does.
pub(crate) fn unix_seconds(timestamp: Timestamp) -> f64 {
    timestamp.since_reference_date + UNIX_TO_REFERENCE_DATE_SECONDS
}

/// A timestamp from seconds since 1970 (`Date(timeIntervalSince1970:)`).
pub(crate) fn timestamp_from_unix(seconds: f64) -> Timestamp {
    Timestamp::from_reference_seconds(seconds - UNIX_TO_REFERENCE_DATE_SECONDS)
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
pub(crate) const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The proleptic Gregorian date for days since 1970-01-01.
pub(crate) const fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

/// Whole seconds and calendar fields of `unix_seconds + offset`, flooring
/// fractional seconds as `DateFormatter` does.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn calendar_fields(unix_seconds: f64, utc_offset_seconds: i64) -> [i64; 6] {
    // Saturating float-to-int conversion; the value is floored first.
    let whole = (unix_seconds.floor() as i64).saturating_add(utc_offset_seconds);
    let (year, month, day) = civil_from_days(whole.div_euclid(86_400));
    let second_of_day = whole.rem_euclid(86_400);
    [
        year,
        month,
        day,
        second_of_day / 3_600,
        second_of_day / 60 % 60,
        second_of_day % 60,
    ]
}

/// `JSONEncoder.DateEncodingStrategy.iso8601`: `yyyy-MM-ddTHH:mm:ssZ` in UTC.
pub(crate) fn iso8601_string(timestamp: Timestamp) -> String {
    let [year, month, day, hour, minute, second] = calendar_fields(unix_seconds(timestamp), 0);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Parses `ISO8601DateFormatter`'s internet date-time format without
/// fractional seconds: `yyyy-MM-ddTHH:mm:ss` then `Z` or `±HH:mm`.
#[allow(clippy::cast_precision_loss)]
pub(crate) fn parse_iso8601(text: &str) -> Option<Timestamp> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<i64> {
        let slice = bytes.get(range)?;
        if !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(slice).ok()?.parse().ok()
    };
    let separators = [(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':')];
    if separators.iter().any(|&(offset, byte)| bytes[offset] != byte) {
        return None;
    }
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=days_in_month).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let offset = match &bytes[19..] {
        b"Z" => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let (hours, minutes) = (number(20..22)?, number(23..25)?);
            if hours > 23 || minutes > 59 {
                return None;
            }
            let magnitude = hours * 3_600 + minutes * 60;
            if *sign == b'-' { -magnitude } else { magnitude }
        }
        _ => return None,
    };
    let seconds = days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second - offset;
    Some(timestamp_from_unix(seconds as f64))
}

/// A UUID as Foundation's uppercase `uuidString`.
pub(crate) fn uuid_string(id: u128) -> String {
    let hex = format!("{id:032X}");
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Parses `UUID(uuidString:)`: 8-4-4-4-12 hexadecimal digits, any case.
pub(crate) fn parse_uuid(text: &str) -> Option<u128> {
    let groups: Vec<&str> = text.split('-').collect();
    let lengths = [8, 4, 4, 4, 12];
    if groups.len() != lengths.len()
        || groups
            .iter()
            .zip(lengths)
            .any(|(group, length)| group.len() != length || !group.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    u128::from_str_radix(&groups.concat(), 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_use_foundation_escapes() {
        let mut out = Vec::new();
        write_string(&mut out, "a/b\"c\\d\n\t\u{1}\u{7f}é");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\"a/b\\\"c\\\\d\\n\\t\\u0001\u{7f}é\""
        );
    }

    #[test]
    fn doubles_match_swift_description() {
        let cases = [
            (100.0, "100"),
            (1.5, "1.5"),
            (1_700_000_000.25, "1700000000.25"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (-2.5, "-2.5"),
            (1e20, "1e+20"),
            (1.25e-7, "1.25e-07"),
            (123_456.0, "123456"),
        ];
        for (value, expected) in cases {
            assert_eq!(swift_double_text(value).unwrap(), expected, "{value}");
        }
        assert_eq!(swift_double_text(f64::NAN), None);
    }

    #[test]
    fn dates_round_trip_iso8601() {
        let stamp = timestamp_from_unix(1_700_000_000.0);
        let text = iso8601_string(stamp);
        assert_eq!(text, "2023-11-14T22:13:20Z");
        assert_eq!(parse_iso8601(&text), Some(stamp));
        assert_eq!(iso8601_string(timestamp_from_unix(10.9)), "1970-01-01T00:00:10Z");
        assert_eq!(parse_iso8601("2023-11-14T23:13:20+01:00"), Some(stamp));
        assert_eq!(parse_iso8601("2023-11-14T22:13:20.5Z"), None);
        assert_eq!(parse_iso8601("2023-02-30T22:13:20Z"), None);
    }

    #[test]
    fn uuids_round_trip() {
        let id = parse_uuid("11111111-2222-3333-4444-55555555555a").unwrap();
        assert_eq!(uuid_string(id), "11111111-2222-3333-4444-55555555555A");
        assert_eq!(parse_uuid("1111-2222"), None);
    }

    #[test]
    fn pretty_sorted_layout_matches_foundation() {
        let value = ObjectBuilder::new()
            .field("b", Json::Array(vec![]))
            .field("A", Json::Array(vec![Json::from("x")]))
            .field("key10", 1_i64)
            .field("key9", true)
            .build();
        let text = String::from_utf8(value.to_bytes(Layout::PrettySorted)).unwrap();
        assert_eq!(
            text,
            "{\n  \"A\" : [\n    \"x\"\n  ],\n  \"b\" : [\n\n  ],\n  \"key9\" : true,\n  \"key10\" : 1\n}"
        );
    }
}

/// On a Mac, runs a Swift script with Foundation's `JSONEncoder` and
/// compares its bytes with this writer's: pretty-printed layout (empty and
/// nested collections, sorted keys, escapes) and `Double` text around the
/// exponent thresholds. Skipped when no Swift toolchain is installed.
#[cfg(all(test, target_os = "macos"))]
mod foundation_parity {
    use super::*;

    /// Doubles as bit patterns, so Swift and Rust encode identical values.
    const DOUBLES: [f64; 24] = [
        0.1 + 0.2,
        9_007_199_254_740_992.0,
        9_007_199_254_740_994.0,
        18_014_398_509_481_984.0,
        1e15,
        1e16,
        1e17,
        1e21,
        1e22,
        123_456_789.123,
        0.0001,
        0.000_099_99,
        0.00001,
        5e-324,
        f64::MAX,
        -0.0,
        1.5,
        100.0,
        4096.0,
        1_700_000_000.25,
        -2.5e-8,
        2.0e-4,
        999_999_999_999_999.9,
        1.0 / 3.0,
    ];

    const SCRIPT: &str = r#"
import Foundation
struct Sample: Encodable {
    let b: [String]
    let A: [String]
    let d: [String: Int]
    let e: [[String]]
    let f: [String: [String]]
    let key10: Int
    let key9: Bool
    let s: String
}
let pretty = JSONEncoder()
pretty.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
let sample = Sample(
    b: [], A: ["x"], d: [:], e: [[]], f: ["k": []], key10: 1, key9: true,
    s: "a/b\"c\\d\n\t\u{1}\u{7f}é"
)
print(String(decoding: try! pretty.encode(sample), as: UTF8.self))
print("===")
let compact = JSONEncoder()
compact.outputFormatting = [.withoutEscapingSlashes]
for bits in CommandLine.arguments.dropFirst() {
    let value = Double(bitPattern: UInt64(bits)!)
    print(String(decoding: try! compact.encode([value]), as: UTF8.self))
}
"#;

    fn run_swift() -> Option<String> {
        let dir = std::env::temp_dir().join(format!("radix-json-parity-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        let script = dir.join("parity.swift");
        std::fs::write(&script, SCRIPT).ok()?;
        let mut command = std::process::Command::new("/usr/bin/xcrun");
        command.arg("swift").arg(&script);
        command.args(DOUBLES.iter().map(|value| value.to_bits().to_string()));
        let output = command.output();
        let _ = std::fs::remove_dir_all(&dir);
        match output {
            Ok(output) if output.status.success() => Some(String::from_utf8(output.stdout).ok()?),
            Ok(output) => {
                eprintln!(
                    "skipped: the Swift script failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                None
            }
            Err(error) => {
                eprintln!("skipped: no Swift toolchain ({error})");
                None
            }
        }
    }

    #[test]
    fn writer_matches_foundation_json_encoder() {
        let Some(output) = run_swift() else {
            return;
        };
        let (pretty, doubles) = output.split_once("\n===\n").expect("separator");

        let sample = ObjectBuilder::new()
            .field("b", Json::Array(vec![]))
            .field("A", Json::Array(vec![Json::from("x")]))
            .field("d", Json::Object(vec![]))
            .field("e", Json::Array(vec![Json::Array(vec![])]))
            .field("f", ObjectBuilder::new().field("k", Json::Array(vec![])).build())
            .field("key10", 1_i64)
            .field("key9", true)
            .field("s", "a/b\"c\\d\n\t\u{1}\u{7f}é")
            .build();
        let ours = String::from_utf8(sample.to_bytes(Layout::PrettySorted)).unwrap();
        assert_eq!(ours, pretty, "pretty-printed layout");

        let mismatches: Vec<String> = DOUBLES
            .iter()
            .zip(doubles.lines())
            .filter_map(|(value, line)| {
                let foundation = line.strip_prefix('[')?.strip_suffix(']')?;
                let ours = swift_double_text(*value)?;
                (ours != foundation).then(|| format!("{value:e}: ours {ours}, Foundation {foundation}"))
            })
            .collect();
        assert_eq!(doubles.lines().count(), DOUBLES.len());
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }
}
