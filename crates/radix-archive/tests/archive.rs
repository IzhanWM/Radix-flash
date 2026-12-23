//! Port of `RadixCoreTests/ScanArchiveServiceTests.swift`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use radix_archive::{
    FILE_EXTENSION, ScanArchiveDocument, ScanArchiveError, ScanArchiveExportOptions,
    ScanArchiveImportProfilePhase, ScanArchiveImportResult, ScanArchiveIntegrityDomain, ScanArchiveNode,
    ScanArchivePreview, ScanArchiveProgress, ScanArchiveProgressPhase, ScanArchiveSectionEncoding,
    ScanArchiveSectionEncodings, ScanArchiveSectionReader, ScanArchiveSectionWriter, ScanArchiveService,
    ScanArchiveTopology, ScanArchiveWarning,
};
use radix_core::cancel::never;
use radix_core::comparison::ScanComparisonService;
use radix_core::record::{DirectorySpec, RecordSpec, UNIX_TO_REFERENCE_DATE_SECONDS};
use radix_core::snapshot::{
    ImportedSnapshotLiveActionCapability, ScanArchivePathMode, ScanOptions, ScanSnapshot, ScanSnapshotSource,
    ScanTarget, ScanTargetKind, SnapshotSpec, now,
};
use radix_core::store::FileTreeStore;
use radix_core::volume::{self, VolumeCapacitySnapshot};
use radix_core::{
    Cancelled, CloneIdentity, FileIdentity, FileNodeRecord, ScanWarning, Timestamp, WarningCategory,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

// MARK: - Fixtures

/// A unique temporary directory, removed on drop (Swift `TemporaryTestFiles`).
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "radix-archive-tests-{}-{}-{nanos}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Swift `makeTemporaryArchiveURL`: `<new dir>/Export.radixscan`.
fn make_temporary_archive_path() -> (TempDir, PathBuf) {
    let dir = TempDir::new();
    let path = dir.0.join("Export.radixscan");
    (dir, path)
}

fn date(seconds_since_1970: f64) -> Timestamp {
    Timestamp::from_reference_seconds(seconds_since_1970 - UNIX_TO_REFERENCE_DATE_SECONDS)
}

fn make_test_file_node(id: &str, name: &str, size: i64) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: name.to_owned(),
        allocated_size: size,
        logical_size: size,
        descendant_file_count: 1,
        ..RecordSpec::default()
    })
}

fn directory_spec(id: &str, path: &str, name: &str) -> DirectorySpec {
    DirectorySpec {
        id: id.to_owned(),
        path: path.to_owned(),
        name: name.to_owned(),
        last_modified: None,
        file_identity: None,
        link_count: 1,
        is_package: false,
        is_accessible: true,
    }
}

fn make_test_directory_node(id: &str, name: &str, children: &[FileNodeRecord]) -> FileNodeRecord {
    FileNodeRecord::directory(directory_spec(id, id, name), children)
}

fn make_test_summarized_directory_node(
    id: &str,
    name: &str,
    size: i64,
    descendant_file_count: i64,
) -> FileNodeRecord {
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

/// Swift `FileTreeStore(root:childrenByID:)`.
fn store_from_children(root: &FileNodeRecord, entries: &[(&str, Vec<FileNodeRecord>)]) -> FileTreeStore {
    let children_by_id: HashMap<String, Vec<FileNodeRecord>> = entries
        .iter()
        .map(|(parent, children)| ((*parent).to_owned(), children.clone()))
        .collect();
    FileTreeStore::from_children(root.clone(), &children_by_id)
}

fn make_test_snapshot(
    target: Option<ScanTarget>,
    root: &FileNodeRecord,
    store: FileTreeStore,
    warnings: Vec<ScanWarning>,
) -> ScanSnapshot {
    ScanSnapshot::new(SnapshotSpec::new(
        target.unwrap_or_else(|| ScanTarget::from_path(&root.path, None, None)),
        store,
        now(),
        Some(now()),
        warnings,
        true,
    ))
}

fn make_archive_snapshot() -> ScanSnapshot {
    let hard_linked_file = FileNodeRecord::new(RecordSpec {
        id: "/archive/folder/hard-link-a.bin".into(),
        path: "/archive/folder/hard-link-a.bin".into(),
        name: "hard-link-a.bin".into(),
        allocated_size: 100,
        unduplicated_allocated_size: Some(40),
        logical_size: 120,
        descendant_file_count: 1,
        last_modified: Some(date(100.0)),
        file_identity: Some(FileIdentity::file_system(10, 20)),
        link_count: 2,
        ..RecordSpec::default()
    });
    let resource_file = FileNodeRecord::new(RecordSpec {
        id: "/archive/folder/résource-文件-🙂.bin".into(),
        path: "/archive/folder/résource-文件-🙂.bin".into(),
        name: "résource-文件-🙂.bin".into(),
        allocated_size: 80,
        data_allocated_size: Some(64),
        logical_size: 80,
        descendant_file_count: 1,
        last_modified: Some(date(200.0)),
        file_identity: Some(FileIdentity::resource_identifier(vec![1, 2, 3, 4])),
        clone_identity: Some(CloneIdentity {
            device: 10,
            clone_id: 30,
        }),
        may_share_data_blocks: true,
        ..RecordSpec::default()
    });
    let inaccessible_file = FileNodeRecord::new(RecordSpec {
        id: "/archive/folder/private.txt".into(),
        path: "/archive/folder/private.txt".into(),
        name: "private.txt".into(),
        allocated_size: 50,
        logical_size: 50,
        descendant_file_count: 1,
        is_accessible: false,
        is_self_accessible: false,
        ..RecordSpec::default()
    });
    let summarized_directory = FileNodeRecord::new(RecordSpec {
        id: "/archive/folder/tiny-cache".into(),
        path: "/archive/folder/tiny-cache".into(),
        name: "tiny-cache".into(),
        is_directory: true,
        allocated_size: 30,
        logical_size: 35,
        descendant_file_count: 400,
        is_auto_summarized: true,
        ..RecordSpec::default()
    });
    let folder_children = vec![
        hard_linked_file,
        resource_file,
        inaccessible_file,
        summarized_directory,
    ];
    let folder = FileNodeRecord::directory(
        directory_spec("/archive/folder", "/archive/folder", "folder"),
        &folder_children,
    );
    let synthetic_node = FileNodeRecord::new(RecordSpec {
        id: "/archive#system-unattributed".into(),
        path: "/archive".into(),
        name: "System & Unattributed".into(),
        allocated_size: 10,
        logical_size: 10,
        descendant_file_count: 0,
        is_synthetic: true,
        ..RecordSpec::default()
    });
    let root_children = vec![folder.clone(), synthetic_node];
    let root = FileNodeRecord::directory(directory_spec("/archive", "/archive", "Archive"), &root_children);
    let store = store_from_children(
        &root,
        &[
            ("/archive", root_children.clone()),
            ("/archive/folder", folder_children),
        ],
    );

    let mut scan_options = ScanOptions::default();
    scan_options.include_hidden_files = true;
    scan_options.treat_packages_as_directories = true;
    scan_options.exclusion_patterns = vec!["*.tmp".to_owned()];

    ScanSnapshot::new(SnapshotSpec {
        id: Some(0x1111_1111_2222_3333_4444_5555_5555_5555),
        scan_options: Some(scan_options),
        volume_capacity: Some(VolumeCapacitySnapshot {
            total_capacity: 1_000,
            available_capacity: 400,
            available_capacity_for_important_usage: Some(500),
        }),
        ..SnapshotSpec::new(
            ScanTarget::new("/archive", "/archive", "Archive", ScanTargetKind::Folder),
            store,
            date(10.0),
            Some(date(20.0)),
            vec![ScanWarning::new(
                "/archive/folder/private.txt",
                "Permission denied",
                WarningCategory::PermissionDenied,
            )],
            true,
        )
    })
}

fn make_large_archive_snapshot(child_count: i64) -> ScanSnapshot {
    let children: Vec<FileNodeRecord> = (0..child_count)
        .map(|index| {
            make_test_file_node(
                &format!("/large/file-{index:04}.txt"),
                &format!("file-{index:04}.txt"),
                child_count - index,
            )
        })
        .collect();
    let root = make_test_directory_node("/large", "large", &children);
    let store = store_from_children(&root, &[("/large", children)]);
    make_test_snapshot(None, &root, store, Vec::new())
}

fn make_deep_archive_node_id(index: usize) -> String {
    format!("/deep/node-{index:05}")
}

fn make_deep_archive_directory_node(id: &str, name: &str) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: name.to_owned(),
        is_directory: true,
        ..RecordSpec::default()
    })
}

fn make_deep_archive_snapshot(depth: usize) -> ScanSnapshot {
    let root_id = "/deep".to_owned();
    let mut nodes_by_id = HashMap::from([(
        root_id.clone(),
        make_deep_archive_directory_node(&root_id, "deep"),
    )]);
    let mut child_ids_by_id: HashMap<String, Vec<String>> = HashMap::new();
    let mut parent_id = root_id.clone();
    for index in 1..=depth {
        let node_id = make_deep_archive_node_id(index);
        let name = format!("node-{index:05}");
        let node = if index == depth {
            make_test_file_node(&node_id, &name, 64)
        } else {
            make_deep_archive_directory_node(&node_id, &name)
        };
        nodes_by_id.insert(node_id.clone(), node);
        child_ids_by_id.insert(parent_id, vec![node_id.clone()]);
        parent_id = node_id;
    }
    let store = FileTreeStore::from_maps(&root_id, nodes_by_id, &child_ids_by_id, None);
    let root = store.root().clone();
    make_test_snapshot(None, &root, store, Vec::new())
}

fn version_four_options(app_version: Option<&str>) -> ScanArchiveExportOptions {
    ScanArchiveExportOptions {
        app_version: app_version.map(str::to_owned),
        format_version: 4,
        ..ScanArchiveExportOptions::default()
    }
}

/// Version 5; `version_six.rs` tests the current one.
fn options(app_version: Option<&str>) -> ScanArchiveExportOptions {
    ScanArchiveExportOptions {
        app_version: app_version.map(str::to_owned),
        format_version: 5,
        ..ScanArchiveExportOptions::default()
    }
}

fn topology_section(manifest: &ScanArchiveDocument) -> &str {
    manifest.sections.topology.as_deref().unwrap()
}

fn export(snapshot: &ScanSnapshot, path: &Path, options: &ScanArchiveExportOptions) -> PathBuf {
    ScanArchiveService::new()
        .export(snapshot, path, options, None, never)
        .unwrap()
        .archive_path
}

fn try_export(
    snapshot: &ScanSnapshot,
    path: &Path,
    options: &ScanArchiveExportOptions,
) -> Result<PathBuf, ScanArchiveError> {
    ScanArchiveService::new()
        .export(snapshot, path, options, None, never)
        .map(|result| result.archive_path)
}

fn import(path: &Path) -> Result<ScanArchiveImportResult, ScanArchiveError> {
    ScanArchiveService::new().import_snapshot(path, None, never)
}

fn preview(path: &Path) -> Result<ScanArchivePreview, ScanArchiveError> {
    ScanArchiveService::new().preview_snapshot(path, never)
}

fn export_and_import(snapshot: &ScanSnapshot, format_version: i64) -> ScanSnapshot {
    let (_dir, path) = make_temporary_archive_path();
    export(
        snapshot,
        &path,
        &ScanArchiveExportOptions {
            format_version,
            ..ScanArchiveExportOptions::default()
        },
    );
    import(&path).unwrap().snapshot
}

fn indexed_node_ids(store: &FileTreeStore) -> Vec<String> {
    store
        .indexed_node_indices()
        .iter()
        .filter_map(|&index| store.node(index))
        .map(|node| node.id.clone())
        .collect()
}

fn node_count(snapshot: &ScanSnapshot) -> i64 {
    i64::try_from(snapshot.tree_store.node_count()).unwrap()
}

fn checksum(data: &[u8]) -> String {
    BASE64.encode(Sha256::digest(data))
}

fn read_manifest(archive: &Path) -> ScanArchiveDocument {
    serde_json::from_slice(&std::fs::read(archive.join("manifest.json")).unwrap()).unwrap()
}

/// Swift `rewriteJSONObject`: mutate the top-level object, write it pretty-printed.
fn rewrite_json_object(path: &Path, mutate: impl FnOnce(&mut Map<String, Value>)) {
    let mut value: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    mutate(value.as_object_mut().unwrap());
    std::fs::write(path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
}

fn object_entry<'a>(object: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    object
        .entry(key.to_owned())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .unwrap()
}

fn rewrite_manifest_checksum(checksum: &str, key: &str, archive: &Path) {
    rewrite_json_object(&archive.join("manifest.json"), |object| {
        object_entry(object, "integrity").insert(key.to_owned(), json!(checksum));
    });
}

fn rewrite_manifest_node_checksum(checksum: &str, archive: &Path) {
    rewrite_manifest_checksum(checksum, "nodes", archive);
}

fn rewrite_manifest_byte_count(byte_count: u64, key: &str, archive: &Path) {
    rewrite_json_object(&archive.join("manifest.json"), |object| {
        object_entry(object, "sectionByteCounts").insert(key.to_owned(), json!(byte_count));
    });
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

fn write_section(data: &[u8], path: &Path, encoding: ScanArchiveSectionEncoding) -> String {
    let file = std::fs::File::create(path).unwrap();
    let mut writer = ScanArchiveSectionWriter::new(file, encoding).unwrap();
    writer.append_bytes(data, never).unwrap();
    writer.finish(never).unwrap()
}

/// Swift `rewriteArchiveNodes`: mutates every JSONL node object.
fn rewrite_archive_nodes(archive: &Path, mut mutate: impl FnMut(&mut Map<String, Value>)) -> String {
    let nodes_path = archive.join("nodes.jsonl");
    let data = std::fs::read_to_string(&nodes_path).unwrap();
    let mut rewritten = Vec::new();
    for line in data.split('\n').filter(|line| !line.is_empty()) {
        let mut object: Value = serde_json::from_str(line).unwrap();
        mutate(object.as_object_mut().unwrap());
        rewritten.extend(serde_json::to_vec(&object).unwrap());
        rewritten.push(b'\n');
    }
    std::fs::write(&nodes_path, &rewritten).unwrap();
    checksum(&rewritten)
}

fn append_archive_node(node: &Value, archive: &Path) -> String {
    let nodes_path = archive.join("nodes.jsonl");
    let mut data = std::fs::read(&nodes_path).unwrap();
    if data.last() != Some(&b'\n') {
        data.push(b'\n');
    }
    data.extend(serde_json::to_vec(node).unwrap());
    data.push(b'\n');
    std::fs::write(&nodes_path, &data).unwrap();
    checksum(&data)
}

fn archive_node_name(node: &Map<String, Value>) -> Option<String> {
    if let Some(Value::Object(payload)) = node.get("v") {
        return payload
            .get("n")
            .or_else(|| node.get("x"))
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    node.get("name")
        .or_else(|| node.get("n"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn set_archive_node_id(id: &str, node: &mut Map<String, Value>) {
    let key = if node.contains_key("id") { "id" } else { "i" };
    node.insert(key.to_owned(), json!(id));
}

fn set_archive_node_path(path: &str, node: &mut Map<String, Value>) {
    let key = if node.contains_key("path") { "path" } else { "p" };
    node.insert(key.to_owned(), json!(path));
}

fn set_archive_node_name(name: &str, node: &mut Map<String, Value>) {
    if let Some(Value::Object(payload)) = node.get_mut("v") {
        payload.insert("n".to_owned(), json!(name));
        return;
    }
    let key = if node.contains_key("name") { "name" } else { "n" };
    node.insert(key.to_owned(), json!(name));
}

fn set_archive_node_allocated_size(size: i64, node: &mut Map<String, Value>) {
    if let Some(Value::Object(payload)) = node.get_mut("v") {
        payload.insert("a".to_owned(), json!(size));
    } else {
        node.insert("a".to_owned(), json!(size));
    }
}

/// Swift `legacyNodeData`: full-path version-3 records in preorder.
fn legacy_node_data(snapshot: &ScanSnapshot) -> Vec<u8> {
    let mut data = Vec::new();
    for id in indexed_node_ids(&snapshot.tree_store) {
        let node = snapshot.tree_store.node_by_id(&id).unwrap();
        ScanArchiveNode::new(node, true, true)
            .write_json(&mut data)
            .unwrap();
        data.push(b'\n');
    }
    data
}

fn rewrite_archive_as_legacy_version_three(snapshot: &ScanSnapshot, archive: &Path) {
    let node_data = legacy_node_data(snapshot);
    std::fs::write(archive.join("nodes.jsonl"), &node_data).unwrap();
    let node_checksum = checksum(&node_data);
    rewrite_json_object(&archive.join("manifest.json"), |object| {
        object.insert("formatVersion".to_owned(), json!(3));
        object_entry(object, "createdBy").insert("swiftSchema".to_owned(), json!("ScanArchiveV3"));
        object_entry(object, "integrity").insert("nodes".to_owned(), json!(node_checksum));
    });
}

/// Swift `makeUncompressedArchive(snapshot:legacy:)`: a version-4 export,
/// rewritten as version 3 when `legacy`.
fn make_uncompressed_archive(snapshot: &ScanSnapshot, legacy: bool) -> (TempDir, PathBuf) {
    let (dir, path) = make_temporary_archive_path();
    export(snapshot, &path, &version_four_options(None));
    if legacy {
        rewrite_archive_as_legacy_version_three(snapshot, &path);
    }
    (dir, path)
}

/// Swift `encodeArchiveJSON` for a topology (any valid JSON layout).
fn encode_topology(topology: &ScanArchiveTopology, path: &Path) {
    let children: Map<String, Value> = topology
        .child_ordinals_by_ordinal
        .iter()
        .map(|(key, ordinals)| (key.clone(), json!(ordinals)))
        .collect();
    let value = json!({ "r": topology.root_ordinal, "c": children });
    std::fs::write(path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
}

fn temporary_archive_siblings(archive: &Path) -> Vec<PathBuf> {
    let prefix = format!(".{}.", archive.file_name().unwrap().to_string_lossy());
    std::fs::read_dir(archive.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with(&prefix) && name.ends_with(".tmp")
        })
        .collect()
}

fn assert_equivalent_snapshots(lhs: &ScanSnapshot, rhs: &ScanSnapshot) {
    assert_eq!(lhs.id, rhs.id);
    assert_eq!(lhs.target, rhs.target);
    assert_eq!(lhs.started_at, rhs.started_at);
    assert_eq!(lhs.finished_at, rhs.finished_at);
    assert_eq!(lhs.is_complete, rhs.is_complete);
    assert_eq!(lhs.scan_options, rhs.scan_options);
    assert_eq!(lhs.volume_capacity, rhs.volume_capacity);
    let warnings = |snapshot: &ScanSnapshot| -> Vec<(String, String, WarningCategory)> {
        snapshot
            .scan_warnings
            .iter()
            .map(|warning| (warning.path.clone(), warning.message.clone(), warning.category))
            .collect()
    };
    assert_eq!(warnings(lhs), warnings(rhs));
    let lhs_ids = indexed_node_ids(&lhs.tree_store);
    assert_eq!(lhs_ids, indexed_node_ids(&rhs.tree_store));
    assert_eq!(lhs.tree_store.root_id(), rhs.tree_store.root_id());
    assert_eq!(lhs.tree_store.child_ids_by_id(), rhs.tree_store.child_ids_by_id());
    for id in &lhs_ids {
        assert_eq!(
            lhs.tree_store.node_by_id(id),
            rhs.tree_store.node_by_id(id),
            "Node mismatch at {id}"
        );
    }
    assert_eq!(lhs.aggregate_stats(), rhs.aggregate_stats());
    match (&lhs.source, &rhs.source) {
        (ScanSnapshotSource::Imported(lhs), ScanSnapshotSource::Imported(rhs)) => {
            assert_eq!(lhs.path_mode, rhs.path_mode);
            assert_eq!(lhs.live_action_capability, rhs.live_action_capability);
        }
        _ => panic!("Expected imported snapshot sources."),
    }
}

fn compare(before: &ScanSnapshot, after: &ScanSnapshot) -> radix_core::comparison::ScanComparison {
    ScanComparisonService::new()
        .compare(before, after, || Ok(()))
        .unwrap()
}

macro_rules! expect_error {
    ($result:expr, $variant:ident) => {
        match $result {
            Err(ScanArchiveError::$variant(detail)) => detail,
            Err(other) => panic!("expected {}, got {other:?}", stringify!($variant)),
            Ok(_) => panic!("expected {}, got success", stringify!($variant)),
        }
    };
}

// MARK: - Tests

#[test]
fn volume_remainder_preserves_real_filenames_through_archive() {
    for root_path in ["/", "/Volumes/Test"] {
        let names = ["#system-unattributed", "mine#system-unattributed"];
        let files: Vec<FileNodeRecord> = names
            .iter()
            .map(|name| {
                let id = if root_path == "/" {
                    format!("/{name}")
                } else {
                    format!("{root_path}/{name}")
                };
                make_test_file_node(&id, name, 10)
            })
            .collect();
        let root = make_test_directory_node(root_path, "Volume", &files);
        let target = ScanTarget::from_path(root_path, Some(ScanTargetKind::Volume), None);
        let scanned = store_from_children(&root, &[(root_path, files.clone())]);
        assert!(!volume::has_unattributed_remainder(&scanned));

        let used: i64 = 128 * 1_024 * 1_024;
        let tree = volume::reconciled_store(
            &scanned,
            &target,
            Some(&VolumeCapacitySnapshot {
                total_capacity: used,
                available_capacity: 0,
                available_capacity_for_important_usage: None,
            }),
            true,
        );
        let (_dir, path) = make_temporary_archive_path();
        let tree_root = tree.root().clone();
        export(
            &make_test_snapshot(Some(target), &tree_root, tree, Vec::new()),
            &path,
            &options(None),
        );
        let imported = import(&path).unwrap().snapshot.tree_store;
        for file in &files {
            assert_eq!(imported.node_by_id(&file.id), Some(file));
        }
        let synthetic: Vec<i64> = imported
            .children(Some(&root.id))
            .into_iter()
            .filter(|node| node.is_synthetic)
            .map(|node| node.allocated_size)
            .collect();
        assert_eq!(synthetic, vec![used - 20]);
        assert!(volume::has_active_exclusions(&imported));
    }
}

#[test]
fn export_import_round_trips_logical_scope_with_non_dense_node_indices() {
    let containing = make_archive_snapshot();
    let target = ScanTarget::from_path("/archive/folder", None, None);
    let snapshot = containing.scoped(target.clone(), never).unwrap().unwrap();
    let (_dir, path) = make_temporary_archive_path();

    assert!(snapshot.tree_store.node_count() < containing.tree_store.node_count());
    assert_eq!(snapshot.tree_store.root_id(), target.id);
    assert!(
        snapshot
            .tree_store
            .node_by_id(containing.tree_store.root_id())
            .is_none()
    );

    export(&snapshot, &path, &options(Some("Tests")));
    let imported = import(&path).unwrap().snapshot;

    assert_eq!(imported.target.id, target.id);
    assert_eq!(imported.tree_store.root(), snapshot.tree_store.root());
    assert_eq!(imported.tree_store.node_count(), snapshot.tree_store.node_count());
    assert_eq!(
        indexed_node_ids(&imported.tree_store),
        indexed_node_ids(&snapshot.tree_store)
    );
    assert_eq!(
        imported.tree_store.child_ids_by_id(),
        snapshot.tree_store.child_ids_by_id()
    );
    assert_eq!(
        imported.aggregate_stats().total_allocated_size,
        snapshot.aggregate_stats().total_allocated_size
    );
    let paths = |snapshot: &ScanSnapshot| -> Vec<String> {
        snapshot
            .scan_warnings
            .iter()
            .map(|warning| warning.path.clone())
            .collect()
    };
    assert_eq!(paths(&imported), paths(&snapshot));
}

#[test]
fn export_import_round_trips_summarized_folder_from_large_tree() {
    let siblings: Vec<FileNodeRecord> = (0..4_096)
        .map(|offset| {
            make_test_file_node(
                &format!("/root/file-{offset}.bin"),
                &format!("file-{offset}.bin"),
                2,
            )
        })
        .collect();
    let target_root = make_test_summarized_directory_node("/root/Target", "Target", 1, 10);
    let mut children = siblings;
    children.push(target_root.clone());
    let root = make_test_directory_node("/root", "root", &children);
    let containing = make_test_snapshot(
        None,
        &root,
        store_from_children(&root, &[("/root", children)]),
        Vec::new(),
    );
    let snapshot = containing
        .scoped(ScanTarget::from_path(&target_root.path, None, None), never)
        .unwrap()
        .unwrap();
    let (_dir, path) = make_temporary_archive_path();

    export(&snapshot, &path, &options(Some("Tests")));
    let imported = import(&path).unwrap().snapshot;

    assert_eq!(imported.tree_store.root(), &target_root);
    assert_eq!(imported.tree_store.node_count(), 1);
    assert_eq!(imported.aggregate_stats().file_count, 10);
}

#[test]
fn export_import_round_trips_snapshot_graph_and_trust_context() {
    let snapshot = make_archive_snapshot();
    let (_dir, path) = make_temporary_archive_path();

    let exported = export(&snapshot, &path, &options(Some("Tests")));
    let result = import(&path).unwrap();
    let imported = &result.snapshot;

    assert_eq!(exported, path);
    assert_eq!(imported.id, snapshot.id);
    assert_eq!(imported.target.display_name, snapshot.target.display_name);
    assert_eq!(imported.tree_store.node_count(), snapshot.tree_store.node_count());
    assert_eq!(
        imported.tree_store.child_ids_by_id(),
        snapshot.tree_store.child_ids_by_id()
    );
    assert_eq!(
        imported.aggregate_stats().total_allocated_size,
        snapshot.aggregate_stats().total_allocated_size
    );
    assert_eq!(imported.scan_warnings[0].path, snapshot.scan_warnings[0].path);
    assert_eq!(imported.scan_options, snapshot.scan_options);
    assert_eq!(imported.volume_capacity, snapshot.volume_capacity);
    assert_eq!(
        result.manifest.integrity.domain,
        Some(ScanArchiveIntegrityDomain::DecodedSectionBytes)
    );
    assert!(result.manifest.integrity.topology.is_some());
    assert!(result.manifest.integrity.warnings.is_some());
    assert!(result.manifest.integrity.stats.is_some());
    assert_eq!(result.manifest.snapshot.scan_options, snapshot.scan_options);
    assert!(result.manifest.snapshot.scan_options_fingerprint.is_some());

    let ScanSnapshotSource::Imported(context) = &imported.source else {
        panic!("Imported snapshot source missing.");
    };
    assert_eq!(context.source_path, path.to_string_lossy());
    assert_eq!(context.path_mode, ScanArchivePathMode::Absolute);
    assert_eq!(
        context.live_action_capability,
        ImportedSnapshotLiveActionCapability::PathValidation
    );

    let hard_linked = imported
        .tree_store
        .node_by_id("/archive/folder/hard-link-a.bin")
        .unwrap();
    assert_eq!(hard_linked.unduplicated_allocated_size, 40);
    assert_eq!(hard_linked.file_identity, Some(FileIdentity::file_system(10, 20)));
    assert_eq!(hard_linked.link_count, 2);
    assert_eq!(hard_linked.last_modified, Some(date(100.0)));

    let resource = imported
        .tree_store
        .node_by_id("/archive/folder/résource-文件-🙂.bin")
        .unwrap();
    assert_eq!(
        resource.file_identity,
        Some(FileIdentity::resource_identifier(vec![1, 2, 3, 4]))
    );
    assert_eq!(
        resource.clone_identity,
        Some(CloneIdentity {
            device: 10,
            clone_id: 30
        })
    );
    assert!(resource.may_share_data_blocks);
    assert_eq!(resource.data_allocated_size, 64);
    assert_eq!(resource.last_modified, Some(date(200.0)));

    let summarized = imported
        .tree_store
        .node_by_id("/archive/folder/tiny-cache")
        .unwrap();
    assert!(summarized.is_auto_summarized);
    assert_eq!(summarized.descendant_file_count, 400);

    // `FileNodeActionAvailability` (open / copy path / no Trash for imported
    // snapshots) is not ported yet; check the source capabilities it reads.
    assert!(imported.source.allows_live_path_actions());
    assert!(imported.source.allows_archived_path_copy());
    assert!(!imported.source.allows_file_mutation());
}

#[test]
fn version_five_uses_compressed_body_sections_and_readable_manifest() {
    let snapshot = make_large_archive_snapshot(1_000);
    let (_dir, path) = make_temporary_archive_path();
    export(&snapshot, &path, &options(Some("Tests")));

    let manifest = read_manifest(&path);
    let nodes_size = file_size(&path.join(&manifest.sections.nodes));
    let topology_size = file_size(&path.join(topology_section(&manifest)));

    assert_eq!(manifest.format_version, 5);
    assert_eq!(manifest.created_by.swift_schema, "ScanArchiveV5");
    assert_eq!(
        manifest.section_encodings,
        Some(ScanArchiveSectionEncodings::VERSION_FIVE)
    );
    assert_eq!(
        manifest.section_byte_counts.map(|counts| counts.nodes),
        Some(i64::try_from(nodes_size).unwrap())
    );
    assert_eq!(
        manifest.section_byte_counts.and_then(|counts| counts.topology),
        Some(i64::try_from(topology_size).unwrap())
    );
    assert_eq!(manifest.sections.nodes, "nodes.jsonl.lzfse");
    assert_eq!(topology_section(&manifest), "topology.json.lzfse");
}

#[test]
fn version_five_preview_does_not_read_compressed_tree_sections() {
    let snapshot = make_archive_snapshot();
    let (_dir, path) = make_temporary_archive_path();
    export(&snapshot, &path, &options(Some("Tests")));
    let manifest = read_manifest(&path);
    std::fs::remove_file(path.join(&manifest.sections.nodes)).unwrap();
    std::fs::remove_file(path.join(topology_section(&manifest))).unwrap();

    let preview = preview(&path).unwrap();

    assert_eq!(preview.app_version, "Tests");
    assert_eq!(preview.node_count, node_count(&snapshot));
    assert_eq!(
        preview.total_allocated_size,
        snapshot.aggregate_stats().total_allocated_size
    );
}

#[test]
fn version_four_and_five_round_trips_are_semantically_equivalent() {
    let snapshot = make_archive_snapshot();
    let (_four_dir, four_path) = make_temporary_archive_path();
    let (_five_dir, five_path) = make_temporary_archive_path();
    export(&snapshot, &four_path, &version_four_options(Some("Tests")));
    export(&snapshot, &five_path, &options(Some("Tests")));
    let four = import(&four_path).unwrap();
    let five = import(&five_path).unwrap();

    assert_eq!(four.manifest.format_version, 4);
    assert_eq!(five.manifest.format_version, 5);
    assert_equivalent_snapshots(&four.snapshot, &five.snapshot);

    let forward = compare(&four.snapshot, &five.snapshot);
    let reverse = compare(&five.snapshot, &four.snapshot);
    assert!(forward.rows.is_empty());
    assert!(reverse.rows.is_empty());
    assert_eq!(forward.summary.allocated_delta(), 0);
    assert_eq!(reverse.summary.allocated_delta(), 0);
    assert_eq!(forward.summary.file_count_delta(), 0);
    assert_eq!(reverse.summary.file_count_delta(), 0);
    assert_eq!(forward.coverage, reverse.coverage);
    assert_eq!(forward.change_tree, reverse.change_tree);
}

#[test]
fn cross_version_comparison_matches_same_version_baseline() {
    let before = make_archive_snapshot();
    let after = before
        .removing_nodes(&["/archive/folder/résource-文件-🙂.bin"], never)
        .unwrap()
        .unwrap();

    let before_four = export_and_import(&before, 4);
    let after_four = export_and_import(&after, 4);
    let before_five = export_and_import(&before, 5);
    let after_five = export_and_import(&after, 5);

    let baseline = compare(&before_four, &after_four);
    let four_to_five = compare(&before_four, &after_five);
    let five_to_four = compare(&before_five, &after_four);

    assert_eq!(four_to_five.rows, baseline.rows);
    assert_eq!(five_to_four.rows, baseline.rows);
    assert_eq!(four_to_five.summary, baseline.summary);
    assert_eq!(five_to_four.summary, baseline.summary);
    assert_eq!(four_to_five.coverage, baseline.coverage);
    assert_eq!(five_to_four.coverage, baseline.coverage);
    assert_eq!(four_to_five.change_tree, baseline.change_tree);
    assert_eq!(five_to_four.change_tree, baseline.change_tree);
}

#[test]
fn lzfse_section_stream_round_trips_chunked_decoded_bytes() {
    let mut state: u64 = 0xD1CE_BA5E_F00D_CAFE;
    let incompressible: Vec<u8> = (0..2 * 1_024 * 1_024)
        .map(|_| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (state >> 32).to_le_bytes()[0]
        })
        .collect();
    let payloads: Vec<Vec<u8>> = vec![
        Vec::new(),
        vec![0],
        vec![0x41; 2 * 1_024 * 1_024],
        incompressible,
        "résource-文件-🙂".as_bytes().to_vec(),
    ];
    let dir = TempDir::new();

    for (index, payload) in payloads.iter().enumerate() {
        let path = dir.0.join(format!("section-{index}"));
        let mut writer = ScanArchiveSectionWriter::new(
            std::fs::File::create(&path).unwrap(),
            ScanArchiveSectionEncoding::Lzfse,
        )
        .unwrap();
        for chunk in payload.chunks(777) {
            writer.append_bytes(chunk, never).unwrap();
        }
        let section_checksum = writer.finish(never).unwrap();
        drop(writer);

        let mut reader = ScanArchiveSectionReader::open(&path, ScanArchiveSectionEncoding::Lzfse).unwrap();
        let mut decoded = Vec::new();
        loop {
            let chunk = reader.read(509, never).unwrap();
            if chunk.is_empty() {
                break;
            }
            decoded.extend(chunk);
        }
        reader.close();

        assert!(decoded == *payload, "payload {index} did not round-trip");
        assert_eq!(section_checksum, checksum(payload));
    }
}

#[test]
fn version_five_rejects_damaged_compressed_tree_sections() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Mutation {
        Corrupt,
        Truncate,
        Append,
    }
    for (section, child_count) in [("nodes", 1_000), ("nodes", 40_000), ("topology", 1_000)] {
        let mutations: &[Mutation] = if section == "nodes" {
            &[Mutation::Corrupt, Mutation::Truncate, Mutation::Append]
        } else {
            &[Mutation::Corrupt, Mutation::Truncate]
        };
        for &mutation in mutations {
            let (_dir, path) = make_temporary_archive_path();
            export(&make_large_archive_snapshot(child_count), &path, &options(None));
            let manifest = read_manifest(&path);
            let section_name = if section == "nodes" {
                &manifest.sections.nodes
            } else {
                topology_section(&manifest)
            };
            let section_path = path.join(section_name);
            let mut data = std::fs::read(&section_path).unwrap();
            match mutation {
                Mutation::Corrupt => {
                    let middle = data.len() / 2;
                    data[middle] ^= 0xFF;
                }
                Mutation::Truncate => {
                    data.pop();
                }
                Mutation::Append => data.push(0),
            }
            std::fs::write(&section_path, &data).unwrap();
            rewrite_manifest_byte_count(data.len() as u64, section, &path);

            let (failed_section, failure) = match import(&path) {
                Ok(_) => panic!("Import should reject a {mutation:?} v5 {section} stream."),
                Err(ScanArchiveError::Nodes(detail)) => ("nodes", detail),
                Err(ScanArchiveError::Topology(detail)) => ("topology", detail),
                Err(ScanArchiveError::Integrity(detail)) => {
                    assert_eq!(
                        mutation,
                        Mutation::Corrupt,
                        "Expected a compressed stream error, got {detail}."
                    );
                    assert!(detail.contains(section), "{detail}");
                    continue;
                }
                Err(other) => panic!("unexpected error {other:?}"),
            };
            assert_eq!(failed_section, section);
            match mutation {
                Mutation::Corrupt => assert!(!failure.is_empty()),
                Mutation::Truncate => assert!(failure.contains("truncated"), "{failure}"),
                Mutation::Append => assert!(failure.contains("trailing"), "{failure}"),
            }
        }
    }
}

#[test]
fn version_five_import_rejects_missing_compressed_tree_sections() {
    for section in ["nodes", "topology"] {
        let (_dir, path) = make_temporary_archive_path();
        export(&make_archive_snapshot(), &path, &options(None));
        let manifest = read_manifest(&path);
        let name = if section == "nodes" {
            &manifest.sections.nodes
        } else {
            topology_section(&manifest)
        };
        std::fs::remove_file(path.join(name)).unwrap();

        let detail = expect_error!(import(&path), Integrity);
        assert!(detail.contains(section), "{detail}");
    }
}

#[test]
fn version_five_preview_and_import_verify_stats_checksum() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &options(None));
    let stats_path = path.join("stats.json");
    rewrite_json_object(&stats_path, |object| {
        object.insert("totalAllocatedSize".to_owned(), json!(1));
    });
    rewrite_manifest_byte_count(file_size(&stats_path), "stats", &path);

    let detail = expect_error!(preview(&path), Integrity);
    assert!(
        detail.contains("stats") && detail.contains("checksum"),
        "{detail}"
    );
    let detail = expect_error!(import(&path), Integrity);
    assert!(
        detail.contains("stats") && detail.contains("checksum"),
        "{detail}"
    );
}

#[test]
fn version_five_rejects_missing_or_incorrect_section_encodings() {
    for mutation in 0..=1 {
        let (_dir, path) = make_temporary_archive_path();
        export(&make_archive_snapshot(), &path, &options(None));
        rewrite_json_object(&path.join("manifest.json"), |object| {
            if mutation == 0 {
                object.remove("sectionEncodings");
            } else {
                object_entry(object, "sectionEncodings").insert("nodes".to_owned(), json!("identity"));
            }
        });

        let detail = expect_error!(preview(&path), Manifest);
        assert!(detail.contains("encodings"), "{detail}");
    }
}

#[test]
fn version_five_requires_complete_integrity_and_stored_byte_counts() {
    for mutation in 0..=3 {
        let (_dir, path) = make_temporary_archive_path();
        export(&make_archive_snapshot(), &path, &options(None));
        rewrite_json_object(&path.join("manifest.json"), |object| match mutation {
            0 => {
                object_entry(object, "integrity").insert("nodes".to_owned(), json!(""));
            }
            1 => {
                object_entry(object, "integrity").remove("topology");
            }
            2 => {
                object.remove("sectionByteCounts");
            }
            _ => {
                object_entry(object, "sectionByteCounts").insert("nodes".to_owned(), json!(-1));
            }
        });

        let detail = expect_error!(preview(&path), Integrity);
        let expected = if mutation < 2 {
            "snapshot section checksums are incomplete"
        } else {
            "snapshot section byte counts are incomplete or invalid"
        };
        assert_eq!(detail, expected);
    }
}

#[test]
fn version_five_import_verifies_warnings_checksum() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &options(None));
    let warnings_path = path.join("warnings.json");
    let original = std::fs::read_to_string(&warnings_path).unwrap();
    let modified = original.replace("Permission denied", "Permission DenieD");
    assert_eq!(modified.len(), original.len());
    assert_ne!(modified, original);
    std::fs::write(&warnings_path, modified).unwrap();

    let detail = expect_error!(import(&path), Integrity);
    assert!(detail.contains("warnings"), "{detail}");
}

#[test]
fn version_five_decoded_topology_limit_applies_after_decompression() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &options(None));
    let manifest = read_manifest(&path);
    let topology_path = path.join(topology_section(&manifest));
    let section_checksum = write_section(
        &[0x20; 128 * 1_024],
        &topology_path,
        ScanArchiveSectionEncoding::Lzfse,
    );
    rewrite_manifest_checksum(&section_checksum, "topology", &path);
    rewrite_manifest_byte_count(file_size(&topology_path), "topology", &path);

    let detail = expect_error!(import(&path), Topology);
    assert!(detail.contains("supported size"), "{detail}");
}

#[test]
fn version_five_decoded_node_line_limit_applies_after_decompression() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &options(None));
    let manifest = read_manifest(&path);
    let nodes_path = path.join(&manifest.sections.nodes);
    let section_checksum = write_section(
        &vec![0x7B; 2 * 1_024 * 1_024],
        &nodes_path,
        ScanArchiveSectionEncoding::Lzfse,
    );
    rewrite_manifest_checksum(&section_checksum, "nodes", &path);
    rewrite_manifest_byte_count(file_size(&nodes_path), "nodes", &path);

    let detail = expect_error!(import(&path), Nodes);
    assert!(detail.contains("too large"), "{detail}");
}

#[test]
fn version_four_node_payload_is_smaller_than_legacy_full_path_records() {
    let snapshot = make_large_archive_snapshot(1_000);
    let (_dir, path) = make_temporary_archive_path();
    export(&snapshot, &path, &version_four_options(Some("Tests")));

    let compact = std::fs::read(path.join("nodes.jsonl")).unwrap();
    let legacy = legacy_node_data(&snapshot);

    assert!((compact.len() as f64) < (legacy.len() as f64) * 0.8);
    assert!(!String::from_utf8_lossy(&compact).contains("/large/"));
}

#[test]
fn import_preserves_node_order_across_decode_batches() {
    let snapshot = make_large_archive_snapshot(40_000);
    let (_dir, path) = make_temporary_archive_path();
    export(&snapshot, &path, &options(Some("Tests")));

    let imported = import(&path).unwrap().snapshot;

    assert_eq!(imported.tree_store.node_count(), snapshot.tree_store.node_count());
    assert_eq!(
        indexed_node_ids(&imported.tree_store),
        indexed_node_ids(&snapshot.tree_store)
    );
    let child_ids = |store: &FileTreeStore| -> Vec<String> {
        store
            .children(None)
            .into_iter()
            .map(|node| node.id.clone())
            .collect()
    };
    assert_eq!(child_ids(&imported.tree_store), child_ids(&snapshot.tree_store));
    assert_eq!(imported.aggregate_stats().file_count, 40_000);
}

#[test]
fn import_supports_compact_nodes_stored_before_their_parents() {
    let snapshot = make_archive_snapshot();
    let (_dir, path) = make_temporary_archive_path();
    export(&snapshot, &path, &version_four_options(Some("Tests")));
    let in_order = import(&path).unwrap().snapshot;

    let nodes_path = path.join("nodes.jsonl");
    let data = std::fs::read(&nodes_path).unwrap();
    let lines: Vec<&[u8]> = data
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty())
        .collect();
    let mut reversed = Vec::new();
    for line in lines.iter().rev() {
        reversed.extend_from_slice(line);
        reversed.push(b'\n');
    }
    std::fs::write(&nodes_path, &reversed).unwrap();
    rewrite_manifest_node_checksum(&checksum(&reversed), &path);

    let topology_path = path.join("topology.json");
    let topology: ScanArchiveTopology =
        serde_json::from_slice(&std::fs::read(&topology_path).unwrap()).unwrap();
    let last = i64::try_from(lines.len()).unwrap() - 1;
    let reversed_topology = ScanArchiveTopology {
        root_ordinal: last - topology.root_ordinal,
        child_ordinals_by_ordinal: topology
            .child_ordinals_by_ordinal
            .iter()
            .map(|(key, children)| {
                (
                    (last - key.parse::<i64>().unwrap()).to_string(),
                    children.iter().map(|child| last - child).collect(),
                )
            })
            .collect(),
    };
    encode_topology(&reversed_topology, &topology_path);

    let imported = import(&path).unwrap().snapshot;

    assert_eq!(
        imported.tree_store.child_ids_by_id(),
        snapshot.tree_store.child_ids_by_id()
    );
    assert_eq!(
        imported.aggregate_stats().total_allocated_size,
        snapshot.aggregate_stats().total_allocated_size
    );
    assert_eq!(
        imported.aggregate_stats().file_count,
        snapshot.aggregate_stats().file_count
    );
    for id in indexed_node_ids(&snapshot.tree_store) {
        assert_eq!(
            imported.tree_store.node_by_id(&id),
            in_order.tree_store.node_by_id(&id)
        );
    }
}

#[test]
fn import_supports_legacy_version_three_full_path_nodes() {
    let snapshot = make_archive_snapshot();
    let (_dir, path) = make_temporary_archive_path();
    export(&snapshot, &path, &version_four_options(None));
    rewrite_archive_as_legacy_version_three(&snapshot, &path);

    let result = import(&path).unwrap();

    assert_eq!(result.manifest.format_version, 3);
    assert_eq!(result.manifest.created_by.swift_schema, "ScanArchiveV3");
    let mut imported_ids = indexed_node_ids(&result.snapshot.tree_store);
    let expected_ids = indexed_node_ids(&snapshot.tree_store);
    imported_ids.sort();
    let mut sorted_expected = expected_ids.clone();
    sorted_expected.sort();
    assert_eq!(imported_ids, sorted_expected);
    for id in &expected_ids {
        let imported = result.snapshot.tree_store.node_by_id(id).unwrap();
        let expected = snapshot.tree_store.node_by_id(id).unwrap();
        assert_eq!(imported.id, expected.id);
        assert_eq!(imported.path, expected.path);
        assert_eq!(imported.name, expected.name);
        assert_eq!(imported.allocated_size, expected.allocated_size);
        assert_eq!(imported.logical_size, expected.logical_size);
        assert_eq!(imported.file_identity, expected.file_identity);
    }
    assert_eq!(
        result.snapshot.tree_store.child_ids_by_id(),
        snapshot.tree_store.child_ids_by_id()
    );
}

#[test]
fn import_supports_archive_without_scan_options_payload() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &options(Some("Tests")));
    rewrite_json_object(&path.join("manifest.json"), |object| {
        object_entry(object, "snapshot").remove("scanOptions");
    });

    let result = import(&path).unwrap();

    assert_eq!(result.manifest.snapshot.scan_options, None);
    assert_eq!(result.snapshot.scan_options, None);
    assert!(result.manifest.snapshot.scan_options_fingerprint.is_some());
}

#[test]
fn import_rejects_scan_options_fingerprint_mismatch() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &options(Some("Tests")));
    rewrite_json_object(&path.join("manifest.json"), |object| {
        let snapshot = object_entry(object, "snapshot");
        object_entry(snapshot, "scanOptions").insert("includeHiddenFiles".to_owned(), json!(false));
    });

    let detail = expect_error!(import(&path), Integrity);
    assert!(detail.contains("scan options"), "{detail}");
}

#[test]
fn import_preserves_legacy_cloud_options_fingerprint() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &options(Some("Tests")));

    let legacy_options_json = r#"{
  "autoSummarizeDirectories" : true,
  "cloudStorageRootPath" : "/Users/legacy/Library/CloudStorage",
  "exclusionPatterns" : [
    "*.tmp"
  ],
  "iCloudDriveRootPath" : "/Users/legacy/Library/Mobile Documents",
  "includeCloudStorage" : false,
  "includeHiddenFiles" : true,
  "treatPackagesAsDirectories" : true
}"#;
    let legacy_fingerprint = checksum(legacy_options_json.as_bytes());
    assert_eq!(legacy_fingerprint, "mm+r4ABNaL/7D66PDeo294NIIBeqAdsGH7crblteDRE=");

    let legacy_options: Value = serde_json::from_str(legacy_options_json).unwrap();
    rewrite_json_object(&path.join("manifest.json"), |object| {
        let snapshot = object_entry(object, "snapshot");
        snapshot.insert("scanOptions".to_owned(), legacy_options);
        snapshot.insert("scanOptionsFingerprint".to_owned(), json!(legacy_fingerprint));
    });

    let result = import(&path).unwrap();
    let imported_options = result.snapshot.scan_options.unwrap();

    assert_eq!(
        ScanArchiveService::scan_options_fingerprint(Some(&imported_options)),
        Some(legacy_fingerprint)
    );
    assert_ne!(Some(imported_options), make_archive_snapshot().scan_options);
}

#[test]
fn current_scan_options_fingerprint_remains_stable() {
    assert_eq!(
        ScanArchiveService::scan_options_fingerprint(make_archive_snapshot().scan_options.as_ref())
            .as_deref(),
        Some("vrZHfBWHKFSVW/Wj90PXwF3ZDHHCphJAdnb1LmzfeT0=")
    );
}

#[test]
fn preview_reads_manifest_and_stats_metadata() {
    let snapshot = make_archive_snapshot();
    let (_dir, path) = make_temporary_archive_path();
    export(&snapshot, &path, &options(Some("Tests")));
    let expected_size: u64 = std::fs::read_dir(&path)
        .unwrap()
        .map(|entry| entry.unwrap().metadata().unwrap())
        .filter(std::fs::Metadata::is_file)
        .map(|metadata| metadata.len())
        .sum();

    let preview = preview(&path).unwrap();

    assert_eq!(preview.archive_path, path);
    assert_eq!(preview.archive_size, i64::try_from(expected_size).unwrap());
    assert_eq!(preview.app_version, "Tests");
    assert_eq!(preview.target.path, snapshot.target.path);
    assert_eq!(preview.target.display_name, snapshot.target.display_name);
    assert_eq!(preview.started_at, snapshot.started_at);
    assert_eq!(preview.finished_at, snapshot.finished_at);
    assert_eq!(preview.node_count, node_count(&snapshot));
    assert_eq!(preview.warning_count, 1);
    let stats = snapshot.aggregate_stats();
    assert_eq!(preview.total_allocated_size, stats.total_allocated_size);
    assert_eq!(preview.total_logical_size, stats.total_logical_size);
    assert_eq!(preview.file_count, stats.file_count);
    assert_eq!(preview.directory_count, stats.directory_count);
    assert_eq!(preview.scan_options, snapshot.scan_options);
}

#[test]
fn preview_and_import_reject_negative_stats() {
    for field in [
        "totalAllocatedSize",
        "totalLogicalSize",
        "fileCount",
        "directoryCount",
        "accessibleItemCount",
        "inaccessibleItemCount",
    ] {
        let (_dir, path) = make_temporary_archive_path();
        export(&make_archive_snapshot(), &path, &version_four_options(None));
        rewrite_json_object(&path.join("stats.json"), |object| {
            object.insert(field.to_owned(), json!(-1));
        });

        let detail = expect_error!(preview(&path), Stats);
        assert!(
            detail.contains("negative"),
            "Unexpected detail for {field}: {detail}"
        );
        let detail = expect_error!(import(&path), Stats);
        assert!(
            detail.contains("negative"),
            "Unexpected detail for {field}: {detail}"
        );
    }
}

#[test]
fn preview_and_import_reject_oversized_stats_before_decoding() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &version_four_options(None));
    std::fs::write(path.join("stats.json"), vec![0x20; 256 * 1_024 + 1]).unwrap();

    let detail = expect_error!(preview(&path), Stats);
    assert!(detail.contains("supported size"), "{detail}");
    let detail = expect_error!(import(&path), Stats);
    assert!(detail.contains("supported size"), "{detail}");
}

#[test]
fn import_rejects_oversized_topology_before_decoding() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &version_four_options(None));
    std::fs::write(path.join("topology.json"), vec![0x20; 128 * 1_024]).unwrap();

    let detail = expect_error!(import(&path), Topology);
    assert!(detail.contains("supported size"), "{detail}");
}

#[test]
fn import_rejects_oversized_warnings_before_decoding() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &version_four_options(None));
    std::fs::write(path.join("warnings.json"), vec![0x20; 192 * 1_024]).unwrap();

    let detail = expect_error!(import(&path), Manifest);
    assert!(detail.contains("supported size"), "{detail}");
}

#[test]
fn preview_rejects_oversized_manifest_before_decoding() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &options(None));
    std::fs::write(path.join("manifest.json"), vec![0x20; 1_024 * 1_024 + 1]).unwrap();

    let detail = expect_error!(preview(&path), Manifest);
    assert!(detail.contains("supported size"), "{detail}");
}

#[test]
fn import_handles_untrusted_huge_manifest_node_count_without_preallocating_it() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &options(None));
    rewrite_json_object(&path.join("manifest.json"), |object| {
        object_entry(object, "snapshot").insert("nodeCount".to_owned(), json!(i64::MAX));
    });

    let detail = expect_error!(import(&path), Nodes);
    assert!(detail.contains("manifest expected"), "{detail}");
}

#[test]
fn export_writes_ordinal_topology() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &version_four_options(None));

    let data = std::fs::read(path.join("topology.json")).unwrap();
    let topology: Value = serde_json::from_slice(&data).unwrap();

    assert_eq!(topology["r"].as_i64(), Some(0));
    assert!(topology["c"]["0"].as_array().is_some());
    assert!(!String::from_utf8(data).unwrap().contains("/archive"));
}

#[test]
fn concurrent_keep_both_exports_preserve_every_archive() {
    let (dir, destination) = make_temporary_archive_path();
    let snapshot = make_archive_snapshot();
    let export_count = 16;
    std::thread::scope(|scope| {
        for _ in 0..export_count {
            scope.spawn(|| {
                export(
                    &snapshot,
                    &destination,
                    &ScanArchiveExportOptions {
                        keep_both: true,
                        ..ScanArchiveExportOptions::default()
                    },
                );
            });
        }
    });
    let entries: Vec<PathBuf> = std::fs::read_dir(&dir.0)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries.len(), export_count);
    assert!(entries.iter().all(|entry| {
        entry
            .extension()
            .is_some_and(|extension| extension == FILE_EXTENSION)
    }));
}

#[test]
fn export_replaces_existing_archive_after_successful_write() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &options(Some("Old")));
    let old_only = path.join("old-only.txt");
    std::fs::write(&old_only, "old").unwrap();

    let replacement = make_large_archive_snapshot(3);
    export(&replacement, &path, &options(Some("New")));

    assert!(!old_only.exists());
    let preview = preview(&path).unwrap();
    assert_eq!(preview.app_version, "New");
    assert_eq!(preview.node_count, node_count(&replacement));
    assert_eq!(import(&path).unwrap().snapshot.tree_store.node_count(), 4);
}

#[test]
fn export_rejects_wrong_archive_extension() {
    let (_dir, path) = make_temporary_archive_path();
    let wrong = path.with_extension("foo");

    let detail = expect_error!(
        try_export(&make_archive_snapshot(), &wrong, &options(None)),
        InvalidArchivePackage
    );
    assert!(detail.contains(".radixscan"), "{detail}");
    assert!(!wrong.exists());
}

#[test]
fn export_rejects_unsupported_internal_format_versions() {
    for format_version in [3, 7] {
        let (_dir, path) = make_temporary_archive_path();
        let result = try_export(
            &make_archive_snapshot(),
            &path,
            &ScanArchiveExportOptions {
                format_version,
                ..ScanArchiveExportOptions::default()
            },
        );
        assert_eq!(result, Err(ScanArchiveError::UnsupportedVersion(format_version)));
        assert!(!path.exists());
    }
}

#[test]
fn import_rejects_wrong_archive_extension() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &options(None));
    let wrong = path.with_extension("foo");
    std::fs::rename(&path, &wrong).unwrap();

    let detail = expect_error!(preview(&wrong), InvalidArchivePackage);
    assert!(detail.contains(".radixscan"), "{detail}");
    let detail = expect_error!(import(&wrong), InvalidArchivePackage);
    assert!(detail.contains(".radixscan"), "{detail}");
}

#[test]
fn import_rejects_empty_archive_package() {
    let (_dir, path) = make_temporary_archive_path();
    std::fs::create_dir(&path).unwrap();

    assert!(!expect_error!(preview(&path), Manifest).is_empty());
    assert!(!expect_error!(import(&path), Manifest).is_empty());
}

#[test]
fn cancelled_export_keeps_existing_archive_and_removes_temporary_package() {
    let (_dir, path) = make_temporary_archive_path();
    let original = make_archive_snapshot();
    export(&original, &path, &options(Some("Original")));

    let replacement = make_large_archive_snapshot(20_000);
    let cancelled = AtomicBool::new(false);
    let mut seen: Option<ScanArchiveProgress> = None;
    let mut on_progress = |progress: &ScanArchiveProgress| {
        if progress.phase == ScanArchiveProgressPhase::WritingNodes && seen.is_none() {
            seen = Some(progress.clone());
            cancelled.store(true, Ordering::Relaxed);
        }
    };
    let result = ScanArchiveService::new().export(
        &replacement,
        &path,
        &options(Some("Cancelled")),
        Some(&mut on_progress),
        || {
            if cancelled.load(Ordering::Relaxed) {
                Err(Cancelled)
            } else {
                Ok(())
            }
        },
    );
    assert_eq!(result, Err(ScanArchiveError::Cancelled));
    assert_eq!(seen.unwrap().message, "Writing node records");

    let preview = preview(&path).unwrap();
    assert_eq!(preview.app_version, "Original");
    assert_eq!(preview.node_count, node_count(&original));
    assert!(temporary_archive_siblings(&path).is_empty());
}

#[test]
fn cancelled_import_stops_before_publishing_snapshot() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancelled);
    let service = ScanArchiveService::with_import_profile_reporter(move |phase, _| {
        if phase == ScanArchiveImportProfilePhase::NodeMaterializationWork {
            flag.store(true, Ordering::Relaxed);
        }
    });
    let (_dir, path) = make_temporary_archive_path();
    service
        .export(&make_archive_snapshot(), &path, &options(None), None, never)
        .unwrap();

    let result = service.import_snapshot(&path, None, || {
        if cancelled.load(Ordering::Relaxed) {
            Err(Cancelled)
        } else {
            Ok(())
        }
    });
    assert!(matches!(result, Err(ScanArchiveError::Cancelled)), "{result:?}");
}

#[test]
fn import_rejects_nodes_checksum_mismatch() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &version_four_options(None));
    let nodes_path = path.join("nodes.jsonl");
    let mut data = std::fs::read(&nodes_path).unwrap();
    data.push(b'\n');
    std::fs::write(&nodes_path, data).unwrap();

    let detail = expect_error!(import(&path), Integrity);
    assert!(detail.contains("checksum"), "{detail}");
}

#[test]
fn import_rejects_missing_node_section_as_archive_error() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &version_four_options(None));
    std::fs::remove_file(path.join("nodes.jsonl")).unwrap();

    assert!(!expect_error!(import(&path), Nodes).is_empty());
}

#[test]
fn preview_and_import_reject_section_symlink_escaping_archive() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &options(None));
    let stats_path = path.join("stats.json");
    let external = path.parent().unwrap().join("external-stats.json");
    std::fs::rename(&stats_path, &external).unwrap();
    std::os::unix::fs::symlink(&external, &stats_path).unwrap();

    let detail = expect_error!(preview(&path), Manifest);
    assert!(detail.contains("stats"), "{detail}");
    let detail = expect_error!(import(&path), Manifest);
    assert!(detail.contains("stats"), "{detail}");
}

#[test]
fn import_rejects_node_payload_exceeding_manifest_count_early() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &version_four_options(None));
    let node_checksum = append_archive_node(&json!({ "x": "extra.txt", "v": { "a": 1 } }), &path);
    rewrite_manifest_node_checksum(&node_checksum, &path);

    let detail = expect_error!(import(&path), Nodes);
    assert!(detail.contains("more nodes"), "{detail}");
}

#[test]
fn import_rejects_oversized_node_line_before_decoding() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &version_four_options(None));
    std::fs::write(path.join("nodes.jsonl"), vec![0x7B; 2 * 1_024 * 1_024]).unwrap();

    let detail = expect_error!(import(&path), Nodes);
    assert!(detail.contains("too large"), "{detail}");
}

#[test]
fn import_rejects_malformed_topology() {
    let snapshot = make_archive_snapshot();
    let node_count = i64::try_from(snapshot.tree_store.node_count()).unwrap();
    let topology = |root: i64, children: &[(&str, &[i64])]| ScanArchiveTopology {
        root_ordinal: root,
        child_ordinals_by_ordinal: children
            .iter()
            .map(|(key, ordinals)| ((*key).to_owned(), ordinals.to_vec()))
            .collect(),
    };
    let cases = [
        ("missing root", topology(node_count, &[]), "root ordinal"),
        (
            "out-of-range child",
            topology(0, &[("0", &[node_count])]),
            "child ordinal",
        ),
        ("duplicate child", topology(0, &[("0", &[1, 1])]), "duplicate"),
        ("self cycle", topology(0, &[("0", &[0])]), "references itself"),
        ("unreachable", topology(0, &[]), "not reachable"),
    ];
    for legacy in [false, true] {
        for (name, topology, expected) in &cases {
            let (_dir, path) = make_uncompressed_archive(&snapshot, legacy);
            encode_topology(topology, &path.join("topology.json"));

            let detail = expect_error!(import(&path), Topology);
            assert!(
                detail.contains(expected),
                "Expected {expected} for {name} (legacy: {legacy}), got {detail}."
            );
        }
    }
}

#[test]
fn empty_child_list_preserves_summarized_folder_totals() {
    for legacy in [false, true] {
        let root = make_test_summarized_directory_node("/scan", "scan", 4096, 7);
        let snapshot = make_test_snapshot(None, &root, FileTreeStore::with_root(root.clone()), Vec::new());
        let (_dir, path) = make_uncompressed_archive(&snapshot, legacy);
        let topology = ScanArchiveTopology {
            root_ordinal: 0,
            child_ordinals_by_ordinal: [("0".to_owned(), Vec::new())].into_iter().collect(),
        };
        encode_topology(&topology, &path.join("topology.json"));

        let imported = import(&path).unwrap().snapshot;
        assert_eq!(imported.root().allocated_size, 4096, "legacy: {legacy}");
        assert_eq!(imported.aggregate_stats().file_count, 7, "legacy: {legacy}");
    }
}

#[test]
fn import_rejects_missing_node_records() {
    for legacy in [false, true] {
        let (_dir, path) = make_uncompressed_archive(&make_archive_snapshot(), legacy);
        let nodes_path = path.join("nodes.jsonl");
        let data = std::fs::read(&nodes_path).unwrap();
        let first_record: Vec<u8> = data.iter().copied().take_while(|&byte| byte != b'\n').collect();
        std::fs::write(&nodes_path, &first_record).unwrap();
        rewrite_manifest_node_checksum(&checksum(&first_record), &path);

        let detail = expect_error!(import(&path), Nodes);
        assert!(detail.contains("node count"), "legacy: {legacy}: {detail}");
    }
}

#[test]
fn import_rejects_node_path_mismatch() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &version_four_options(None));
    let node_checksum = rewrite_archive_nodes(&path, |node| {
        if archive_node_name(node).as_deref() == Some("hard-link-a.bin") {
            set_archive_node_path("/tmp/other.txt", node);
        }
    });
    rewrite_manifest_node_checksum(&node_checksum, &path);

    let detail = expect_error!(import(&path), Nodes);
    assert!(detail.contains("path"), "{detail}");
}

#[test]
fn import_rejects_unsafe_relative_path_components() {
    for component in ["..", "unsafe\0name"] {
        let (_dir, path) = make_temporary_archive_path();
        export(&make_archive_snapshot(), &path, &version_four_options(None));
        let node_checksum = rewrite_archive_nodes(&path, |node| {
            if archive_node_name(node).as_deref() == Some("hard-link-a.bin") {
                node.insert("x".to_owned(), json!(component));
            }
        });
        rewrite_manifest_node_checksum(&node_checksum, &path);

        let detail = expect_error!(import(&path), Nodes);
        assert!(detail.contains("relative path"), "{component:?}: {detail}");
    }
}

#[test]
fn import_rejects_target_root_path_mismatch() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &options(None));
    rewrite_json_object(&path.join("manifest.json"), |object| {
        let snapshot = object_entry(object, "snapshot");
        object_entry(snapshot, "target").insert("path".to_owned(), json!("/other"));
    });

    let detail = expect_error!(import(&path), Manifest);
    assert!(detail.contains("root"), "{detail}");
}

#[test]
fn import_rejects_child_outside_parent_path() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &version_four_options(None));
    let new_id = "/tmp/other.txt";
    let node_checksum = rewrite_archive_nodes(&path, |node| {
        if archive_node_name(node).as_deref() == Some("hard-link-a.bin") {
            set_archive_node_id(new_id, node);
            set_archive_node_path(new_id, node);
            set_archive_node_name("other.txt", node);
        }
    });
    rewrite_manifest_node_checksum(&node_checksum, &path);

    let detail = expect_error!(import(&path), Topology);
    assert!(detail.contains("path"), "{detail}");
}

#[test]
fn import_rejects_relative_child_of_synthetic_parent_outside_target() {
    let child = make_test_file_node("/tmp/archive-synthetic/child.bin", "child.bin", 1);
    let synthetic_parent = FileNodeRecord::new(RecordSpec {
        id: "/archive#synthetic-directory".into(),
        path: "/tmp/archive-synthetic".into(),
        name: "Synthetic Directory".into(),
        is_directory: true,
        allocated_size: 1,
        logical_size: 1,
        descendant_file_count: 1,
        is_synthetic: true,
        ..RecordSpec::default()
    });
    let root = make_test_directory_node("/archive", "archive", std::slice::from_ref(&synthetic_parent));
    let store = store_from_children(
        &root,
        &[
            ("/archive", vec![synthetic_parent.clone()]),
            (synthetic_parent.id.as_str(), vec![child]),
        ],
    );
    let (_dir, path) = make_temporary_archive_path();
    export(
        &make_test_snapshot(None, &root, store, Vec::new()),
        &path,
        &options(None),
    );

    let detail = expect_error!(import(&path), Topology);
    assert!(detail.contains("outside target"), "{detail}");
}

#[test]
fn import_rejects_explicit_node_id_with_unsafe_components() {
    for node_id in [
        "/scan/../Applications/Calculator.app",
        "/scan/folder/../../etc",
        "/scan/./file",
        "/scan//file",
    ] {
        let unsafe_node = make_test_file_node(node_id, "unsafe", 1);
        let root = make_test_directory_node("/scan", "scan", std::slice::from_ref(&unsafe_node));
        let snapshot = make_test_snapshot(
            None,
            &root,
            store_from_children(&root, &[("/scan", vec![unsafe_node])]),
            Vec::new(),
        );
        for legacy in [false, true] {
            let (_dir, path) = make_temporary_archive_path();
            export(&snapshot, &path, &version_four_options(None));
            if legacy {
                rewrite_archive_as_legacy_version_three(&snapshot, &path);
            }

            let detail = expect_error!(import(&path), Topology);
            assert!(
                detail.contains("outside target"),
                "{node_id} (legacy: {legacy}): {detail}"
            );
        }
    }
}

#[test]
fn preview_and_import_reject_unsupported_versions() {
    for version in [2, 99] {
        let (_dir, path) = make_temporary_archive_path();
        export(&make_archive_snapshot(), &path, &options(None));
        rewrite_json_object(&path.join("manifest.json"), |object| {
            object.insert("formatVersion".to_owned(), json!(version));
        });

        assert_eq!(
            preview(&path).err(),
            Some(ScanArchiveError::UnsupportedVersion(version))
        );
        assert_eq!(
            import(&path).err(),
            Some(ScanArchiveError::UnsupportedVersion(version))
        );
    }
}

#[test]
fn import_rejects_minimal_future_version_manifest() {
    let (_dir, path) = make_temporary_archive_path();
    std::fs::create_dir(&path).unwrap();
    std::fs::write(
        path.join("manifest.json"),
        format!(
            "{{\n  \"format\": \"{}\",\n  \"formatVersion\": 99\n}}",
            radix_archive::FORMAT_IDENTIFIER
        ),
    )
    .unwrap();

    assert_eq!(
        preview(&path).err(),
        Some(ScanArchiveError::UnsupportedVersion(99))
    );
    assert_eq!(
        import(&path).err(),
        Some(ScanArchiveError::UnsupportedVersion(99))
    );
}

#[test]
fn import_repairs_mismatched_stats_and_records_warning() {
    let (_dir, path) = make_temporary_archive_path();
    export(&make_archive_snapshot(), &path, &version_four_options(None));
    rewrite_json_object(&path.join("stats.json"), |object| {
        object.insert("totalAllocatedSize".to_owned(), json!(1));
    });

    let imported = import(&path).unwrap().snapshot;

    assert_eq!(
        imported.aggregate_stats().total_allocated_size,
        imported.root().allocated_size
    );
    assert!(
        imported
            .scan_warnings
            .iter()
            .any(|warning| warning.message.contains("repaired totals"))
    );
}

#[test]
fn repaired_stats_warning_keeps_comparison_rows() {
    let file = make_test_file_node("/scan/file", "file", 10);
    let added = make_test_file_node("/scan/added", "added", 50);
    let snapshot = |files: Vec<FileNodeRecord>| {
        let root = make_test_directory_node("/scan", "scan", &files);
        let store = store_from_children(&root, &[("/scan", files)]);
        make_test_snapshot(None, &root, store, Vec::new())
    };
    let (_dir, path) = make_temporary_archive_path();
    export(
        &snapshot(vec![file.clone(), added]),
        &path,
        &version_four_options(None),
    );
    rewrite_json_object(&path.join("stats.json"), |object| {
        object.insert("totalAllocatedSize".to_owned(), json!(1));
    });
    let imported = import(&path).unwrap().snapshot;
    let paths: Vec<&str> = imported
        .scan_warnings
        .iter()
        .map(|warning| warning.path.as_str())
        .collect();
    assert_eq!(paths, ["/scan"]);

    let comparison = compare(&snapshot(vec![file]), &imported);

    let rows: Vec<&str> = comparison
        .rows
        .iter()
        .map(|row| row.relative_path.as_str())
        .collect();
    assert_eq!(rows, ["added"]);
    assert_eq!(comparison.summary.gross_increased_allocated_size, 50);
}

#[test]
fn warning_coverage_round_trips_through_archive() {
    for format_version in [4, 5, 6] {
        let file = make_test_file_node("/scan/file", "file", 10);
        let root = make_test_directory_node("/scan", "scan", std::slice::from_ref(&file));
        let overlap = ScanWarning {
            path: "/scan".to_owned(),
            message:
                "File allocations overlap by 4096 bytes; APFS clones or files changed during the scan may \
                      share physical storage."
                    .to_owned(),
            category: WarningCategory::FileSystem,
            affects_coverage: false,
        };
        let snapshot = make_test_snapshot(
            None,
            &root,
            store_from_children(&root, &[("/scan", vec![file])]),
            vec![
                overlap,
                ScanWarning::new(
                    "/scan/blocked",
                    "Permission denied",
                    WarningCategory::PermissionDenied,
                ),
            ],
        );

        let imported = export_and_import(&snapshot, format_version);

        let paths: Vec<&str> = imported
            .scan_warnings
            .iter()
            .map(|warning| warning.path.as_str())
            .collect();
        assert_eq!(paths, ["/scan", "/scan/blocked"]);
        let coverage: Vec<bool> = imported
            .scan_warnings
            .iter()
            .map(|warning| warning.affects_coverage)
            .collect();
        assert_eq!(coverage, [false, true]);
    }
}

#[test]
fn warning_from_older_archive_affects_coverage() {
    let record: ScanArchiveWarning =
        serde_json::from_str(r#"{"path":"/scan","message":"Overlap","category":"fileSystem"}"#).unwrap();

    assert!(record.model_warning().unwrap().affects_coverage);
}

#[test]
fn import_repairs_mismatched_materialized_directory_totals() {
    let snapshot = make_archive_snapshot();
    let (_dir, path) = make_temporary_archive_path();
    export(&snapshot, &path, &version_four_options(None));
    let expected = snapshot.tree_store.node_by_id("/archive/folder").unwrap().clone();

    let node_checksum = rewrite_archive_nodes(&path, |node| {
        if archive_node_name(node).as_deref() == Some("folder") {
            set_archive_node_allocated_size(1, node);
        }
    });
    rewrite_manifest_node_checksum(&node_checksum, &path);

    let imported = import(&path).unwrap().snapshot;
    let folder = imported.tree_store.node_by_id(&expected.id).unwrap();

    assert_eq!(folder.allocated_size, expected.allocated_size);
    assert_eq!(folder.logical_size, expected.logical_size);
    assert_eq!(folder.descendant_file_count, expected.descendant_file_count);
}

#[test]
fn deep_topology_import_does_not_overflow_stack() {
    let depth = 12_000;
    let snapshot = make_deep_archive_snapshot(depth);
    let (_dir, path) = make_temporary_archive_path();

    export(&snapshot, &path, &options(None));
    let imported = import(&path).unwrap().snapshot;

    assert_eq!(imported.tree_store.node_count(), snapshot.tree_store.node_count());
    assert_eq!(
        imported.tree_store.child_ids_by_id(),
        snapshot.tree_store.child_ids_by_id()
    );
    assert_eq!(imported.aggregate_stats().file_count, 1);
    assert_eq!(
        imported
            .tree_store
            .path_to(Some(&make_deep_archive_node_id(depth)))
            .len(),
        depth + 1
    );
}

// MARK: - Byte compatibility (Rust-only checks of the Swift encodings)

#[test]
fn manifest_and_node_lines_use_swift_key_order() {
    let (_dir, path) = make_temporary_archive_path();
    export(
        &make_archive_snapshot(),
        &path,
        &version_four_options(Some("Tests")),
    );

    let manifest = std::fs::read_to_string(path.join("manifest.json")).unwrap();
    assert!(
        manifest.starts_with(
            "{\"format\":\"dev.colinkim.radix.scan\",\"formatVersion\":4,\"createdBy\":{\"app\":\"Radix\",\
             \"appVersion\":\"Tests\",\"swiftSchema\":\"ScanArchiveV4\"},\"exportedAt\":\""
        ),
        "{manifest}"
    );
    assert!(
        manifest.contains(
            "\"snapshot\":{\"id\":\"11111111-2222-3333-4444-555555555555\",\"startedAt\":\"1970-01-01T00:00:10Z\",\
             \"finishedAt\":\"1970-01-01T00:00:20Z\",\"isComplete\":true,\"target\":{\"path\":\"/archive\",\
             \"displayName\":\"Archive\",\"kind\":\"folder\"},\"rootID\":\"/archive\",\"nodeCount\":7,\
             \"warningCount\":1,\"pathMode\":\"absolute\",\"scanOptions\":{\"includeHiddenFiles\":true,\
             \"treatPackagesAsDirectories\":true,\"autoSummarizeDirectories\":true,\"exclusionPatterns\":[\"*.tmp\"]},\
             \"scanOptionsFingerprint\":\"vrZHfBWHKFSVW/Wj90PXwF3ZDHHCphJAdnb1LmzfeT0=\",\"volumeCapacity\":\
             {\"totalCapacity\":1000,\"availableCapacity\":400,\"availableCapacityForImportantUsage\":500}}"
        ),
        "{manifest}"
    );
    assert!(
        manifest.contains(
            ",\"sections\":{\"nodes\":\"nodes.jsonl\",\"topology\":\"topology.json\",\"warnings\":\"warnings.json\",\
             \"stats\":\"stats.json\"},\"integrity\":{\"algorithm\":\"sha256\",\"nodes\":\""
        ),
        "{manifest}"
    );

    let nodes = std::fs::read_to_string(path.join("nodes.jsonl")).unwrap();
    assert!(
        nodes.contains(
            "{\"x\":\"hard-link-a.bin\",\"v\":{\"a\":100,\"u\":40,\"l\":120,\"m\":100,\"f\":{\"k\":1,\"d\":10,\"i\":20},\
             \"k\":2}}\n"
        ),
        "{nodes}"
    );
    assert!(
        nodes.contains(
            "{\"i\":\"/archive#system-unattributed\",\"p\":\"/archive\",\"v\":{\"n\":\"System & Unattributed\",\
             \"a\":10,\"c\":0,\"y\":true}}\n"
        ),
        "{nodes}"
    );
    assert!(
        nodes.contains("{\"x\":\"private.txt\",\"v\":{\"a\":50,\"r\":false}}\n"),
        "{nodes}"
    );
    let warnings = std::fs::read_to_string(path.join("warnings.json")).unwrap();
    assert_eq!(
        warnings,
        "[{\"path\":\"/archive/folder/private.txt\",\"message\":\"Permission denied\",\
         \"category\":\"permissionDenied\",\"affectsCoverage\":true}]"
    );
}

#[test]
fn autosave_names_follow_swift_format() {
    let mut snapshot = make_archive_snapshot();
    snapshot.target.display_name = "Mac/intosh: HD".to_owned();
    let name = radix_archive::default_export_file_name(&snapshot, now(), 3_600);
    assert_eq!(name, "Mac-intosh- HD 1970-01-01 01.00.20");
    let destination = radix_archive::autosave_destination(Path::new("/saves"), &snapshot, now(), 0);
    assert_eq!(
        destination,
        PathBuf::from("/saves/Mac-intosh- HD 1970-01-01 00.00.20.radixscan")
    );
}

#[test]
fn keep_both_export_adds_numbered_suffix() {
    let (_dir, path) = make_temporary_archive_path();
    let keep_both = ScanArchiveExportOptions {
        keep_both: true,
        ..ScanArchiveExportOptions::default()
    };
    assert_eq!(export(&make_archive_snapshot(), &path, &keep_both), path);
    let second = export(&make_archive_snapshot(), &path, &keep_both);
    assert_eq!(second, path.parent().unwrap().join("Export (2).radixscan"));
    let third = export(&make_archive_snapshot(), &path, &keep_both);
    assert_eq!(third, path.parent().unwrap().join("Export (3).radixscan"));
    assert!(import(&third).is_ok());
}
