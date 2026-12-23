//! The version 6 format (after `ScanArchiveTreeFormatTests.swift`).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use radix_archive::{
    ScanArchiveError, ScanArchiveExportOptions, ScanArchiveProgress, ScanArchiveProgressPhase,
    ScanArchiveService,
};
use radix_core::cancel::never;
use radix_core::record::{DirectorySpec, RecordSpec, ResourceEvidence};
use radix_core::snapshot::{ScanSnapshot, ScanTarget, ScanTargetKind, SnapshotSpec, new_snapshot_id, now};
use radix_core::store::FileTreeStore;
use radix_core::{CloneIdentity, FileIdentity, FileNodeRecord, Timestamp};
use sha2::{Digest, Sha256};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "radix-archive-six-{}-{}",
            std::process::id(),
            new_snapshot_id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn archive(&self) -> PathBuf {
        self.0.join("Export.radixscan")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn file_spec(id: &str) -> RecordSpec {
    RecordSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: id.rsplit('/').next().unwrap().to_owned(),
        descendant_file_count: 1,
        ..RecordSpec::default()
    }
}

fn file(id: &str, size: i64) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        allocated_size: size,
        logical_size: size,
        ..file_spec(id)
    })
}

fn directory(id: &str, children: &[FileNodeRecord]) -> FileNodeRecord {
    let spec = DirectorySpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: id.rsplit('/').next().unwrap().to_owned(),
        last_modified: None,
        file_identity: None,
        link_count: 1,
        is_package: false,
        is_accessible: true,
    };
    FileNodeRecord::directory(spec, children)
}

fn snapshot(root: &FileNodeRecord, children: &HashMap<String, Vec<FileNodeRecord>>) -> ScanSnapshot {
    ScanSnapshot::new(SnapshotSpec::new(
        ScanTarget::new(&root.id, &root.id, &root.name, ScanTargetKind::Folder),
        FileTreeStore::from_children(root.clone(), children),
        now(),
        Some(now()),
        Vec::new(),
        true,
    ))
}

fn flat_snapshot(children: Vec<FileNodeRecord>) -> ScanSnapshot {
    let root = directory("/scan", &children);
    snapshot(&root, &HashMap::from([(root.id.clone(), children)]))
}

fn wide_snapshot(file_count: usize) -> ScanSnapshot {
    let files = (0..file_count)
        .map(|index| {
            file(
                &format!("/scan/file-{index}"),
                i64::try_from(file_count - index).unwrap(),
            )
        })
        .collect();
    flat_snapshot(files)
}

fn export(snapshot: &ScanSnapshot, path: &Path) {
    ScanArchiveService::new()
        .export(snapshot, path, &ScanArchiveExportOptions::default(), None, never)
        .unwrap();
}

fn import(path: &Path) -> Result<ScanSnapshot, ScanArchiveError> {
    ScanArchiveService::new()
        .import_snapshot(path, None, never)
        .map(|result| result.snapshot)
}

fn assert_round_trip(snapshot: &ScanSnapshot) {
    let folder = TempDir::new();
    export(snapshot, &folder.archive());
    let imported = import(&folder.archive()).unwrap().tree_store;
    let expected = &snapshot.tree_store;
    assert_eq!(imported.node_count(), expected.node_count());
    assert_eq!(imported.aggregate_stats(), expected.aggregate_stats());
    for (&index, &expected_index) in imported
        .indexed_node_indices()
        .iter()
        .zip(expected.indexed_node_indices())
    {
        let (node, expected_node) = (
            imported.node(index).unwrap(),
            expected.node(expected_index).unwrap(),
        );
        // Unlike `==`, this also shows what an identity's evidence is.
        assert_eq!(format!("{node:?}"), format!("{expected_node:?}"));
        assert_eq!(
            imported.child_ids(Some(&node.id)),
            expected.child_ids(Some(&node.id))
        );
    }
}

/// Damages the tree section with `change`, and keeps the manifest consistent
/// unless told otherwise.
fn replace_tree(archive: &Path, tree: &[u8], updates_checksum: bool) {
    fs::write(archive.join("tree.bin"), tree).unwrap();
    let path = archive.join("manifest.json");
    let mut manifest: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["sectionByteCounts"]["nodes"] = tree.len().into();
    if updates_checksum {
        manifest["integrity"]["nodes"] = BASE64.encode(Sha256::digest(tree)).into();
    }
    fs::write(&path, manifest.to_string()).unwrap();
}

#[test]
fn the_tree_is_one_section_beside_readable_metadata() {
    let folder = TempDir::new();
    let archive = folder.archive();
    export(&wide_snapshot(1_000), &archive);
    let mut names: Vec<String> = fs::read_dir(&archive)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["manifest.json", "stats.json", "tree.bin", "warnings.json"]
    );

    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(archive.join("manifest.json")).unwrap()).unwrap();
    let tree = fs::read(archive.join("tree.bin")).unwrap();
    assert_eq!(manifest["formatVersion"], 6);
    assert_eq!(manifest["createdBy"]["swiftSchema"], "ScanArchiveV6");
    assert_eq!(manifest["sections"]["nodes"], "tree.bin");
    assert_eq!(manifest["sectionEncodings"]["nodes"], "columnar-lzfse");
    for section in ["sections", "sectionEncodings", "sectionByteCounts", "integrity"] {
        assert!(manifest[section].get("topology").is_none(), "{section}");
    }
    assert_eq!(manifest["sectionByteCounts"]["nodes"], tree.len());
    assert_eq!(manifest["integrity"]["domain"], "stored-section-bytes");
    assert_eq!(
        manifest["integrity"]["nodes"],
        BASE64.encode(Sha256::digest(&tree))
    );

    // A preview must stay cheap, so it cannot depend on the tree.
    fs::remove_file(archive.join("tree.bin")).unwrap();
    let preview = ScanArchiveService::new()
        .preview_snapshot(&archive, never)
        .unwrap();
    assert_eq!(preview.node_count, 1_001);
    assert!(import(&archive).is_err());
}

#[test]
fn unusual_values_survive() {
    let identity = |device, inode, token: Option<u64>| {
        Some(FileIdentity::FileSystem {
            device,
            inode,
            resource_evidence: token.map(ResourceEvidence::VolumeToken),
            birth_time: None,
        })
    };
    let clone = |device, clone_id| Some(CloneIdentity { device, clone_id });
    let date = |seconds| Some(Timestamp::from_reference_seconds(seconds));
    let sized = |name: &str, allocated_size, logical_size| RecordSpec {
        allocated_size,
        logical_size,
        ..file_spec(&format!("/scan/{name}"))
    };
    let named = |name: &str| sized(name, 0, 0);
    let specs = vec![
        sized("huge", i64::MAX / 4, i64::MAX / 4),
        sized("block", 4_096, 1),
        sized("unaligned", 4_097, 4_096),
        sized("compressed", 0, 9_999_999),
        RecordSpec {
            unduplicated_allocated_size: Some(5),
            data_allocated_size: Some(3),
            ..sized("shared", 10, 10)
        },
        RecordSpec {
            last_modified: date(788_123_456.123_456_7),
            ..named("date-fraction")
        },
        RecordSpec {
            last_modified: date(-1e12),
            ..named("date-ancient")
        },
        RecordSpec {
            file_identity: identity(u64::MAX, u64::MAX, None),
            ..named("inode-max")
        },
        RecordSpec {
            file_identity: identity(u64::MAX, 0, Some(u64::MAX)),
            ..named("token")
        },
        RecordSpec {
            file_identity: identity(3, 9, None),
            clone_identity: clone(3, 0),
            ..named("other-volume")
        },
        RecordSpec {
            file_identity: identity(3, 10, None),
            clone_identity: clone(4, u64::MAX),
            ..named("foreign-clone")
        },
        RecordSpec {
            clone_identity: clone(9, 1),
            ..named("clone-only")
        },
        RecordSpec {
            file_identity: Some(FileIdentity::resource_identifier((0..255).collect())),
            ..named("resource")
        },
        RecordSpec {
            link_count: u64::MAX,
            ..named("links")
        },
        named("e\u{301}-decomposed"),
        named("\u{E9}-precomposed"),
        named("line\nbreak\t\u{1F642}"),
        named("..."),
        named(" "),
        named(&"n".repeat(255)),
        RecordSpec {
            name: "Finder: name".to_owned(),
            ..named("renamed")
        },
        RecordSpec {
            name: String::new(),
            ..named("unnamed")
        },
        RecordSpec {
            is_accessible: false,
            is_self_accessible: false,
            is_symbolic_link: true,
            ..named("unreadable")
        },
        // Not directly below its parent, so it needs an explicit location.
        file_spec("/scan/missing/skipped-level"),
        RecordSpec {
            id: "/scan#unattributed".to_owned(),
            path: "/scan".to_owned(),
            name: "System".to_owned(),
            is_synthetic: true,
            descendant_file_count: 0,
            ..sized("", 1, 1)
        },
    ];
    assert_round_trip(&flat_snapshot(
        specs.into_iter().map(FileNodeRecord::new).collect(),
    ));
}

/// Every frame but the first starts below folders stored in earlier frames.
#[test]
fn parents_are_found_across_frames() {
    fn add(id: &str, depth: usize, children: &mut HashMap<String, Vec<FileNodeRecord>>) -> FileNodeRecord {
        let mut items: Vec<FileNodeRecord> = (0..120)
            .map(|index| file(&format!("{id}/file-{index}"), 10_000 - index))
            .collect();
        if depth > 0 {
            items.extend((0..6).map(|index| add(&format!("{id}/dir é {index}"), depth - 1, children)));
        }
        let folder = directory(id, &items);
        children.insert(id.to_owned(), items);
        folder
    }
    let mut children = HashMap::new();
    let root = add("/scan", 3, &mut children);
    let snapshot = snapshot(&root, &children);
    assert!(snapshot.tree_store.node_count() > 26_000);
    assert_round_trip(&snapshot);
}

#[test]
fn damaged_sections_are_rejected() {
    for file_count in [10, 40_000] {
        let folder = TempDir::new();
        let archive = folder.archive();
        export(&wide_snapshot(file_count), &archive);
        let original = fs::read(archive.join("tree.bin")).unwrap();
        for offset in [0, 9, original.len() / 2, original.len() - 1] {
            let mut damaged = original.clone();
            damaged[offset] ^= 1;
            replace_tree(&archive, &damaged, false);
            assert!(import(&archive).is_err(), "{offset}");
        }
        let mut longer = original.clone();
        longer.push(0);
        for (tree, expected) in [
            (&original[..original.len() - 1], "truncated"),
            (&longer[..], "trailing"),
            (&[][..], "truncated"),
        ] {
            replace_tree(&archive, tree, true);
            match import(&archive) {
                Err(ScanArchiveError::Nodes(detail)) => assert!(detail.contains(expected), "{detail}"),
                other => panic!("expected a node error, not {other:?}"),
            }
        }
        replace_tree(&archive, &original, true);
        assert!(import(&archive).is_ok());
    }
}

/// Repairing these bytes would silently rename the files.
#[test]
fn names_must_be_utf8() {
    let names = ["ab\u{E9}", "\u{E9}cd", "ef"];
    let files = names.map(|name| file(&format!("/scan/{name}"), 1)).to_vec();
    let folder = TempDir::new();
    let archive = folder.archive();
    export(&flat_snapshot(files), &archive);
    let original = fs::read(archive.join("tree.bin")).unwrap();
    let find = |bytes: &[u8]| {
        original
            .windows(bytes.len())
            .position(|window| window == bytes)
            .unwrap()
    };
    let stored = format!("scan{}", names.concat());
    let mut invalid = original.clone();
    invalid[find(stored.as_bytes()) + stored.len() - 1] = 0xFF;
    // Lengths 4, 3, 5, 2 cut the first name inside its last character.
    let mut split = original.clone();
    let lengths = find(&[4, 4, 4, 2]);
    split[lengths..lengths + 4].copy_from_slice(&[4, 3, 5, 2]);
    for tree in [invalid, split] {
        replace_tree(&archive, &tree, true);
        assert!(import(&archive).is_err());
    }
}

#[test]
fn import_progress_never_moves_backwards() {
    let folder = TempDir::new();
    export(&wide_snapshot(50_000), &folder.archive());
    let mut counts = Vec::new();
    let mut progress = |progress: &ScanArchiveProgress| {
        if progress.phase == ScanArchiveProgressPhase::ReadingNodes {
            counts.push(progress.completed_unit_count);
        }
    };
    ScanArchiveService::new()
        .import_snapshot(&folder.archive(), Some(&mut progress), never)
        .unwrap();
    assert!(counts.is_sorted());
    assert_eq!(counts.last(), Some(&50_001));
}

/// Swift's `URL.path` may spell an accent differently from the node's ID.
#[test]
fn ids_and_paths_may_spell_accents_differently() {
    let dir = TempDir::new();
    let (id, path) = ("/scan/r\u{e9}sum\u{e9}", "/scan/re\u{301}sume\u{301}");
    let node = FileNodeRecord::new(RecordSpec {
        path: path.to_owned(),
        ..file_spec(id)
    });
    export(&flat_snapshot(vec![node]), &dir.archive());
    let imported = import(&dir.archive()).unwrap();
    let node = imported.tree_store.node_by_id(id).unwrap();
    assert_eq!((node.id.as_str(), node.path.as_str()), (id, path));
    assert!(imported.tree_store.node_by_id(path).is_some());
}
