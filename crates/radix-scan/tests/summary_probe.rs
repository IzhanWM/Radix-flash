//! Port of `AtomicProbeReplayTests.swift` and the probe and gate tests of
//! `ScanEngineTests.swift` that call the summarizer directly.

mod common;
mod summary_support;

use std::sync::Arc;

use common::TempDir;
use radix_core::Cancelled;
use radix_core::exclusion::ScanExclusionMatcher;
use radix_core::progress::ScanMetrics;
use radix_core::record::FileNodeRecord;
use radix_core::text::swift_string_cmp;
use radix_fs::ChildName;
use radix_scan::diagnostics::ScanDiagnostics;
use radix_scan::entry::{AtomicDirectoryProbeListing, DirectoryEntry};
use radix_scan::metadata::{NodeMetadata, NodeMetadataSpec, ScanMetadataLoader};
use radix_scan::policy::ScanVolumeBoundaryPolicy;
use radix_scan::summary::listing::{CursorOptions, ListingError, SummaryCursor, directory_entries};
use radix_scan::summary::probe::{AtomicProbeRequest, immediate_children_suggest_atomic_directory};
use radix_scan::summary::{
    AtomicDirectoryProbeOutcome, AtomicDirectorySummarizer, AtomicDirectorySummaryPool,
    AtomicSummaryDecisionRequest, ScanEmissionState, SummarizeRequest, SummaryProgressContext,
    discarding_progress_sink, never_cancelled,
};
use summary_support::{CancellationProbe, FaultFs, ForcedFailure, make_probe_files, matcher};

struct ProbeOptions<'a> {
    replay_entry_limit: usize,
    forced_failure: Option<ForcedFailure>,
    check: Option<Arc<CancellationProbe>>,
    ordered_child_names: Option<&'a [&'a str]>,
    root_entries: Option<Vec<DirectoryEntry>>,
    exclusion_matcher: Option<Arc<ScanExclusionMatcher>>,
    max_average_file_size: i64,
    is_node_dependency_layout: bool,
    diagnostics: Option<Arc<ScanDiagnostics>>,
}

impl Default for ProbeOptions<'_> {
    fn default() -> Self {
        Self {
            replay_entry_limit: AtomicDirectoryProbeListing::RETAINED_ENTRY_LIMIT,
            forced_failure: None,
            check: None,
            ordered_child_names: None,
            root_entries: None,
            exclusion_matcher: None,
            max_average_file_size: 1,
            is_node_dependency_layout: true,
            diagnostics: None,
        }
    }
}

fn list_root(
    fs: &Arc<FaultFs>,
    loader: &ScanMetadataLoader,
    path: &str,
    include_hidden_files: bool,
) -> Vec<DirectoryEntry> {
    let options = CursorOptions {
        include_hidden_files,
        ..CursorOptions::default()
    };
    directory_entries(fs, loader, path, options, &mut common::never)
        .unwrap()
        .unwrap()
        .entries
}

/// Swift's `probe(at:minFileCount:...)` helper.
fn probe(
    fs: &Arc<FaultFs>,
    root: &str,
    min_file_count: i64,
    options: ProbeOptions<'_>,
) -> Result<AtomicDirectoryProbeOutcome<FaultFs>, Cancelled> {
    let loader = ScanMetadataLoader::new().with_diagnostics(options.diagnostics.clone());
    let root_metadata = loader.metadata(fs.as_ref(), root, false).unwrap();
    let mut root_entries = options
        .root_entries
        .unwrap_or_else(|| list_root(fs, &loader, root, true));
    if let Some(order) = options.ordered_child_names {
        let rank = |entry: &DirectoryEntry| order.iter().position(|name| *name == entry.name()).unwrap();
        root_entries.sort_by_key(rank);
    }
    let pool = Arc::new(AtomicDirectorySummaryPool::new(Arc::clone(fs), 1));
    let summarizer = AtomicDirectorySummarizer::new(loader, pool).with_diagnostics(options.diagnostics);
    let exclusion_matcher = options.exclusion_matcher.unwrap_or_else(|| matcher(&[], root));
    let request = AtomicProbeRequest {
        path: root,
        root_entries: &root_entries,
        root_metadata: &root_metadata,
        include_hidden_files: true,
        treat_packages_as_directories: false,
        is_node_dependency_layout: options.is_node_dependency_layout,
        min_file_count,
        max_average_file_size: options.max_average_file_size,
        exclusion_matcher: &exclusion_matcher,
        replay_entry_limit: options.replay_entry_limit,
    };
    let mut metrics = ScanMetrics::default();
    let mut emission_state = ScanEmissionState::default();
    let sink = discarding_progress_sink();
    let mut progress = SummaryProgressContext {
        metrics: &mut metrics,
        emission_state: &mut emission_state,
        sink: &sink,
    };
    fs.set_global_failure(options.forced_failure);
    let result = match &options.check {
        Some(probe) => {
            summarizer.descendant_atomic_probe_profile(&request, &mut || probe.check(), &mut progress)
        }
        None => summarizer.descendant_atomic_probe_profile(&request, &mut common::never, &mut progress),
    };
    fs.set_global_failure(None);
    result
}

/// Swift `walkProbeReplay`: walks the tree, reusing the outcome's listings.
fn walk_probe_replay(
    fs: &Arc<FaultFs>,
    root: &str,
    outcome: &AtomicDirectoryProbeOutcome<FaultFs>,
) -> (Vec<FileNodeRecord>, usize) {
    let loader = ScanMetadataLoader::new();
    let mut pending = list_root(fs, &loader, root, true);
    let mut nodes = Vec::new();
    let mut native_reopens = 0;
    while let Some(entry) = pending.pop() {
        let metadata = entry.metadata.clone().unwrap();
        nodes.push(metadata.file_node(entry.path()));
        if !metadata.is_directory {
            continue;
        }
        if let Some(listing) = outcome.reusable_directory_listings.get(entry.path()) {
            pending.extend(listing.entries.iter().cloned());
        } else {
            native_reopens += 1;
            pending.extend(list_root(fs, &loader, entry.path(), true));
        }
    }
    nodes.sort_by(|lhs, rhs| swift_string_cmp(&lhs.id, &rhs.id));
    (nodes, native_reopens)
}

fn files(nodes: &[FileNodeRecord]) -> impl Iterator<Item = &FileNodeRecord> {
    nodes.iter().filter(|node| !node.is_directory)
}

fn native_cursor_open_count(diagnostics: &ScanDiagnostics, root: &str) -> usize {
    let report = diagnostics.make_report(root, 0.0, None);
    let line = report
        .lines()
        .find(|line| line.contains("bulk.cursor.open: "))
        .expect("a cursor-open line");
    let count = line
        .split(' ')
        .find_map(|field| field.strip_prefix("count="))
        .expect("a count field");
    count.parse().unwrap()
}

#[test]
fn directory_only_probe_stops_at_bounded_directory_budget() {
    for force_fallback in [false, true] {
        for (minimum_file_count, directory_limit) in [(3, 64), (1_024, 256), (4_096, 512)] {
            let root = TempDir::new("probe-budget");
            for index in 0..=directory_limit {
                std::fs::create_dir(root.join(&format!("empty-{index}"))).unwrap();
            }
            let fs = FaultFs::new();
            let outcome = probe(
                &fs,
                root.str(),
                minimum_file_count,
                ProbeOptions {
                    forced_failure: force_fallback.then(|| ForcedFailure::unavailable(0)),
                    is_node_dependency_layout: false,
                    ..ProbeOptions::default()
                },
            )
            .unwrap();
            let label = format!("fallback={force_fallback} min={minimum_file_count}");
            assert_eq!(
                outcome.profile.observed_directory_count, directory_limit,
                "{label}"
            );
            assert_eq!(outcome.profile.observed_file_count, 0, "{label}");
            assert_eq!(outcome.visited_item_count, directory_limit, "{label}");
            assert!(outcome.resume_state.is_none(), "{label}");
            assert!(!outcome.fully_exhausted, "{label}");
        }
    }
}

#[test]
fn directory_only_probe_visits_every_directory_below_budget() {
    for force_fallback in [false, true] {
        let root = TempDir::new("probe-below-budget");
        for index in 0..63 {
            std::fs::create_dir(root.join(&format!("empty-{index}"))).unwrap();
        }
        let fs = FaultFs::new();
        let outcome = probe(
            &fs,
            root.str(),
            3,
            ProbeOptions {
                forced_failure: force_fallback.then(|| ForcedFailure::unavailable(0)),
                is_node_dependency_layout: false,
                ..ProbeOptions::default()
            },
        )
        .unwrap();
        assert_eq!(outcome.profile.observed_directory_count, 63);
        assert_eq!(outcome.profile.observed_file_count, 0);
        assert_eq!(outcome.visited_item_count, 63);
        assert!(outcome.resume_state.is_none());
    }
}

#[test]
fn bulk_probe_failure_falls_back_without_replay_state() {
    let root = TempDir::new("probe-fallback");
    make_probe_files(&root.join("files"), 3);
    let fs = FaultFs::new();
    let outcome = probe(
        &fs,
        root.str(),
        2,
        ProbeOptions {
            forced_failure: Some(ForcedFailure::unavailable(0)),
            max_average_file_size: 256,
            ..ProbeOptions::default()
        },
    )
    .unwrap();
    assert_eq!(outcome.profile.observed_directory_count, 1);
    assert_eq!(outcome.profile.observed_file_count, 2);
    assert_eq!(outcome.profile.total_sampled_logical_size, 256);
    assert_eq!(outcome.visited_item_count, 3);
    assert!(outcome.resume_state.is_none());
    assert!(outcome.reusable_directory_listings.is_empty());
}

#[test]
fn threshold_rejection_reuses_whole_multi_batch_directory() {
    let root = TempDir::new("probe-wide");
    let child = root.join("wide");
    make_probe_files(&child, 1_600);
    let fs = FaultFs::new();
    let outcome = probe(&fs, root.str(), 3, ProbeOptions::default()).unwrap();

    assert!(outcome.resume_state.is_none());
    assert_eq!(outcome.profile.observed_file_count, 3);
    assert_eq!(outcome.visited_item_count, 4);
    assert!(!outcome.fully_exhausted);
    let listing = &outcome.reusable_directory_listings[&child];
    assert_eq!(listing.entries.len(), 1_600);
    assert_eq!(listing.enumerated_item_count, 1_600);
    let logical: i64 = listing
        .entries
        .iter()
        .map(|entry| {
            entry
                .metadata
                .as_ref()
                .map_or(0, |metadata| metadata.logical_size)
        })
        .sum();
    assert_eq!(logical, 204_800);

    let reference = probe(
        &fs,
        root.str(),
        3,
        ProbeOptions {
            replay_entry_limit: 0,
            ..ProbeOptions::default()
        },
    )
    .unwrap();
    let (replayed, replayed_reopens) = walk_probe_replay(&fs, root.str(), &outcome);
    let (restarted, restarted_reopens) = walk_probe_replay(&fs, root.str(), &reference);
    assert_eq!(replayed, restarted);
    assert_eq!(replayed_reopens, 0);
    assert_eq!(restarted_reopens, 1);
}

#[test]
fn rejection_seals_ancestors_and_keeps_completed_sibling_without_opening_tail() {
    let root = TempDir::new("probe-seal");
    let completed = root.join("completed");
    let branch = root.join("branch");
    let leaf = format!("{branch}/leaf");
    let unopened = root.join("unopened");
    make_probe_files(&completed, 1);
    make_probe_files(&leaf, 1_600);
    make_probe_files(&unopened, 1);
    let diagnostics = Arc::new(ScanDiagnostics::new(|_| None));
    let fs = FaultFs::new();
    let outcome = probe(
        &fs,
        root.str(),
        4,
        ProbeOptions {
            ordered_child_names: Some(&["completed", "branch", "unopened"]),
            diagnostics: Some(Arc::clone(&diagnostics)),
            ..ProbeOptions::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.profile.observed_file_count, 4);
    assert_eq!(outcome.profile.observed_directory_count, 3);
    assert_eq!(outcome.visited_item_count, 7);
    assert!(!outcome.fully_exhausted);
    let listings = &outcome.reusable_directory_listings;
    assert_eq!(listings.len(), 3);
    assert_eq!(listings[&completed].entries.len(), 1);
    assert_eq!(listings[&branch].entries.len(), 1);
    assert_eq!(listings[&leaf].entries.len(), 1_600);
    assert!(!listings.contains_key(&unopened));
    // The root listing plus `completed`, `branch` and `leaf`.
    assert_eq!(native_cursor_open_count(&diagnostics, root.str()), 4);
}

#[test]
fn replay_budget_drops_oversized_prefix_and_retains_fitting_completed_listing() {
    let root = TempDir::new("probe-replay-budget");
    let completed = root.join("completed");
    let wide = root.join("wide");
    make_probe_files(&completed, 1);
    make_probe_files(&wide, 1_600);
    let fs = FaultFs::new();
    let order: &[&str] = &["completed", "wide"];
    let outcome = probe(
        &fs,
        root.str(),
        4,
        ProbeOptions {
            replay_entry_limit: 500,
            ordered_child_names: Some(order),
            ..ProbeOptions::default()
        },
    )
    .unwrap();
    let reference = probe(
        &fs,
        root.str(),
        4,
        ProbeOptions {
            replay_entry_limit: 0,
            ordered_child_names: Some(order),
            ..ProbeOptions::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.profile.observed_file_count, 4);
    assert_eq!(outcome.visited_item_count, reference.visited_item_count);
    assert_eq!(
        outcome.profile.total_sampled_logical_size,
        reference.profile.total_sampled_logical_size
    );
    assert_eq!(outcome.reusable_directory_listings.len(), 1);
    assert_eq!(outcome.reusable_directory_listings[&completed].entries.len(), 1);
    assert!(!outcome.reusable_directory_listings.contains_key(&wide));
    let (replayed, replayed_reopens) = walk_probe_replay(&fs, root.str(), &outcome);
    let (restarted, restarted_reopens) = walk_probe_replay(&fs, root.str(), &reference);
    assert_eq!(replayed, restarted);
    assert_eq!(files(&replayed).count(), 1_601);
    assert_eq!(
        files(&replayed).map(|node| node.logical_size).sum::<i64>(),
        204_928
    );
    assert_eq!(replayed_reopens, 1);
    assert_eq!(restarted_reopens, 2);
}

#[test]
fn empty_listings_consume_replay_budget() {
    let root = TempDir::new("probe-empty-budget");
    for name in ["empty-a", "empty-b"] {
        make_probe_files(&root.join(name), 0);
    }
    make_probe_files(&root.join("wide"), 30);
    let fs = FaultFs::new();
    let outcome = probe(
        &fs,
        root.str(),
        3,
        ProbeOptions {
            replay_entry_limit: 1,
            ordered_child_names: Some(&["empty-a", "empty-b", "wide"]),
            ..ProbeOptions::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.reusable_directory_listings.len(), 1);
    let listing = &outcome.reusable_directory_listings[&root.join("empty-a")];
    assert!(listing.entries.is_empty());
    assert_eq!(listing.enumerated_item_count, 0);
    assert_eq!(outcome.profile.observed_file_count, 3);
    assert_eq!(outcome.visited_item_count, 6);
}

/// The probe half of Swift's `testLateDrainFailureDiscardsListingAndLeavesOrdinaryFailureHandling`.
#[test]
fn late_drain_failure_discards_listing() {
    for error in [libc::EIO, libc::ENOTSUP] {
        let root = TempDir::new("probe-late-drain");
        let child = root.join("wide");
        make_probe_files(&child, 1_600);
        let fs = FaultFs::new();
        let outcome = probe(
            &fs,
            root.str(),
            3,
            ProbeOptions {
                forced_failure: Some(ForcedFailure::error(1, error)),
                ..ProbeOptions::default()
            },
        )
        .unwrap();
        assert!(outcome.resume_state.is_none());
        assert!(!outcome.reusable_directory_listings.contains_key(&child));
        assert_eq!(outcome.profile.observed_file_count, 3);
        assert_eq!(outcome.visited_item_count, 4);
        assert!(!outcome.fully_exhausted);
    }
}

#[test]
fn mid_listing_failure_keeps_bulk_probe_resume_state() {
    let root = TempDir::new("probe-mid-listing");
    let wide = root.join("wide");
    make_probe_files(&wide, 1_600);
    let root_file_names: Vec<String> = (0..20).map(|index| format!("root-{index}.bin")).collect();
    for name in &root_file_names {
        std::fs::write(root.join(name), [0x61; 128]).unwrap();
    }
    let fs = FaultFs::new();
    let loader = ScanMetadataLoader::new();
    let mut cursor =
        SummaryCursor::open(&fs, &loader, &wide, CursorOptions::default(), &mut common::never).unwrap();
    let first_batch = cursor.next_batch(&mut common::never).unwrap().unwrap();
    drop(cursor);
    assert!(first_batch.entries.len() < 1_600);
    let first_count = i64::try_from(first_batch.entries.len()).unwrap();

    let mut order: Vec<&str> = vec!["wide"];
    order.extend(root_file_names.iter().map(String::as_str));
    let outcome = probe(
        &fs,
        root.str(),
        first_count + 10,
        ProbeOptions {
            forced_failure: Some(ForcedFailure::error(1, libc::EIO)),
            ordered_child_names: Some(&order),
            max_average_file_size: 256,
            ..ProbeOptions::default()
        },
    )
    .unwrap();

    let mut resume = outcome.resume_state.expect("an accepted probe");
    assert_eq!(outcome.visited_item_count, 1 + first_count + 10);
    assert_eq!(resume.partial.descendant_file_count, first_count + 10);
    let warned: Vec<&str> = resume
        .partial
        .warnings
        .iter()
        .map(|warning| radix_scan::last_path_component(&warning.path))
        .collect();
    assert_eq!(warned, ["wide"]);
    assert!(!resume.partial.is_accessible);
    resume.invalidate_cursors();
}

#[cfg(target_os = "linux")]
#[test]
fn cancellation_during_drain_propagates_and_closes_cursor() {
    let root = TempDir::new("probe-cancel-drain");
    let child = root.join("wide");
    make_probe_files(&child, 1_600);
    let baseline = summary_support::fixture_descriptor_count(&child);
    let fs = FaultFs::new();
    let checks = CancellationProbe::new(usize::MAX);
    let reference = probe(
        &fs,
        root.str(),
        3,
        ProbeOptions {
            replay_entry_limit: 0,
            check: Some(Arc::clone(&checks)),
            ..ProbeOptions::default()
        },
    )
    .unwrap();
    assert_eq!(reference.profile.observed_file_count, 3);
    let cancellation = CancellationProbe::new(checks.check_count());

    let result = probe(
        &fs,
        root.str(),
        3,
        ProbeOptions {
            check: Some(cancellation),
            ..ProbeOptions::default()
        },
    );
    assert!(matches!(result, Err(Cancelled)));
    assert_eq!(summary_support::fixture_descriptor_count(&child), baseline);
}

#[cfg(target_os = "linux")]
#[test]
fn rejected_outcome_retains_no_descriptor_and_accepted_outcome_still_resumes() {
    let root = TempDir::new("probe-descriptors");
    let child = root.join("wide");
    make_probe_files(&child, 1_600);
    let baseline = summary_support::fixture_descriptor_count(&child);
    let fs = FaultFs::new();
    let outcomes: Vec<_> = (0..3)
        .map(|_| probe(&fs, root.str(), 3, ProbeOptions::default()).unwrap())
        .collect();
    assert!(
        outcomes
            .iter()
            .all(|outcome| outcome.reusable_directory_listings[&child].entries.len() == 1_600)
    );
    assert_eq!(summary_support::fixture_descriptor_count(&child), baseline);

    let accepted = probe(
        &fs,
        root.str(),
        3,
        ProbeOptions {
            max_average_file_size: 256,
            ..ProbeOptions::default()
        },
    )
    .unwrap();
    let mut resume = accepted.resume_state.expect("an accepted probe");
    assert_eq!(accepted.profile.observed_file_count, 3);
    assert_eq!(accepted.visited_item_count, 4);
    assert_eq!(resume.work_items.len(), 2);
    assert_eq!(resume.partial.descendant_file_count, 3);
    assert_eq!(resume.partial.logical_size, 384);
    // Swift holds one descriptor per open cursor; the POSIX backend holds the
    // directory descriptor plus the duplicate its `DIR` stream owns.
    assert!(summary_support::fixture_descriptor_count(&child) > baseline);
    resume.invalidate_cursors();
    assert_eq!(summary_support::fixture_descriptor_count(&child), baseline);
}

#[test]
fn probe_rejects_replaced_directory_identity() {
    let root = TempDir::new("probe-replaced");
    let child = root.join("child");
    make_probe_files(&child, 1);
    let fs = FaultFs::new();
    let loader = ScanMetadataLoader::new();
    let discovered = DirectoryEntry::new(
        root.str(),
        &ChildName::from_bytes(b"child").unwrap(),
        Some(loader.metadata(fs.as_ref(), &child, false).unwrap()),
        None,
        None,
    );
    std::fs::rename(&child, root.join("original")).unwrap();
    make_probe_files(&child, 30);
    let outcome = probe(
        &fs,
        root.str(),
        3,
        ProbeOptions {
            root_entries: Some(vec![discovered]),
            ..ProbeOptions::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.profile.observed_directory_count, 1);
    assert_eq!(outcome.profile.observed_file_count, 0);
    assert_eq!(outcome.visited_item_count, 1);
    assert!(!outcome.fully_exhausted);
    assert!(!outcome.reusable_directory_listings.contains_key(&child));
}

#[test]
fn eager_listing_validates_discovered_identity() {
    let root = TempDir::new("probe-eager-identity");
    let child = root.join("child");
    make_probe_files(&child, 1);
    let fs = FaultFs::new();
    let loader = ScanMetadataLoader::new();
    let stale_identity = loader.file_system_identity(fs.as_ref(), &child).unwrap();
    std::fs::rename(&child, root.join("original")).unwrap();
    make_probe_files(&child, 30);
    let options = CursorOptions {
        expected_identity: Some(&stale_identity),
        ..CursorOptions::default()
    };
    match directory_entries(&fs, &loader, &child, options, &mut common::never) {
        Err(ListingError::Failed(error)) => assert_eq!(error.raw_os_error(), Some(libc::ESTALE)),
        other => panic!("expected ESTALE, got {other:?}"),
    }
}

#[test]
fn atomic_probe_cursor_cap_across_depths() {
    let temporary = TempDir::new("probe-cursor-cap");
    let fs = FaultFs::new();
    let loader = ScanMetadataLoader::new();
    let pool = Arc::new(AtomicDirectorySummaryPool::new(Arc::clone(&fs), 1));
    let summarizer = AtomicDirectorySummarizer::new(loader.clone(), pool);
    for depth in [32_usize, 64, 128, 256] {
        let root = temporary.join(&format!("depth-{depth}"));
        let deepest = format!("{root}{}", "/d".repeat(depth));
        std::fs::create_dir_all(&deepest).unwrap();
        std::fs::write(format!("{deepest}/payload.bin"), [0x11]).unwrap();

        let root_metadata = loader.metadata(fs.as_ref(), &root, false).unwrap();
        let root_entries = list_root(&fs, &loader, &root, true);
        let exclusion_matcher = matcher(&[], &root);
        let request = AtomicProbeRequest {
            treat_packages_as_directories: true,
            is_node_dependency_layout: true,
            min_file_count: 1,
            max_average_file_size: 256,
            ..AtomicProbeRequest::new(&root, &root_entries, &root_metadata, &exclusion_matcher)
        };
        let mut metrics = ScanMetrics::default();
        let mut emission_state = ScanEmissionState::default();
        let sink = discarding_progress_sink();
        let outcome = summarizer
            .descendant_atomic_probe_profile(
                &request,
                &mut common::never,
                &mut SummaryProgressContext {
                    metrics: &mut metrics,
                    emission_state: &mut emission_state,
                    sink: &sink,
                },
            )
            .unwrap();

        let resume = outcome.resume_state.expect("an accepted probe");
        let depth_count = i64::try_from(depth).unwrap();
        assert_eq!(outcome.visited_item_count, depth_count + 1, "depth {depth}");
        assert_eq!(
            outcome.profile.observed_directory_count, depth_count,
            "depth {depth}"
        );
        assert_eq!(resume.work_items.len(), depth + 1, "depth {depth}");
        assert_eq!(
            resume
                .work_items
                .iter()
                .filter(|item| item.cursor.is_some())
                .count(),
            depth.min(64),
            "depth {depth}"
        );
        assert!(
            !resume.work_items.iter().any(|item| item.needs_cursor),
            "depth {depth}"
        );
    }
}

#[test]
fn immediate_auto_summary_rejects_overflowing_file_sizes() {
    let metadata = NodeMetadata::new(NodeMetadataSpec {
        logical_size: i64::MAX,
        ..NodeMetadataSpec::default()
    });
    let entries = [
        DirectoryEntry::new(
            "/",
            &ChildName::from_bytes(b"first.bin").unwrap(),
            Some(metadata.clone()),
            None,
            None,
        ),
        DirectoryEntry::new(
            "/",
            &ChildName::from_bytes(b"second.bin").unwrap(),
            Some(metadata),
            None,
            None,
        ),
    ];
    let is_candidate =
        immediate_children_suggest_atomic_directory(&entries, i64::MAX / 2, &mut common::never).unwrap();
    assert!(!is_candidate);
}

/// A policy whose root device is not the fixture's (Swift
/// `rejectingVolumeBoundaryPolicy`).
fn rejecting_volume_boundary_policy(fs: &FaultFs, root: &str) -> Arc<ScanVolumeBoundaryPolicy> {
    let device = ScanMetadataLoader::new()
        .file_system_identity(fs, root)
        .unwrap()
        .file_system_device_id()
        .unwrap();
    Arc::new(ScanVolumeBoundaryPolicy::resolve(root, Some(device ^ 1), &[]))
}

#[test]
fn auto_summary_probe_stops_at_volume_boundary() {
    let root = TempDir::new("probe-boundary");
    let boundary = root.join("Mounted");
    std::fs::create_dir(&boundary).unwrap();
    std::fs::write(format!("{boundary}/foreign.bin"), [0x11]).unwrap();
    let fs = FaultFs::new();
    let loader = ScanMetadataLoader::new();
    let pool = Arc::new(AtomicDirectorySummaryPool::new(Arc::clone(&fs), 2));
    let summarizer = AtomicDirectorySummarizer::new(loader.clone(), Arc::clone(&pool))
        .with_volume_boundary_policy(rejecting_volume_boundary_policy(&fs, root.str()));
    let root_metadata = loader.metadata(fs.as_ref(), root.str(), false).unwrap();
    let boundary_metadata = loader.metadata(fs.as_ref(), &boundary, false).unwrap();
    let root_entries = [DirectoryEntry::new(
        root.str(),
        &ChildName::from_bytes(b"Mounted").unwrap(),
        Some(boundary_metadata),
        None,
        Some(true),
    )];
    let exclusion_matcher = matcher(&[], root.str());
    let check = never_cancelled();
    let mut metrics = ScanMetrics::default();
    let mut emission_state = ScanEmissionState::default();
    let sink = discarding_progress_sink();
    let decision = summarizer
        .summary_decision_if_needed(
            &AtomicSummaryDecisionRequest {
                path: root.str(),
                child_entries: &root_entries,
                metadata: &root_metadata,
                expected_root_identity: None,
                include_hidden_files: true,
                treat_packages_as_directories: true,
                is_node_dependency_layout: false,
                min_file_count: 1,
                max_average_file_size: 256,
                progress_weight: 0.0,
                exclusion_matcher: &exclusion_matcher,
                cancellation_check: &check,
            },
            &mut SummaryProgressContext {
                metrics: &mut metrics,
                emission_state: &mut emission_state,
                sink: &sink,
            },
        )
        .unwrap();
    pool.finish();
    assert!(decision.summary.is_none());
}

/// Swift's `testSuccessfulAtomicProbeResumesTraversalState` (debug-only there).
#[test]
fn successful_atomic_probe_resumes_traversal_state() {
    let root = TempDir::new("probe-resume-diagnostics");
    for index in 0..12 {
        let shard = root.join(&format!("shard-{index}"));
        std::fs::create_dir(&shard).unwrap();
        std::fs::write(format!("{shard}/payload.bin"), [u8::try_from(index).unwrap(); 32]).unwrap();
    }
    let diagnostics = Arc::new(ScanDiagnostics::new(|key| match key {
        "RADIX_SCAN_DIAGNOSTICS_LIMIT" => Some("20".to_owned()),
        "RADIX_SCAN_DIAGNOSTICS_SLOW_MS" => Some("0".to_owned()),
        _ => None,
    }));
    let fs = FaultFs::new();
    let loader = ScanMetadataLoader::new().with_diagnostics(Some(Arc::clone(&diagnostics)));
    let root_metadata = loader.metadata(fs.as_ref(), root.str(), false).unwrap();
    let root_entries = list_root(&fs, &loader, root.str(), true);
    let pool = Arc::new(AtomicDirectorySummaryPool::new(Arc::clone(&fs), 4));
    let summarizer = AtomicDirectorySummarizer::new(loader, Arc::clone(&pool))
        .with_diagnostics(Some(Arc::clone(&diagnostics)));
    let exclusion_matcher = matcher(&[], root.str());
    let check = never_cancelled();
    let mut metrics = ScanMetrics::default();
    let mut emission_state = ScanEmissionState::default();
    let sink = discarding_progress_sink();
    let summary = summarizer
        .summary_decision_if_needed(
            &AtomicSummaryDecisionRequest {
                path: root.str(),
                child_entries: &root_entries,
                metadata: &root_metadata,
                expected_root_identity: None,
                include_hidden_files: true,
                treat_packages_as_directories: false,
                is_node_dependency_layout: false,
                min_file_count: 10,
                max_average_file_size: 256,
                progress_weight: 0.0,
                exclusion_matcher: &exclusion_matcher,
                cancellation_check: &check,
            },
            &mut SummaryProgressContext {
                metrics: &mut metrics,
                emission_state: &mut emission_state,
                sink: &sink,
            },
        )
        .unwrap()
        .summary
        .expect("a summary");
    pool.finish();

    assert_eq!(summary.descendant_file_count, 12);
    assert_eq!(summary.logical_size, 384);
    let report = diagnostics.make_report(root.str(), 0.0, None);
    assert!(report.contains("atomic.summary.pool"));
    assert_eq!(native_cursor_open_count(&diagnostics, root.str()), 13);
}

#[test]
fn resumed_atomic_probe_matches_full_summary_semantics() {
    let root = TempDir::new("probe-resumed-semantics");
    let shards: Vec<String> = (0..14)
        .map(|index| root.join(&format!("shard-{index}")))
        .collect();
    for (index, shard) in shards.iter().enumerate() {
        std::fs::create_dir(shard).unwrap();
        std::fs::write(format!("{shard}/payload.bin"), [u8::try_from(index).unwrap(); 32]).unwrap();
    }
    let original = format!("{}/original.bin", shards[0]);
    let linked = format!("{}/linked.bin", shards[13]);
    std::fs::write(&original, [0xA5; 64]).unwrap();
    std::fs::hard_link(&original, &linked).unwrap();
    std::fs::write(format!("{}/ignored.tmp", shards[1]), [0xEE; 4_096]).unwrap();
    std::fs::write(format!("{}/.hidden.bin", shards[2]), [0xDD; 2_048]).unwrap();
    std::os::unix::fs::symlink(root.path(), format!("{}/cycle", shards[3])).unwrap();

    let fs = FaultFs::new();
    let loader = ScanMetadataLoader::new();
    let root_metadata = loader.metadata(fs.as_ref(), root.str(), false).unwrap();
    let root_entries = list_root(&fs, &loader, root.str(), false);
    let pool = Arc::new(AtomicDirectorySummaryPool::new(Arc::clone(&fs), 4));
    let summarizer = AtomicDirectorySummarizer::new(loader.clone(), Arc::clone(&pool));
    let exclusion_matcher = matcher(&["*.tmp"], root.str());
    let sink = discarding_progress_sink();

    let mut reference_request = SummarizeRequest::new(
        root.str(),
        root.str(),
        false,
        Arc::clone(&exclusion_matcher),
        Arc::clone(&sink),
    );
    reference_request.include_hidden_files = false;
    let reference = summarizer.summarize(reference_request).unwrap();

    let check = never_cancelled();
    let mut metrics = ScanMetrics::default();
    let mut emission_state = ScanEmissionState::default();
    let resumed = summarizer
        .summary_decision_if_needed(
            &AtomicSummaryDecisionRequest {
                path: root.str(),
                child_entries: &root_entries,
                metadata: &root_metadata,
                expected_root_identity: None,
                include_hidden_files: false,
                treat_packages_as_directories: false,
                is_node_dependency_layout: false,
                min_file_count: 10,
                max_average_file_size: 256,
                progress_weight: 0.0,
                exclusion_matcher: &exclusion_matcher,
                cancellation_check: &check,
            },
            &mut SummaryProgressContext {
                metrics: &mut metrics,
                emission_state: &mut emission_state,
                sink: &sink,
            },
        )
        .unwrap()
        .summary
        .expect("a summary");
    pool.finish();

    assert_eq!(resumed.descendant_file_count, reference.descendant_file_count);
    assert_eq!(resumed.logical_size, reference.logical_size);
    assert_eq!(resumed.allocated_size, reference.allocated_size);
    assert_eq!(resumed.is_accessible, reference.is_accessible);
    assert_eq!(resumed.warnings.len(), reference.warnings.len());
    let original_allocation = loader
        .metadata(fs.as_ref(), &original, false)
        .unwrap()
        .allocated_size;
    assert!(original_allocation > 0);
    let corrections = resumed
        .shared_allocation_accumulator
        .duplicate_allocated_size_by_owner(radix_core::cancel::never)
        .unwrap();
    assert_eq!(
        corrections,
        std::collections::HashMap::from([(root.str().to_owned(), original_allocation)])
    );
}
