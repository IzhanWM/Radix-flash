//! Port of the `ScanEngineTests.swift` tests that process pooled and
//! Foundation summary work items directly, plus the accumulator and
//! reporter tests of `AtomicSummaryRetryProgressTests.swift`.

mod common;
mod summary_support;

use std::sync::{Arc, Mutex};

use common::TempDir;
use radix_core::record::{FileIdentity, WarningCategory};
use radix_fs::ChildName;
use radix_scan::entry::DirectoryEntry;
use radix_scan::metadata::{NodeMetadata, NodeMetadataSpec, ScanMetadataLoader};
use radix_scan::policy::ScanVolumeBoundaryPolicy;
use radix_scan::summary::listing::{CursorOptions, FoundationChild, FoundationListing, SummaryCursor};
use radix_scan::summary::parallel::{process_foundation_work_item, process_pooled_work_item};
use radix_scan::summary::{
    AtomicDirectorySummaryPartial, AtomicSummaryAccumulator, AtomicSummaryProgressReporter,
    AtomicSummaryWorkError, AtomicSummaryWorkItem, AtomicSummaryWorkResult, SummaryTraversal,
};
use radix_scan::{CancellationCheck, ScanError};
use summary_support::{CancellationProbe, FaultFs, ForcedFailure, matcher};

/// Runs `process_pooled_work_item` with a discarding reporter.
fn pooled(
    fs: &Arc<FaultFs>,
    item: AtomicSummaryWorkItem<FaultFs>,
    include_hidden_files: bool,
    patterns: &[&str],
    root: &str,
) -> AtomicSummaryWorkResult<FaultFs> {
    let exclusion_matcher = matcher(patterns, root);
    let loader = ScanMetadataLoader::new();
    let traversal = SummaryTraversal {
        fs,
        include_hidden_files,
        exclusion_matcher: &exclusion_matcher,
        metadata_loader: &loader,
    };
    process_pooled_work_item(
        &traversal,
        item,
        &mut common::never,
        &mut AtomicSummaryProgressReporter::discarding(),
        false,
    )
    .unwrap()
}

/// Runs `process_foundation_work_item` with a discarding reporter.
fn foundation(
    fs: &Arc<FaultFs>,
    item: &AtomicSummaryWorkItem<FaultFs>,
    include_hidden_files: bool,
    patterns: &[&str],
    root: &str,
) -> AtomicSummaryWorkResult<FaultFs> {
    let exclusion_matcher = matcher(patterns, root);
    let loader = ScanMetadataLoader::new();
    let traversal = SummaryTraversal {
        fs,
        include_hidden_files,
        exclusion_matcher: &exclusion_matcher,
        metadata_loader: &loader,
    };
    process_foundation_work_item(
        &traversal,
        item,
        &mut common::never,
        &mut AtomicSummaryProgressReporter::discarding(),
        None,
    )
    .unwrap()
}

fn identity(fs: &FaultFs, path: &str) -> FileIdentity {
    ScanMetadataLoader::new().file_system_identity(fs, path).unwrap()
}

fn rejecting_volume_boundary_policy(fs: &FaultFs, root: &str) -> Arc<ScanVolumeBoundaryPolicy> {
    let device = identity(fs, root).file_system_device_id().unwrap();
    Arc::new(ScanVolumeBoundaryPolicy::resolve(root, Some(device ^ 1), &[]))
}

fn write(path: &str, byte: u8, count: usize) {
    std::fs::write(path, vec![byte; count]).unwrap();
}

#[test]
fn native_atomic_work_result_preserves_excluded_visited_count() {
    let root = TempDir::new("work-native-excluded");
    let nested = root.join("Nested");
    std::fs::create_dir(&nested).unwrap();
    write(&root.join("visible.bin"), 0x11, 11);
    write(&root.join(".hidden.bin"), 0x22, 7);
    write(&root.join("ignored.tmp"), 0x33, 13);
    let fs = FaultFs::new();
    let item = AtomicSummaryWorkItem::new(root.str(), true, root.str())
        .with_expected_identity(Some(identity(&fs, root.str())));
    let result = pooled(&fs, item, false, &["*.tmp"], root.str());

    assert_eq!(result.partial.descendant_file_count, 1);
    assert_eq!(result.partial.logical_size, 11);
    assert_eq!(result.partial.visited_item_count, 3);
    assert!(result.partial.warnings.is_empty());
    assert_eq!(result.pending_items.len(), 1);
    assert_eq!(result.pending_items[0].path, nested);
}

#[test]
fn foundation_atomic_work_result_seeds_protected_children_and_preserves_semantics() {
    let root = TempDir::new("work-foundation-seeds");
    let nested = root.join("Nested");
    std::fs::create_dir(&nested).unwrap();
    write(&root.join("visible.bin"), 0x11, 11);
    write(&root.join(".hidden.bin"), 0x22, 7);
    write(&root.join("ignored.tmp"), 0x33, 13);
    write(&format!("{nested}/nested.bin"), 0x44, 20);
    let fs = FaultFs::new();
    let item = AtomicSummaryWorkItem::new(root.str(), true, root.str())
        .with_expected_identity(Some(identity(&fs, root.str())));
    let root_result = foundation(&fs, &item, false, &["*.tmp"], root.str());

    assert_eq!(root_result.partial.descendant_file_count, 1);
    assert_eq!(root_result.partial.logical_size, 11);
    assert_eq!(root_result.partial.visited_item_count, 3);
    assert!(root_result.partial.warnings.is_empty());
    assert_eq!(root_result.pending_items.len(), 1);
    let child_work = &root_result.pending_items[0];
    assert_eq!(child_work.path, nested);
    assert!(
        child_work
            .expected_identity
            .as_ref()
            .is_some_and(FileIdentity::is_file_system_identity)
    );

    let child_result = foundation(&fs, child_work, false, &["*.tmp"], root.str());
    let mut accumulator = AtomicSummaryAccumulator::new(Some(root_result.partial));
    accumulator.merge(child_result.partial);
    let summary = accumulator.make_summary();
    assert_eq!(summary.descendant_file_count, 2);
    assert_eq!(summary.logical_size, 31);
    assert_eq!(summary.visited_item_count, 4);
    assert!(summary.is_accessible);
    assert!(summary.warnings.is_empty());
}

#[test]
fn foundation_atomic_work_result_stops_at_volume_boundary() {
    let root = TempDir::new("work-foundation-boundary");
    let boundary = root.join("Mounted");
    std::fs::create_dir(&boundary).unwrap();
    write(&format!("{boundary}/foreign.bin"), 0x11, 1);
    let fs = FaultFs::new();
    let item = AtomicSummaryWorkItem::new(root.str(), true, root.str())
        .with_expected_identity(Some(identity(&fs, root.str())))
        .with_volume_boundary_policy(rejecting_volume_boundary_policy(&fs, root.str()));
    let result = foundation(&fs, &item, true, &[], root.str());

    assert!(result.pending_items.is_empty());
    assert_eq!(result.partial.descendant_file_count, 0);
    assert_eq!(result.partial.logical_size, 0);
    assert_eq!(result.partial.warnings.len(), 1);
    assert_eq!(result.partial.warnings[0].path, boundary);
    assert_eq!(result.partial.warnings[0].category, WarningCategory::FileSystem);
}

#[test]
fn foundation_atomic_work_result_rejects_pre_and_post_enumeration_replacement() {
    let parent = TempDir::new("work-foundation-replace");
    let foreign = TempDir::new("work-foundation-foreign");
    let root = parent.join("ReplaceMe");
    let original = parent.join("Original");
    std::fs::create_dir(&root).unwrap();
    write(&format!("{root}/original.bin"), 0x11, 1);
    write(&foreign.join("foreign.bin"), 0x22, 1);
    let fs = FaultFs::new();
    let expected_identity = identity(&fs, &root);

    let pre_item = AtomicSummaryWorkItem::new(&root, true, &root)
        .with_expected_identity(Some(FileIdentity::file_system(0, 0)));
    let pre_mismatch = foundation(&fs, &pre_item, true, &[], parent.str());
    assert_eq!(pre_mismatch.partial.visited_item_count, 0);
    assert_eq!(pre_mismatch.partial.descendant_file_count, 0);
    assert!(pre_mismatch.pending_items.is_empty());
    assert_eq!(pre_mismatch.partial.warnings.len(), 1);
    assert_eq!(
        pre_mismatch.partial.warnings[0].category,
        WarningCategory::FileSystem
    );

    let exclusion_matcher = matcher(&[], parent.str());
    let loader = ScanMetadataLoader::new();
    let traversal = SummaryTraversal {
        fs: &fs,
        include_hidden_files: true,
        exclusion_matcher: &exclusion_matcher,
        metadata_loader: &loader,
    };
    let foreign_file = foreign.join("foreign.bin");
    let provider =
        |_: &str, _: bool, check: &mut CancellationCheck<'_>| -> Result<FoundationListing, ScanError> {
            check()?;
            std::fs::rename(&root, &original).unwrap();
            std::os::unix::fs::symlink(foreign.path(), &root).unwrap();
            Ok(FoundationListing {
                children: vec![FoundationChild {
                    path: foreign_file.clone(),
                    is_directory_hint: false,
                    metadata: None,
                    is_dataless_hint: false,
                }],
                localized_failures: Vec::new(),
            })
        };
    let post_item =
        AtomicSummaryWorkItem::new(&root, true, &root).with_expected_identity(Some(expected_identity));
    let post_mismatch = process_foundation_work_item(
        &traversal,
        &post_item,
        &mut common::never,
        &mut AtomicSummaryProgressReporter::discarding(),
        Some(&provider),
    )
    .unwrap();
    assert_eq!(post_mismatch.partial.visited_item_count, 1);
    assert_eq!(post_mismatch.partial.descendant_file_count, 0);
    assert_eq!(post_mismatch.partial.logical_size, 0);
    assert!(post_mismatch.pending_items.is_empty());
    assert_eq!(post_mismatch.partial.warnings.len(), 1);
    assert_eq!(post_mismatch.partial.warnings[0].path, root);
    assert_eq!(
        post_mismatch.partial.warnings[0].category,
        WarningCategory::FileSystem
    );
}

#[test]
fn foundation_atomic_work_result_skips_child_without_filesystem_identity() {
    let root = TempDir::new("work-foundation-no-identity");
    let child = root.join("Child");
    std::fs::create_dir(&child).unwrap();
    let fs = FaultFs::new();
    fs.hide_identity(&child);
    let item = AtomicSummaryWorkItem::new(root.str(), true, root.str());
    let result = foundation(&fs, &item, true, &[], root.str());

    assert!(result.pending_items.is_empty());
    assert_eq!(result.partial.warnings.len(), 1);
    assert_eq!(result.partial.warnings[0].path, child);
    assert_eq!(result.partial.warnings[0].category, WarningCategory::FileSystem);
}

#[test]
fn pooled_atomic_work_item_keeps_entries_read_before_bulk_failure() {
    let root = TempDir::new("work-pooled-keeps");
    let subdirectory = root.join("Sub");
    std::fs::create_dir(&subdirectory).unwrap();
    for index in 0..3_u8 {
        write(&root.join(&format!("payload-{index}.bin")), index, 1);
    }
    let fs = FaultFs::new();
    fs.arm_once(root.str(), ForcedFailure::error(1, libc::EIO));
    let loader = ScanMetadataLoader::new();
    let cursor = SummaryCursor::open(
        &fs,
        &loader,
        root.str(),
        CursorOptions::default(),
        &mut common::never,
    )
    .unwrap();
    let item = AtomicSummaryWorkItem::new(root.str(), true, root.str()).with_cursor(cursor);
    let result = pooled(&fs, item, true, &[], root.str());

    assert_eq!(result.partial.descendant_file_count, 3);
    let pending: Vec<&str> = result
        .pending_items
        .iter()
        .map(|item| item.path.as_str())
        .collect();
    assert_eq!(pending, [subdirectory.as_str()]);
    assert!(!result.partial.is_accessible);
    let warned: Vec<&str> = result
        .partial
        .warnings
        .iter()
        .map(|warning| warning.path.as_str())
        .collect();
    assert_eq!(warned, [root.str()]);
}

#[test]
fn foundation_atomic_work_cancellation_does_not_return_partial_work() {
    let root = TempDir::new("work-foundation-cancel");
    let children: Vec<String> = (0..4_u8)
        .map(|index| {
            let path = root.join(&format!("payload-{index}.bin"));
            write(&path, index, 1);
            path
        })
        .collect();
    let fs = FaultFs::new();
    let exclusion_matcher = matcher(&[], root.str());
    let loader = ScanMetadataLoader::new();
    let traversal = SummaryTraversal {
        fs: &fs,
        include_hidden_files: true,
        exclusion_matcher: &exclusion_matcher,
        metadata_loader: &loader,
    };
    let provider =
        |_: &str, _: bool, _: &mut CancellationCheck<'_>| -> Result<FoundationListing, ScanError> {
            Ok(FoundationListing {
                children: children
                    .iter()
                    .map(|path| FoundationChild {
                        path: path.clone(),
                        is_directory_hint: false,
                        metadata: None,
                        is_dataless_hint: false,
                    })
                    .collect(),
                localized_failures: Vec::new(),
            })
        };
    let cancellation = CancellationProbe::new(3);
    let item = AtomicSummaryWorkItem::new(root.str(), true, root.str());
    let result = process_foundation_work_item(
        &traversal,
        &item,
        &mut || cancellation.check(),
        &mut AtomicSummaryProgressReporter::discarding(),
        Some(&provider),
    );
    assert!(matches!(result, Err(AtomicSummaryWorkError::Cancelled)));
}

#[test]
fn pooled_reused_entries_reload_missing_prefetched_metadata() {
    let root = TempDir::new("work-reload");
    write(&root.join("payload.dat"), 0xAB, 32);
    let fs = FaultFs::new();
    let entry = DirectoryEntry::new(
        root.str(),
        &ChildName::from_bytes(b"payload.dat").unwrap(),
        None,
        Some(libc::EIO),
        None,
    );
    let item = AtomicSummaryWorkItem::new(root.str(), true, root.str())
        .with_buffered_entries(vec![entry])
        .reloading_missing_buffered_metadata();
    let result = pooled(&fs, item, true, &[], root.str());

    assert_eq!(result.partial.descendant_file_count, 1);
    assert_eq!(result.partial.logical_size, 32);
    assert_eq!(result.partial.visited_item_count, 1);
    assert!(result.partial.warnings.is_empty());
}

#[test]
fn pooled_atomic_work_item_rejects_replaced_directory() {
    let root = TempDir::new("work-replaced");
    write(&root.join("intruder.bin"), 0x11, 11);
    let fs = FaultFs::new();
    let device = identity(&fs, root.str()).file_system_device_id().unwrap();
    let item = AtomicSummaryWorkItem::new(root.str(), true, root.str())
        .with_expected_identity(Some(FileIdentity::file_system(device, u64::MAX)));
    let result = pooled(&fs, item, true, &[], root.str());

    assert_eq!(result.partial.descendant_file_count, 0);
    assert!(result.pending_items.is_empty());
    let warned: Vec<&str> = result
        .partial
        .warnings
        .iter()
        .map(|warning| warning.path.as_str())
        .collect();
    assert_eq!(warned, [root.str()]);
}

#[test]
fn atomic_summary_size_accumulation_clamps_instead_of_overflowing() {
    let mut partial = AtomicDirectorySummaryPartial {
        allocated_size: i64::MAX,
        logical_size: i64::MAX,
        descendant_file_count: i64::MAX,
        ..AtomicDirectorySummaryPartial::default()
    };
    let metadata = NodeMetadata::new(NodeMetadataSpec {
        logical_size: 1,
        allocated_size: 1,
        ..NodeMetadataSpec::default()
    });
    partial.accumulate_file(&metadata, "/overflow.bin", "/");
    assert_eq!(partial.allocated_size, i64::MAX);
    assert_eq!(partial.logical_size, i64::MAX);
    assert_eq!(partial.descendant_file_count, i64::MAX);

    let mut accumulator = AtomicSummaryAccumulator::new(Some(partial));
    accumulator.merge(AtomicDirectorySummaryPartial {
        allocated_size: 1,
        logical_size: 1,
        descendant_file_count: 1,
        ..AtomicDirectorySummaryPartial::default()
    });
    let summary = accumulator.make_summary();
    assert_eq!(summary.allocated_size, i64::MAX);
    assert_eq!(summary.logical_size, i64::MAX);
    assert_eq!(summary.descendant_file_count, i64::MAX);
}

/// Swift `makeRetryFixture`: 2,048 seven-byte files.
fn make_retry_fixture(root: &TempDir) {
    for index in 0..2_048 {
        write(&root.join(&format!("payload-{index}.bin")), 0x11, 7);
    }
}

#[test]
fn local_foundation_retry_reports_each_stable_entry_once() {
    let root = TempDir::new("work-local-retry");
    make_retry_fixture(&root);
    let fs = FaultFs::new();
    let loader = ScanMetadataLoader::new();
    let root_identity = identity(&fs, root.str());
    fs.arm_once(root.str(), ForcedFailure::unavailable(1));
    let cursor = SummaryCursor::open(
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
    let deltas = Mutex::new(Vec::new());
    let mut reporter =
        AtomicSummaryProgressReporter::new(|delta, _: &str| deltas.lock().unwrap().push(delta));
    let exclusion_matcher = matcher(&[], root.str());
    let traversal = SummaryTraversal {
        fs: &fs,
        include_hidden_files: true,
        exclusion_matcher: &exclusion_matcher,
        metadata_loader: &loader,
    };
    let item = AtomicSummaryWorkItem::new(root.str(), true, root.str())
        .with_expected_identity(Some(root_identity.clone()))
        .with_cursor(cursor);
    let result =
        process_pooled_work_item(&traversal, item, &mut common::never, &mut reporter, false).unwrap();
    drop(reporter);

    assert_eq!(result.partial.descendant_file_count, 2_048);
    assert_eq!(result.partial.logical_size, 14_336);
    assert_eq!(result.partial.visited_item_count, 2_048);
    assert!(result.partial.warnings.is_empty());
    assert!(result.pending_items.is_empty());
    let deltas = deltas.into_inner().unwrap();
    assert_eq!(deltas.first(), Some(&1));
    assert!(deltas.iter().all(|delta| *delta > 0));
    assert_eq!(deltas.iter().sum::<i64>(), 2_048);
}

#[test]
fn retry_reporter_retains_largest_observed_count_when_listing_shrinks() {
    let mut deltas = Vec::new();
    {
        let mut reporter = AtomicSummaryProgressReporter::new(|delta, _: &str| deltas.push(delta));
        reporter.emit("/summary", 64);
        reporter.emit("/summary", 32);
        reporter.emit("/summary", 64);
        reporter.emit("/summary", 65);
    }
    assert_eq!(deltas, [64, 1]);
}
