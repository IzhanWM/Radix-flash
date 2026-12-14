//! Port of `RadixFormattersTests.swift`: on a Mac, the Foundation-backed
//! formatting gives exactly the text of Swift's `RadixFormatters` set-up
//! (checked against a Swift script using the same formatters). Skipped
//! without a Swift toolchain.
#![cfg(target_os = "macos")]

use radix_core::Timestamp;
use radix_core::format::{EnglishFormatting, Formatting};
use radix_core::record::UNIX_TO_REFERENCE_DATE_SECONDS;
use radix_platform::FoundationFormatting;

const BYTES: [i64; 14] = [
    0,
    1,
    512,
    999,
    1_024,
    999_499,
    999_999,
    1_500_000,
    12_345_678,
    1_000_000_000,
    1_234_567_890,
    1_000_000_000_000,
    987_654_321_098_765,
    -2_048,
];
const RATIOS: [f64; 7] = [0.0, 0.25, 1.0 / 3.0, 1.0, 1.5, 0.000_49, 0.999_95];
const UNIX_SECONDS: [f64; 3] = [0.0, 1_893_501_840.0, 1_700_000_000.5];

const SCRIPT: &str = r#"
import Foundation
let args = CommandLine.arguments.dropFirst()
let split1 = args.firstIndex(of: "--")!
let rest = args[args.index(after: split1)...]
let split2 = rest.firstIndex(of: "--")!
let bytes = args[..<split1].map { Int64($0)! }
let ratios = rest[..<split2].map { Double(bitPattern: UInt64($0)!) }
let dates = rest[rest.index(after: split2)...].map { Double(bitPattern: UInt64($0)!) }

let byteFormatter = ByteCountFormatter()
byteFormatter.allowedUnits = [.useBytes, .useKB, .useMB, .useGB, .useTB]
byteFormatter.countStyle = .file
byteFormatter.includesActualByteCount = false
byteFormatter.isAdaptive = true
for value in bytes { print(byteFormatter.string(fromByteCount: value)) }

let percent = NumberFormatter()
percent.locale = .current
percent.numberStyle = .percent
percent.minimumFractionDigits = 1
percent.maximumFractionDigits = 1
for ratio in ratios {
    // Swift's RadixFormatters uses the FormatStyle; its test checks it equals this.
    let style = ratio.formatted(.percent.precision(.fractionLength(1)))
    print(percent.string(from: NSNumber(value: ratio))! + "\t" + style)
}

let dateFormatter = DateFormatter()
dateFormatter.locale = .current
dateFormatter.timeZone = .current
dateFormatter.dateStyle = .medium
dateFormatter.timeStyle = .short
for seconds in dates { print(dateFormatter.string(from: Date(timeIntervalSince1970: seconds))) }
"#;

fn run_swift() -> Option<Vec<String>> {
    let dir = std::env::temp_dir().join(format!("radix-format-parity-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let script = dir.join("formatters.swift");
    std::fs::write(&script, SCRIPT).ok()?;
    let mut command = std::process::Command::new("/usr/bin/xcrun");
    command.arg("swift").arg(&script);
    command.args(BYTES.iter().map(ToString::to_string));
    command.arg("--");
    command.args(RATIOS.iter().map(|ratio| ratio.to_bits().to_string()));
    command.arg("--");
    command.args(UNIX_SECONDS.iter().map(|seconds| seconds.to_bits().to_string()));
    let output = command.output();
    let _ = std::fs::remove_dir_all(&dir);
    match output {
        Ok(output) if output.status.success() => Some(
            String::from_utf8(output.stdout)
                .ok()?
                .lines()
                .map(str::to_owned)
                .collect(),
        ),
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

fn timestamp(unix_seconds: f64) -> Timestamp {
    Timestamp::from_reference_seconds(unix_seconds - UNIX_TO_REFERENCE_DATE_SECONDS)
}

#[test]
fn foundation_formatting_matches_swift_radix_formatters() {
    let Some(lines) = run_swift() else {
        return;
    };
    assert_eq!(
        lines.len(),
        BYTES.len() + RATIOS.len() + UNIX_SECONDS.len(),
        "{lines:?}"
    );
    let (byte_lines, rest) = lines.split_at(BYTES.len());
    let (ratio_lines, date_lines) = rest.split_at(RATIOS.len());
    let foundation = FoundationFormatting;
    let english = EnglishFormatting;
    let mut mismatches = Vec::new();
    let mut fallback_differences = Vec::new();

    for (bytes, swift) in BYTES.iter().zip(byte_lines) {
        let ours = foundation.size(*bytes);
        if &ours != swift {
            mismatches.push(format!("size {bytes}: ours {ours:?}, Swift {swift:?}"));
        }
        if &english.size(*bytes) != swift {
            fallback_differences.push(format!("size {bytes}: {:?} vs {swift:?}", english.size(*bytes)));
        }
    }
    for (ratio, line) in RATIOS.iter().zip(ratio_lines) {
        let (formatter, style) = line.split_once('\t').expect("two columns");
        let ours = foundation.percentage(*ratio);
        if ours != formatter || ours != style {
            mismatches.push(format!(
                "percent {ratio}: ours {ours:?}, NumberFormatter {formatter:?}, FormatStyle {style:?}"
            ));
        }
        if english.percentage(*ratio) != formatter {
            fallback_differences.push(format!(
                "percent {ratio}: {:?} vs {formatter:?}",
                english.percentage(*ratio)
            ));
        }
    }
    for (seconds, swift) in UNIX_SECONDS.iter().zip(date_lines) {
        let ours = foundation.date(timestamp(*seconds));
        if &ours != swift {
            mismatches.push(format!("date {seconds}: ours {ours:?}, Swift {swift:?}"));
        }
        if &english.date(timestamp(*seconds)) != swift {
            fallback_differences.push(format!(
                "date {seconds}: {:?} vs {swift:?}",
                english.date(timestamp(*seconds))
            ));
        }
    }
    // The English fallback is only an approximation (UTC dates, en_US);
    // report how close it is on this machine without failing.
    eprintln!("English fallback differences from Foundation here: {fallback_differences:#?}");
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
