//! Port of `ScanDiagnostics.swift`: opt-in timing statistics for scans.
//!
//! Swift compiles this only into DEBUG builds. Here the type always exists
//! (recording costs nothing when the engine holds `None`), and
//! [`ScanDiagnostics::make_if_enabled`] returns `None` in release builds, so
//! `RADIX_SCAN_DIAGNOSTICS=1` only works in debug builds, as in Swift.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use radix_core::text::swift_string_cmp;

/// CPU time used by the process.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProcessCpuTime {
    pub user_seconds: f64,
    pub system_seconds: f64,
}

#[derive(Clone, Copy, Debug, Default)]
struct OperationStats {
    count: usize,
    total_nanoseconds: u64,
    item_count: usize,
    max_nanoseconds: u64,
}

impl OperationStats {
    fn update(&mut self, nanoseconds: u64, item_count: Option<usize>) {
        self.count += 1;
        self.total_nanoseconds = self.total_nanoseconds.saturating_add(nanoseconds);
        self.item_count += item_count.unwrap_or(0);
        self.max_nanoseconds = self.max_nanoseconds.max(nanoseconds);
    }
}

#[derive(Clone, Debug)]
struct SlowEvent {
    operation: String,
    path: String,
    nanoseconds: u64,
    item_count: Option<usize>,
    detail: Option<String>,
}

#[derive(Debug, Default)]
struct State {
    stats_by_operation: HashMap<String, OperationStats>,
    stats_by_path_bucket: HashMap<String, OperationStats>,
    /// Slowest first.
    slow_events: Vec<SlowEvent>,
    peaks: HashMap<String, i64>,
}

/// Swift `ScanDiagnostics`: per-operation and per-path-bucket timings, the
/// slowest events, and peak gauges, printed as one report after a scan.
#[derive(Debug)]
pub struct ScanDiagnostics {
    report_limit: usize,
    slow_threshold_nanoseconds: u64,
    state: Mutex<State>,
}

impl ScanDiagnostics {
    /// Reads `RADIX_SCAN_DIAGNOSTICS_LIMIT` (default 30, at least 1) and
    /// `RADIX_SCAN_DIAGNOSTICS_SLOW_MS` (default 50) through `environment`.
    #[must_use]
    pub fn new(environment: impl Fn(&str) -> Option<String>) -> Self {
        let report_limit = environment("RADIX_SCAN_DIAGNOSTICS_LIMIT")
            .and_then(|value| value.parse::<i64>().ok())
            .map_or(30, |limit| usize::try_from(limit.max(1)).unwrap_or(usize::MAX));
        let slow_threshold_milliseconds = environment("RADIX_SCAN_DIAGNOSTICS_SLOW_MS")
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or(50.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let slow_threshold_nanoseconds = (slow_threshold_milliseconds.max(0.0) * 1_000_000.0) as u64;
        Self {
            report_limit,
            slow_threshold_nanoseconds,
            state: Mutex::new(State::default()),
        }
    }

    /// Diagnostics when `RADIX_SCAN_DIAGNOSTICS=1` in a debug build.
    #[must_use]
    pub fn make_if_enabled(environment: impl Fn(&str) -> Option<String>) -> Option<Self> {
        if !cfg!(debug_assertions) || environment("RADIX_SCAN_DIAGNOSTICS").as_deref() != Some("1") {
            return None;
        }
        Some(Self::new(environment))
    }

    /// [`Self::make_if_enabled`] with the process environment.
    #[must_use]
    pub fn from_process_environment() -> Option<Self> {
        Self::make_if_enabled(|key| std::env::var(key).ok())
    }

    /// The start of a timed operation.
    #[must_use]
    pub fn start(&self) -> Instant {
        Instant::now()
    }

    /// Raises the peak gauge `name` to `value`.
    pub fn record_peak(&self, name: &str, value: i64) {
        let mut state = self.lock();
        let peak = state.peaks.entry(name.to_owned()).or_insert(0);
        *peak = (*peak).max(value);
    }

    /// Records an operation that started at `start`.
    pub fn record(
        &self,
        operation: &str,
        path: &str,
        start: Instant,
        item_count: Option<usize>,
        detail: Option<String>,
    ) {
        let nanoseconds = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.record_elapsed(operation, path, nanoseconds, item_count, detail);
    }

    /// Records an operation that took `nanoseconds`.
    pub fn record_elapsed(
        &self,
        operation: &str,
        path: &str,
        nanoseconds: u64,
        item_count: Option<usize>,
        detail: Option<String>,
    ) {
        let mut state = self.lock();
        state
            .stats_by_operation
            .entry(operation.to_owned())
            .or_default()
            .update(nanoseconds, item_count);
        state
            .stats_by_path_bucket
            .entry(path_bucket(path))
            .or_default()
            .update(nanoseconds, item_count);
        self.record_slow_event(
            &mut state,
            SlowEvent {
                operation: operation.to_owned(),
                path: path.to_owned(),
                nanoseconds,
                item_count,
                detail,
            },
        );
    }

    /// The process's CPU time (`getrusage`).
    #[must_use]
    pub fn process_cpu_time(&self) -> Option<ProcessCpuTime> {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        // SAFETY: `usage` is a valid out pointer for one `rusage`.
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: `getrusage` succeeded and filled the struct.
        let usage = unsafe { usage.assume_init() };
        Some(ProcessCpuTime {
            user_seconds: seconds(usage.ru_utime),
            system_seconds: seconds(usage.ru_stime),
        })
    }

    /// The report Swift prints after a scan.
    #[must_use]
    pub fn make_report(
        &self,
        target_path: &str,
        elapsed_seconds: f64,
        process_cpu_time_at_start: Option<ProcessCpuTime>,
    ) -> String {
        let process_cpu_time_at_end = process_cpu_time_at_start.and_then(|_| self.process_cpu_time());
        let state = self.lock();

        let mut summary = format!(
            "RADIX_SCAN_DIAGNOSTICS target={target_path} elapsed={}s",
            format_seconds(elapsed_seconds)
        );
        if let (Some(start), Some(end)) = (process_cpu_time_at_start, process_cpu_time_at_end) {
            summary.push_str(&format!(
                " process_user_cpu={}s",
                format_seconds((end.user_seconds - start.user_seconds).max(0.0))
            ));
            summary.push_str(&format!(
                " process_system_cpu={}s",
                format_seconds((end.system_seconds - start.system_seconds).max(0.0))
            ));
        }
        let mut lines = vec![summary, "RADIX_SCAN_DIAGNOSTICS peaks".to_owned()];
        let mut peak_names: Vec<&String> = state.peaks.keys().collect();
        peak_names.sort_by(|lhs, rhs| swift_string_cmp(lhs, rhs));
        for name in peak_names {
            lines.push(format!("  {name}={}", state.peaks[name]));
        }
        lines.push("RADIX_SCAN_DIAGNOSTICS operations".to_owned());
        for (operation, stats) in sorted_stats(&state.stats_by_operation) {
            let average = if stats.count == 0 {
                0
            } else {
                stats.total_nanoseconds / stats.count as u64
            };
            lines.push(format!(
                "  {operation}: total={}s count={} avg={}s max={}s items={}",
                format_nanoseconds(stats.total_nanoseconds),
                stats.count,
                format_nanoseconds(average),
                format_nanoseconds(stats.max_nanoseconds),
                stats.item_count
            ));
        }
        lines.push("RADIX_SCAN_DIAGNOSTICS hot_path_buckets".to_owned());
        for (path, stats) in sorted_stats(&state.stats_by_path_bucket)
            .into_iter()
            .take(self.report_limit)
        {
            lines.push(format!(
                "  total={}s count={} max={}s items={} path={path}",
                format_nanoseconds(stats.total_nanoseconds),
                stats.count,
                format_nanoseconds(stats.max_nanoseconds),
                stats.item_count
            ));
        }
        lines.push("RADIX_SCAN_DIAGNOSTICS slow_events".to_owned());
        for event in state.slow_events.iter().take(self.report_limit) {
            let item_text = event
                .item_count
                .map(|count| format!(" items={count}"))
                .unwrap_or_default();
            let detail_text = event
                .detail
                .as_ref()
                .map(|detail| format!(" {detail}"))
                .unwrap_or_default();
            lines.push(format!(
                "  {}s {}{item_text}{detail_text} path={}",
                format_nanoseconds(event.nanoseconds),
                event.operation,
                event.path
            ));
        }
        lines.join("\n")
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn record_slow_event(&self, state: &mut State, event: SlowEvent) {
        if event.nanoseconds < self.slow_threshold_nanoseconds && state.slow_events.len() >= self.report_limit
        {
            if state
                .slow_events
                .last()
                .is_some_and(|smallest| event.nanoseconds > smallest.nanoseconds)
            {
                state.slow_events.pop();
                insert_slow_event(&mut state.slow_events, event);
            }
            return;
        }
        insert_slow_event(&mut state.slow_events, event);
        state.slow_events.truncate(self.report_limit);
    }
}

fn insert_slow_event(events: &mut Vec<SlowEvent>, event: SlowEvent) {
    let index = events
        .iter()
        .position(|existing| event.nanoseconds > existing.nanoseconds)
        .unwrap_or(events.len());
    events.insert(index, event);
}

/// Most total time first; ties by name.
fn sorted_stats(stats: &HashMap<String, OperationStats>) -> Vec<(&String, OperationStats)> {
    let mut sorted: Vec<(&String, OperationStats)> = stats.iter().map(|(key, value)| (key, *value)).collect();
    sorted.sort_by(|(lhs_key, lhs), (rhs_key, rhs)| {
        rhs.total_nanoseconds
            .cmp(&lhs.total_nanoseconds)
            .then_with(|| swift_string_cmp(lhs_key, rhs_key))
    });
    sorted
}

/// The first three path components (`/a/b/c`), or `/`.
fn path_bucket(path: &str) -> String {
    let components: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).take(3).collect();
    if components.is_empty() {
        return "/".to_owned();
    }
    format!("/{}", components.join("/"))
}

#[allow(clippy::cast_precision_loss)]
fn format_nanoseconds(nanoseconds: u64) -> String {
    format_seconds(nanoseconds as f64 / 1_000_000_000.0)
}

fn format_seconds(seconds: f64) -> String {
    format!("{seconds:.3}")
}

#[allow(clippy::cast_precision_loss, clippy::unnecessary_cast)]
fn seconds(value: libc::timeval) -> f64 {
    value.tv_sec as f64 + value.tv_usec as f64 / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diagnostics(limit: &str, slow: &str) -> ScanDiagnostics {
        let limit = limit.to_owned();
        let slow = slow.to_owned();
        ScanDiagnostics::new(move |key| match key {
            "RADIX_SCAN_DIAGNOSTICS_LIMIT" => Some(limit.clone()),
            "RADIX_SCAN_DIAGNOSTICS_SLOW_MS" => Some(slow.clone()),
            _ => None,
        })
    }

    #[test]
    fn report_orders_operations_buckets_and_slow_events() {
        let diagnostics = diagnostics("2", "1");
        diagnostics.record_elapsed("b.op", "/Users/me/a/b", 3_000_000, Some(4), None);
        diagnostics.record_elapsed("a.op", "/Users/me/x", 3_000_000, None, Some("error=x".into()));
        diagnostics.record_elapsed("c.op", "/", 500_000, None, None);
        diagnostics.record_peak("work_stack.items", 7);
        diagnostics.record_peak("work_stack.items", 3);
        let report = diagnostics.make_report("/Users", 1.5, None);
        let lines: Vec<&str> = report.lines().collect();
        assert_eq!(lines[0], "RADIX_SCAN_DIAGNOSTICS target=/Users elapsed=1.500s");
        assert_eq!(lines[2], "  work_stack.items=7");
        assert_eq!(
            lines[4],
            "  a.op: total=0.003s count=1 avg=0.003s max=0.003s items=0"
        );
        assert_eq!(
            lines[5],
            "  b.op: total=0.003s count=1 avg=0.003s max=0.003s items=4"
        );
        assert_eq!(
            lines[8],
            "  total=0.003s count=1 max=0.003s items=4 path=/Users/me/a"
        );
        assert_eq!(
            lines[9],
            "  total=0.003s count=1 max=0.003s items=0 path=/Users/me/x"
        );
        assert_eq!(lines[10], "RADIX_SCAN_DIAGNOSTICS slow_events");
        assert_eq!(lines[11], "  0.003s b.op items=4 path=/Users/me/a/b");
        assert_eq!(lines[12], "  0.003s a.op error=x path=/Users/me/x");
        assert_eq!(lines.len(), 13);
    }

    #[test]
    fn disabled_without_the_variable() {
        assert!(ScanDiagnostics::make_if_enabled(|_| None).is_none());
    }
}
