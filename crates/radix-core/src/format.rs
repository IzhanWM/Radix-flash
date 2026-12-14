//! Port of `RadixFormatters`: the app's size, percentage and date text.
//!
//! Swift formats through Foundation (`ByteCountFormatter` with file units,
//! a medium-date/short-time `DateFormatter`, and a one-decimal percent
//! style), so the text follows the user's locale. Here the formatting goes
//! through an installable [`Formatting`] provider: `radix-platform`
//! installs a Foundation-backed one on macOS, so the text is Foundation's
//! own. Without one (Linux tests and development), [`EnglishFormatting`]
//! approximates `en_US` and formats dates in UTC.

use std::sync::OnceLock;

use crate::Timestamp;
use crate::record::UNIX_TO_REFERENCE_DATE_SECONDS;

/// Locale-aware text for sizes, ratios and dates.
pub trait Formatting: Send + Sync {
    /// `ByteCountFormatter` with byte–TB units, file count style, adaptive.
    fn size(&self, bytes: i64) -> String;
    /// A ratio as a percentage with one fraction digit (`0.25` → `25.0%`).
    fn percentage(&self, ratio: f64) -> String;
    /// A date with the medium date style and the short time style.
    fn date(&self, date: Timestamp) -> String;
    /// The placeholder for a missing date.
    fn unknown_date(&self) -> String {
        "Unknown".to_owned()
    }
}

static PROVIDER: OnceLock<Box<dyn Formatting>> = OnceLock::new();

/// Installs the process's formatting provider; `false` when one was
/// already installed or used (the first wins, as formatting must not
/// change mid-session).
pub fn install(provider: Box<dyn Formatting>) -> bool {
    PROVIDER.set(provider).is_ok()
}

fn provider() -> &'static dyn Formatting {
    PROVIDER.get_or_init(|| Box::new(EnglishFormatting)).as_ref()
}

/// Swift `RadixFormatters.size(_:)`.
#[must_use]
pub fn size(bytes: i64) -> String {
    provider().size(bytes)
}

/// Swift `RadixFormatters.date(_:)`.
#[must_use]
pub fn date(date: Option<Timestamp>) -> String {
    date.map_or_else(|| provider().unknown_date(), |date| provider().date(date))
}

/// Swift `RadixFormatters.percentage(part:total:)`: `None` for a
/// non-positive total; not clamped above 100%.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn percentage(part: i64, total: i64) -> Option<String> {
    (total > 0).then(|| provider().percentage(part as f64 / total as f64))
}

/// An `en_US` approximation of Foundation's formatting, used when no
/// provider is installed. Dates are shown in UTC.
#[derive(Clone, Copy, Debug, Default)]
pub struct EnglishFormatting;

impl Formatting for EnglishFormatting {
    #[allow(clippy::cast_precision_loss)]
    fn size(&self, bytes: i64) -> String {
        let magnitude = bytes.unsigned_abs();
        let sign = if bytes < 0 { "-" } else { "" };
        match magnitude {
            0 => "Zero KB".to_owned(),
            1 => format!("{sign}1 byte"),
            2..=999 => format!("{sign}{magnitude} bytes"),
            _ => {
                // File style counts in powers of 1000. KB shows whole numbers,
                // MB one decimal, GB and TB two, without trailing zeros.
                let units = [("KB", 0usize), ("MB", 1), ("GB", 2), ("TB", 2)];
                let mut value = magnitude as f64 / 1000.0;
                let mut index = 0;
                while index + 1 < units.len() && round_to(value, units[index].1) >= 1000.0 {
                    value /= 1000.0;
                    index += 1;
                }
                let (unit, decimals) = units[index];
                let text = format!("{value:.decimals$}");
                let text = if text.contains('.') {
                    text.trim_end_matches('0').trim_end_matches('.').to_owned()
                } else {
                    text
                };
                format!("{sign}{text} {unit}")
            }
        }
    }

    fn percentage(&self, ratio: f64) -> String {
        format!("{:.1}%", ratio * 100.0)
    }

    fn date(&self, date: Timestamp) -> String {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        #[allow(clippy::cast_possible_truncation)]
        let unix = (date.since_reference_date + UNIX_TO_REFERENCE_DATE_SECONDS).floor() as i64;
        let days = unix.div_euclid(86_400);
        let seconds = unix.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        let (hour, minute) = (seconds / 3600, seconds % 3600 / 60);
        let (hour12, meridiem) = match hour {
            0 => (12, "AM"),
            1..=11 => (hour, "AM"),
            12 => (12, "PM"),
            _ => (hour - 12, "PM"),
        };
        let month_name = MONTHS[usize::try_from(month - 1).unwrap_or(0)];
        format!("{month_name} {day}, {year} at {hour12}:{minute:02}\u{202F}{meridiem}")
    }
}

fn round_to(value: f64, decimals: usize) -> f64 {
    let scale = 10f64.powi(i32::try_from(decimals).unwrap_or(0));
    (value * scale).round() / scale
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_sizes_follow_file_style_units() {
        let english = EnglishFormatting;
        for (bytes, expected) in [
            (0, "Zero KB"),
            (1, "1 byte"),
            (512, "512 bytes"),
            (1_024, "1 KB"),
            (999_499, "999 KB"),
            (1_500_000, "1.5 MB"),
            (12_000_000, "12 MB"),
            (1_000_000_000, "1 GB"),
            (1_234_567_890, "1.23 GB"),
            (1_000_000_000_000, "1 TB"),
            (-2_048, "-2 KB"),
        ] {
            assert_eq!(english.size(bytes), expected, "{bytes}");
        }
    }

    #[test]
    fn percentages_have_one_fraction_digit_and_need_a_positive_total() {
        assert_eq!(percentage(1, 0), None);
        assert_eq!(percentage(1, -10), None);
        let english = EnglishFormatting;
        assert_eq!(english.percentage(0.25), "25.0%");
        assert_eq!(english.percentage(1.0 / 3.0), "33.3%");
        assert_eq!(english.percentage(1.5), "150.0%");
    }

    #[test]
    fn english_dates_use_medium_date_and_short_time() {
        let english = EnglishFormatting;
        let epoch = Timestamp::from_reference_seconds(-UNIX_TO_REFERENCE_DATE_SECONDS);
        assert_eq!(english.date(epoch), "Jan 1, 1970 at 12:00\u{202F}AM");
        let later = Timestamp::from_reference_seconds(1_893_501_840.0 - UNIX_TO_REFERENCE_DATE_SECONDS);
        assert_eq!(english.date(later), "Jan 1, 2030 at 12:44\u{202F}PM");
        assert_eq!(date(None), "Unknown");
    }
}
