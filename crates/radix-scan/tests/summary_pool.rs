//! Port of the pool tests of `ScanEngineTests.swift` and
//! `AtomicSummaryRetryProgressTests.swift`.

mod common;
mod summary_support;

use std::collections::BTreeSet;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::TempDir;
use radix_core::progress::{ScanMetrics, UNOBSERVED_SUMMARY_ESTIMATED_ITEM_COUNT};
use radix_core::record::{FileIdentity, ScanWarning, WarningCategory};
use radix_scan::ScanError;
use radix_scan::metadata::ScanMetadataLoader;
use radix_scan::policy::ScanVolumeBoundaryPolicy;
use radix_scan::summary::listing::{CursorOptions, SummaryCursor};
use radix_scan::summary::parallel::process_pooled_work_item;
use radix_scan::summary::{
    AtomicDirectoryProbeResumeState, AtomicDirectorySummarizer, AtomicDirectorySummary,
    AtomicDirectorySummaryPartial, AtomicDirectorySummaryPool, AtomicSummaryPoolOptions,
    AtomicSummaryPoolRequest, AtomicSummaryProgressKind, AtomicSummaryProgressReporter,
    AtomicSummaryWorkItem, AtomicSummaryWorkerObserver, ProgressSink, SummarizeRequest, SummaryTraversal,
    discarding_progress_sink,
};
use summary_support::{FaultFs, ForcedFailure, RecordingSink, TestClock, matcher, permissions_are_enforced};

fn identity(fs: &FaultFs, path: &str) -> FileIdentity {
    ScanMetadataLoader::new().file_system_identity(fs, path).unwrap()
}

fn pool_with_interval(
    fs: &Arc<FaultFs>,
    worker_limit: usize,
    interval: Duration,
) -> AtomicDirectorySummaryPool<FaultFs> {
    AtomicDirectorySummaryPool::with_options(
        Arc::clone(fs),
        worker_limit,
        AtomicSummaryPoolOptions {
            progress_emission_interval: interval,
            ..AtomicSummaryPoolOptions::default()
        },
    )
}

fn request(path: &str, root: &str, patterns: &[&str]) -> AtomicSummaryPoolRequest<FaultFs> {
    AtomicSummaryPoolRequest::new(path, path, matcher(patterns, root), ScanMetadataLoader::new())
}

fn duplicate_by_owner(summary: &AtomicDirectorySummary) -> std::collections::HashMap<String, i64> {
    summary
        .shared_allocation_accumulator
        .duplicate_allocated_size_by_owner(radix_core::cancel::never)
        .unwrap()
}

/// Swift `warningSemantics`.
fn warning_semantics(warnings: &[ScanWarning]) -> BTreeSet<String> {
    warnings
        .iter()
        .map(|warning| format!("{}|{:?}|{}", warning.path, warning.category, warning.message))
        .collect()
}

fn write(path: &str, byte: u8, count: usize) {
    std::fs::write(path, vec![byte; count]).unwrap();
}

#[test]
fn pooled_package_summary_stops_at_volume_boundary() {
    let package = TempDir::new("pool-package-boundary");
    let boundary = package.join("Mounted");
    std::fs::create_dir(&boundary).unwrap();
    write(&package.join("local.bin"), 0x11, 7);
    write(&format!("{boundary}/foreign.bin"), 0x22, 13);
    let fs = FaultFs::new();
    let root_identity = identity(&fs, package.str());
    let device = root_identity.file_system_device_id().unwrap();
    let policy = Arc::new(ScanVolumeBoundaryPolicy::resolve(
        package.str(),
        Some(device ^ 1),
        &[],
    ));
    let pool = Arc::new(pool_with_interval(&fs, 2, Duration::ZERO));
    let summarizer = AtomicDirectorySummarizer::new(ScanMetadataLoader::new(), Arc::clone(&pool))
        .with_volume_boundary_policy(policy);
    let mut request = SummarizeRequest::new(
        package.str(),
        package.str(),
        true,
        matcher(&[], package.str()),
        discarding_progress_sink(),
    );
    request.progress_weight = 1.0;
    request.progress_kind = AtomicSummaryProgressKind::Package;
    request.expected_root_identity = Some(root_identity);
    let summary = summarizer.summarize(request).unwrap();
    pool.finish();

    assert_eq!(summary.descendant_file_count, 1);
    assert_eq!(summary.logical_size, 7);
    assert_eq!(summary.warnings.len(), 1);
    assert_eq!(summary.warnings[0].path, boundary);
    assert_eq!(summary.warnings[0].category, WarningCategory::FileSystem);
}

#[test]
fn pooled_foundation_restart_matches_pooled_summary() {
    let root = TempDir::new("pool-restart-matches");
    let nested = root.join("Nested");
    let package = root.join("Payload.app/Contents");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir_all(&package).unwrap();
    let original = root.join("original.bin");
    write(&original, 0x11, 64);
    std::fs::hard_link(&original, format!("{nested}/linked.bin")).unwrap();
    write(&format!("{package}/asset.bin"), 0x22, 32);
    write(&root.join(".hidden.bin"), 0x33, 16);
    write(&format!("{nested}/ignored.tmp"), 0x44, 8);
    std::os::unix::fs::symlink(&original, root.join("alias.bin")).unwrap();

    let fs = FaultFs::new();
    let root_identity = identity(&fs, root.str());
    let pool = pool_with_interval(&fs, 3, Duration::ZERO);
    let make_request = || {
        let mut request = request(root.str(), root.str(), &["*.tmp"]);
        request.expected_root_identity = Some(root_identity.clone());
        request.include_hidden_files = false;
        request.progress_weight = 1.0;
        request
    };
    let reference = pool.summarize(make_request()).unwrap();

    fs.arm_once(root.str(), ForcedFailure::unavailable(0));
    let loader = ScanMetadataLoader::new();
    let cursor = SummaryCursor::open(
        &fs,
        &loader,
        root.str(),
        CursorOptions {
            include_hidden_files: false,
            ..CursorOptions::default()
        },
        &mut common::never,
    )
    .unwrap();
    let mut restarted_request = make_request();
    restarted_request.resume_state = Some(AtomicDirectoryProbeResumeState::new(
        AtomicDirectorySummaryPartial::default(),
        vec![
            AtomicSummaryWorkItem::new(root.str(), false, root.str())
                .with_expected_identity(Some(root_identity.clone()))
                .with_cursor(cursor)
                .requiring_root_restart_on_fallback(),
        ],
        0,
    ));
    let restarted = pool.summarize(restarted_request).unwrap();
    pool.finish();

    assert_eq!(restarted.allocated_size, reference.allocated_size);
    assert_eq!(restarted.logical_size, reference.logical_size);
    assert_eq!(restarted.descendant_file_count, reference.descendant_file_count);
    assert_eq!(restarted.visited_item_count, reference.visited_item_count);
    assert_eq!(restarted.is_accessible, reference.is_accessible);
    assert_eq!(
        warning_semantics(&restarted.warnings),
        warning_semantics(&reference.warnings)
    );
    assert_eq!(duplicate_by_owner(&restarted), duplicate_by_owner(&reference));
}

#[test]
fn late_native_fallback_preserves_original_root_identity() {
    let parent = TempDir::new("pool-late-fallback");
    let root = parent.join("Root");
    let moved = parent.join("Moved");
    std::fs::create_dir(&root).unwrap();
    for index in 0..128_u8 {
        write(&format!("{root}/payload-{index}.bin"), index, 1);
    }
    let fs = FaultFs::new();
    let original_identity = identity(&fs, &root);
    fs.arm_once(&root, ForcedFailure::unavailable(1));
    let loader = ScanMetadataLoader::new();
    let cursor =
        SummaryCursor::open(&fs, &loader, &root, CursorOptions::default(), &mut common::never).unwrap();
    std::fs::rename(&root, &moved).unwrap();
    std::fs::create_dir(&root).unwrap();
    write(&format!("{root}/foreign.bin"), 0xFF, 1);

    let pool = pool_with_interval(&fs, 1, Duration::ZERO);
    let mut summary_request = request(&root, &root, &[]);
    summary_request.expected_root_identity = Some(original_identity.clone());
    summary_request.treat_packages_as_directories = true;
    summary_request.progress_weight = 1.0;
    summary_request.resume_state = Some(AtomicDirectoryProbeResumeState::new(
        AtomicDirectorySummaryPartial::default(),
        vec![
            AtomicSummaryWorkItem::new(&root, true, &root)
                .with_expected_identity(Some(original_identity))
                .with_cursor(cursor)
                .requiring_root_restart_on_fallback(),
        ],
        0,
    ));
    let summary = pool.summarize(summary_request).unwrap();
    pool.finish();

    assert_eq!(summary.descendant_file_count, 0);
    assert_eq!(summary.logical_size, 0);
    assert!(
        summary
            .warnings
            .iter()
            .any(|warning| warning.path == root && warning.category == WarningCategory::FileSystem)
    );
}

fn clock_pool(
    fs: &Arc<FaultFs>,
    interval: Duration,
    clock: &Arc<TestClock>,
) -> AtomicDirectorySummaryPool<FaultFs> {
    let clock = Arc::clone(clock);
    AtomicDirectorySummaryPool::with_options(
        Arc::clone(fs),
        1,
        AtomicSummaryPoolOptions {
            progress_emission_interval: interval,
            progress_now: Arc::new(move || clock.now()),
            ..AtomicSummaryPoolOptions::default()
        },
    )
}

fn is_monotonic(publications: &[ScanMetrics]) -> bool {
    publications
        .windows(2)
        .all(|pair| pair[0].progress_fraction <= pair[1].progress_fraction)
}

#[test]
fn summary_progress_throttle_publishes_only_when_due_or_forced() {
    let fs = FaultFs::new();
    let clock = TestClock::new();
    let pool = clock_pool(&fs, Duration::from_secs(1), &clock);
    let recorder = RecordingSink::default();
    let sink = recorder.sink();
    let metrics = |fraction: f64, count: i64| ScanMetrics {
        progress_fraction: fraction,
        completed_package_summary_count: count,
        ..ScanMetrics::default()
    };

    pool.update_progress(&metrics(0.6, 1), &sink, Some("/first"), false);
    pool.update_progress(&metrics(0.2, 2), &sink, Some("/throttled"), false);
    clock.advance(Duration::from_secs(1));
    pool.report_current_path("/due", &sink);
    pool.report_current_path("/throttled-again", &sink);
    pool.update_progress(&metrics(0.1, 3), &sink, Some("/forced"), true);
    pool.finish();

    let publications = recorder.publications();
    let paths: Vec<&str> = publications
        .iter()
        .map(|metrics| metrics.current_path.as_str())
        .collect();
    assert_eq!(paths, ["/first", "/due", "/forced"]);
    let counts: Vec<i64> = publications
        .iter()
        .map(|metrics| metrics.completed_package_summary_count)
        .collect();
    assert_eq!(counts, [1, 2, 3]);
    assert!(is_monotonic(&publications));
}

#[test]
fn summary_completion_publishes_before_committed_base_within_throttle_interval() {
    let root = TempDir::new("pool-completion-publication");
    write(&root.join("payload.bin"), 0x11, 1);
    let fs = FaultFs::new();
    let clock = TestClock::new();
    let pool = clock_pool(&fs, Duration::from_secs(60), &clock);
    let recorder = RecordingSink::default();
    let sink = recorder.sink();
    let mut queued = ScanMetrics {
        discovered_items: 1,
        pending_package_summary_count: 1,
        ..ScanMetrics::default()
    };
    queued.recalculate_progress(false);
    pool.update_progress(&queued, &sink, Some("/queued"), false);

    let mut summary_request = request(root.str(), root.str(), &[]);
    summary_request.treat_packages_as_directories = true;
    summary_request.progress_weight = 1.0;
    summary_request.progress_kind = AtomicSummaryProgressKind::Package;
    summary_request.metrics = queued.clone();
    summary_request.progress_sink = Arc::clone(&sink);
    let completed = pool.summarize(summary_request).unwrap();

    let mut committed = queued;
    committed.pending_package_summary_count = 0;
    committed.completed_package_summary_count = 1;
    committed.completed_package_summary_visited_item_count = completed.visited_item_count;
    committed.completed_summary_additional_visited_item_count = completed.visited_item_count;
    committed.completed_items = 1;
    committed.completed_traversal_weight = 1.0;
    committed.recalculate_progress(false);
    pool.update_progress(&committed, &sink, Some("/committed"), true);
    pool.finish();

    let publications = recorder.publications();
    assert_eq!(completed.descendant_file_count, 1);
    assert_eq!(publications.len(), 3);
    assert_eq!(publications[0].current_path, "/queued");
    assert_eq!(publications[1].active_atomic_summary_count, 1);
    assert!((publications[1].atomic_summary_completed_traversal_weight - 1.0).abs() < f64::EPSILON);
    assert_eq!(
        publications[1].atomic_summary_visited_items,
        completed.visited_item_count
    );
    assert_eq!(publications[2].current_path, "/committed");
    assert_eq!(publications[2].active_atomic_summary_count, 0);
    assert_eq!(publications[2].atomic_summary_visited_items, 0);
    assert_eq!(publications[2].completed_package_summary_count, 1);
    assert!(is_monotonic(&publications));
}

#[test]
fn summary_path_reporting_preserves_canonical_base_metrics() {
    let fs = FaultFs::new();
    let pool = pool_with_interval(&fs, 1, Duration::ZERO);
    let recorder = RecordingSink::default();
    let sink = recorder.sink();
    let canonical = ScanMetrics {
        completed_package_summary_count: 1,
        completed_package_summary_visited_item_count: 400,
        completed_summary_additional_visited_item_count: 400,
        completed_traversal_weight: 0.4,
        ..ScanMetrics::default()
    };
    pool.update_progress(&canonical, &sink, None, false);
    pool.report_current_path("/newer/worker/path", &sink);
    pool.finish();

    let publications = recorder.publications();
    assert_eq!(publications.len(), 2);
    assert!(
        publications
            .iter()
            .all(|metrics| metrics.completed_package_summary_count == 1)
    );
    assert!(
        publications
            .iter()
            .all(|metrics| metrics.completed_summary_additional_visited_item_count == 400)
    );
    assert_eq!(publications.last().unwrap().current_path, "/newer/worker/path");
}

/// Swift `AtomicSummaryWorkerLifecycleProbe`.
#[derive(Debug, Default)]
struct LifecycleProbe {
    state: Mutex<LifecycleState>,
}

#[derive(Debug, Default)]
struct LifecycleState {
    active: usize,
    events: Vec<&'static str>,
}

impl LifecycleProbe {
    fn observer(self: &Arc<Self>) -> AtomicSummaryWorkerObserver {
        let started = Arc::clone(self);
        let finished = Arc::clone(self);
        let shutdown = Arc::clone(self);
        AtomicSummaryWorkerObserver::new(
            move |_, _| {
                let mut state = started.state.lock().unwrap();
                state.active += 1;
                state.events.push("started");
            },
            move |_, _| {
                let mut state = finished.state.lock().unwrap();
                state.active = state.active.saturating_sub(1);
                state.events.push("finished");
            },
        )
        .with_shutdown(move || shutdown.state.lock().unwrap().events.push("shutdown"))
    }
}

#[test]
fn summary_fallback_advances_progress_generation_before_restarted_lease() {
    let root = TempDir::new("pool-fallback-generation");
    for index in 0..128_u8 {
        write(&root.join(&format!("payload-{index}.dat")), index, 1);
    }
    let fs = FaultFs::new();
    fs.arm_once(root.str(), ForcedFailure::unavailable(0));
    let loader = ScanMetadataLoader::new();
    let cursor = SummaryCursor::open(
        &fs,
        &loader,
        root.str(),
        CursorOptions::default(),
        &mut common::never,
    )
    .unwrap();
    let resume_state = AtomicDirectoryProbeResumeState::new(
        AtomicDirectorySummaryPartial::default(),
        vec![
            AtomicSummaryWorkItem::new(root.str(), true, root.str())
                .with_cursor(cursor)
                .requiring_root_restart_on_fallback(),
        ],
        0,
    );
    let lifecycle = Arc::new(LifecycleProbe::default());
    let pool = AtomicDirectorySummaryPool::with_options(
        Arc::clone(&fs),
        1,
        AtomicSummaryPoolOptions {
            worker_observer: Some(lifecycle.observer()),
            progress_emission_interval: Duration::ZERO,
            ..AtomicSummaryPoolOptions::default()
        },
    );
    let recorder = RecordingSink::default();
    let sink = recorder.sink();
    let base = ScanMetrics {
        discovered_items: 1,
        enumerated_directory_count: 1,
        pending_package_summary_count: 1,
        ..ScanMetrics::default()
    };
    pool.update_progress(&base, &sink, None, false);

    let mut summary_request = request(root.str(), root.str(), &[]);
    summary_request.treat_packages_as_directories = true;
    summary_request.progress_weight = 1.0;
    summary_request.progress_kind = AtomicSummaryProgressKind::Package;
    summary_request.metrics = base;
    summary_request.progress_sink = Arc::clone(&sink);
    summary_request.resume_state = Some(resume_state);
    let summary = pool.summarize(summary_request).unwrap();
    pool.finish();
    pool.finish();

    assert_eq!(summary.descendant_file_count, 128);
    let publications = recorder.publications();
    let first_restarted_visit = publications
        .iter()
        .find(|metrics| {
            metrics.atomic_summary_visited_items == 1 && metrics.active_package_summary_count == 1
        })
        .expect("a restarted visit");
    assert_eq!(
        first_restarted_visit.atomic_summary_estimated_remaining_items,
        UNOBSERVED_SUMMARY_ESTIMATED_ITEM_COUNT
    );
    let state = lifecycle.state.lock().unwrap();
    assert_eq!(state.active, 0);
    assert_eq!(
        state.events.iter().filter(|event| **event == "shutdown").count(),
        1
    );
    assert_eq!(state.events.last(), Some(&"shutdown"));
}

#[test]
fn pooled_summary_preserves_root_accessibility_and_errors() {
    let root = TempDir::new("pool-root-accessibility");
    let mut states = vec!["readable", "missing"];
    if permissions_are_enforced(root.str()) {
        states.push("unreadable");
    }
    for state in states {
        use std::os::unix::fs::PermissionsExt;
        let package = root.join(&format!("{state}.app"));
        if state != "missing" {
            std::fs::create_dir(&package).unwrap();
        }
        if state == "unreadable" {
            std::fs::set_permissions(&package, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let fs = FaultFs::new();
        let pool = Arc::new(AtomicDirectorySummaryPool::new(Arc::clone(&fs), 1));
        let summarizer = AtomicDirectorySummarizer::new(ScanMetadataLoader::new(), Arc::clone(&pool));
        let mut request = SummarizeRequest::new(
            &package,
            &package,
            true,
            matcher(&[], &package),
            discarding_progress_sink(),
        );
        request.progress_kind = AtomicSummaryProgressKind::Package;
        let summary = summarizer.summarize(request).unwrap();
        pool.finish();
        if state == "unreadable" {
            std::fs::set_permissions(&package, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        assert_eq!(summary.is_accessible, state == "readable", "{state}");
        assert_eq!(summary.warnings.is_empty(), state == "readable", "{state}");
        assert!(
            summary.warnings.iter().all(|warning| warning.path == package),
            "{state}"
        );
        assert_eq!(summary.descendant_file_count, 0, "{state}");
        assert_eq!(summary.allocated_size, 0, "{state}");
    }
}

#[test]
fn root_foundation_retry_resets_nonzero_probe_visits_and_keeps_fraction_monotonic() {
    let root = TempDir::new("pool-root-retry");
    for index in 0..2_048 {
        write(&root.join(&format!("payload-{index}.bin")), 0x11, 7);
    }
    let fs = FaultFs::new();
    let loader = ScanMetadataLoader::new();
    let root_identity = identity(&fs, root.str());
    let exclusion_matcher = matcher(&[], root.str());
    fs.arm_once(root.str(), ForcedFailure::unavailable(2));
    let mut cursor = SummaryCursor::open(
        &fs,
        &loader,
        root.str(),
        CursorOptions {
            expected_identity: Some(&root_identity),
            ..CursorOptions::default()
        },
        &mut common::never,
    )
    .unwrap();
    let probe_batch = cursor.next_batch(&mut common::never).unwrap().unwrap();
    assert!(probe_batch.enumerated_item_count > 0);
    assert!(probe_batch.enumerated_item_count < 2_048);
    let traversal = SummaryTraversal {
        fs: &fs,
        include_hidden_files: true,
        exclusion_matcher: &exclusion_matcher,
        metadata_loader: &loader,
    };
    let probe = process_pooled_work_item(
        &traversal,
        AtomicSummaryWorkItem::new(root.str(), true, root.str())
            .with_expected_identity(Some(root_identity.clone()))
            .with_buffered_entries(probe_batch.entries.clone()),
        &mut common::never,
        &mut AtomicSummaryProgressReporter::discarding(),
        false,
    )
    .unwrap();
    let seeded_visits = probe.partial.visited_item_count;
    assert_eq!(
        seeded_visits,
        i64::try_from(probe_batch.enumerated_item_count).unwrap()
    );

    let recorder = RecordingSink::default();
    let sink: ProgressSink = recorder.sink();
    let base = ScanMetrics {
        discovered_items: 1,
        enumerated_directory_count: 1,
        ..ScanMetrics::default()
    };
    let pool = pool_with_interval(&fs, 1, Duration::ZERO);
    pool.update_progress(&base, &sink, None, false);
    let mut summary_request = request(root.str(), root.str(), &[]);
    summary_request.expected_root_identity = Some(root_identity.clone());
    summary_request.treat_packages_as_directories = true;
    summary_request.progress_weight = 1.0;
    summary_request.metrics = base;
    summary_request.progress_sink = Arc::clone(&sink);
    summary_request.resume_state = Some(AtomicDirectoryProbeResumeState::new(
        probe.partial,
        vec![
            AtomicSummaryWorkItem::new(root.str(), true, root.str())
                .with_expected_identity(Some(root_identity))
                .with_cursor(cursor)
                .requiring_root_restart_on_fallback(),
        ],
        seeded_visits,
    ));
    let finished = pool.summarize(summary_request).unwrap();
    pool.finish();
    let progress = recorder.publications();

    assert_eq!(finished.descendant_file_count, 2_048);
    assert_eq!(finished.logical_size, 14_336);
    assert_eq!(finished.visited_item_count, 2_048);
    assert!(finished.is_accessible);
    assert!(finished.warnings.is_empty());
    let restarted_index = progress
        .iter()
        .position(|metrics| {
            metrics.active_atomic_summary_count == 1 && metrics.atomic_summary_visited_items == 0
        })
        .expect("a restart publication");
    assert!(
        progress[..restarted_index]
            .iter()
            .any(|metrics| metrics.atomic_summary_visited_items > seeded_visits)
    );
    let restarted_visit = progress[restarted_index + 1..]
        .iter()
        .find(|metrics| metrics.atomic_summary_visited_items > 0)
        .expect("a restarted visit");
    assert_eq!(restarted_visit.atomic_summary_visited_items, 1);
    assert_eq!(progress.last().unwrap().atomic_summary_visited_items, 2_048);
    assert!(is_monotonic(&progress));
}

#[test]
fn root_foundation_retry_completes_while_other_workers_hold_probe_cursors() {
    let directory_count = 40;
    let files_per_directory = 20;
    let root = TempDir::new("pool-fan-out");
    for directory in 0..directory_count {
        let path = root.join(&format!("d{directory}"));
        std::fs::create_dir(&path).unwrap();
        for file in 0..files_per_directory {
            write(&format!("{path}/f{file}"), 0x11, 1);
        }
    }
    let fs = FaultFs::new();
    let loader = ScanMetadataLoader::new();
    let root_identity = identity(&fs, root.str());

    for _ in 0..10 {
        let mut work_items = Vec::new();
        for index in 0..directory_count {
            let path = root.join(&format!("d{index}"));
            if index == directory_count - 1 {
                fs.arm_once(&path, ForcedFailure::unavailable(0));
            }
            let cursor =
                SummaryCursor::open(&fs, &loader, &path, CursorOptions::default(), &mut common::never)
                    .unwrap();
            work_items.push(
                AtomicSummaryWorkItem::new(&path, true, root.str())
                    .with_cursor(cursor)
                    .requiring_root_restart_on_fallback(),
            );
        }
        let pool = Arc::new(pool_with_interval(&fs, 4, Duration::ZERO));
        let mut summary_request = request(root.str(), root.str(), &[]);
        summary_request.expected_root_identity = Some(root_identity.clone());
        summary_request.treat_packages_as_directories = true;
        summary_request.progress_weight = 1.0;
        summary_request.resume_state = Some(AtomicDirectoryProbeResumeState::new(
            AtomicDirectorySummaryPartial::default(),
            work_items,
            0,
        ));

        let (sender, receiver) = mpsc::channel();
        let ticket = pool.submit(summary_request);
        let waiter = std::thread::spawn(move || {
            let _ = sender.send(ticket.wait());
        });
        let summary = receiver.recv_timeout(Duration::from_secs(5));
        pool.cancel_and_finish(ScanError::Cancelled);
        waiter.join().unwrap();
        let summary = summary
            .expect("Summary did not finish after a root restart")
            .unwrap();
        assert_eq!(
            summary.descendant_file_count,
            directory_count * files_per_directory
        );
    }
}

#[test]
fn cancelled_request_fails_queued_job_and_closed_pool_rejects_jobs() {
    let root = TempDir::new("pool-cancel");
    write(&root.join("payload.bin"), 0x11, 1);
    let fs = FaultFs::new();
    let pool = pool_with_interval(&fs, 1, Duration::ZERO);

    let mut cancelled = request(root.str(), root.str(), &[]);
    cancelled.cancellation_check = Arc::new(|| Err(radix_core::Cancelled));
    assert!(matches!(pool.summarize(cancelled), Err(ScanError::Cancelled)));

    pool.finish();
    let late = pool.summarize(request(root.str(), root.str(), &[]));
    assert!(matches!(late, Err(ScanError::Cancelled)));
}

/// The pool-level half of Swift's
/// `testCancellingDescriptorRelativeScanClosesInFlightAndRetainedLeases`:
/// at most `worker_limit` items run at once, and a cancelled request fails
/// its job while workers are busy.
#[test]
fn pool_bounds_active_workers_and_cancels_waiting_jobs() {
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct Gate {
        state: Mutex<(usize, usize, bool)>,
        changed: Condvar,
    }

    let root = TempDir::new("pool-bounds");
    let packages: Vec<String> = (0..4)
        .map(|index| {
            let package = root.join(&format!("Package-{index:02}.app"));
            std::fs::create_dir(&package).unwrap();
            for file in 0..3 {
                write(&format!("{package}/payload-{file}.dat"), 0x11, file + 1);
            }
            package
        })
        .collect();
    let gate = Arc::new(Gate::default());
    let started = Arc::clone(&gate);
    let finished = Arc::clone(&gate);
    let observer = AtomicSummaryWorkerObserver::new(
        move |_, _| {
            let mut state = started.state.lock().unwrap();
            state.0 += 1;
            state.1 = state.1.max(state.0);
            started.changed.notify_all();
            while !state.2 {
                state = started.changed.wait(state).unwrap();
            }
        },
        move |_, _| {
            finished.state.lock().unwrap().0 -= 1;
        },
    );
    let fs = FaultFs::new();
    let pool = AtomicDirectorySummaryPool::with_options(
        Arc::clone(&fs),
        2,
        AtomicSummaryPoolOptions {
            worker_observer: Some(observer),
            progress_emission_interval: Duration::ZERO,
            ..AtomicSummaryPoolOptions::default()
        },
    );
    let cancel_last = Arc::new(AtomicBool::new(false));
    let tickets: Vec<_> = packages
        .iter()
        .enumerate()
        .map(|(index, package)| {
            let mut package_request = request(package, package, &[]);
            package_request.treat_packages_as_directories = true;
            package_request.progress_kind = AtomicSummaryProgressKind::Package;
            if index == 3 {
                let cancel_last = Arc::clone(&cancel_last);
                package_request.cancellation_check = Arc::new(move || {
                    if cancel_last.load(Ordering::SeqCst) {
                        Err(radix_core::Cancelled)
                    } else {
                        Ok(())
                    }
                });
            }
            pool.submit(package_request)
        })
        .collect();

    {
        let mut state = gate.state.lock().unwrap();
        while state.0 < 2 {
            state = gate.changed.wait(state).unwrap();
        }
        assert_eq!(state.1, 2);
    }
    cancel_last.store(true, Ordering::SeqCst);
    let mut tickets = tickets.into_iter();
    let first_three: Vec<_> = tickets.by_ref().take(3).collect();
    let last = tickets.next().unwrap();
    assert!(matches!(last.wait(), Err(ScanError::Cancelled)));
    {
        let mut state = gate.state.lock().unwrap();
        state.2 = true;
        gate.changed.notify_all();
    }
    for ticket in first_three {
        assert_eq!(ticket.wait().unwrap().descendant_file_count, 3);
    }
    pool.finish();
    assert_eq!(gate.state.lock().unwrap().1, 2);
}
