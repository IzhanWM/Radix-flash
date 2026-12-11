//! Ports of `ScanEngineTests.swift` scans for packages and automatic
//! summaries. Foundation's package classification is replaced by a test
//! provider that treats `.app`, `.appex` and `.bundle` directories as packages.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use radix_core::Cancelled;
use radix_core::progress::ScanMetrics;
use radix_core::record::FileNodeRecord;
use radix_core::snapshot::{ScanOptions, ScanSnapshot, ScanTarget};
use radix_core::store::FileTreeStore;
use radix_fs::posix::PosixFileSystem;
use radix_scan::engine::{ScanEngine, ScanProgressEvent};
use radix_scan::metadata::ScanMetadataLoader;
use radix_scan::package::PackageClassifier;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "radix-summaries-{label}-{}-{}",
            std::process::id(),
            radix_core::snapshot::new_snapshot_id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, relative: &str, bytes: usize, fill: u8) -> PathBuf {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![fill; bytes]).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn engine() -> ScanEngine<PosixFileSystem> {
    let provider = Arc::new(|path: &str| {
        Some(path.ends_with(".app") || path.ends_with(".appex") || path.ends_with(".bundle"))
    });
    let loader = ScanMetadataLoader::new().with_package_classifier(PackageClassifier::new(provider));
    ScanEngine::new(Arc::new(PosixFileSystem)).with_metadata_loader(loader)
}

fn never() -> Result<(), Cancelled> {
    Ok(())
}

fn scan_with_metrics(root: &Path, options: &ScanOptions) -> (ScanSnapshot, Vec<ScanMetrics>) {
    let target = ScanTarget::from_path(root.to_str().unwrap(), None, None);
    let progress = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&progress);
    let snapshot = engine()
        .scan(
            &target,
            options,
            move |event| {
                if let ScanProgressEvent::Progress(metrics) = event {
                    sink.lock().unwrap().push(metrics);
                }
            },
            never,
        )
        .expect("scan succeeds");
    let metrics = std::mem::take(&mut *progress.lock().unwrap());
    (snapshot, metrics)
}

fn scan(root: &Path, options: &ScanOptions) -> ScanSnapshot {
    scan_with_metrics(root, options).0
}

fn node(snapshot: &ScanSnapshot, path: &Path) -> FileNodeRecord {
    snapshot
        .tree_store
        .node_by_id(path.to_str().unwrap())
        .cloned()
        .unwrap_or_else(|| panic!("missing {}", path.display()))
}

fn has_children(snapshot: &ScanSnapshot, node: &FileNodeRecord) -> bool {
    snapshot.tree_store.contains_children(Some(&node.id))
}

fn auto_summary_options(min_files: i64, max_average: i64) -> ScanOptions {
    let mut options = ScanOptions::default();
    options.auto_summarize_min_file_count = Some(min_files);
    options.auto_summarize_max_average_file_size = Some(max_average);
    options.auto_summarize_min_depth_for_summarization = Some(2);
    options
}

#[test]
fn packages_are_leaf_nodes_by_default() {
    let root = TempDir::new("package-leaf");
    root.write("Sample.app/Contents/MacOS/Binary", 6, 1);
    let snapshot = scan(root.path(), &ScanOptions::default());
    let package = node(&snapshot, &root.path().join("Sample.app"));
    assert!(package.is_package && package.is_directory);
    assert!(!has_children(&snapshot, &package));
    assert_eq!(package.descendant_file_count, 1);
    assert!(package.logical_size >= 6);
    assert_eq!(snapshot.aggregate_stats().file_count, 1);
}

#[test]
fn package_leaf_nodes_include_nested_package_contents() {
    let root = TempDir::new("nested-package");
    root.write(
        "Host.app/Contents/PlugIns/Nested.appex/Contents/MacOS/NestedBinary",
        2_048,
        0x5A,
    );
    let snapshot = scan(root.path(), &ScanOptions::default());
    let package = node(&snapshot, &root.path().join("Host.app"));
    assert_eq!(package.descendant_file_count, 1);
    assert!(package.logical_size >= 2_048);
}

#[test]
fn package_leaf_sizes_ignore_nested_directory_entries() {
    let root = TempDir::new("package-sizes");
    root.write(
        "Deep.app/Contents/Frameworks/A.framework/Resources/B.bundle/C.txt",
        1_024,
        0x7F,
    );
    let snapshot = scan(root.path(), &ScanOptions::default());
    let package = node(&snapshot, &root.path().join("Deep.app"));
    assert_eq!(package.descendant_file_count, 1);
    assert_eq!(package.logical_size, 1_024);
    assert!(package.allocated_size >= 1_024);
}

#[test]
fn package_root_hard_links_only_count_allocated_storage_once() {
    let root = TempDir::new("package-links");
    let original = root.write("Linked.app/Contents/Resources/original.bin", 4_096, 0xCA);
    fs::hard_link(
        &original,
        root.path().join("Linked.app/Contents/Resources/linked.bin"),
    )
    .unwrap();
    let snapshot = scan(&root.path().join("Linked.app"), &ScanOptions::default());
    let root_node = snapshot.root();
    assert_eq!(root_node.descendant_file_count, 2);
    assert_eq!(root_node.logical_size, 8_192);
    assert!(root_node.allocated_size > 0);
    assert!(root_node.allocated_size < root_node.logical_size);
    assert_eq!(
        snapshot.aggregate_stats().total_allocated_size,
        root_node.allocated_size
    );
}

#[test]
fn hard_link_crossing_atomic_package_and_visible_file_uses_lexicographic_owner() {
    let root = TempDir::new("package-cross-link");
    let visible = root.write("a-shared.bin", 4_096, 0xA6);
    fs::create_dir_all(root.path().join("z.app/Contents/Resources")).unwrap();
    fs::hard_link(&visible, root.path().join("z.app/Contents/Resources/shared.bin")).unwrap();
    let package_path = root.path().join("z.app");
    let package_minimum = ScanMetadataLoader::new()
        .metadata(&PosixFileSystem, package_path.to_str().unwrap(), false)
        .unwrap()
        .allocated_size;
    let snapshot = scan(root.path(), &ScanOptions::default());
    let file = node(&snapshot, &visible);
    let package = node(&snapshot, &package_path);
    assert!(file.allocated_size > 0, "the smaller path owns the storage");
    assert_eq!(package.allocated_size, package_minimum);
    assert_eq!(package.descendant_file_count, 1);
    assert_eq!(snapshot.root().logical_size, 8_192);
    assert_eq!(
        snapshot.root().allocated_size,
        file.allocated_size + package.allocated_size
    );
    assert_eq!(
        snapshot.aggregate_stats().total_allocated_size,
        snapshot.root().allocated_size
    );
}

#[test]
fn packages_can_be_expanded_when_enabled() {
    let root = TempDir::new("package-expanded");
    root.write("Sample.app/Contents/MacOS/Binary", 6, 1);
    let mut options = ScanOptions::default();
    options.treat_packages_as_directories = true;
    let snapshot = scan(root.path(), &options);
    let package = node(&snapshot, &root.path().join("Sample.app"));
    assert!(has_children(&snapshot, &package));
    assert_eq!(package.descendant_file_count, 1);
}

#[test]
fn package_leaf_excludes_hidden_contents_when_hidden_files_disabled() {
    let root = TempDir::new("package-hidden");
    root.write("Sample.app/Contents/MacOS/Binary", 128, 1);
    root.write("Sample.app/Contents/Resources/.secret", 256, 2);
    let snapshot = scan(root.path(), &ScanOptions::default());
    let package = node(&snapshot, &root.path().join("Sample.app"));
    assert_eq!(package.descendant_file_count, 1);
    assert_eq!(package.logical_size, 128);
    assert!(package.allocated_size >= 128);
}

#[test]
fn excluded_files_do_not_contribute_through_package_summaries() {
    let root = TempDir::new("package-excluded");
    root.write("Sample.app/Contents/MacOS/Binary", 128, 1);
    root.write("Sample.app/Contents/Resources/debug.log", 4_096, 2);
    let mut options = ScanOptions::default();
    options.exclusion_patterns = vec!["*.log".to_owned()];
    let snapshot = scan(root.path(), &options);
    let package = node(&snapshot, &root.path().join("Sample.app"));
    assert_eq!(package.descendant_file_count, 1);
    assert_eq!(package.logical_size, 128);
}

#[test]
fn deep_tiny_file_directory_is_auto_summarized() {
    let root = TempDir::new("deep-tiny");
    for index in 0..12u8 {
        root.write(&format!("projects/cache/shard-{index}/payload.tmp"), 32, index);
    }
    let snapshot = scan(root.path(), &auto_summary_options(10, 256));
    let cache = node(&snapshot, &root.path().join("projects/cache"));
    assert!(cache.is_auto_summarized);
    assert!(!has_children(&snapshot, &cache));
    assert_eq!(cache.descendant_file_count, 12);
}

#[test]
fn node_modules_pnpm_store_auto_summarizes_at_shallow_depth() {
    let root = TempDir::new("pnpm");
    for index in 0..20u8 {
        root.write(
            &format!("node_modules/.pnpm/left-pad@1.3.0/node_modules/left-pad/file-{index}.js"),
            32,
            index,
        );
    }
    let mut options = auto_summary_options(20, 256);
    options.include_hidden_files = true;
    let snapshot = scan(root.path(), &options);
    let node_modules = node(&snapshot, &root.path().join("node_modules"));
    assert!(node_modules.is_auto_summarized);
    assert!(!has_children(&snapshot, &node_modules));
    assert_eq!(node_modules.descendant_file_count, 20);
}

#[test]
fn scoped_node_package_container_auto_summarizes_at_shallow_depth() {
    let root = TempDir::new("scoped");
    for index in 0..20u8 {
        root.write(
            &format!("node_modules/@radix-ui/colors/dist/token-{index}.js"),
            24,
            index,
        );
    }
    let snapshot = scan(&root.path().join("node_modules"), &auto_summary_options(20, 256));
    let scope = node(&snapshot, &root.path().join("node_modules/@radix-ui"));
    assert!(scope.is_auto_summarized);
    assert!(!has_children(&snapshot, &scope));
    assert_eq!(scope.descendant_file_count, 20);
}

#[test]
fn nested_node_modules_forest_auto_summarizes_through_sparse_parent() {
    let root = TempDir::new("forest");
    for index in 0..20u8 {
        root.write(
            &format!("workspace/packages/app/node_modules/vite/dist/client/chunk-{index}.js"),
            40,
            index,
        );
    }
    let snapshot = scan(root.path(), &auto_summary_options(20, 256));
    let node_modules = node(
        &snapshot,
        &root.path().join("workspace/packages/app/node_modules"),
    );
    assert!(node_modules.is_auto_summarized);
    assert!(!has_children(&snapshot, &node_modules));
    assert_eq!(node_modules.descendant_file_count, 20);
}

#[test]
fn sparse_ancestor_defers_auto_summarization_to_dense_descendant() {
    let root = TempDir::new("sparse");
    for index in 0..20u8 {
        root.write(&format!("projects/cache/dense/payload-{index}.tmp"), 32, index);
    }
    let snapshot = scan(root.path(), &auto_summary_options(20, 256));
    let cache = node(&snapshot, &root.path().join("projects/cache"));
    let dense = node(&snapshot, &root.path().join("projects/cache/dense"));
    assert!(!cache.is_auto_summarized);
    assert!(dense.is_auto_summarized);
    assert!(!has_children(&snapshot, &dense));
    assert_eq!(dense.descendant_file_count, 20);
}

#[test]
fn auto_summarized_directory_includes_package_leaf_contents() {
    let root = TempDir::new("summary-package");
    for index in 0..12u8 {
        root.write(&format!("projects/cache/file_{index}.tmp"), 32, index);
    }
    root.write("projects/cache/Tool.app/Contents/MacOS/Tool", 2_048, 0x5A);
    let snapshot = scan(root.path(), &auto_summary_options(10, 256));
    let cache = node(&snapshot, &root.path().join("projects/cache"));
    assert!(cache.is_auto_summarized);
    assert_eq!(cache.descendant_file_count, 13);
    assert!(cache.logical_size >= 12 * 32 + 2_048);
    assert_eq!(snapshot.aggregate_stats().file_count, 13);
    let rebuilt = FileTreeStore::from_maps(
        snapshot.tree_store.root_id(),
        snapshot.tree_store.nodes_by_id(),
        &snapshot.tree_store.child_ids_by_id(),
        None,
    );
    assert_eq!(rebuilt.aggregate_stats(), snapshot.aggregate_stats());
}

#[test]
fn auto_summarized_directory_counts_as_single_visited_directory() {
    let root = TempDir::new("visited");
    for index in 0..20u8 {
        root.write(&format!("projects/cache/file_{index}.tmp"), 32, index);
    }
    let (_, metrics) = scan_with_metrics(root.path(), &auto_summary_options(10, 256));
    let last = metrics.last().expect("progress was reported");
    assert_eq!(last.directories_visited, 3);
    assert_eq!(last.files_visited, 20);
}

#[test]
fn auto_summarized_directory_releases_child_directory_discovery_counts() {
    let root = TempDir::new("release-counts");
    for index in 0..12u8 {
        root.write(&format!("projects/cache/shard-{index}/payload.tmp"), 32, index);
    }
    let (snapshot, metrics) = scan_with_metrics(root.path(), &auto_summary_options(10, 256));
    let cache = node(&snapshot, &root.path().join("projects/cache"));
    let last = metrics.last().expect("progress was reported");
    assert!(cache.is_auto_summarized);
    assert_eq!(last.enumerated_directory_count, 3);
    assert_eq!(last.discovered_directory_count, 3);
    assert_eq!(last.pending_directory_count, 0);
    assert!(
        (last.progress_fraction - 1.0).abs() <= 0.0001,
        "{}",
        last.progress_fraction
    );
}

#[test]
fn directory_not_auto_summarized_when_files_are_large() {
    let root = TempDir::new("large-files");
    for index in 0..20u8 {
        root.write(&format!("projects/cache/file_{index}.dat"), 100_000, index);
    }
    let snapshot = scan(root.path(), &auto_summary_options(10, 4_096));
    let cache = node(&snapshot, &root.path().join("projects/cache"));
    assert!(!cache.is_auto_summarized);
    assert_eq!(snapshot.tree_store.child_count(Some(&cache.id)), 20);
}

#[test]
fn rejected_auto_summary_probe_reuses_listings_across_sibling_directories() {
    let root = TempDir::new("rejected-probe");
    for index in 0..12usize {
        root.write(
            &format!("projects/cache/shard-{index}/payload.bin"),
            8_192 + index,
            u8::try_from(index).unwrap(),
        );
        root.write(&format!("projects/cache/shard-{index}/ignored.tmp"), 1, 0xFF);
    }
    let mut options = auto_summary_options(10, 256);
    options.exclusion_patterns = vec!["*.tmp".to_owned()];
    let snapshot = scan(root.path(), &options);
    assert!(snapshot.scan_warnings.is_empty());
    for index in 0..12usize {
        let shard = root.path().join(format!("projects/cache/shard-{index}"));
        let files: Vec<FileNodeRecord> = snapshot
            .tree_store
            .children(Some(shard.to_str().unwrap()))
            .into_iter()
            .cloned()
            .collect();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].id, shard.join("payload.bin").to_str().unwrap());
        assert_eq!(files[0].logical_size, i64::try_from(8_192 + index).unwrap());
    }
}

#[test]
fn node_dependency_layout_not_auto_summarized_when_files_are_large() {
    let root = TempDir::new("pnpm-large");
    for index in 0..20u8 {
        root.write(
            &format!("node_modules/.pnpm/large-payload@1.0.0/node_modules/large-payload/asset-{index}.dat"),
            8_192,
            index,
        );
    }
    let mut options = auto_summary_options(20, 256);
    options.include_hidden_files = true;
    let snapshot = scan(root.path(), &options);
    let node_modules = node(&snapshot, &root.path().join("node_modules"));
    assert!(!node_modules.is_auto_summarized);
    assert!(has_children(&snapshot, &node_modules));
}

#[test]
fn auto_summarized_directory_excludes_hidden_files_when_hidden_files_disabled() {
    let root = TempDir::new("summary-hidden");
    for index in 0..12u8 {
        root.write(&format!("projects/cache/file_{index}.tmp"), 32, index);
    }
    for index in 0..3u8 {
        root.write(&format!("projects/cache/.hidden_{index}.tmp"), 32, 0x7F);
    }
    let snapshot = scan(root.path(), &auto_summary_options(10, 256));
    let cache = node(&snapshot, &root.path().join("projects/cache"));
    assert!(cache.is_auto_summarized);
    assert_eq!(cache.descendant_file_count, 12);
    assert_eq!(cache.logical_size, 12 * 32);
}

#[test]
fn finalization_progress_covers_assembly_and_indexing() {
    let root = TempDir::new("finalization");
    for index in 0..700 {
        fs::create_dir_all(root.path().join(format!("Folder-{index}"))).unwrap();
    }
    let (_, metrics) = scan_with_metrics(root.path(), &ScanOptions::default());
    let finalizing: Vec<&ScanMetrics> = metrics.iter().filter(|metrics| metrics.is_finalizing).collect();
    assert_eq!(
        finalizing.first().map(|metrics| metrics.current_path.as_str()),
        Some("Summarizing results…")
    );
    assert!(
        finalizing
            .iter()
            .any(|metrics| (metrics.finalization_fraction - 0.5).abs() < f64::EPSILON)
    );
    assert!(
        finalizing
            .iter()
            .any(|metrics| metrics.finalization_fraction > 0.5 && metrics.finalization_fraction < 1.0)
    );
    assert!((finalizing.last().unwrap().finalization_fraction - 1.0).abs() < f64::EPSILON);
    for pair in finalizing.windows(2) {
        assert!(pair[1].progress_fraction >= pair[0].progress_fraction);
    }
}
