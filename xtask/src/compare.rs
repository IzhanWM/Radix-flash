//! `cargo xtask compare FOLDER`: time both scan engines on one folder.
//!
//! Both run through `ScanEngine.scan`, as in the app, so the Rust times
//! include handing the tree over to Swift. One unrecorded round per engine
//! warms the file-system cache; the recorded rounds alternate which engine
//! goes first.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use clap::Args;

use crate::bench::{median, run_logged};
use crate::bundle::run_command;
use crate::mac_app::{NATIVE, build_engine};

const TEST: &str = "ScanBenchmarkTests/testRealWorldScanBenchmark";
const TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Swift first, as the baseline.
const ENGINES: [&str; 2] = ["swift", "rust"];

#[derive(Debug, Args)]
pub struct CompareArgs {
    /// Folder to scan.
    folder: PathBuf,
    /// Recorded rounds per engine.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(1..))]
    rounds: u8,
}

pub fn run(args: &CompareArgs) -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return Err("compare needs macOS and Xcode".into());
    }
    let folder = args
        .folder
        .canonicalize()
        .map_err(|error| format!("{}: {error}", args.folder.display()))?;
    let root = crate::workspace_root();
    let library = build_engine(&root, NATIVE.targets())?;
    let swift = |subcommand: &str| {
        let mut command = Command::new("swift");
        command
            .current_dir(&root)
            .args([subcommand, "-c", "release", "--scratch-path", ".build/compare"])
            .args([
                "-Xswiftc",
                "-enable-testing",
                "-Xswiftc",
                "-DRADIX_ENGINE_TESTING",
            ]);
        command
    };
    run_command(swift("build").arg("--build-tests"), "swift build")?;

    // Not in the project: it may be inside the folder being scanned, and a log
    // written between two scans would make their results differ.
    let logs = std::env::temp_dir().join(format!("radix-compare-{}", std::process::id()));
    fs::create_dir_all(&logs).map_err(|error| error.to_string())?;
    let mut seconds: HashMap<&str, Vec<f64>> = HashMap::new();
    let mut results: HashMap<&str, HashMap<String, String>> = HashMap::new();
    for round in 0..=args.rounds {
        let mut order = ENGINES;
        if round % 2 == 1 {
            order.reverse();
        }
        for engine in order {
            let log = logs.join(format!("{engine}-{round}.log"));
            let mut command = swift("test");
            command
                .args(["--skip-build", "--filter", TEST])
                .env("RADIX_BENCH", "1")
                .env("RADIX_BENCH_PATH", &folder)
                // The app's default.
                .env("RADIX_BENCH_INCLUDE_HIDDEN", "1")
                .env("RADIX_ENGINE", engine)
                .env("RADIX_ENGINE_LIBRARY", &library);
            run_logged(&mut command, &log, TIMEOUT)?;
            let result = read_result(&log, engine)?;
            let elapsed: f64 = field(&result, "elapsed")?
                .trim_end_matches('s')
                .parse()
                .map_err(|error| format!("bad time in {}: {error}", log.display()))?;
            if round == 0 {
                println!("{engine:>5}  warm-up  {elapsed:.2}s");
            } else {
                println!("{engine:>5}  round {round}  {elapsed:.2}s");
                seconds.entry(engine).or_default().push(elapsed);
            }
            results.insert(engine, result);
        }
    }

    let mut typical = |engine| seconds.get_mut(engine).map_or(f64::NAN, |times| median(times));
    let (swift_time, rust_time) = (typical("swift"), typical("rust"));
    println!(
        "\n{} files in {}",
        field(&results["swift"], "files")?,
        folder.display()
    );
    println!("Swift engine: {swift_time:.2}s");
    println!("Rust engine:  {rust_time:.2}s");
    println!("{}", verdict(swift_time, rust_time));
    let differences: Vec<&str> = ["files", "folders", "discovered", "fingerprint"]
        .into_iter()
        .filter(|key| results["swift"].get(*key) != results["rust"].get(*key))
        .collect();
    if differences.is_empty() {
        println!("Results: identical");
    } else {
        if root.starts_with(&folder) {
            println!("Note: this project is inside the folder, and running the test changes files in it.");
        }
        println!(
            "Results: DIFFERENT ({}). Files that changed between runs can cause this; logs: {}",
            differences.join(", "),
            logs.display()
        );
        for key in ["files", "folders", "discovered"] {
            println!(
                "  {key}: Swift {}, Rust {}",
                field(&results["swift"], key)?,
                field(&results["rust"], key)?
            );
        }
    }
    Ok(())
}

fn verdict(swift: f64, rust: f64) -> String {
    let ratio = swift / rust;
    if (0.95..=1.05).contains(&ratio) {
        "About the same speed.".to_owned()
    } else if ratio > 1.0 {
        format!("Rust is {ratio:.2}x as fast.")
    } else {
        format!("Swift is {:.2}x as fast.", rust / swift)
    }
}

/// The `key=value` lines the benchmark prints, checked to be from `engine`.
fn read_result(log: &Path, engine: &str) -> Result<HashMap<String, String>, String> {
    let text = fs::read_to_string(log).map_err(|error| error.to_string())?;
    let result = parse_result(&text).ok_or_else(|| format!("no result in {}", log.display()))?;
    let ran = field(&result, "engine")?;
    if ran == engine {
        Ok(result)
    } else {
        Err(format!(
            "asked for the {engine} engine but {ran} ran; see {}",
            log.display()
        ))
    }
}

fn parse_result(text: &str) -> Option<HashMap<String, String>> {
    let (_, result) = text.split_once("RADIX_BENCH_RESULT ")?;
    Some(
        result
            .lines()
            .map_while(|line| line.trim().split_once('='))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect(),
    )
}

fn field<'a>(result: &'a HashMap<String, String>, key: &str) -> Result<&'a str, String> {
    result
        .get(key)
        .map(String::as_str)
        .ok_or_else(|| format!("the benchmark did not report {key}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_are_read_up_to_the_first_other_line() {
        let result =
            parse_result("noise a=b\nRADIX_BENCH_RESULT path=/a=b\nengine=rust\nelapsed=1.250s\n\nx=y")
                .unwrap();
        assert_eq!(result["path"], "/a=b");
        assert_eq!(result["engine"], "rust");
        assert_eq!(result["elapsed"], "1.250s");
        assert!(!result.contains_key("x"));
        assert!(parse_result("nothing").is_none());
    }

    #[test]
    fn verdict_names_the_faster_engine() {
        assert_eq!(verdict(2.0, 1.0), "Rust is 2.00x as fast.");
        assert_eq!(verdict(1.0, 2.0), "Swift is 2.00x as fast.");
        assert_eq!(verdict(1.0, 1.01), "About the same speed.");
    }
}
