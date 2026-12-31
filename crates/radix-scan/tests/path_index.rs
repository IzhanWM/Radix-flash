//! Port of `ScanPathIndexTests.swift`.

mod common;

use std::collections::HashSet;

use common::never;
use radix_core::Cancelled;
use radix_core::record::{FileNodeRecord, RecordSpec};
use radix_scan::path_index::ScanPathIndex;
use unicode_normalization::UnicodeNormalization;

fn node(id: &str) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        path: id.to_owned(),
        name: id.to_owned(),
        descendant_file_count: 1,
        ..RecordSpec::default()
    })
}

fn discover(prefix: &str) -> (ScanPathIndex, Vec<FileNodeRecord>) {
    let mut index = ScanPathIndex::new();
    let paths: Vec<String> = std::iter::once(prefix.to_owned())
        .chain((0..1_024).map(|n| format!("{prefix}/file-{n}")))
        .collect();
    for (key, path) in paths.iter().enumerate() {
        let parent = if key == 0 { None } else { Some(0) };
        assert!(index.insert(path, parent, key, key == 0, &mut never).unwrap());
    }
    index.release_discovery_state();
    (index, paths.iter().rev().map(|path| node(path)).collect())
}

#[test]
fn final_lookup_preserves_offsets_after_discovery_state_is_released() {
    for prefix in ["/ascii", "/café"] {
        let (index, nodes) = discover(prefix);
        let mut progress = Vec::new();
        let lookup = index
            .node_index(&nodes, 256, &mut never, &mut |count| progress.push(count))
            .unwrap();
        assert_eq!(lookup.len(), nodes.len());
        for (offset, node) in nodes.iter().enumerate() {
            assert_eq!(
                lookup.find(&node.id, &nodes).unwrap().as_usize(),
                offset,
                "{prefix}"
            );
        }
        assert_eq!(progress, [256, 512, 768, 1_024, 1_025], "{prefix}");
    }
}

#[test]
fn cancellation_during_final_lookup() {
    for prefix in ["/ascii", "/café"] {
        let (index, nodes) = discover(prefix);
        let cancelled = std::cell::Cell::new(false);
        let mut progress = Vec::new();
        let mut check = || if cancelled.get() { Err(Cancelled) } else { Ok(()) };
        let result = index.node_index(&nodes, 256, &mut check, &mut |count| {
            progress.push(count);
            cancelled.set(true);
        });
        assert_eq!(result.unwrap_err(), Cancelled);
        assert_eq!(progress, [256], "{prefix}");
    }
}

/// Swift `Set<String>` semantics: canonically equivalent strings are equal.
#[derive(Default)]
struct SwiftStringSet(HashSet<String>);

impl SwiftStringSet {
    fn insert(&mut self, value: &str) -> bool {
        self.0.insert(value.nfc().collect())
    }
}

fn parent(key: i64) -> Option<usize> {
    usize::try_from(key).ok()
}

#[test]
fn parent_name_discovery_preserves_global_path_equality() {
    let mut index = ScanPathIndex::new();
    let mut reference = SwiftStringSet::default();
    // Parent indices are hints; paths from another parent must still dedupe.
    let entries: [(&str, i64, bool); 27] = [
        ("/", -1, true),
        ("/café", 0, true),
        ("/other", 0, true),
        ("/café/file", 1, false),
        ("/cafe\u{301}/file", 2, false),
        ("/café/file", 2, false),
        ("/other/file", 1, false),
        ("/other/file", 2, false),
        ("/café/文件😀", 1, false),
        ("/other/文件😀", 2, false),
        ("/café/100% #?.dat", 1, false),
        ("/café/a/b", 1, false),
        ("/café/a/b", 2, false),
        ("//file", 0, false),
        ("/file", 0, false),
        ("file", -1, false),
        ("", -1, false),
        ("/", 0, false),
        ("/other/", 2, true),
        ("/other/file", 18, false),
        // Canonical equivalence can cross the ASCII/Unicode routing boundary.
        ("/K", 0, true),
        ("/\u{212A}/file", 2, false),
        ("/K/file", 20, false),
        ("/\u{212A}", 0, true),
        ("/\u{212A}-first", 0, true),
        ("/\u{212A}-first/file", 24, false),
        ("/K-first/file", 2, false),
    ];
    for (ordinal, (path, parent_key, may_have_children)) in entries.iter().enumerate() {
        let inserted = index
            .insert(path, parent(*parent_key), ordinal, *may_have_children, &mut never)
            .unwrap();
        assert_eq!(inserted, reference.insert(path), "{path:?} at {ordinal}");
    }
    for ordinal in 0..2_000 {
        let path = format!("/café/entry-{}-é", ordinal % 137);
        let inserted = index
            .insert(
                &path,
                Some(ordinal % 3),
                ordinal + entries.len(),
                false,
                &mut never,
            )
            .unwrap();
        assert_eq!(inserted, reference.insert(&path), "{path}");
    }
}

#[test]
fn late_unicode_directory_migrates_earlier_unexpected_discoveries() {
    let mut index = ScanPathIndex::new();
    let entries: [(&str, i64, bool); 7] = [
        ("/", -1, true),
        ("/ascii", 0, true),
        ("/café/file", 1, false),
        ("/ascii/文件", 1, false),
        ("/K-first/file", 1, false),
        ("/café", 0, true),
        ("/\u{212A}-first", 0, true),
    ];
    for (key, (path, parent_key, may_have_children)) in entries.iter().enumerate() {
        assert!(
            index
                .insert(path, parent(*parent_key), key, *may_have_children, &mut never)
                .unwrap()
        );
    }
    assert!(
        !index
            .insert("/cafe\u{301}/file", Some(5), 7, false, &mut never)
            .unwrap()
    );
    assert!(
        !index
            .insert("/ascii/文件", Some(5), 7, false, &mut never)
            .unwrap()
    );
    assert!(
        !index
            .insert("/\u{212A}-first/file", Some(6), 7, false, &mut never)
            .unwrap()
    );
    index.release_discovery_state();
    let nodes: Vec<FileNodeRecord> = entries.iter().rev().map(|(path, _, _)| node(path)).collect();
    let lookup = index.node_index(&nodes, 512, &mut never, &mut |_| {}).unwrap();
    for (offset, node) in nodes.iter().enumerate() {
        assert_eq!(lookup.find(&node.id, &nodes).unwrap().as_usize(), offset);
    }
}
