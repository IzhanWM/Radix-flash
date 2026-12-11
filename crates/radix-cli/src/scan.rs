//! Runs the real scan engine (`radix-scan`) for `radix-cli scan`.
//!
//! The options mirror the Swift benchmark's `BenchmarkScenario.makeOptions()`
//! (hidden files included; packages, summaries and exclusions per
//! scenario), and the event counters mirror its `CompletionMeasurement`.

use std::sync::Arc;

use radix_core::progress::ScanMetrics;
use radix_core::record::ScanWarning;
use radix_core::snapshot::{ScanOptions, ScanSnapshot, ScanTarget};
use radix_scan::ScanError;
use radix_scan::engine::{ScanEngine, ScanProgressEvent, default_mounted_file_systems};

use crate::scenario::Scenario;

/// Name recorded in benchmark output for this engine.
pub const ENGINE_NAME: &str = "radix-scan";

/// Worker-count overrides (`ScanOptions`' `*_worker_limit`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkerLimits {
    pub directory_traversal: Option<i64>,
    pub directory_classification: Option<i64>,
    pub atomic_summary: Option<i64>,
}

/// A finished scan with the counters the benchmark record needs.
#[derive(Debug)]
pub struct ScanOutput {
    pub snapshot: ScanSnapshot,
    /// The last progress event (Swift `finalMetrics`).
    pub metrics: ScanMetrics,
    pub progress_events: i64,
    pub warning_events: i64,
}

impl ScanOutput {
    pub fn warnings(&self) -> &[ScanWarning] {
        &self.snapshot.scan_warnings
    }
}

/// Swift `BenchmarkScenario.makeOptions()` plus the worker overrides.
#[must_use]
pub fn scan_options(scenario: &Scenario, workers: WorkerLimits) -> ScanOptions {
    let mut options = ScanOptions::default();
    options.include_hidden_files = true;
    options.treat_packages_as_directories = scenario.packages_expanded;
    options.auto_summarize_directories = scenario.automatic_summarization;
    options.exclusion_patterns = scenario
        .exclusion_profile
        .patterns()
        .iter()
        .map(|pattern| (*pattern).to_owned())
        .collect();
    options.directory_traversal_worker_limit = workers.directory_traversal;
    options.directory_classification_worker_limit = workers.directory_classification;
    options.atomic_summary_worker_limit = workers.atomic_summary;
    options
}

/// The target for an already resolved path; a mount root is a volume.
#[must_use]
pub fn scan_target(path: &str) -> ScanTarget {
    let mounts: Vec<String> = default_mounted_file_systems()
        .into_iter()
        .map(|mount| mount.mount_path)
        .collect();
    ScanTarget::from_path(path, None, Some(&mounts))
}

/// Scans `target` with the platform's file-system backend.
///
/// # Errors
/// The engine's error (for example, the root cannot be read).
pub fn scan(target: &ScanTarget, options: &ScanOptions) -> Result<ScanOutput, ScanError> {
    #[cfg(target_os = "macos")]
    let engine = ScanEngine::new(Arc::new(radix_fs::macos::MacFileSystem));
    #[cfg(not(target_os = "macos"))]
    let engine = ScanEngine::new(Arc::new(radix_fs::posix::PosixFileSystem));
    // Foundation's package, resource-identity and capacity answers, and the
    // Low Power Mode and thermal state, on macOS; "unknown" elsewhere.
    let engine = engine
        .with_metadata_loader(radix_platform::scan_metadata_loader())
        .with_conditions(radix_platform::system_conditions());

    let mut metrics = ScanMetrics::default();
    let mut progress_events = 0i64;
    let mut warning_events = 0i64;
    let snapshot = engine.scan(
        target,
        options,
        |event| match event {
            ScanProgressEvent::Progress(update) => {
                metrics = update;
                progress_events += 1;
            }
            ScanProgressEvent::Warning(_) => warning_events += 1,
            ScanProgressEvent::ExecutionMode(_) | ScanProgressEvent::Finished(_) => {}
        },
        || Ok(()),
    )?;
    Ok(ScanOutput {
        snapshot,
        metrics,
        progress_events,
        warning_events,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn default_scenario() -> Scenario {
        "collapsed-auto-none".parse().unwrap()
    }

    #[test]
    fn scans_nested_tree_with_totals_and_order() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("sub/big.bin"), vec![1_u8; 64 * 1024]).unwrap();
        fs::write(root.join("small.txt"), b"hello").unwrap();
        std::os::unix::fs::symlink("small.txt", root.join("link")).unwrap();

        let target = scan_target(root.to_str().unwrap());
        let output = scan(
            &target,
            &scan_options(&default_scenario(), WorkerLimits::default()),
        )
        .unwrap();
        let tree = &output.snapshot.tree_store;
        let root_node = tree.root();

        assert!(output.warnings().is_empty());
        assert_eq!(tree.node_count(), 5);
        assert_eq!(root_node.logical_size, 64 * 1024 + 5 + "small.txt".len() as i64);
        assert_eq!(root_node.descendant_file_count, 2, "symlinks are not files");
        assert_eq!(output.metrics.directories_visited, 2);
        assert_eq!(output.metrics.files_visited, 2, "symlinks are not visited files");
        assert!(output.progress_events > 0);

        let first_child = tree.children(None)[0];
        assert_eq!(first_child.name, "sub", "largest allocation sorts first");
        let order: Vec<&str> = tree
            .indexed_node_indices()
            .iter()
            .filter_map(|&index| tree.node(index))
            .map(|node| node.name.as_str())
            .collect();
        assert_eq!(order[1..3], ["sub", "big.bin"]);
    }

    #[test]
    fn single_file_root_is_a_leaf() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().canonicalize().unwrap().join("only.dat");
        fs::write(&file, b"abc").unwrap();
        let target = scan_target(file.to_str().unwrap());
        let output = scan(
            &target,
            &scan_options(&default_scenario(), WorkerLimits::default()),
        )
        .unwrap();
        let tree = &output.snapshot.tree_store;
        assert_eq!(tree.node_count(), 1);
        assert_eq!(tree.root().logical_size, 3);
    }
}
