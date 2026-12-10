//! `radix-cli`: developer tool for Radix Flash.
//!
//! `radix-cli scan PATH --bench-json` prints one
//! `RADIX_BENCH_FULL_SCAN_SCALING_RESULT {json}` line in the same format as
//! the Swift benchmark, so both apps can be compared run for run.

mod bench;
mod scan;
mod scenario;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use clap::{Parser, Subcommand};
use radix_core::fingerprint::{
    ordered_warning_fingerprint, representation_excluded_path, representation_stats, semantic_fingerprint,
    tree_fingerprint, warning_fingerprint,
};
use radix_core::TreeView;

use crate::bench::{BenchmarkRecord, RESULT_PREFIX, RssSampler, cpu_times, current_rss_bytes};
use crate::scan::WorkerLimits;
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
        /// Directory-traversal workers (`ScanOptions.directoryTraversalWorkerLimit`).
        #[arg(long)]
        traversal_workers: Option<i64>,
        /// Directory-classification workers (`ScanOptions.directoryClassificationWorkerLimit`).
        #[arg(long)]
        classification_workers: Option<i64>,
        /// Summary workers (`ScanOptions.atomicSummaryWorkerLimit`).
        #[arg(long)]
        summary_workers: Option<i64>,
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
            traversal_workers,
            classification_workers,
            summary_workers,
        } => match scan(
            &path,
            &scenario,
            round,
            sequence,
            WorkerLimits {
                directory_traversal: traversal_workers,
                directory_classification: classification_workers,
                atomic_summary: summary_workers,
            },
        ) {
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
    workers: WorkerLimits,
) -> Result<BenchmarkRecord, Box<dyn std::error::Error>> {
    // Same normalisation as Swift's `resolvingSymlinksInPath().standardizedFileURL`.
    let resolved = path.canonicalize()?;
    let target_path = resolved.to_string_lossy().into_owned();
    let target = scan::scan_target(&target_path);
    let options = scan::scan_options(scenario, workers);

    let start_rss = current_rss_bytes();
    let sampler = RssSampler::start(start_rss);
    let (user_start, system_start) = cpu_times();
    let started = Instant::now();

    let output = scan::scan(&target, &options)?;

    let wall_seconds = started.elapsed().as_secs_f64();
    let (user_end, system_end) = cpu_times();
    let current_rss = current_rss_bytes();
    let peak_rss = sampler.finish().max(current_rss);

    let snapshot = &output.snapshot;
    let tree = &snapshot.tree_store;
    let stats = tree.aggregate_stats();
    let excluded_path = representation_excluded_path(&target_path);
    let representation = representation_stats(tree, excluded_path);
    let metrics = &output.metrics;
    let warnings = output.warnings();
    let ordinary_discovered_items = metrics.discovered_items.max(0);
    let summary_additional_visited_items = metrics.completed_summary_additional_visited_item_count.max(0);

    Ok(BenchmarkRecord {
        engine: scan::ENGINE_NAME.to_owned(),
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
        enumerated_items: ordinary_discovered_items.saturating_add(summary_additional_visited_items),
        ordinary_discovered_items,
        ordinary_completed_items: metrics.completed_items.max(0),
        summary_additional_visited_items,
        metadata_work_items: metrics
            .files_visited
            .max(0)
            .saturating_add(metrics.directories_visited.max(0)),
        ordinary_directory_enumerations: metrics.enumerated_directory_count.max(0),
        files_visited: metrics.files_visited.max(0),
        directories_visited: metrics.directories_visited.max(0),
        aggregate_files: stats.file_count,
        aggregate_directories: stats.directory_count,
        allocated_bytes: stats.total_allocated_size,
        logical_bytes: stats.total_logical_size,
        progress_events: output.progress_events,
        warning_events: output.warning_events,
        warnings: i64::try_from(warnings.len()).unwrap_or(i64::MAX),
        warning_fingerprint: warning_fingerprint(warnings),
        warning_order_fingerprint: ordered_warning_fingerprint(warnings),
        semantic_fingerprint: semantic_fingerprint(
            &target_path,
            tree.node(tree.root()),
            stats.file_count,
            warnings,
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
