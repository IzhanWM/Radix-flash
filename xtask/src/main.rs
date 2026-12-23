//! Project automation: `cargo xtask <command>`.
//!
//! - `bench`: alternate Swift and Rust benchmark runs and compare them.
//! - `bundle`: build the egui prototype's app bundle (macOS only).
//! - `compare`: time both scan engines on one folder (macOS only).
//! - `mac-app`: build the SwiftUI app with the Rust engine inside (macOS only).

mod bench;
mod bundle;
mod compare;
mod mac_app;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "xtask", about = "Radix Flash project automation")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Benchmark full scans, alternating Swift and Rust runs.
    Bench(bench::BenchArgs),
    /// Build the egui prototype as a universal (Apple silicon + Intel) bundle.
    Bundle(bundle::BundleArgs),
    /// Time Radix's own scan engine against the Rust one on a folder.
    Compare(compare::CompareArgs),
    /// Build Radix Flash: Radix's SwiftUI app with the Rust scan engine.
    MacApp(mac_app::MacAppArgs),
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Command::Bench(args) => bench::run(&args),
        Command::Bundle(args) => bundle::run(&args),
        Command::Compare(args) => compare::run(&args),
        Command::MacApp(args) => mac_app::run(&args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("xtask: {message}");
            ExitCode::FAILURE
        }
    }
}

/// The workspace root (the parent of `xtask/`).
fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace")
        .to_path_buf()
}
