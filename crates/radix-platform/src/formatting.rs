//! Foundation-backed [`radix_core::format::Formatting`]: the same
//! `ByteCountFormatter`, `DateFormatter` and percent `NumberFormatter`
//! settings as Swift's `RadixFormatters`, so sizes, dates and percentages
//! read exactly as in the Swift app, in the user's locale.

use objc2::rc::{Retained, autoreleasepool};
use objc2_foundation::{
    NSByteCountFormatter, NSByteCountFormatterCountStyle, NSByteCountFormatterUnits, NSDate, NSDateFormatter,
    NSDateFormatterStyle, NSNumber, NSNumberFormatter, NSNumberFormatterStyle,
};
use radix_core::Timestamp;
use radix_core::format::Formatting;

/// One set of formatters per thread: Foundation formatters are not safe to
/// share between threads, and creating them per call is slow.
struct Formatters {
    bytes: Retained<NSByteCountFormatter>,
    date: Retained<NSDateFormatter>,
    percent: Retained<NSNumberFormatter>,
}

impl Formatters {
    fn new() -> Self {
        let bytes = NSByteCountFormatter::new();
        bytes.setAllowedUnits(
            NSByteCountFormatterUnits::UseBytes
                | NSByteCountFormatterUnits::UseKB
                | NSByteCountFormatterUnits::UseMB
                | NSByteCountFormatterUnits::UseGB
                | NSByteCountFormatterUnits::UseTB,
        );
        bytes.setCountStyle(NSByteCountFormatterCountStyle::File);
        bytes.setIncludesActualByteCount(false);
        bytes.setAdaptive(true);

        let date = NSDateFormatter::new();
        date.setDateStyle(NSDateFormatterStyle::MediumStyle);
        date.setTimeStyle(NSDateFormatterStyle::ShortStyle);

        let percent = NSNumberFormatter::new();
        percent.setNumberStyle(NSNumberFormatterStyle::PercentStyle);
        percent.setMinimumFractionDigits(1);
        percent.setMaximumFractionDigits(1);
        Self { bytes, date, percent }
    }
}

thread_local! {
    static FORMATTERS: Formatters = Formatters::new();
}

/// Swift `RadixFormatters` through Foundation.
#[derive(Clone, Copy, Debug, Default)]
pub struct FoundationFormatting;

impl Formatting for FoundationFormatting {
    fn size(&self, bytes: i64) -> String {
        autoreleasepool(|_| {
            FORMATTERS.with(|formatters| formatters.bytes.stringFromByteCount(bytes).to_string())
        })
    }

    fn percentage(&self, ratio: f64) -> String {
        autoreleasepool(|_| {
            FORMATTERS.with(|formatters| {
                formatters
                    .percent
                    .stringFromNumber(&NSNumber::numberWithDouble(ratio))
                    .map_or_else(|| format!("{:.1}%", ratio * 100.0), |text| text.to_string())
            })
        })
    }

    fn date(&self, date: Timestamp) -> String {
        autoreleasepool(|_| {
            let date = NSDate::dateWithTimeIntervalSinceReferenceDate(date.since_reference_date);
            FORMATTERS.with(|formatters| formatters.date.stringFromDate(&date).to_string())
        })
    }
}
