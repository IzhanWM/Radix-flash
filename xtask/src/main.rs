//! Project automation: `cargo xtask <command>`.
//!
//! - `bench`: alternate Swift and Rust benchmark runs and compare them.
//! - `bundle`: build the universal macOS app bundle (macOS only).

mod bench;
mod bundle;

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
    /// Build `Radix Flash.app` as a universal (Apple silicon + Intel) bundle.
    Bundle(bundle::BundleArgs),
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Command::Bench(args) => bench::run(&args),
        Command::Bundle(args) => bundle::run(&args),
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
