//! Port of the service-level tests in `RadixCoreTests/FileBrowserModelTests.swift`
//! (`FileSearchService`, `FileBrowserResults`, `FileBrowserQuery`, size units,
//! `FileNodeTableComparator`, `SearchNormalizer` and package contents).
//!
//! Tests that need `FileBrowserModel`, the display service or display state are
//! not ported; where a model test's core assertion only depends on the ported
//! services, that part is ported under the same name (noted per test).

use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use radix_core::browser::*;
use radix_core::cancel::never;
use radix_core::collation::localized_standard_compare;
use radix_core::labels::display_name;
use radix_core::record::{DirectorySpec, Timestamp};
use radix_core::store::FileTreeStore;
use radix_core::*;
use unicode_normalization::UnicodeNormalization;

// MARK: - Helpers (Swift TestFixtures.swift and FileBrowserModelTests.swift)

/// Seconds between 1970-01-01 and 2001-01-01.
const UNIX_TO_REFERENCE: f64 = 978_307_200.0;

/// Swift `Date(timeIntervalSince1970:)`.
fn date_since_1970(seconds: f64) -> Timestamp {
    Timestamp::from_reference_seconds(seconds - UNIX_TO_REFERENCE)
}

#[derive(Default)]
struct FileOptions {
    size: Option<i64>,
    last_modified: Option<Timestamp>,
    is_symbolic_link: bool,
    is_synthetic: bool,
}

fn file_with(id: &str, name: &str, options: FileOptions) -> FileNodeRecord {
    let size = options.size.unwrap_or(1);
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: name.to_owned(),
        is_directory: false,
        is_symbolic_link: options.is_symbolic_link,
        allocated_size: size,
        logical_size: size,
        descendant_file_count: 1,
        last_modified: options.last_modified,
        is_synthetic: options.is_synthetic,
        ..RecordSpec::default()
    })
}

/// Swift `makeTestFileNode(id:name:size:)`.
fn file(id: &str, name: &str, size: i64) -> FileNodeRecord {
    file_with(
        id,
        name,
        FileOptions {
            size: Some(size),
            ..FileOptions::default()
        },
    )
}

/// Swift `makeTestFileNode(id:name:)` (size 1).
fn file1(id: &str, name: &str) -> FileNodeRecord {
    file(id, name, 1)
}

/// Swift `makeTestDirectoryNode`.
fn dir_with(id: &str, name: &str, children: &[FileNodeRecord], is_package: bool) -> FileNodeRecord {
    FileNodeRecord::directory(
        DirectorySpec {
            id: id.to_owned(),
            path: id.to_owned(),
            name: name.to_owned(),
            last_modified: None,
            file_identity: None,
            link_count: 1,
            is_package,
            is_accessible: true,
        },
        children,
    )
}

fn dir(id: &str, name: &str, children: &[FileNodeRecord]) -> FileNodeRecord {
    dir_with(id, name, children, false)
}

/// Swift `makeTestSummarizedDirectoryNode`.
fn summarized_dir(id: &str, name: &str, size: i64, descendant_file_count: i64) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: name.to_owned(),
        is_directory: true,
        allocated_size: size,
        logical_size: size,
        descendant_file_count,
        is_auto_summarized: true,
        ..RecordSpec::default()
    })
}

/// Swift `makeSearchTestFileNode` (`url` override = `path`).
fn search_file(id: &str, path: &str, name: &str, is_synthetic: bool) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        path: path.to_owned(),
        name: name.to_owned(),
        is_directory: false,
        allocated_size: 1,
        logical_size: 1,
        descendant_file_count: 1,
        is_synthetic,
        ..RecordSpec::default()
    })
}

fn store(root: &FileNodeRecord, entries: &[(&FileNodeRecord, &[FileNodeRecord])]) -> FileTreeStore {
    let children: HashMap<String, Vec<FileNodeRecord>> = entries
        .iter()
        .map(|(parent, children)| (parent.id.clone(), children.to_vec()))
        .collect();
    FileTreeStore::from_children(root.clone(), &children)
}

fn ids(records: &[FileNodeRecord]) -> Vec<&str> {
    records.iter().map(|r| r.id.as_str()).collect()
}

fn text(text: &str) -> FileBrowserQuery {
    FileBrowserQuery {
        text: text.to_owned(),
        ..FileBrowserQuery::default()
    }
}

fn kind(item_kind: ItemKindFilter) -> FileBrowserQuery {
    FileBrowserQuery {
        item_kind: Some(item_kind),
        ..FileBrowserQuery::default()
    }
}

fn size_filter(relation: SizeRelation, bytes: i64) -> AllocatedSizeFilter {
    AllocatedSizeFilter { relation, bytes }
}

fn size_reverse() -> Vec<FileNodeTableComparator> {
    vec![FileNodeTableComparator::with_order(
        SortField::AllocatedSize,
        SortOrder::Reverse,
    )]
}

fn search(
    service: &mut FileSearchService,
    snapshot_id: SnapshotId,
    store: &FileTreeStore,
    query: &FileBrowserQuery,
    sort_order: &[FileNodeTableComparator],
) -> Vec<FileNodeRecord> {
    search_hiding(service, snapshot_id, store, query, sort_order, &[])
}

fn search_hiding(
    service: &mut FileSearchService,
    snapshot_id: SnapshotId,
    store: &FileTreeStore,
    query: &FileBrowserQuery,
    sort_order: &[FileNodeTableComparator],
    hidden: &[&str],
) -> Vec<FileNodeRecord> {
    let hidden: HashSet<String> = hidden.iter().map(|&id| id.to_owned()).collect();
    service
        .search(snapshot_id, store, query, sort_order, &hidden, never)
        .expect("search is not cancelled")
}

fn current_contents(
    nodes: &[FileNodeRecord],
    query: &FileBrowserQuery,
    sort_order: &[FileNodeTableComparator],
    store: Option<&FileTreeStore>,
) -> Vec<FileNodeRecord> {
    filtered_and_sorted_current_contents(nodes.to_vec(), query, sort_order, store, never)
        .expect("filtering is not cancelled")
}

fn sorted_nodes(nodes: &[FileNodeRecord], sort_order: &[FileNodeTableComparator]) -> Vec<FileNodeRecord> {
    sorted(nodes.to_vec(), sort_order, None, never).expect("sorting is not cancelled")
}

/// Distinct snapshot IDs per test (Swift `UUID()`).
fn snapshot_id(seed: u128) -> SnapshotId {
    0x5EED_0000_0000_0000_0000_0000_0000_0000 | seed
}

/// Swift `CancellationProbe`: cancels from the `throw_on_check`-th check on.
struct CancellationProbe {
    throw_on_check: usize,
    checks: Cell<usize>,
}

impl CancellationProbe {
    fn new(throw_on_check: usize) -> Self {
        Self {
            throw_on_check,
            checks: Cell::new(0),
        }
    }

    fn check_count(&self) -> usize {
        self.checks.get()
    }

    fn check(&self) -> Result<(), Cancelled> {
        self.checks.set(self.checks.get() + 1);
        if self.checks.get() >= self.throw_on_check {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Swift `Double.formatted(.number.precision(.fractionLength(0...editingFractionDigits)))`
/// in `en_US`, for the values used here.
fn format_editing(value: f64) -> String {
    let digits = SizeUnit::EDITING_FRACTION_DIGITS as usize;
    let formatted = format!("{value:.digits$}");
    if formatted.contains('.') {
        formatted.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        formatted
    }
}

// MARK: - Tests

/// Model test; ports the sort/filter assertions with the model's default sort
/// order (allocated size, reverse). `displayedNode(id:)` is not ported.
#[test]
fn current_contents_sorts_filters_and_finds_displayed_nodes() {
    let small = file("/root/small.txt", "small.txt", 10);
    let large = file("/root/large.log", "large.log", 30);
    let nested = file("/root/Folder/nested.txt", "nested.txt", 20);
    let folder = dir("/root/Folder", "Folder", std::slice::from_ref(&nested));
    let children = [small.clone(), large.clone(), folder.clone()];
    let root = dir("/root", "root", &children);
    let store = store(&root, &[(&root, &children)]);

    let displayed = current_contents(
        &children,
        &FileBrowserQuery::default(),
        &size_reverse(),
        Some(&store),
    );
    assert_eq!(ids(&displayed), [&large.id, &folder.id, &small.id]);
    let found = displayed.iter().find(|node| node.id == large.id);
    assert_eq!(found.map(|node| node.name.as_str()), Some("large.log"));

    let filtered = current_contents(&children, &text("small"), &size_reverse(), Some(&store));
    assert_eq!(ids(&filtered), [&small.id]);

    let by_name = current_contents(
        &children,
        &text(""),
        &[FileNodeTableComparator::new(SortField::Name)],
        Some(&store),
    );
    assert_eq!(ids(&by_name), [&folder.id, &large.id, &small.id]);
}

#[test]
fn current_contents_and_entire_scan_search_use_same_normalized_rules() {
    let korean: String = "한".repeat(12);
    let cases: Vec<(String, Vec<&str>)> = vec![
        (
            ".pdf".into(),
            vec!["/root/reports/quarterly.pdf", "/root/docs/resume.pdf"],
        ),
        ("resume".into(), vec!["/root/docs/resume.pdf"]),
        ("report".into(), vec!["/root/reports/quarterly.pdf"]),
        ("/library/caches".into(), vec!["/root/Library/Caches/cache.db"]),
        ("\\library\\caches".into(), vec!["/root/Library/Caches/cache.db"]),
        ("Library".into(), vec![]),
        (korean.nfd().collect(), vec!["/root/korean"]),
    ];
    for (offset, (query, expected_ids)) in cases.iter().enumerate() {
        let resume = file("/root/docs/resume.pdf", "Résumé.pdf", 10);
        let report = file("/root/reports/quarterly.pdf", "REPORT.PDF", 20);
        let cache = file("/root/Library/Caches/cache.db", "cache.db", 30);
        let ignored = file("/root/other.bin", "other.bin", 40);
        let korean_node = file("/root/korean", &korean, 1);
        let nodes = [resume, report, cache, ignored, korean_node];
        let root = dir("/root", "root", &nodes);
        let store = store(&root, &[(&root, &nodes)]);
        let mut service = FileSearchService::new();
        let sort_order = size_reverse();

        let current = current_contents(&nodes, &text(query), &sort_order, Some(&store));
        let entire = search(
            &mut service,
            snapshot_id(offset as u128),
            &store,
            &text(query),
            &sort_order,
        );

        assert_eq!(&ids(&current), expected_ids, "Current contents query: {query}");
        assert_eq!(&ids(&entire), expected_ids, "Entire scan query: {query}");
    }
}

#[test]
fn path_search_matches_names_beginning_with_combining_marks() {
    let cases = [
        (
            "/root/\u{FE0F}x",
            "/root/\u{FE0F}x",
            "\u{FE0F}x",
            vec!["/root/\u{FE0F}x"],
        ),
        (
            "/root/\u{034F}x",
            "/root/\u{034F}x",
            "\u{034F}x",
            vec!["/root/\u{034F}x"],
        ),
        (
            "imported-child",
            "/detached/\u{FE0F}x",
            "\u{FE0F}x",
            vec!["imported-child"],
        ),
        (
            "imported-child",
            "/detached/\u{034F}x",
            "\u{034F}x",
            vec!["imported-child"],
        ),
    ];
    for (offset, (id, path, name, expected_ids)) in cases.iter().enumerate() {
        let file = search_file(id, path, name, false);
        let root = dir("/root", "root", std::slice::from_ref(&file));
        let store = store(&root, &[(&root, std::slice::from_ref(&file))]);
        let query = text("/x");

        let current = current_contents(std::slice::from_ref(&file), &query, &[], Some(&store));
        let entire = search(
            &mut FileSearchService::new(),
            snapshot_id(offset as u128),
            &store,
            &query,
            &[],
        );

        assert_eq!(&ids(&current), expected_ids, "Current contents: {path:?}");
        assert_eq!(&ids(&entire), expected_ids, "Entire scan: {path:?}");
    }
}

#[test]
fn path_search_preserves_grapheme_boundaries_across_directories() {
    let cases: [(&str, &str, &str, Vec<String>); 4] = [
        ("a", "\u{200D}x", "a/", vec![]),
        (
            "a",
            "\u{200D}x",
            "a/\u{200D}x/",
            vec!["/root/a/\u{200D}x/target".to_owned()],
        ),
        ("x\u{0600}", "a", "/a", vec![]),
        (
            "x\u{0600}",
            "a",
            "x\u{0600}/a/",
            vec!["/root/x\u{0600}/a/target".to_owned()],
        ),
    ];
    for (offset, (outer_name, inner_name, query_text, expected_ids)) in cases.iter().enumerate() {
        let file = file1(&format!("/root/{outer_name}/{inner_name}/target"), "target");
        let inner = dir(
            &format!("/root/{outer_name}/{inner_name}"),
            inner_name,
            std::slice::from_ref(&file),
        );
        let outer = dir(
            &format!("/root/{outer_name}"),
            outer_name,
            std::slice::from_ref(&inner),
        );
        let root = dir("/root", "root", std::slice::from_ref(&outer));
        let store = store(
            &root,
            &[
                (&root, std::slice::from_ref(&outer)),
                (&outer, std::slice::from_ref(&inner)),
                (&inner, std::slice::from_ref(&file)),
            ],
        );
        let query = text(query_text);

        let current = current_contents(std::slice::from_ref(&file), &query, &[], Some(&store));
        let entire = search(
            &mut FileSearchService::new(),
            snapshot_id(offset as u128),
            &store,
            &query,
            &[],
        );

        assert_eq!(
            ids(&current),
            *expected_ids,
            "Current contents query: {query_text:?}"
        );
        assert_eq!(ids(&entire), *expected_ids, "Entire scan query: {query_text:?}");
    }
}

#[test]
fn entire_scan_search_cannot_observe_logical_scope_siblings() {
    let visible = file("/root/Home/report-visible.pdf", "report-visible.pdf", 20);
    let home = dir("/root/Home", "Home", std::slice::from_ref(&visible));
    let outside = file("/root/report-outside.pdf", "report-outside.pdf", 30);
    let mut root_children = vec![home.clone(), outside.clone()];
    root_children.extend((0..4_100).map(|offset| {
        file(
            &format!("/root/unrelated-{offset}.dat"),
            &format!("unrelated-{offset}.dat"),
            1,
        )
    }));
    let root = dir("/root", "root", &root_children);
    let store = store(
        &root,
        &[(&root, &root_children), (&home, std::slice::from_ref(&visible))],
    );
    let scope = store
        .logical_scope(&home.id, never)
        .expect("not cancelled")
        .expect("home has a logical scope");
    let mut service = FileSearchService::new();
    let snapshot = snapshot_id(1);

    let metadata_results = search(
        &mut service,
        snapshot,
        &scope,
        &FileBrowserQuery {
            allocated_size: Some(size_filter(SizeRelation::AtLeast, 0)),
            ..FileBrowserQuery::default()
        },
        &[],
    );
    let visible_results = search(
        &mut service,
        snapshot,
        &scope,
        &text("\\HOME\\REPORT-VIS"),
        &size_reverse(),
    );
    let sibling_results = search(&mut service, snapshot, &scope, &text("/root/report-outside"), &[]);

    assert_eq!(ids(&metadata_results), [&visible.id]);
    assert_eq!(ids(&visible_results), [&visible.id]);
    assert!(sibling_results.is_empty());
    assert!(scope.node_by_id(&outside.id).is_none());
}

#[test]
fn search_excludes_hidden_nodes_and_descendants_with_and_without_text_index() {
    let nested = file("/root/folder/inner/report-nested.txt", "report-nested.txt", 30);
    let inner = dir("/root/folder/inner", "inner", std::slice::from_ref(&nested));
    let sibling = file("/root/folder/report-sibling.txt", "report-sibling.txt", 20);
    let folder_children = [inner.clone(), sibling.clone()];
    let folder = dir("/root/folder", "folder", &folder_children);
    let hidden_file = file("/root/report-hidden.txt", "report-hidden.txt", 50);
    let visible = file("/root/report-visible.txt", "report-visible.txt", 10);
    let root_children = [folder.clone(), hidden_file.clone(), visible.clone()];
    let root = dir("/root", "root", &root_children);
    let store = store(
        &root,
        &[
            (&root, &root_children),
            (&folder, &folder_children),
            (&inner, std::slice::from_ref(&nested)),
        ],
    );
    let mut service = FileSearchService::new();
    let snapshot = snapshot_id(1);
    let sort_order = size_reverse();
    let metadata_query = kind(ItemKindFilter::File);

    let metadata_before_index = search_hiding(
        &mut service,
        snapshot,
        &store,
        &metadata_query,
        &sort_order,
        &[&inner.id, &hidden_file.id],
    );
    let text_results = search_hiding(
        &mut service,
        snapshot,
        &store,
        &text("report"),
        &sort_order,
        &[&folder.id],
    );
    let metadata_from_index = search_hiding(
        &mut service,
        snapshot,
        &store,
        &metadata_query,
        &sort_order,
        &[&inner.id, &hidden_file.id],
    );
    let unhidden = search(&mut service, snapshot, &store, &metadata_query, &sort_order);

    assert_eq!(ids(&metadata_before_index), [&sibling.id, &visible.id]);
    assert_eq!(ids(&text_results), [&hidden_file.id, &visible.id]);
    assert_eq!(ids(&metadata_from_index), [&sibling.id, &visible.id]);
    assert_eq!(
        ids(&unhidden),
        [&hidden_file.id, &nested.id, &sibling.id, &visible.id]
    );
}

#[test]
fn structured_query_combines_text_kind_and_allocated_size_across_scopes() {
    let small_target = file("/root/small-target.bin", "small-target.bin", 499_999_999);
    let boundary_target = file("/root/boundary-target.bin", "boundary-target.bin", 500_000_000);
    let large_target = file("/root/large-target.bin", "large-target.bin", 500_000_001);
    let large_other = file("/root/large-other.bin", "large-other.bin", 700_000_000);
    let large_folder = dir(
        "/root/target-folder",
        "target-folder",
        std::slice::from_ref(&large_other),
    );
    let nodes = [
        small_target,
        boundary_target,
        large_target.clone(),
        large_folder.clone(),
    ];
    let root = dir("/root", "root", &nodes);
    let store = store(
        &root,
        &[
            (&root, &nodes),
            (&large_folder, std::slice::from_ref(&large_other)),
        ],
    );
    let query = FileBrowserQuery {
        text: "target".to_owned(),
        item_kind: Some(ItemKindFilter::File),
        allocated_size: Some(size_filter(SizeRelation::GreaterThan, 500_000_000)),
    };
    let sort_order = size_reverse();

    let current = current_contents(&nodes, &query, &sort_order, Some(&store));
    let entire = search(
        &mut FileSearchService::new(),
        snapshot_id(1),
        &store,
        &query,
        &sort_order,
    );

    assert_eq!(ids(&current), [&large_target.id]);
    assert_eq!(ids(&entire), [&large_target.id]);
}

#[test]
fn metadata_search_preserves_kinds_sizes_and_order_before_and_after_text_search() {
    let a = file("/root/a.txt", "a.txt", 10);
    let nested = file("/root/folder/b.txt", "b.txt", 20);
    let folder = dir("/root/folder", "folder", std::slice::from_ref(&nested));
    let payload = file("/root/app/c.txt", "c.txt", 30);
    let package = dir_with("/root/app", "app", std::slice::from_ref(&payload), true);
    let link = file_with(
        "/root/link",
        "link",
        FileOptions {
            size: Some(20),
            is_symbolic_link: true,
            ..FileOptions::default()
        },
    );
    let synthetic = file_with(
        "/root/other",
        "other",
        FileOptions {
            size: Some(20),
            is_synthetic: true,
            ..FileOptions::default()
        },
    );
    let children = [
        a.clone(),
        folder.clone(),
        package.clone(),
        link.clone(),
        synthetic.clone(),
    ];
    let root = dir("/root", "root", &children);
    let store = store(
        &root,
        &[
            (&root, &children),
            (&folder, std::slice::from_ref(&nested)),
            (&package, std::slice::from_ref(&payload)),
        ],
    );
    let mut service = FileSearchService::new();
    let snapshot = snapshot_id(1);
    let cases: Vec<(FileBrowserQuery, Vec<&str>)> = vec![
        (
            FileBrowserQuery {
                text: " \n ".to_owned(),
                item_kind: Some(ItemKindFilter::File),
                allocated_size: None,
            },
            vec![&payload.id, &nested.id, &a.id],
        ),
        (kind(ItemKindFilter::Folder), vec![&folder.id]),
        (kind(ItemKindFilter::Package), vec![&package.id]),
        (
            FileBrowserQuery {
                allocated_size: Some(size_filter(SizeRelation::AtLeast, 20)),
                ..FileBrowserQuery::default()
            },
            vec![
                &package.id,
                &payload.id,
                &folder.id,
                &nested.id,
                &link.id,
                &synthetic.id,
            ],
        ),
        (
            FileBrowserQuery {
                item_kind: Some(ItemKindFilter::File),
                allocated_size: Some(size_filter(SizeRelation::GreaterThan, 20)),
                ..FileBrowserQuery::default()
            },
            vec![&payload.id],
        ),
    ];

    for has_text_index in [false, true] {
        if has_text_index {
            let text_matches = search(&mut service, snapshot, &store, &text("/folder/b"), &[]);
            assert_eq!(ids(&text_matches), [&nested.id]);
        }
        for (query, expected) in &cases {
            let results = search(&mut service, snapshot, &store, query, &[]);
            assert_eq!(
                &ids(&results),
                expected,
                "{query:?}, text index: {has_text_index}"
            );
        }
    }
}

#[test]
fn allocated_size_relations_handle_exact_boundary() {
    let boundary: i64 = 500_000_000;

    assert!(!size_filter(SizeRelation::GreaterThan, boundary).matches(boundary));
    assert!(size_filter(SizeRelation::AtLeast, boundary).matches(boundary));
    assert!(!size_filter(SizeRelation::LessThan, boundary).matches(boundary));
    assert!(size_filter(SizeRelation::AtMost, boundary).matches(boundary));
}

/// Swift checks the editable text with `FloatingPointFormatStyle`; here the
/// same precision (`EDITING_FRACTION_DIGITS`, trailing zeros dropped) is
/// formatted with `format!`.
#[test]
#[allow(clippy::cast_precision_loss)]
fn size_units_preserve_editable_precision_and_reject_invalid_byte_counts() {
    let fractional_kilobytes: i64 = 1_500;
    let unit = SizeUnit::best_unit(fractional_kilobytes);
    let reopened_value = fractional_kilobytes as f64 / unit.bytes() as f64;

    assert_eq!(unit, SizeUnit::Kilobytes);
    assert_eq!(unit.byte_count(reopened_value), Some(fractional_kilobytes));
    assert_eq!(format_editing(reopened_value), "1.5");
    let megabyte_unit = SizeUnit::best_unit(1_230_000);
    let fractional_megabytes = 1_230_000_f64 / megabyte_unit.bytes() as f64;
    assert_eq!(megabyte_unit, SizeUnit::Megabytes);
    assert_eq!(format_editing(fractional_megabytes), "1.23");
    assert_eq!(megabyte_unit.byte_count(fractional_megabytes), Some(1_230_000));
    assert_eq!(SizeUnit::best_unit(500_000_000), SizeUnit::Megabytes);
    assert_eq!(SizeUnit::best_unit(1_500_000_000), SizeUnit::Gigabytes);
    assert_eq!(SizeUnit::best_unit(1_234_560), SizeUnit::Kilobytes);
    assert_eq!(SizeUnit::Kilobytes.byte_count(1.234), Some(1_234));
    assert_eq!(SizeUnit::Megabytes.byte_count(f64::NEG_INFINITY), None);
    assert_eq!(SizeUnit::Megabytes.byte_count(-1.0), None);
    assert_eq!(
        SizeUnit::Kilobytes.byte_count(i64::MAX as f64 / SizeUnit::Kilobytes.bytes() as f64),
        None
    );
}

/// Model test; ports the result assertion with the services the model's
/// entire-scan search uses (`FileSearchService.search`).
#[test]
fn entire_scan_supports_structured_filter_without_search_text() {
    let small = file("/root/small.bin", "small.bin", 100);
    let large = file("/root/large.bin", "large.bin", 1_000);
    let folder = dir("/root/folder", "folder", std::slice::from_ref(&large));
    let root_children = [small.clone(), folder.clone()];
    let root = dir("/root", "root", &root_children);
    let store = store(
        &root,
        &[(&root, &root_children), (&folder, std::slice::from_ref(&large))],
    );
    let query = FileBrowserQuery {
        item_kind: Some(ItemKindFilter::File),
        allocated_size: Some(size_filter(SizeRelation::GreaterThan, 500)),
        ..FileBrowserQuery::default()
    };

    assert!(query.is_active());
    let results = search(
        &mut FileSearchService::new(),
        snapshot_id(1),
        &store,
        &query,
        &size_reverse(),
    );
    assert_eq!(ids(&results), [&large.id]);
}

/// Model test; ports the result assertions with the services the model's
/// current-contents refresh uses (`visibleNodes`, then
/// `filteredAndSortedCurrentContents` with the default sort order).
#[test]
fn current_contents_hide_discard_pile_queued_nodes() {
    let hidden_file = file("/root/hidden.txt", "hidden.txt", 40);
    let visible_file = file("/root/visible.txt", "visible.txt", 10);
    let children = [hidden_file.clone(), visible_file.clone()];
    let root = dir("/root", "root", &children);
    let store = store(&root, &[(&root, &children)]);
    let displayed = |hidden: &HashSet<String>| {
        let visible = visible_nodes(children.to_vec(), hidden, Some(&store), never).expect("not cancelled");
        current_contents(
            &visible,
            &FileBrowserQuery::default(),
            &size_reverse(),
            Some(&store),
        )
    };

    let excluded = HashSet::from([hidden_file.id.clone()]);
    assert_eq!(ids(&displayed(&excluded)), [&visible_file.id]);
    assert_eq!(
        ids(&displayed(&HashSet::new())),
        [&hidden_file.id, &visible_file.id]
    );
}

#[test]
fn hidden_node_filtering_checks_cancellation() {
    let nodes: Vec<FileNodeRecord> = (0..600)
        .map(|index| file1(&format!("/root/file-{index}.txt"), &format!("file-{index}.txt")))
        .collect();
    let root = dir("/root", "root", &nodes);
    let store = store(&root, &[(&root, &nodes)]);
    let probe = CancellationProbe::new(3);

    let result = visible_nodes(
        nodes.clone(),
        &HashSet::from([nodes[0].id.clone()]),
        Some(&store),
        || probe.check(),
    );
    assert_eq!(result, Err(Cancelled));
}

/// Model test; ports the result assertion with `FileSearchService.search`
/// excluding the hidden folder, as the model passes its hidden node IDs.
#[test]
fn entire_scan_search_hides_descendants_of_excluded_folders() {
    let hidden_target = file("/root/folder/target-hidden.txt", "target-hidden.txt", 40);
    let hidden_folder = dir("/root/folder", "folder", std::slice::from_ref(&hidden_target));
    let visible_target = file("/root/target-visible.txt", "target-visible.txt", 10);
    let root_children = [hidden_folder.clone(), visible_target.clone()];
    let root = dir("/root", "root", &root_children);
    let store = store(
        &root,
        &[
            (&root, &root_children),
            (&hidden_folder, std::slice::from_ref(&hidden_target)),
        ],
    );

    let results = search_hiding(
        &mut FileSearchService::new(),
        snapshot_id(1),
        &store,
        &text("target"),
        &size_reverse(),
        &[&hidden_folder.id],
    );
    assert_eq!(ids(&results), [&visible_target.id]);
}

#[test]
fn equal_sort_values_fall_back_to_name_and_id() {
    let beta = file("/root/beta.txt", "Beta.txt", 10);
    let alpha_b = file("/root/b-alpha.txt", "Alpha.txt", 10);
    let alpha_a = file("/root/a-alpha.txt", "Alpha.txt", 10);
    let nodes = [beta.clone(), alpha_b.clone(), alpha_a.clone()];
    let sort_order = size_reverse();

    let current = current_contents(&nodes, &FileBrowserQuery::default(), &sort_order, None);
    assert_eq!(ids(&current), [&alpha_a.id, &alpha_b.id, &beta.id]);

    let root = dir("/root", "root", &nodes);
    let store = store(&root, &[(&root, &nodes)]);
    let results = search(
        &mut FileSearchService::new(),
        snapshot_id(1),
        &store,
        &text("txt"),
        &sort_order,
    );

    assert_eq!(ids(&results), [&alpha_a.id, &alpha_b.id, &beta.id]);
}

#[test]
fn sorts_by_displayed_file_count_and_modified_date_columns() {
    let older = date_since_1970(10.0);
    let newer = date_since_1970(20.0);
    let dated = |id: &str, name: &str, date: Timestamp| {
        file_with(
            id,
            name,
            FileOptions {
                last_modified: Some(date),
                ..FileOptions::default()
            },
        )
    };
    let package_payloads = [
        file1("/root/Sample.app/a.dat", "a.dat"),
        file1("/root/Sample.app/b.dat", "b.dat"),
        file1("/root/Sample.app/c.dat", "c.dat"),
    ];
    let hidden_package = dir_with("/root/Sample.app", "Sample.app", &package_payloads, true);
    let small_folder = dir(
        "/root/small",
        "small",
        &[dated("/root/small/a.txt", "a.txt", older)],
    );
    let large_folder = dir(
        "/root/large",
        "large",
        &[
            dated("/root/large/a.txt", "a.txt", older),
            dated("/root/large/b.txt", "b.txt", newer),
        ],
    );
    let old_file = dated("/root/old.txt", "old.txt", older);
    let new_file = dated("/root/new.txt", "new.txt", newer);
    let unknown_file = file1("/root/unknown.txt", "unknown.txt");
    let count_reverse = [FileNodeTableComparator::with_order(
        SortField::DescendantFileCount,
        SortOrder::Reverse,
    )];

    let file_count_results = current_contents(
        &[
            small_folder.clone(),
            large_folder.clone(),
            hidden_package.clone(),
            old_file.clone(),
        ],
        &FileBrowserQuery::default(),
        &count_reverse,
        None,
    );
    assert_eq!(
        ids(&file_count_results),
        [
            &large_folder.id,
            &old_file.id,
            &small_folder.id,
            &hidden_package.id
        ]
    );

    let root_children = [hidden_package.clone(), large_folder.clone(), old_file.clone()];
    let root = dir("/root", "root", &root_children);
    let visible_package_store = store(
        &root,
        &[(&root, &root_children), (&hidden_package, &package_payloads)],
    );
    let visible_file_count_results = current_contents(
        &[large_folder.clone(), hidden_package.clone(), old_file.clone()],
        &FileBrowserQuery::default(),
        &count_reverse,
        Some(&visible_package_store),
    );
    assert_eq!(
        ids(&visible_file_count_results),
        [&hidden_package.id, &large_folder.id, &old_file.id]
    );

    let modified_results = current_contents(
        &[new_file.clone(), unknown_file.clone(), old_file.clone()],
        &FileBrowserQuery::default(),
        &[FileNodeTableComparator::new(SortField::LastModified)],
        None,
    );
    assert_eq!(
        ids(&modified_results),
        [&unknown_file.id, &old_file.id, &new_file.id]
    );
}

#[test]
fn node_sorting_honors_cancellation_at_early_middle_and_final_polls() {
    for count in [600_i64, 20_000] {
        let nodes: Vec<FileNodeRecord> = (0..count)
            .map(|index| {
                file(
                    &format!("/root/file-{index}.txt"),
                    &format!("file-{index}.txt"),
                    index,
                )
            })
            .collect();
        let sort_order = size_reverse();
        let completed = CancellationProbe::new(usize::MAX);
        sorted(nodes.clone(), &sort_order, None, || completed.check()).expect("completes");
        for poll in [1, completed.check_count() / 2, completed.check_count()] {
            let cancelled = CancellationProbe::new(poll);
            let result = sorted(nodes.clone(), &sort_order, None, || cancelled.check());
            assert_eq!(result, Err(Cancelled), "count {count}, poll {poll}");
        }
    }
}

fn compare_by(
    sort_order: &[FileNodeTableComparator],
    lhs: &FileNodeRecord,
    rhs: &FileNodeRecord,
) -> Ordering {
    sort_order
        .iter()
        .map(|comparator| comparator.compare(lhs, rhs))
        .find(|result| *result != Ordering::Equal)
        .unwrap_or(Ordering::Equal)
}

#[test]
fn large_sort_preserves_order_across_sorted_runs() {
    let nodes: Vec<FileNodeRecord> = (0..20_000_i64)
        .map(|index| {
            if index % 3 == 0 {
                summarized_dir(
                    &format!("/root/folder-{index}"),
                    &format!("folder-{index}"),
                    index,
                    index % 7,
                )
            } else {
                file(
                    &format!("/root/file-{index}.dat"),
                    &format!("file-{index}.dat"),
                    index,
                )
            }
        })
        .collect();

    let sorted_by_size = sorted_nodes(&nodes, &size_reverse());
    let reversed: Vec<&str> = nodes.iter().rev().map(|node| node.id.as_str()).collect();
    assert_eq!(ids(&sorted_by_size), reversed);

    let sort_order = [
        FileNodeTableComparator::new(SortField::ItemKind),
        FileNodeTableComparator::with_order(SortField::DescendantFileCount, SortOrder::Reverse),
        FileNodeTableComparator::with_order(SortField::AllocatedSize, SortOrder::Reverse),
    ];
    let mut expected = nodes.clone();
    // Allocated sizes are unique in this fixture.
    expected.sort_by(|lhs, rhs| compare_by(&sort_order, lhs, rhs));
    assert_eq!(ids(&sorted_nodes(&nodes, &sort_order)), ids(&expected));
}

#[test]
fn sort_order_matches_table_comparators() {
    let older = date_since_1970(10.0);
    let newer = date_since_1970(20.0);
    let alpha = file_with(
        "/root/alpha.txt",
        "alpha.txt",
        FileOptions {
            size: Some(10),
            last_modified: Some(newer),
            ..FileOptions::default()
        },
    );
    let beta = file("/root/beta.txt", "beta.txt", 30);
    let folder_child = |id: &str, name: &str| {
        file_with(
            id,
            name,
            FileOptions {
                size: Some(10),
                last_modified: Some(older),
                ..FileOptions::default()
            },
        )
    };
    let folder = dir(
        "/root/folder",
        "folder",
        &[
            folder_child("/root/folder/a.txt", "a.txt"),
            folder_child("/root/folder/b.txt", "b.txt"),
        ],
    );
    let nodes = [folder.clone(), beta.clone(), alpha.clone()];

    let name_results = sorted_nodes(&nodes, &[FileNodeTableComparator::new(SortField::Name)]);
    assert_eq!(ids(&name_results), [&alpha.id, &beta.id, &folder.id]);

    let size_results = sorted_nodes(&nodes, &size_reverse());
    assert_eq!(ids(&size_results), [&beta.id, &folder.id, &alpha.id]);

    let kind_results = sorted_nodes(&nodes, &[FileNodeTableComparator::new(SortField::ItemKind)]);
    assert_eq!(ids(&kind_results), [&alpha.id, &beta.id, &folder.id]);

    let count_results = sorted_nodes(
        &nodes,
        &[FileNodeTableComparator::with_order(
            SortField::DescendantFileCount,
            SortOrder::Reverse,
        )],
    );
    assert_eq!(ids(&count_results), [&folder.id, &alpha.id, &beta.id]);

    let modified_results = sorted_nodes(&nodes, &[FileNodeTableComparator::new(SortField::LastModified)]);
    assert_eq!(ids(&modified_results), [&beta.id, &folder.id, &alpha.id]);
}

#[test]
fn sort_order_uses_secondary_descriptor_before_deterministic_fallback() {
    let older = date_since_1970(10.0);
    let newer = date_since_1970(20.0);
    let dated = |id: &str, name: &str, date: Timestamp| {
        file_with(
            id,
            name,
            FileOptions {
                size: Some(10),
                last_modified: Some(date),
                ..FileOptions::default()
            },
        )
    };
    let alpha = dated("/root/alpha.txt", "alpha.txt", older);
    let zeta = dated("/root/zeta.txt", "zeta.txt", newer);

    let secondary_result = sorted_nodes(
        &[alpha.clone(), zeta.clone()],
        &[
            FileNodeTableComparator::with_order(SortField::AllocatedSize, SortOrder::Reverse),
            FileNodeTableComparator::with_order(SortField::LastModified, SortOrder::Reverse),
        ],
    );
    let fallback_result = sorted_nodes(&[zeta.clone(), alpha.clone()], &size_reverse());

    assert_eq!(ids(&secondary_result), [&zeta.id, &alpha.id]);
    assert_eq!(ids(&fallback_result), [&alpha.id, &zeta.id]);
}

#[test]
fn name_order_matches_localized_standard_compare() {
    let names = [
        "file2",
        "file10",
        "file02",
        "File2",
        "FILE10",
        "1.10",
        "1.9",
        "v1.2.10",
        "v1.2.9",
        "readme",
        "README",
        "ReadMe",
        "e",
        "é",
        "e\u{301}",
        "É",
        "è",
        "Ä",
        "A\u{308}",
        "a",
        "ä",
        "résumé",
        "re\u{301}sume\u{301}",
        "resume",
        "ß",
        "ss",
        "ﬁle",
        "ＡＢＣ",
        "ABC",
        "abc",
        "ｱ",
        "ア",
        "ガ",
        "カ\u{3099}",
        "日本語",
        "中文",
        "한국어",
        "Ελληνικά",
        "Кириллица",
        "العربية",
        "١٢٣",
        "123",
        "🙂",
        "👍🏽",
        ".hidden",
        "_x",
        "-x",
        " space",
        "item-0001.dat",
        "item-1.dat",
    ];
    let nodes: Vec<FileNodeRecord> = ["/b", "/a"]
        .iter()
        .flat_map(|folder| {
            names
                .iter()
                .enumerate()
                .map(move |(offset, name)| file(&format!("{folder}/{name}"), name, (offset % 3) as i64))
        })
        .collect();

    for comparator in [
        FileNodeTableComparator::new(SortField::Name),
        FileNodeTableComparator::with_order(SortField::Name, SortOrder::Reverse),
        FileNodeTableComparator::with_order(SortField::AllocatedSize, SortOrder::Reverse),
    ] {
        let mut expected = nodes.clone();
        expected.sort_by(|lhs, rhs| {
            comparator
                .compare(lhs, rhs)
                .then_with(|| localized_standard_compare(display_name(lhs), display_name(rhs)))
                .then_with(|| localized_standard_compare(&lhs.id, &rhs.id))
        });
        let sorted_ids = sorted_nodes(&nodes, &[comparator]);
        assert_eq!(ids(&sorted_ids), ids(&expected), "{comparator:?}");
    }
}

#[test]
fn search_service_matches_ancestor_and_boundary_path_queries() {
    let resume = file1("/root/Archívé/Projects/Résumé.pdf", "Résumé.pdf");
    let report = file1("/root/Archívé/Projects/Report.txt", "Report.txt");
    let project_children = [resume.clone(), report.clone()];
    let projects = dir("/root/Archívé/Projects", "Projects", &project_children);
    let archive = dir("/root/Archívé", "Archívé", std::slice::from_ref(&projects));
    let root = dir("/root", "root", std::slice::from_ref(&archive));
    let store = store(
        &root,
        &[
            (&root, std::slice::from_ref(&archive)),
            (&archive, std::slice::from_ref(&projects)),
            (&projects, &project_children),
        ],
    );
    let mut service = FileSearchService::new();
    let snapshot = snapshot_id(1);
    let cases: [(&str, Vec<&str>); 5] = [
        (
            "/archive",
            vec![&archive.id, &projects.id, &resume.id, &report.id],
        ),
        ("hive/pro", vec![&projects.id, &resume.id, &report.id]),
        ("projects/resu", vec![&resume.id]),
        ("\\ARCHÍVE\\PROJECTS\\RÉSU", vec![&resume.id]),
        ("/archive/projects/", vec![&resume.id, &report.id]),
    ];

    for (query, expected_ids) in cases {
        let results = search(&mut service, snapshot, &store, &text(query), &[]);
        let result_ids: HashSet<&str> = ids(&results).into_iter().collect();
        let expected: HashSet<&str> = expected_ids.iter().copied().collect();

        assert_eq!(result_ids, expected, "Query: {query}");
        assert_eq!(results.len(), expected.len(), "Query: {query}");
    }
}

fn names(records: &[FileNodeRecord]) -> Vec<&str> {
    records.iter().map(|r| r.name.as_str()).collect()
}

#[test]
fn search_service_replaces_index_for_different_tree_with_same_snapshot_id() {
    let snapshot = snapshot_id(1);
    let original_file = search_file("stable-file", "/root/old/alpha.txt", "alpha.txt", false);
    let original_folder = dir("/root/old", "old", std::slice::from_ref(&original_file));
    let original_root = dir("/root", "root", std::slice::from_ref(&original_folder));
    let original_store = store(
        &original_root,
        &[
            (&original_root, std::slice::from_ref(&original_folder)),
            (&original_folder, std::slice::from_ref(&original_file)),
        ],
    );
    let replacement_file = search_file(&original_file.id, "/root/new/beta.txt", "beta.txt", false);
    let replacement_root = dir(
        &original_root.id,
        &original_root.name,
        std::slice::from_ref(&replacement_file),
    );
    let replacement_store = store(
        &replacement_root,
        &[(&replacement_root, std::slice::from_ref(&replacement_file))],
    );
    let mut service = FileSearchService::new();

    let original_matches = search(&mut service, snapshot, &original_store, &text("/old/alpha"), &[]);
    let replacement_metadata_matches = search(
        &mut service,
        snapshot,
        &replacement_store,
        &kind(ItemKindFilter::File),
        &[],
    );
    let replacement_matches = search(
        &mut service,
        snapshot,
        &replacement_store,
        &text("/new/beta"),
        &[],
    );
    let stale_path_matches = search(
        &mut service,
        snapshot,
        &replacement_store,
        &text("/old/alpha"),
        &[],
    );
    let restored_original_matches = search(&mut service, snapshot, &original_store, &text("/old/alpha"), &[]);

    assert_eq!(names(&original_matches), ["alpha.txt"]);
    assert_eq!(names(&replacement_metadata_matches), ["beta.txt"]);
    assert_eq!(names(&replacement_matches), ["beta.txt"]);
    assert!(stale_path_matches.is_empty());
    assert_eq!(names(&restored_original_matches), ["alpha.txt"]);
}

#[test]
fn search_service_pruning_and_repeated_searches_preserve_results() {
    let target = file1("/root/target.txt", "target.txt");
    let root = dir("/root", "root", std::slice::from_ref(&target));
    let store = store(&root, &[(&root, std::slice::from_ref(&target))]);
    let mut service = FileSearchService::new();
    let snapshot = snapshot_id(1);

    let result_ids = |service: &mut FileSearchService| -> Vec<String> {
        search(service, snapshot, &store, &text("/root/target"), &[])
            .into_iter()
            .map(|node| node.id)
            .collect()
    };

    let baseline = result_ids(&mut service);
    assert_eq!(baseline, std::slice::from_ref(&target.id));
    let repeated = result_ids(&mut service);
    assert_eq!(repeated, baseline);

    service.prune_indexes(Some(snapshot));
    let retained = result_ids(&mut service);
    assert_eq!(retained, baseline);

    service.prune_indexes(Some(snapshot_id(2)));
    let rebuilt_after_snapshot_prune = result_ids(&mut service);
    assert_eq!(rebuilt_after_snapshot_prune, baseline);

    service.prune_indexes(None);
    let rebuilt_after_full_prune = result_ids(&mut service);
    assert_eq!(rebuilt_after_full_prune, baseline);
}

/// Swift cancels the task before the search starts; here the check fails
/// from its first call.
#[test]
fn search_service_honors_pre_cancellation_and_remains_reusable() {
    let target = file1("/root/target.txt", "target.txt");
    let root = dir("/root", "root", std::slice::from_ref(&target));
    let store = store(&root, &[(&root, std::slice::from_ref(&target))]);
    let no_hidden = HashSet::new();
    for (offset, query) in [text("target"), kind(ItemKindFilter::File)].iter().enumerate() {
        let mut service = FileSearchService::new();
        let snapshot = snapshot_id(offset as u128);

        let cancelled_cold_search =
            service.search(snapshot, &store, query, &[], &no_hidden, || Err(Cancelled));
        assert_eq!(cancelled_cold_search, Err(Cancelled));

        let warmed_results = search(&mut service, snapshot, &store, query, &[]);
        assert_eq!(ids(&warmed_results), [&target.id]);

        let cancelled_warm_search =
            service.search(snapshot, &store, query, &[], &no_hidden, || Err(Cancelled));
        assert_eq!(cancelled_warm_search, Err(Cancelled));

        let repeated_results = search(&mut service, snapshot, &store, query, &[]);
        assert_eq!(repeated_results, warmed_results);
    }
}

#[test]
fn search_handles_exceptional_paths_and_display_names() {
    let synthetic = search_file("synthetic-child", "/scan", "Synthetic Usage", true);
    let detached = search_file("detached-child", "/detached/place/odd.bin", "Odd", false);
    let renamed = search_file("renamed-child", "/scan/on-disk.txt", "Friendly Résumé", false);
    let repeated_separator = search_file(
        "repeated-separator-child",
        "/scan//double-only.bin",
        "Repeated Separator",
        false,
    );
    let repeated_root_separator = search_file(
        "repeated-root-separator-child",
        "//leading-only.bin",
        "Repeated Root Separator",
        false,
    );
    // Swift `url: URL(string: "relative-node")!`, whose path is "relative-node".
    let relative = search_file("relative-child", "relative-node", "Relative", false);
    let overlapping_prefix_file = search_file(
        "/scan/abababa/ababa.txt",
        "/scan/abababa/ababa.txt",
        "ababa.txt",
        false,
    );
    let overlapping_prefix_folder = dir(
        "/scan/abababa",
        "abababa",
        std::slice::from_ref(&overlapping_prefix_file),
    );
    let scan_children = [
        synthetic.clone(),
        detached.clone(),
        renamed.clone(),
        repeated_separator.clone(),
        repeated_root_separator.clone(),
        relative.clone(),
        overlapping_prefix_folder.clone(),
    ];
    let scan = dir("/scan", "scan", &scan_children);
    let root = dir("/", "/", std::slice::from_ref(&scan));
    let store = store(
        &root,
        &[
            (&root, std::slice::from_ref(&scan)),
            (&scan, &scan_children),
            (
                &overlapping_prefix_folder,
                std::slice::from_ref(&overlapping_prefix_file),
            ),
        ],
    );
    let mut service = FileSearchService::new();
    let snapshot = snapshot_id(1);
    let all_nodes = [
        &scan,
        &synthetic,
        &detached,
        &renamed,
        &repeated_separator,
        &repeated_root_separator,
        &relative,
        &overlapping_prefix_folder,
        &overlapping_prefix_file,
    ];
    let path_queries = [
        "/",
        "//",
        "/scan",
        "/scan/",
        "/scan/synthetic",
        "/detached/place/odd",
        "/scan/friendly",
        "/scan/on-disk",
        "/scan//double-only",
        "/scan/double-only",
        "//leading-only",
        "/leading-only",
        "ababab/ababa",
        "/scan/abababa/ababa",
    ];
    let mut cases: Vec<(&str, Vec<&str>)> = path_queries
        .iter()
        .map(|&text| {
            let expected = all_nodes
                .iter()
                .filter(|node| node.path.contains(text))
                .map(|node| node.id.as_str())
                .collect();
            (text, expected)
        })
        .collect();
    cases.push(("friendly resume", vec![&renamed.id]));
    cases.push(("\\SCAN\\ON-DISK", vec![&renamed.id]));

    for (query_text, mut expected_ids) in cases {
        let results = search(&mut service, snapshot, &store, &text(query_text), &[]);
        let mut result_ids = ids(&results);
        result_ids.sort_unstable();
        expected_ids.sort_unstable();

        assert_eq!(result_ids, expected_ids, "Query: {query_text}");
    }
}

/// Model test; ports the result assertion with `FileSearchService.search` and
/// the model's default sort order.
#[test]
fn entire_scan_publishes_sorted_matches_after_search_completes() {
    let small_target = file("/root/target-small.txt", "target-small.txt", 5);
    let large_target = file("/root/target-large.txt", "target-large.txt", 50);
    let other = file("/root/other.log", "other.log", 10);
    let children = [small_target.clone(), large_target.clone(), other];
    let root = dir("/root", "root", &children);
    let store = store(&root, &[(&root, &children)]);

    let results = search(
        &mut FileSearchService::new(),
        snapshot_id(1),
        &store,
        &text("target"),
        &size_reverse(),
    );
    assert_eq!(ids(&results), [&large_target.id, &small_target.id]);
}
