//! Benchmark records in the exact JSON shape the Swift
//! `FullDiskScanScalingBenchmarkTests` prints, so `xtask bench` (and the
//! existing `tools/*.py` scripts) can read Swift and Rust runs the same way.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::Serialize;

/// Prefix of the result line, shared with the Swift benchmark.
pub const RESULT_PREFIX: &str = "RADIX_BENCH_FULL_SCAN_SCALING_RESULT ";

/// Mirror of Swift's `BenchmarkRecord`, plus `engine`, which says which
/// scanner produced it. Optional values are omitted when absent, as Swift's
/// synthesised `Encodable` does.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_excessive_bools)]
pub struct BenchmarkRecord {
    pub engine: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sequence_index: Option<i64>,
    pub scenario: String,
    pub path: String,
    pub packages_expanded: bool,
    pub automatic_summarization: bool,
    pub exclusion_profile: String,
    pub exclusion_pattern_count: i64,
    pub wall_seconds: f64,
    #[serde(rename = "userCPUSeconds")]
    pub user_cpu_seconds: f64,
    #[serde(rename = "systemCPUSeconds")]
    pub system_cpu_seconds: f64,
    #[serde(rename = "startRSSBytes")]
    pub start_rss_bytes: u64,
    #[serde(rename = "currentRSSBytes")]
    pub current_rss_bytes: u64,
    #[serde(rename = "peakRSSBytes")]
    pub peak_rss_bytes: u64,
    #[serde(rename = "peakRSSIncreaseBytes")]
    pub peak_rss_increase_bytes: u64,
    pub retained_nodes: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub representation_excluded_path: Option<String>,
    pub package_nodes: i64,
    pub auto_summarized_nodes: i64,
    pub summarized_descendant_files: i64,
    pub representation_fingerprint: String,
    pub enumerated_items: i64,
    pub ordinary_discovered_items: i64,
    pub ordinary_completed_items: i64,
    pub summary_additional_visited_items: i64,
    pub metadata_work_items: i64,
    pub ordinary_directory_enumerations: i64,
    pub files_visited: i64,
    pub directories_visited: i64,
    pub aggregate_files: i64,
    pub aggregate_directories: i64,
    pub allocated_bytes: i64,
    pub logical_bytes: i64,
    pub progress_events: i64,
    pub warning_events: i64,
    pub warnings: i64,
    pub warning_fingerprint: String,
    pub warning_order_fingerprint: String,
    pub semantic_fingerprint: String,
    pub tree_fingerprint: String,
}

impl BenchmarkRecord {
    /// The record as one JSON object with sorted keys, like Swift's
    /// `.sortedKeys` output.
    ///
    /// # Panics
    /// Never in practice: every field serialises to JSON.
    #[must_use]
    pub fn to_sorted_json(&self) -> String {
        // serde_json's `Value::Object` is a BTreeMap, so keys come out sorted.
        let value = serde_json::to_value(self).expect("benchmark record serialises");
        serde_json::to_string(&value).expect("JSON value serialises")
    }
}

/// User and system CPU seconds for this process.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn cpu_times() -> (f64, f64) {
    // SAFETY: `rusage` is plain data, and `getrusage` only writes to the
    // struct we pass.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: valid pointer to a zeroed `rusage`.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut usage) } != 0 {
        return (0.0, 0.0);
    }
    let seconds = |value: libc::timeval| value.tv_sec as f64 + value.tv_usec as f64 / 1_000_000.0;
    (seconds(usage.ru_utime), seconds(usage.ru_stime))
}

/// Current resident memory of this process, in bytes (0 if unknown).
#[cfg(target_os = "macos")]
#[must_use]
pub fn current_rss_bytes() -> u64 {
    // SAFETY: `proc_taskinfo` is plain data.
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = i32::try_from(std::mem::size_of::<libc::proc_taskinfo>()).unwrap_or(i32::MAX);
    // SAFETY: the buffer is a valid, correctly sized `proc_taskinfo`.
    let written = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            (&raw mut info).cast::<libc::c_void>(),
            size,
        )
    };
    if written == size {
        info.pti_resident_size
    } else {
        0
    }
}

/// Current resident memory of this process, in bytes (0 if unknown).
#[cfg(target_os = "linux")]
#[must_use]
pub fn current_rss_bytes() -> u64 {
    let Ok(statm) = std::fs::read_to_string("/proc/self/statm") else {
        return 0;
    };
    let resident_pages: u64 = statm
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    // SAFETY: `sysconf` has no preconditions.
    let page_size = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
    resident_pages.saturating_mul(page_size)
}

/// Samples resident memory every 5 ms on a background thread, matching the
/// Swift benchmark's `BenchmarkMemorySampler`.
#[derive(Debug)]
pub struct RssSampler {
    peak: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl RssSampler {
    /// Starts sampling.
    #[must_use]
    pub fn start(initial: u64) -> Self {
        let peak = Arc::new(AtomicU64::new(initial));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let peak = Arc::clone(&peak);
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    peak.fetch_max(current_rss_bytes(), Ordering::Relaxed);
                    thread::sleep(Duration::from_millis(5));
                }
            })
        };
        Self {
            peak,
            stop,
            thread: Some(thread),
        }
    }

    /// Stops sampling and returns the peak, including one final sample.
    #[must_use]
    pub fn finish(mut self) -> u64 {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.peak.fetch_max(current_rss_bytes(), Ordering::Relaxed);
        self.peak.load(Ordering::Relaxed)
    }
}

impl Drop for RssSampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_uses_swift_key_names_sorted_and_omits_absent_optionals() {
        let record = BenchmarkRecord {
            engine: "test".into(),
            round: Some(2),
            ..BenchmarkRecord::default()
        };
        let json = record.to_sorted_json();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let object = value.as_object().unwrap();

        for key in [
            "userCPUSeconds",
            "peakRSSIncreaseBytes",
            "treeFingerprint",
            "aggregateFiles",
            "round",
        ] {
            assert!(object.contains_key(key), "missing {key}");
        }
        assert!(!object.contains_key("sequenceIndex"));
        assert!(!object.contains_key("representationExcludedPath"));
        let keys: Vec<&String> = object.keys().collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        assert!(json.find("\"aggregateDirectories\"").unwrap() < json.find("\"wallSeconds\"").unwrap());
    }

    #[test]
    fn memory_and_cpu_probes_report_values() {
        assert!(current_rss_bytes() > 0);
        let sampler = RssSampler::start(current_rss_bytes());
        let peak = sampler.finish();
        assert!(peak > 0);
        let (user, system) = cpu_times();
        assert!(user >= 0.0 && system >= 0.0);
    }
}
