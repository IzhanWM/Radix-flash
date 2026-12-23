//! `cargo xtask bench`: alternating Swift/Rust full-scan benchmark.
//!
//! Same method as `tools/benchmark-rejected-probe.py`: one unrecorded warm-up
//! round, then at least five recorded rounds whose order alternates, medians
//! reported per side. Each side must produce identical fingerprints in every
//! round; cross-side parity is reported (and required with
//! `--require-parity`, which becomes the default once the M2 engine lands).

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Args;
use serde_json::{Map, Value};

const RESULT_PREFIX: &str = "RADIX_BENCH_FULL_SCAN_SCALING_RESULT ";
const FINGERPRINT_KEYS: [&str; 3] = ["treeFingerprint", "semanticFingerprint", "warningFingerprint"];
const RECORDED_KEYS: [&str; 15] = [
    "engine",
    "wallSeconds",
    "userCPUSeconds",
    "systemCPUSeconds",
    "peakRSSBytes",
    "peakRSSIncreaseBytes",
    "retainedNodes",
    "aggregateFiles",
    "aggregateDirectories",
    "logicalBytes",
    "allocatedBytes",
    "warningEvents",
    "treeFingerprint",
    "semanticFingerprint",
    "warningFingerprint",
];

#[derive(Debug, Args)]
pub struct BenchArgs {
    /// Folder to scan.
    #[arg(long)]
    path: PathBuf,
    /// Recorded rounds (after one warm-up round). At least 5.
    #[arg(long, default_value_t = 5)]
    rounds: usize,
    /// Scenario name shared by both apps.
    #[arg(long, default_value = "collapsed-auto-none")]
    scenario: String,
    /// Checkout of the Swift app to compare against (the pinned reference).
    /// Without it, only the Rust side runs.
    #[arg(long)]
    swift_checkout: Option<PathBuf>,
    /// SwiftPM scratch path for the Swift build.
    #[arg(long)]
    swift_scratch: Option<PathBuf>,
    /// Reuse an existing Swift release build.
    #[arg(long)]
    skip_swift_build: bool,
    /// Cargo profile for the Rust CLI.
    #[arg(long, default_value = "release")]
    profile: String,
    /// Fail unless Swift and Rust fingerprints match.
    #[arg(long)]
    require_parity: bool,
    /// Per-run timeout in seconds.
    #[arg(long, default_value_t = 600)]
    timeout_secs: u64,
    /// Output folder for logs and `records.json`. Defaults to `target/bench/<time>`.
    #[arg(long)]
    output: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Swift,
    Rust,
}

impl Side {
    const fn name(self) -> &'static str {
        match self {
            Self::Swift => "swift",
            Self::Rust => "rust",
        }
    }
}

pub fn run(args: &BenchArgs) -> Result<(), String> {
    if args.rounds < 5 {
        return Err("use at least five recorded rounds".into());
    }
    let target = args
        .path
        .canonicalize()
        .map_err(|error| format!("{}: {error}", args.path.display()))?;
    let output = args.output.clone().unwrap_or_else(default_output_dir);
    fs::create_dir_all(&output).map_err(|error| format!("{}: {error}", output.display()))?;

    let rust_bin = build_rust_cli(&args.profile)?;
    let swift = match &args.swift_checkout {
        Some(checkout) => {
            let checkout = checkout
                .canonicalize()
                .map_err(|error| format!("{}: {error}", checkout.display()))?;
            let scratch = args
                .swift_scratch
                .clone()
                .unwrap_or_else(|| checkout.join(".build/radix-bench"));
            if !args.skip_swift_build {
                build_swift(&checkout, &scratch)?;
            }
            Some((checkout, scratch))
        }
        None => None,
    };
    let sides: Vec<Side> = if swift.is_some() {
        vec![Side::Swift, Side::Rust]
    } else {
        vec![Side::Rust]
    };

    let mut records: Vec<Value> = Vec::new();
    let mut reference: Vec<(Side, Vec<String>)> = Vec::new();
    let mut sequence = 0_u64;
    for round in 0..=args.rounds {
        let mut order = sides.clone();
        if round % 2 == 1 {
            order.reverse();
        }
        for side in order {
            sequence += 1;
            let log = output.join(format!("round-{round}-{}.log", side.name()));
            let mut command = match (side, &swift) {
                (Side::Swift, Some((checkout, scratch))) => {
                    swift_command(checkout, scratch, &target, args, round)
                }
                _ => rust_command(&rust_bin, &target, args, round, sequence),
            };
            run_logged(&mut command, &log, Duration::from_secs(args.timeout_secs))?;
            let record = parse_result(&log)?;

            let fingerprints = fingerprints(&record, &log)?;
            match reference.iter().find(|(known, _)| *known == side) {
                Some((_, known)) if *known != fingerprints => {
                    return Err(format!(
                        "{} fingerprints changed between rounds; see {}",
                        side.name(),
                        log.display()
                    ));
                }
                Some(_) => {}
                None => reference.push((side, fingerprints)),
            }

            if round > 0 {
                let mut kept = Map::new();
                for key in RECORDED_KEYS {
                    if let Some(value) = record.get(key) {
                        kept.insert(key.to_owned(), value.clone());
                    }
                }
                if side == Side::Swift && !kept.contains_key("engine") {
                    kept.insert("engine".into(), Value::from("swift"));
                }
                kept.insert("round".into(), Value::from(round));
                kept.insert("side".into(), Value::from(side.name()));
                println!("{}", Value::Object(kept.clone()));
                records.push(Value::Object(kept));
                let json = serde_json::to_string_pretty(&records).map_err(|error| error.to_string())?;
                fs::write(output.join("records.json"), json + "\n").map_err(|error| error.to_string())?;
            }
        }
    }

    println!("{}", summary(&records, &sides));
    let parity = parity(&reference);
    match parity {
        Some(true) => {
            println!("PARITY: MATCH. Swift and Rust produced identical trees, totals and warnings.")
        }
        Some(false) => {
            let message = "PARITY: MISMATCH. Swift and Rust fingerprints differ \
                           (expected until the M2 scan engine replaces the reference walker).";
            if args.require_parity {
                return Err(message.into());
            }
            println!("{message}");
        }
        None => println!("PARITY: not checked (Rust only; pass --swift-checkout to compare)."),
    }
    println!("records: {}", output.join("records.json").display());
    Ok(())
}

fn default_output_dir() -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    crate::workspace_root()
        .join("target/bench")
        .join(stamp.to_string())
}

fn build_rust_cli(profile: &str) -> Result<PathBuf, String> {
    let status = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .current_dir(crate::workspace_root())
        .args(["build", "--package", "radix-cli", "--profile", profile])
        .status()
        .map_err(|error| format!("cargo build: {error}"))?;
    if !status.success() {
        return Err("building radix-cli failed".into());
    }
    let directory = if profile == "dev" { "debug" } else { profile };
    Ok(crate::workspace_root()
        .join("target")
        .join(directory)
        .join("radix-cli"))
}

fn build_swift(checkout: &Path, scratch: &Path) -> Result<(), String> {
    let status = Command::new("swift")
        .current_dir(checkout)
        .args(["build", "-c", "release", "--build-tests", "--scratch-path"])
        .arg(scratch)
        .status()
        .map_err(|error| format!("swift build: {error} (the Swift side needs macOS with Xcode)"))?;
    if status.success() {
        Ok(())
    } else {
        Err("building the Swift benchmark failed".into())
    }
}

fn swift_command(checkout: &Path, scratch: &Path, target: &Path, args: &BenchArgs, round: usize) -> Command {
    let mut command = Command::new("swift");
    command
        .current_dir(checkout)
        .args(["test", "-c", "release", "--skip-build", "--scratch-path"])
        .arg(scratch)
        .args([
            "--filter",
            "FullDiskScanScalingBenchmarkTests/testFullDiskScanScalingBenchmark",
        ])
        .env("RADIX_BENCH_FULL_SCAN_SCALING", "1")
        .env("RADIX_BENCH_FULL_SCAN_PATH", target)
        .env("RADIX_BENCH_FULL_SCAN_SCENARIO", &args.scenario)
        .env("RADIX_BENCH_FULL_SCAN_CANCELLATION", "0")
        .env("RADIX_BENCH_FULL_SCAN_ROUND", round.to_string());
    command
}

fn rust_command(binary: &Path, target: &Path, args: &BenchArgs, round: usize, sequence: u64) -> Command {
    let mut command = Command::new(binary);
    command
        .arg("scan")
        .arg(target)
        .args(["--bench-json", "--scenario", &args.scenario])
        .args(["--round", &round.to_string(), "--sequence", &sequence.to_string()]);
    command
}

pub fn run_logged(command: &mut Command, log: &Path, timeout: Duration) -> Result<(), String> {
    let file = fs::File::create(log).map_err(|error| format!("{}: {error}", log.display()))?;
    let stderr = file.try_clone().map_err(|error| error.to_string())?;
    let mut child = command
        .stdout(Stdio::from(file))
        .stderr(Stdio::from(stderr))
        .spawn()
        .map_err(|error| format!("cannot start {:?}: {error}", command.get_program()))?;
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            return if status.success() {
                Ok(())
            } else {
                Err(format!("run failed ({status}); see {}", log.display()))
            };
        }
        if started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "run timed out after {}s; see {}",
                timeout.as_secs(),
                log.display()
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn parse_result(log: &Path) -> Result<Map<String, Value>, String> {
    let text = fs::read_to_string(log).map_err(|error| error.to_string())?;
    parse_result_text(&text).map_err(|message| format!("{message}; see {}", log.display()))
}

fn parse_result_text(text: &str) -> Result<Map<String, Value>, String> {
    let matches: Vec<&str> = text
        .lines()
        .filter_map(|line| line.split_once(RESULT_PREFIX).map(|(_, json)| json))
        .collect();
    let [json] = matches.as_slice() else {
        return Err(format!("expected one result line, found {}", matches.len()));
    };
    match serde_json::from_str::<Value>(json) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err("result is not a JSON object".into()),
        Err(error) => Err(format!("bad result JSON: {error}")),
    }
}

fn fingerprints(record: &Map<String, Value>, log: &Path) -> Result<Vec<String>, String> {
    FINGERPRINT_KEYS
        .iter()
        .map(|key| {
            record
                .get(*key)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("missing {key}; see {}", log.display()))
        })
        .collect()
}

fn parity(reference: &[(Side, Vec<String>)]) -> Option<bool> {
    let swift = reference.iter().find(|(side, _)| *side == Side::Swift)?;
    let rust = reference.iter().find(|(side, _)| *side == Side::Rust)?;
    Some(swift.1 == rust.1)
}

pub fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    if values.len().is_multiple_of(2) {
        f64::midpoint(values[middle - 1], values[middle])
    } else {
        values[middle]
    }
}

#[allow(clippy::cast_precision_loss)]
fn summary(records: &[Value], sides: &[Side]) -> String {
    let mut text = String::new();
    for side in sides {
        let of_side = || records.iter().filter(|record| record["side"] == side.name());
        let mut wall: Vec<f64> = of_side()
            .filter_map(|record| record["wallSeconds"].as_f64())
            .collect();
        let mut rss: Vec<f64> = of_side()
            .filter_map(|record| record["peakRSSBytes"].as_f64())
            .collect();
        if wall.is_empty() {
            continue;
        }
        let (min, max) = (
            wall.iter().copied().fold(f64::INFINITY, f64::min),
            wall.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        );
        let _ = writeln!(
            text,
            "{} n={} median_seconds={:.6} min_seconds={min:.6} max_seconds={max:.6} median_peak_rss_mib={:.1}",
            side.name(),
            wall.len(),
            median(&mut wall),
            median(&mut rss) / (1024.0 * 1024.0),
        );
    }
    text.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exactly_one_result_line_among_test_output() {
        let text = format!("Building...\n{RESULT_PREFIX}{{\"treeFingerprint\":\"ab\"}}\nTest passed\n");
        assert_eq!(parse_result_text(&text).unwrap()["treeFingerprint"], "ab");
        assert!(parse_result_text("no result here").is_err());
        let twice = format!("{RESULT_PREFIX}{{}}\n{RESULT_PREFIX}{{}}\n");
        assert!(parse_result_text(&twice).is_err());
    }

    #[test]
    fn median_handles_odd_and_even_counts() {
        assert!((median(&mut [3.0, 1.0, 2.0]) - 2.0).abs() < f64::EPSILON);
        assert!((median(&mut [4.0, 1.0, 2.0, 3.0]) - 2.5).abs() < f64::EPSILON);
    }

    #[test]
    fn parity_needs_both_sides() {
        let print = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        assert_eq!(parity(&[(Side::Rust, print.clone())]), None);
        assert_eq!(
            parity(&[(Side::Swift, print.clone()), (Side::Rust, print.clone())]),
            Some(true)
        );
        assert_eq!(parity(&[(Side::Swift, print), (Side::Rust, vec![])]), Some(false));
    }
}
