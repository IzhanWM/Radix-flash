//! `radix-cli`: developer tool for Radix Flash.
//!
//! `radix-cli scan PATH --bench-json` prints one
//! `RADIX_BENCH_FULL_SCAN_SCALING_RESULT {json}` line in the same format as
//! the Swift benchmark, so both apps can be compared run for run.

mod bench;
mod scenario;
mod walk;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use clap::{Parser, Subcommand};
use radix_core::fingerprint::{
    ordered_warning_fingerprint, representation_excluded_path, representation_stats, semantic_fingerprint,
    tree_fingerprint, warning_fingerprint,
};
use radix_core::{AggregateStats, TreeView};

use crate::bench::{BenchmarkRecord, RESULT_PREFIX, RssSampler, cpu_times, current_rss_bytes};
use crate::scenario::Scenario;

#[derive(Debug, Parser)]
#[command(name = "radix-cli", version, about = "Developer tool for Radix Flash")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Scan a folder and print totals and fingerprints.
    Scan {
        /// Folder or file to scan.
        path: PathBuf,
        /// Benchmark scenario name, as in the Swift benchmark.
        #[arg(long, default_value = "collapsed-auto-none")]
        scenario: Scenario,
        /// Print a Swift-compatible benchmark result line.
        #[arg(long)]
        bench_json: bool,
        /// Benchmark round number to record.
        #[arg(long)]
        round: Option<i64>,
        /// Benchmark sequence number to record.
        #[arg(long)]
        sequence: Option<i64>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Scan {
            path,
            scenario,
            bench_json,
            round,
            sequence,
        } => match scan(&path, &scenario, round, sequence) {
            Ok(record) => {
                if bench_json {
                    println!("{RESULT_PREFIX}{}", record.to_sorted_json());
                } else {
                    print_summary(&record);
                }
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("radix-cli: cannot scan {}: {error}", path.display());
                ExitCode::FAILURE
            }
        },
    }
}

fn scan(
    path: &std::path::Path,
    scenario: &Scenario,
    round: Option<i64>,
    sequence: Option<i64>,
) -> std::io::Result<BenchmarkRecord> {
    // Same normalisation as Swift's `resolvingSymlinksInPath().standardizedFileURL`.
    let target = path.canonicalize()?;
    let target_path = target.to_string_lossy().into_owned();

    let start_rss = current_rss_bytes();
    let sampler = RssSampler::start(start_rss);
    let (user_start, system_start) = cpu_times();
    let started = Instant::now();

    let output = walk::walk(&target)?;

    let wall_seconds = started.elapsed().as_secs_f64();
    let (user_end, system_end) = cpu_times();
    let current_rss = current_rss_bytes();
    let peak_rss = sampler.finish().max(current_rss);

    let tree = &output.tree;
    let stats = AggregateStats::compute(tree);
    let excluded_path = representation_excluded_path(&target_path);
    let representation = representation_stats(tree, excluded_path);
    let metrics = output.metrics;
    let warning_count = i64::try_from(output.warnings.len()).unwrap_or(i64::MAX);

    Ok(BenchmarkRecord {
        engine: walk::ENGINE_NAME.to_owned(),
        round,
        sequence_index: sequence,
        scenario: scenario.name.clone(),
        path: target_path.clone(),
        packages_expanded: scenario.packages_expanded,
        automatic_summarization: scenario.automatic_summarization,
        exclusion_profile: scenario.exclusion_profile.raw_value().to_owned(),
        exclusion_pattern_count: i64::try_from(scenario.exclusion_profile.patterns().len()).unwrap_or(0),
        wall_seconds,
        user_cpu_seconds: (user_end - user_start).max(0.0),
        system_cpu_seconds: (system_end - system_start).max(0.0),
        start_rss_bytes: start_rss,
        current_rss_bytes: current_rss,
        peak_rss_bytes: peak_rss,
        peak_rss_increase_bytes: peak_rss.saturating_sub(start_rss),
        retained_nodes: i64::try_from(tree.node_count()).unwrap_or(i64::MAX),
        representation_excluded_path: excluded_path.map(str::to_owned),
        package_nodes: representation.package_nodes,
        auto_summarized_nodes: representation.auto_summarized_nodes,
        summarized_descendant_files: representation.summarized_descendant_files,
        representation_fingerprint: representation.fingerprint,
        enumerated_items: metrics.discovered_items,
        ordinary_discovered_items: metrics.discovered_items,
        ordinary_completed_items: metrics.discovered_items,
        summary_additional_visited_items: 0,
        metadata_work_items: metrics.files_visited + metrics.directories_visited,
        ordinary_directory_enumerations: metrics.enumerated_directories,
        files_visited: metrics.files_visited,
        directories_visited: metrics.directories_visited,
        aggregate_files: stats.file_count,
        aggregate_directories: stats.directory_count,
        allocated_bytes: stats.total_allocated_size,
        logical_bytes: stats.total_logical_size,
        progress_events: 0,
        warning_events: warning_count,
        warnings: warning_count,
        warning_fingerprint: warning_fingerprint(&output.warnings),
        warning_order_fingerprint: ordered_warning_fingerprint(&output.warnings),
        semantic_fingerprint: semantic_fingerprint(
            &target_path,
            tree.node(tree.root()),
            stats.file_count,
            &output.warnings,
        ),
        tree_fingerprint: tree_fingerprint(tree),
    })
}

#[allow(clippy::cast_precision_loss)]
fn print_summary(record: &BenchmarkRecord) {
    let mib = |bytes: u64| bytes as f64 / (1024.0 * 1024.0);
    println!("path           {}", record.path);
    println!("engine         {}", record.engine);
    println!("nodes          {}", record.retained_nodes);
    println!("files          {}", record.aggregate_files);
    println!("directories    {}", record.aggregate_directories);
    println!("allocated      {} bytes", record.allocated_bytes);
    println!("logical        {} bytes", record.logical_bytes);
    println!("warnings       {}", record.warnings);
    println!("wall           {:.3} s", record.wall_seconds);
    println!("peak RSS       {:.1} MiB", mib(record.peak_rss_bytes));
    println!("tree print     {}", record.tree_fingerprint);
    println!("semantic print {}", record.semantic_fingerprint);
}
