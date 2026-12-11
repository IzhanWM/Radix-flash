//! Scans a folder several times in one process and prints each wall time,
//! so start-up costs do not hide the engine's own cost.
//!
//!     cargo run -p radix-scan --release --example repeat -- PATH [RUNS] [WORKERS]

use std::sync::Arc;
use std::time::Instant;

use radix_core::snapshot::{ScanOptions, ScanTarget};
use radix_scan::engine::ScanEngine;

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("usage: repeat PATH [RUNS] [WORKERS]");
    let runs: usize = args.next().map_or(5, |runs| runs.parse().expect("RUNS"));
    let workers: Option<i64> = args.next().map(|workers| workers.parse().expect("WORKERS"));
    let mut options = ScanOptions::default();
    options.include_hidden_files = true;
    options.directory_traversal_worker_limit = workers;
    options.directory_classification_worker_limit = workers;
    options.atomic_summary_worker_limit = workers;
    let target = ScanTarget::from_path(&path, None, None);
    let engine = ScanEngine::new(Arc::new(radix_fs::posix::PosixFileSystem));
    for _ in 0..runs {
        let start = Instant::now();
        let snapshot = engine.scan(&target, &options, |_| {}, || Ok(())).expect("scan");
        println!(
            "{} nodes in {:.3} s",
            snapshot.tree_store.node_count(),
            start.elapsed().as_secs_f64()
        );
    }
}
