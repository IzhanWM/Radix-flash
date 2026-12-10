//! Port of `ScanPathResolverTests` (in `GoToPathTests.swift`). The
//! `GoToPathTests` app-model cases wait for the app shell (M6).

mod common;

use std::collections::HashMap;

use common::never;
use radix_core::Cancelled;
use radix_core::record::{FileNodeRecord, RecordSpec};
use radix_core::store::FileTreeStore;
use radix_scan::path_resolver::ScanPathResolver;

fn record(id: &str, path: &str, directory: bool, synthetic: bool) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        path: path.to_owned(),
        name: radix_scan::last_path_component(path).to_owned(),
        is_directory: directory,
        allocated_size: 1,
        logical_size: 1,
        descendant_file_count: i64::from(!directory),
        is_synthetic: synthetic,
        ..RecordSpec::default()
    })
}

fn file(id: &str, path: &str) -> FileNodeRecord {
    record(id, path, false, false)
}

fn dir(id: &str, path: &str) -> FileNodeRecord {
    record(id, path, true, false)
}

struct PathFixture {
    root: FileNodeRecord,
    folder: FileNodeRecord,
    empty: FileNodeRecord,
    file: FileNodeRecord,
    store: FileTreeStore,
}

impl PathFixture {
    fn new() -> Self {
        let root = dir("root", "/scan");
        let folder = dir("reports", "/scan/Reports");
        let empty = dir("empty", "/scan/Reports/Empty");
        let notes = file("file", "/scan/Reports/notes.txt");
        let store = store(
            &root,
            &[
                (
                    &root,
                    vec![folder.clone(), record("synthetic", "/scan/System", false, true)],
                ),
                (
                    &folder,
                    vec![
                        empty.clone(),
                        notes.clone(),
                        file("spaces", "/scan/Reports/space name.txt"),
                        file("unicode", "/scan/Reports/末尾 "),
                    ],
                ),
            ],
        );
        Self {
            root,
            folder,
            empty,
            file: notes,
            store,
        }
    }
}

fn store(root: &FileNodeRecord, children: &[(&FileNodeRecord, Vec<FileNodeRecord>)]) -> FileTreeStore {
    let children_by_id: HashMap<String, Vec<FileNodeRecord>> = children
        .iter()
        .map(|(parent, children)| (parent.id.clone(), children.clone()))
        .collect();
    FileTreeStore::from_children(root.clone(), &children_by_id)
}

fn resolver<'a>(store: &'a FileTreeStore, base: Option<&str>) -> ScanPathResolver<'a> {
    ScanPathResolver::new(store, Vec::<String>::new(), base).with_home_directory("/Users/tester")
}

fn ids(nodes: &[&FileNodeRecord]) -> Vec<String> {
    nodes.iter().map(|node| node.id.clone()).collect()
}

fn resolve(resolver: &ScanPathResolver<'_>, input: &str) -> Option<String> {
    resolver
        .resolve(input, &mut never)
        .unwrap()
        .map(|node| node.id.clone())
}

fn completions(resolver: &ScanPathResolver<'_>, input: &str) -> Vec<String> {
    ids(&resolver.completions(input, 8, &mut never).unwrap())
}

#[test]
fn resolves_scanned_paths_with_independent_record_ids() {
    let fixture = PathFixture::new();
    let resolver = resolver(&fixture.store, Some(&fixture.folder.id));
    for (input, expected) in [
        ("/scan", "root"),
        ("/scan/Reports/Empty/", "empty"),
        ("./notes.txt", "file"),
        ("../Reports/./notes.txt", "file"),
        ("/scan/Reports/space name.txt", "spaces"),
        ("/scan/Reports/末尾 ", "unicode"),
        ("/scan//Reports/Empty/../notes.txt", "file"),
        ("/SCAN/reports/EMPTY/", "empty"),
        ("/ScAn/REPORTS/NOTES.TXT", "file"),
        ("/scan/reports", "reports"),
    ] {
        assert_eq!(resolve(&resolver, input).as_deref(), Some(expected), "{input}");
    }
}

#[test]
fn unavailable_paths_do_not_resolve() {
    let fixture = PathFixture::new();
    let resolver = resolver(&fixture.store, None);
    for input in [
        "",
        "/scan-other/Reports",
        "/SCAN-other/Reports",
        "/scan/Reports/missing",
        "/scan/Reports/notes.txt/",
        "~someone/Reports",
    ] {
        assert_eq!(resolve(&resolver, input), None, "{input}");
    }
}

#[test]
fn completions_stay_inside_the_scan_and_exclude_hidden_and_synthetic_nodes() {
    let fixture = PathFixture::new();
    let hidden = ScanPathResolver::new(&fixture.store, [fixture.folder.id.as_str()], None);
    assert_eq!(resolve(&hidden, "/scan/Reports/notes.txt"), None);
    assert_eq!(resolve(&hidden, "/SCAN/reports/NOTES.TXT"), None);
    assert_eq!(resolve(&hidden, "/scan/System"), None);
    assert_eq!(resolve(&hidden, "/SCAN/system"), None);
    assert_eq!(completions(&hidden, "/scan/"), [fixture.root.id.as_str()]);
    assert_eq!(completions(&hidden, "/SCAN/"), [fixture.root.id.as_str()]);
    assert_eq!(completions(&hidden, "/sc"), [fixture.root.id.as_str()]);
    let visible = resolver(&fixture.store, None);
    assert_eq!(completions(&visible, "/scan/rep"), [fixture.folder.id.as_str()]);
    assert_eq!(
        completions(&visible, "/scan/Reports/Empty/"),
        [fixture.empty.id.as_str()]
    );
}

#[test]
fn exact_scan_root_completes_without_a_trailing_slash() {
    let fixture = PathFixture::new();
    assert_eq!(
        completions(&resolver(&fixture.store, None), "/scan"),
        [fixture.root.id.as_str()]
    );
}

#[test]
fn ancestors_of_scan_root_complete_to_the_root() {
    let root = dir("root", "/scan/nested");
    let store = FileTreeStore::with_root(root.clone());
    for input in ["/", "/scan/"] {
        assert_eq!(
            completions(&resolver(&store, None), input),
            [root.id.as_str()],
            "{input}"
        );
    }
}

#[test]
fn completion_match_identifies_only_the_current_component() {
    let fixture = PathFixture::new();
    let resolver = resolver(&fixture.store, Some(&fixture.folder.id));
    for (input, candidate_id, component_index, character_count) in [
        ("/scan/rep", "reports", 1, 3),
        ("/SCAN/REP", "reports", 1, 3),
        ("no", "file", 2, 2),
        ("./no", "file", 2, 2),
        ("../Reports/no", "file", 2, 2),
        ("/scan//Reports/Empty/../no", "file", 2, 2),
    ] {
        let found = resolver.completions(input, 8, &mut never).unwrap();
        let candidate = found.iter().find(|node| node.id == candidate_id).unwrap();
        let matched = resolver.completion_match(input, candidate).unwrap();
        assert_eq!(matched.component_index, component_index, "{input}");
        assert_eq!(matched.matched_character_count, character_count, "{input}");
    }
}

#[test]
fn child_listings_and_invalid_inputs_have_no_completion_match() {
    let fixture = PathFixture::new();
    let resolver = resolver(&fixture.store, Some(&fixture.folder.id));
    for input in [
        "",
        "/",
        "/scan/Reports/",
        "~",
        "~/",
        ".",
        "..",
        "/scan/Reports/.",
        "/scan/Reports/..",
        "~someone",
        "/scan/\0",
    ] {
        assert!(
            resolver.completion_match(input, &fixture.folder).is_none(),
            "{input:?}"
        );
    }
}

#[test]
fn completion_match_counts_candidate_graphemes() {
    for (name, input, character_count) in [
        ("ßeta.txt", "SS", 1),
        ("Straße.txt", "STRASS", 5),
        ("e\u{301}clair.txt", "\u{e9}", 1),
    ] {
        let root = dir("root", "/scan");
        let child = file("file", &format!("/scan/{name}"));
        let store = store(&root, &[(&root, vec![child])]);
        let resolver = resolver(&store, None);
        let typed = format!("/scan/{input}");
        let found = resolver.completions(&typed, 8, &mut never).unwrap();
        let candidate = found
            .first()
            .unwrap_or_else(|| panic!("no completion for {typed}"));
        let matched = resolver.completion_match(&typed, candidate).unwrap();
        assert_eq!(matched.component_index, 1, "{name}");
        assert_eq!(matched.matched_character_count, character_count, "{name}");
    }
}

#[test]
fn completion_match_can_identify_an_ancestor_of_the_scan_root() {
    let root = dir("root", "/scan/nested");
    let store = FileTreeStore::with_root(root.clone());
    let resolver = resolver(&store, None);
    for (input, component_index, character_count) in [("/sc", 0, 2), ("/scan/ne", 1, 2)] {
        let matched = resolver.completion_match(input, &root).unwrap();
        assert_eq!(matched.component_index, component_index, "{input}");
        assert_eq!(matched.matched_character_count, character_count, "{input}");
    }
}

#[test]
fn completion_is_bounded_naturally_ordered_and_cancellable() {
    let root = dir("root", "/scan");
    let children: Vec<FileNodeRecord> = (1..=20)
        .rev()
        .map(|n| file(&format!("id-{n}"), &format!("/scan/item{n}")))
        .collect();
    let store = store(&root, &[(&root, children)]);
    let resolver = resolver(&store, None);
    let expected: Vec<String> = (1..=8).map(|n| format!("id-{n}")).collect();
    assert_eq!(completions(&resolver, "/scan/item"), expected);
    let mut listing = vec![root.id.clone()];
    listing.extend((1..=7).map(|n| format!("id-{n}")));
    assert_eq!(completions(&resolver, "/scan/"), listing);
    assert_eq!(
        ids(&resolver.completions("/scan/", 1, &mut never).unwrap()),
        [root.id.as_str()]
    );
    assert!(resolver.completions("/scan/", 0, &mut never).unwrap().is_empty());
    let mut checks = 0;
    let mut probe = || {
        checks += 1;
        if checks >= 5 { Err(Cancelled) } else { Ok(()) }
    };
    assert_eq!(
        resolver.completions("/scan/", 8, &mut probe).unwrap_err(),
        Cancelled
    );
}

#[test]
fn exact_completion_precedes_case_variants_before_applying_the_limit() {
    let names = [
        "README", "Readme", "readme", "rEADME", "ReADME", "REaDME", "REAdME", "READmE", "READMe", "rEadme",
        "reAdme", "reaDme", "readMe", "readmE", "ReAdMe", "rEaDmE",
    ];
    let root = dir("root", "/scan");
    let children: Vec<FileNodeRecord> = names
        .iter()
        .enumerate()
        .map(|(index, name)| file(&format!("variant-{index}"), &format!("/scan/{name}")))
        .collect();
    let store = store(&root, &[(&root, children)]);
    let resolver = resolver(&store, None);
    for (index, name) in names.iter().enumerate() {
        let expected = format!("variant-{index}");
        assert_eq!(
            completions(&resolver, &format!("/scan/{name}")).first(),
            Some(&expected)
        );
        assert_eq!(resolve(&resolver, &format!("/scan/{name}")), Some(expected));
    }
    assert_eq!(resolve(&resolver, "/scan/ReAdmE"), None);
}

#[test]
fn case_insensitive_completions_traverse_directories_and_list_the_root() {
    let fixture = PathFixture::new();
    let resolver = resolver(&fixture.store, None);
    assert_eq!(
        completions(&resolver, "/SCAN/"),
        [fixture.root.id.clone(), fixture.folder.id.clone()]
    );
    assert_eq!(
        completions(&resolver, "/SCAN/reports/no"),
        [fixture.file.id.as_str()]
    );
    assert_eq!(
        completions(&resolver, "/SCAN/reports/empty/"),
        [fixture.empty.id.as_str()]
    );
}

#[test]
fn exact_directory_spelling_disambiguates_case_variants() {
    let root = dir("root", "/Scan");
    let upper = dir("upper", "/Scan/Reports");
    let lower = dir("lower", "/Scan/reports");
    let upper_file = file("upper-file", "/Scan/Reports/notes.txt");
    let lower_file = file("lower-file", "/Scan/reports/notes.txt");
    let store = store(
        &root,
        &[
            (&root, vec![lower.clone(), upper.clone()]),
            (&upper, vec![upper_file]),
            (&lower, vec![lower_file]),
        ],
    );
    let resolver = resolver(&store, None);
    for (spelling, expected) in [
        ("Reports", Some("upper-file")),
        ("reports", Some("lower-file")),
        ("REPORTS", None),
    ] {
        assert_eq!(
            resolve(&resolver, &format!("/SCAN/{spelling}/NOTES.TXT")).as_deref(),
            expected,
            "{spelling}"
        );
        let expected_ids: Vec<String> = expected.into_iter().map(str::to_owned).collect();
        assert_eq!(
            completions(&resolver, &format!("/SCAN/{spelling}/no")),
            expected_ids,
            "{spelling}"
        );
    }
}

#[test]
fn tilde_uses_the_home_directory() {
    let home = "/Users/tester";
    let root = dir("home", home);
    let child = file("file", &format!("{home}/scanned-only.txt"));
    let store = store(&root, &[(&root, vec![child.clone()])]);
    let resolver = ScanPathResolver::new(&store, Vec::<String>::new(), None).with_home_directory(home);
    assert_eq!(resolve(&resolver, "~/scanned-only.txt").as_deref(), Some("file"));
    let matched = resolver.completion_match("~/sca", &child).unwrap();
    assert_eq!(matched.component_index, 2);
    assert_eq!(matched.matched_character_count, 3);
}

#[test]
fn private_path_components_and_filename_whitespace_are_preserved() {
    let root = dir("root", "/private/tmp/scan");
    let child = file("file", "/private/tmp/scan/ padded ");
    let store = store(&root, &[(&root, vec![child])]);
    let resolver = resolver(&store, None);
    assert_eq!(
        resolve(&resolver, "/private/tmp/scan/ padded ").as_deref(),
        Some("file")
    );
    assert_eq!(
        resolve(&resolver, "/PRIVATE/TMP/SCAN/ padded ").as_deref(),
        Some("file")
    );
    assert_eq!(resolve(&resolver, "/tmp/scan/ padded "), None);
}

#[test]
fn initial_and_completion_paths_end_directories_with_a_slash() {
    let fixture = PathFixture::new();
    assert_eq!(resolver(&fixture.store, None).initial_path(), "/scan/");
    assert_eq!(
        resolver(&fixture.store, Some(&fixture.folder.id)).initial_path(),
        "/scan/Reports/"
    );
    assert_eq!(
        ScanPathResolver::completion_path(&fixture.folder),
        "/scan/Reports/"
    );
    assert_eq!(
        ScanPathResolver::completion_path(&fixture.file),
        "/scan/Reports/notes.txt"
    );
}
