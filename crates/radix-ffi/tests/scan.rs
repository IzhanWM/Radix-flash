//! Drives the C interface as the Swift app does.

use std::ffi::c_void;
use std::fs;
use std::path::PathBuf;

use radix_engine::archive::{radix_archive_export, radix_archive_import, radix_archive_preview};
use radix_engine::handle::{
    INFO_WORDS, NO_NODE, NODE_WORDS, Operation, Tree, radix_tree_call, radix_tree_children, radix_tree_find,
    radix_tree_free, radix_tree_info, radix_tree_new, radix_tree_node, radix_tree_parent,
};
use radix_engine::tree::{IS_ACCESSIBLE, IS_DIRECTORY, IS_SELF_ACCESSIBLE, MAGIC, WIDE_COLUMNS};
use radix_engine::{
    ABI_VERSION, EventKind, Status, radix_engine_abi_version, radix_engine_cancellation_cancel,
    radix_engine_cancellation_free, radix_engine_cancellation_new, radix_engine_rescan, radix_engine_scan,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "radix-ffi-{}-{}",
            std::process::id(),
            radix_core::snapshot::new_snapshot_id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(fs::canonicalize(&path).unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

type Events = Vec<(u32, Vec<u8>)>;

extern "C" fn collect(context: *mut c_void, kind: u32, bytes: *const u8, length: usize) {
    // SAFETY: `run` passes a live `Events` and the engine passes valid bytes.
    unsafe {
        let events = &mut *context.cast::<Events>();
        events.push((kind, std::slice::from_raw_parts(bytes, length).to_vec()));
    }
}

fn target(path: &str) -> serde_json::Value {
    serde_json::json!({ "id": path, "path": path, "displayName": "scan", "isVolume": false })
}

fn request(path: &str) -> String {
    let target = target(path);
    serde_json::json!({
        "target": target,
        "scanTarget": target,
        "options": {
            "includeHiddenFiles": true,
            "treatPackagesAsDirectories": false,
            "autoSummarizeDirectories": true,
            "exclusionPatterns": [],
        },
    })
    .to_string()
}

fn run(request: &str, cancel: bool) -> (i32, Events) {
    let mut events = Events::new();
    let flag = radix_engine_cancellation_new();
    // SAFETY: the flag, request and events are live for the calls, and the
    // flag is freed once.
    let status = unsafe {
        if cancel {
            radix_engine_cancellation_cancel(flag);
        }
        let status = radix_engine_scan(
            std::ptr::null(),
            request.as_ptr(),
            request.len(),
            flag,
            (&raw mut events).cast(),
            collect,
        );
        radix_engine_cancellation_free(flag);
        status
    };
    (status, events)
}

/// A tree from a scan or an operation, freed at the end.
struct Handle(*mut Tree);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the test owns the tree and frees it once.
        unsafe { radix_tree_free(self.0) };
    }
}

extern "C" fn never(_: *mut c_void) -> bool {
    false
}

extern "C" fn always(_: *mut c_void) -> bool {
    true
}

extern "C" fn keep(context: *mut c_void, is_failure: bool, bytes: *const u8, length: usize) {
    // SAFETY: `call` passes a live value and the engine passes valid bytes.
    unsafe {
        *context.cast::<Option<(bool, Vec<u8>)>>() =
            Some((is_failure, std::slice::from_raw_parts(bytes, length).to_vec()));
    }
}

impl Handle {
    fn new(address: &[u8]) -> Self {
        let address = usize::try_from(u64_at(address, 0)).unwrap();
        Self(std::ptr::with_exposed_provenance_mut(address))
    }

    fn call(&self, operation: Operation, request: &serde_json::Value) -> Option<Vec<u8>> {
        self.call_with(None, operation, request)
    }

    fn call_with(
        &self,
        other: Option<&Self>,
        operation: Operation,
        request: &serde_json::Value,
    ) -> Option<Vec<u8>> {
        let request = request.to_string();
        let mut output: Option<(bool, Vec<u8>)> = None;
        // SAFETY: everything passed is live for the call.
        let status = unsafe {
            radix_tree_call(
                self.0,
                other.map_or(std::ptr::null(), |other| other.0.cast_const()),
                operation as u32,
                request.as_ptr(),
                request.len(),
                (&raw mut output).cast(),
                never,
                keep,
            )
        };
        assert_eq!(status, Status::Finished as i32, "{output:?}");
        output.map(|(is_failure, bytes)| {
            assert!(!is_failure);
            bytes
        })
    }

    fn find(&self, id: &str) -> u32 {
        // SAFETY: everything passed is live for the call.
        unsafe { radix_tree_find(self.0, id.as_ptr(), id.len()) }
    }

    fn info(&self) -> [u64; INFO_WORDS] {
        let mut words = [0; INFO_WORDS];
        // SAFETY: there is room for the words.
        unsafe { radix_tree_info(self.0, words.as_mut_ptr()) };
        words
    }
}

/// The tree a finished scan of `root` hands over.
fn scanned(root: &TempDir) -> Handle {
    scanned_path(root.0.to_str().unwrap())
}

fn scanned_path(path: &str) -> Handle {
    let (status, events) = run(&request(path), false);
    assert_eq!(status, Status::Finished as i32);
    let (kind, address) = &events[events.len() - 2];
    assert_eq!(*kind, EventKind::Tree as u32);
    Handle::new(address)
}

fn u32_at(block: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(block[offset..offset + 4].try_into().unwrap())
}

fn u64_at(block: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(block[offset..offset + 8].try_into().unwrap())
}

#[test]
fn scan_sends_the_tree_and_then_the_summary() {
    let root = TempDir::new();
    fs::create_dir(root.0.join("folder")).unwrap();
    fs::write(root.0.join("folder/big.dat"), vec![1; 100_000]).unwrap();
    fs::write(root.0.join("small.txt"), b"hello").unwrap();
    assert_eq!(radix_engine_abi_version(), ABI_VERSION);

    let (status, events) = run(&request(root.0.to_str().unwrap()), false);
    assert_eq!(status, Status::Finished as i32);
    let kinds: Vec<u32> = events.iter().map(|(kind, _)| *kind).collect();
    assert!(kinds.contains(&(EventKind::Progress as u32)));
    assert_eq!(
        kinds[kinds.len() - 2..],
        [EventKind::Tree as u32, EventKind::Finished as u32]
    );

    let tree = Handle::new(&events[events.len() - 2].1);
    assert_eq!(tree.info()[0], 4, "nodes");
    assert_eq!(tree.info()[5], 2, "files");

    let finished: serde_json::Value = serde_json::from_slice(&events.last().unwrap().1).unwrap();
    assert_eq!(finished["isComplete"], true);
    assert_eq!(finished["warnings"], serde_json::json!([]));
}

#[test]
fn failures_say_why() {
    let root = TempDir::new();
    let missing = root.0.join("missing");
    let (status, events) = run(&request(missing.to_str().unwrap()), false);
    assert_eq!(status, Status::Failed as i32);
    let (kind, message) = events.last().unwrap();
    assert_eq!(*kind, EventKind::Failure as u32);
    let failure: serde_json::Value = serde_json::from_slice(message).unwrap();
    assert_eq!(failure, serde_json::json!({ "kind": "posix", "code": 2 }));

    let (status, events) = run("{}", false);
    assert_eq!(status, Status::Failed as i32);
    let failure: serde_json::Value = serde_json::from_slice(&events.last().unwrap().1).unwrap();
    assert_eq!(failure["kind"], "internal");
}

#[test]
fn a_cancelled_scan_sends_no_tree() {
    let root = TempDir::new();
    let (status, events) = run(&request(root.0.to_str().unwrap()), true);
    assert_eq!(status, Status::Cancelled as i32);
    assert!(events.iter().all(|(kind, _)| *kind != EventKind::Tree as u32));
}

#[test]
fn a_tree_is_read_through_its_handle() {
    let root = TempDir::new();
    fs::create_dir(root.0.join("folder")).unwrap();
    fs::write(root.0.join("folder/big.dat"), vec![1; 100_000]).unwrap();
    let tree = scanned(&root);
    let id = |name: &str| format!("{}{name}", root.0.to_str().unwrap());
    let [root_index, folder, file] = ["", "/folder", "/folder/big.dat"].map(|name| tree.find(&id(name)));
    assert_eq!(tree.info()[0], 3);
    assert_eq!(tree.info()[2], u64::from(root_index));
    assert_eq!(tree.find("missing"), NO_NODE);

    // SAFETY: the tree is live and there is room for every result.
    unsafe {
        assert_eq!(radix_tree_parent(tree.0, file), folder);
        assert_eq!(radix_tree_parent(tree.0, root_index), NO_NODE);
        let mut children = std::ptr::null();
        assert_eq!(radix_tree_children(tree.0, folder, &raw mut children), 1);
        assert_eq!((*children).raw(), file);
        let mut words = [0; NODE_WORDS];
        assert!(radix_tree_node(tree.0, file, words.as_mut_ptr()));
        assert_eq!(words[4], 100_000);
        assert!(!radix_tree_node(tree.0, NO_NODE, words.as_mut_ptr()));
    }
}

#[test]
fn operations_make_new_trees() {
    let root = TempDir::new();
    fs::create_dir(root.0.join("folder")).unwrap();
    fs::write(root.0.join("folder/big.dat"), vec![1; 100_000]).unwrap();
    fs::write(root.0.join("small.txt"), b"hello").unwrap();
    let tree = scanned(&root);
    let id = |name: &str| format!("{}{name}", root.0.to_str().unwrap());

    let request = serde_json::json!({ "nodeIds": [id("/folder")] });
    let smaller = Handle::new(&tree.call(Operation::Remove, &request).unwrap());
    assert_eq!((tree.info()[0], smaller.info()[0]), (4, 2));
    assert_eq!(smaller.find(&id("/folder/big.dat")), NO_NODE);

    let request = serde_json::json!({ "nodeId": id("/folder") });
    let scope = Handle::new(&tree.call(Operation::Scope, &request).unwrap());
    assert_eq!(scope.info()[0], 2);
    assert_eq!(scope.find(&id("/small.txt")), NO_NODE);
    let request = serde_json::json!({ "nodeId": "missing" });
    assert!(tree.call(Operation::Scope, &request).is_none());

    let request = serde_json::json!({
        "text": "BIG", "itemKind": "file", "sizeRelation": "atLeast", "sizeBytes": 1,
        "sort": [{ "field": "name", "isReversed": true }], "hiddenNodeIds": [],
        "kindTitles": ["System Data", "Summarized", "Alias", "Package", "Folder", "File"],
    });
    let found = tree.call(Operation::Search, &request).unwrap();
    assert_eq!(found, tree.find(&id("/folder/big.dat")).to_le_bytes());

    let [folder, small] = ["/folder", "/small.txt"].map(|name| tree.find(&id(name)));
    let mut table = request.clone();
    (table["text"], table["itemKind"], table["sizeRelation"]) = ("".into(), ().into(), ().into());
    let request = serde_json::json!({ "folder": tree.find(&id("")), "search": table });
    let rows = tree.call(Operation::FolderContents, &request).unwrap();
    assert_eq!(rows, [small, folder].map(u32::to_le_bytes).concat());
    let request = serde_json::json!({ "nodes": [folder], "search": table });
    let rows = tree.call(Operation::FolderContents, &request).unwrap();
    assert_eq!(rows, folder.to_le_bytes());
    assert!(
        tree.call(Operation::DropSearchIndex, &serde_json::Value::Null)
            .is_none()
    );

    let request = serde_json::json!({ "rootId": id(""), "depthLimit": 3, "width": 800.0, "height": 600.0 });
    for operation in [Operation::Treemap, Operation::Sunburst] {
        assert!(u64_at(&tree.call(operation, &request).unwrap(), 0) > 0);
    }
}

#[test]
fn a_failed_or_cancelled_operation_says_so() {
    let root = TempDir::new();
    let tree = scanned(&root);
    let mut output: Option<(bool, Vec<u8>)> = None;
    let mut call = |cancelled: extern "C" fn(*mut c_void) -> bool| {
        // SAFETY: everything passed is live for the call.
        unsafe {
            radix_tree_call(
                tree.0,
                std::ptr::null(),
                Operation::Remove as u32,
                b"{}".as_ptr(),
                2,
                (&raw mut output).cast(),
                cancelled,
                keep,
            )
        }
    };
    assert_eq!(call(always), Status::Cancelled as i32);
    assert_eq!(call(never), Status::Failed as i32);
    assert!(output.is_some_and(|(is_failure, _)| is_failure));
}

#[test]
fn a_folder_read_again_is_only_unchanged_if_nothing_in_it_changed() {
    let root = TempDir::new();
    fs::create_dir(root.0.join("folder")).unwrap();
    fs::write(root.0.join("folder/a.dat"), vec![1; 100]).unwrap();
    fs::write(root.0.join("b.dat"), vec![1; 100]).unwrap();
    let tree = scanned(&root);
    let is_unchanged = || {
        let contents = scanned_path(root.0.join("folder").to_str().unwrap());
        tree.call_with(
            Some(&contents),
            Operation::HasUnchangedFolder,
            &serde_json::Value::Null,
        )
        .is_some()
    };
    assert!(is_unchanged());
    fs::write(root.0.join("b.dat"), vec![1; 9_000]).unwrap();
    assert!(is_unchanged(), "the change is elsewhere");
    fs::write(root.0.join("folder/a.dat"), vec![1; 101]).unwrap();
    assert!(!is_unchanged());
}

/// Writes a node as the app does.
fn write_node(block: &mut Vec<u8>, flags: u32, size: i64, id: &str, name: &str) {
    block.extend((flags | IS_ACCESSIBLE | IS_SELF_ACCESSIBLE).to_le_bytes());
    let mut wide = [0_i64; WIDE_COLUMNS.len()];
    (wide[0], wide[1], wide[2], wide[3], wide[6]) = (size, size, size, size, 1);
    for value in wide {
        block.extend(value.to_le_bytes());
    }
    for text in [id, name, "", ""] {
        block.extend((text.len() as u64).to_le_bytes());
        block.extend(text.as_bytes());
    }
}

/// Makes a tree from a block, or returns `None` if the engine refuses it.
fn made(block: &[u8]) -> Option<Handle> {
    let mut output: Option<(bool, Vec<u8>)> = None;
    // SAFETY: everything passed is live for the call.
    let status = unsafe { radix_tree_new(block.as_ptr(), block.len(), (&raw mut output).cast(), keep) };
    let (is_failure, bytes) = output.unwrap();
    assert_eq!(is_failure, status != Status::Finished as i32);
    (!is_failure).then(|| Handle::new(&bytes))
}

#[test]
fn the_app_can_make_a_tree() {
    let mut block = MAGIC.to_le_bytes().to_vec();
    write_node(&mut block, IS_DIRECTORY, 0, "/root", "root");
    block.extend(1_u64.to_le_bytes());
    block.extend(5_u64.to_le_bytes());
    block.extend(b"/root");
    block.extend(2_u64.to_le_bytes());
    write_node(&mut block, 0, 3, "/root/small", "small");
    write_node(&mut block, 0, 7, "/root/large", "large");

    let tree = made(&block).unwrap();
    assert_eq!(tree.info()[0], 3);
    assert_eq!(tree.info()[3], 10, "the root has the total of its children");
    let mut children = std::ptr::null();
    // SAFETY: the tree is live and has two children.
    unsafe {
        assert_eq!(
            radix_tree_children(tree.0, tree.find("/root"), &raw mut children),
            2
        );
        assert_eq!((*children).raw(), tree.find("/root/large"));
    }

    for length in 0..block.len() {
        assert!(made(&block[..length]).is_none(), "cut off after {length} bytes");
    }
    block.push(0);
    assert!(made(&block).is_none());
}

/// Updates `baseline` and returns what came of it, and the new tree.
fn rescanned(
    baseline: &Handle,
    contents: Option<&Handle>,
    root: &TempDir,
    update: &serde_json::Value,
) -> (serde_json::Value, Option<Handle>) {
    let mut request: serde_json::Value = serde_json::from_str(&request(root.0.to_str().unwrap())).unwrap();
    request["warnings"] = serde_json::json!([]);
    request["expandedDirectories"] = serde_json::json!({});
    request["update"] = update.clone();
    let request = request.to_string();
    let mut events = Events::new();
    // SAFETY: everything passed is live for the call.
    let status = unsafe {
        radix_engine_rescan(
            baseline.0,
            contents.map_or(std::ptr::null(), |contents| contents.0.cast_const()),
            request.as_ptr(),
            request.len(),
            std::ptr::null(),
            (&raw mut events).cast(),
            collect,
        )
    };
    assert_eq!(status, Status::Finished as i32, "{events:?}");
    let tree = events
        .iter()
        .find(|(kind, _)| *kind == EventKind::Tree as u32)
        .map(|(_, address)| Handle::new(address));
    let (kind, outcome) = events.last().unwrap();
    assert_eq!(*kind, EventKind::RescanOutcome as u32);
    (serde_json::from_slice(outcome).unwrap(), tree)
}

#[test]
fn a_rescan_reads_changed_folders_and_reports_differences() {
    let root = TempDir::new();
    let id = |path: &str| format!("{}{path}", root.0.display());
    for folder in ["kept", "changed"] {
        fs::create_dir(root.0.join(folder)).unwrap();
        fs::write(root.0.join(folder).join("file.dat"), vec![1; 50_000]).unwrap();
    }
    let before = scanned(&root);
    // In this order, no file system can reuse the inode, which would be a move.
    fs::write(root.0.join("changed/new.dat"), vec![1; 90_000]).unwrap();
    fs::remove_file(root.0.join("changed/file.dat")).unwrap();

    let far_future = 1e10;
    let changes = |events: serde_json::Value| {
        serde_json::json!({ "changes": {
            "since": far_future, "events": events, "relistedFolders": [], "filesOpenForWriting": [],
        }})
    };
    let created = 1 << 7;
    let event = serde_json::json!([{ "path": id("/changed/new.dat"), "flags": created, "fileId": null }]);
    let (outcome, after) = rescanned(&before, None, &root, &changes(event));
    assert_eq!(outcome["kind"], "updated");
    let after = after.unwrap();
    assert_eq!(after.find(&id("/changed/file.dat")), NO_NODE);
    assert_ne!(after.find(&id("/changed/new.dat")), NO_NODE);
    // The same totals as those of a new scan.
    assert_eq!(after.info()[3..9], scanned(&root).info()[3..9]);

    let side = serde_json::json!({ "target": target(root.0.to_str().unwrap()), "warnings": [] });
    let comparison = before
        .call_with(
            Some(&after),
            Operation::Compare,
            &serde_json::json!({ "before": side, "after": side }),
        )
        .unwrap();
    // Growth, shrinkage and the number of rows.
    assert!(u64_at(&comparison, 0) >= 90_000 && u64_at(&comparison, 8) >= 50_000);
    assert_eq!(u64_at(&comparison, 16), 2);
    // The largest change comes first: an added file, only in the later tree.
    assert_eq!(u32_at(&comparison, 24), 0);
    assert_eq!(u32_at(&comparison, 28), NO_NODE);
    assert_eq!(u32_at(&comparison, 32), after.find(&id("/changed/new.dat")));

    let (outcome, tree) = rescanned(&after, None, &root, &changes(serde_json::json!([])));
    assert_eq!(outcome["kind"], "unchanged");
    assert!(tree.is_none());

    let dropped = serde_json::json!([{ "path": id(""), "flags": 1 << 2, "fileId": null }]);
    let (outcome, _) = rescanned(&after, None, &root, &changes(dropped));
    assert_eq!(outcome["reason"], "kernelDroppedEvents");
}

#[test]
fn a_new_scan_of_a_folder_takes_its_place() {
    let root = TempDir::new();
    let id = |path: &str| format!("{}{path}", root.0.display());
    fs::create_dir(root.0.join("folder")).unwrap();
    fs::write(root.0.join("folder/old.dat"), vec![1; 50_000]).unwrap();
    let tree = scanned(&root);
    fs::rename(root.0.join("folder/old.dat"), root.0.join("folder/new.dat")).unwrap();
    let folder = scanned(&root)
        .call(Operation::Scope, &serde_json::json!({ "nodeId": id("/folder") }))
        .map(|address| Handle::new(&address))
        .unwrap();

    let update = serde_json::json!({ "folder": { "path": id("/folder"), "warnings": [] } });
    let (outcome, updated) = rescanned(&tree, Some(&folder), &root, &update);
    assert_eq!(outcome["kind"], "updated");
    let replaced = tree
        .call_with(
            Some(&folder),
            Operation::Replace,
            &serde_json::json!({ "nodeId": id("/folder") }),
        )
        .map(|address| Handle::new(&address));
    for tree in [updated.unwrap(), replaced.unwrap()] {
        assert_eq!(tree.find(&id("/folder/old.dat")), NO_NODE);
        assert_ne!(tree.find(&id("/folder/new.dat")), NO_NODE);
    }
    let missing = serde_json::json!({ "folder": { "path": id("/missing"), "warnings": [] } });
    assert_eq!(
        rescanned(&tree, Some(&folder), &root, &missing).0["kind"],
        "missingFolder"
    );
    assert!(
        tree.call_with(
            Some(&folder),
            Operation::Replace,
            &serde_json::json!({ "nodeId": id("/missing") })
        )
        .is_none()
    );
}

#[test]
fn an_expanded_scan_names_the_folders_it_opened() {
    let root = TempDir::new();
    fs::create_dir(root.0.join("folder")).unwrap();
    let path = root.0.to_str().unwrap();
    let mut request: serde_json::Value = serde_json::from_str(&request(path)).unwrap();
    request["expandsFully"] = true.into();
    let (status, events) = run(&request.to_string(), false);
    assert_eq!(status, Status::Finished as i32);
    drop(Handle::new(&events[events.len() - 2].1));
    let finished: serde_json::Value = serde_json::from_slice(&events.last().unwrap().1).unwrap();
    assert!(
        !finished["expandedDirectories"][path]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

/// The events of a call that must succeed.
fn events(call: impl FnOnce(*mut c_void) -> i32) -> Events {
    let mut events = Events::new();
    let status = call((&raw mut events).cast());
    assert_eq!(status, Status::Finished as i32, "{events:?}");
    events
}

fn message(events: &Events, kind: EventKind) -> serde_json::Value {
    let (_, bytes) = events.iter().find(|(found, _)| *found == kind as u32).unwrap();
    serde_json::from_slice(bytes).unwrap()
}

#[test]
fn a_saved_scan_opens_again() {
    let root = TempDir::new();
    fs::create_dir(root.0.join("folder")).unwrap();
    fs::write(root.0.join("folder/file.dat"), vec![1; 50_000]).unwrap();
    let tree = scanned(&root);
    let saved = TempDir::new();
    let path = saved.0.join("Scan.radixscan");
    let warning = serde_json::json!({
        "path": "/x", "message": "m", "category": "permissionDenied", "affectsCoverage": true,
    });
    let request = serde_json::json!({
        "path": path, "appVersion": "1.0", "keepBoth": false,
        "id": "11111111-2222-3333-4444-555555555555", "target": target(root.0.to_str().unwrap()),
        "startedAt": 10.0, "finishedAt": 20.0, "isComplete": true, "warnings": [warning],
    })
    .to_string();
    // SAFETY: everything passed is live for the call.
    let exported = events(|context| unsafe {
        radix_archive_export(
            tree.0,
            request.as_ptr(),
            request.len(),
            std::ptr::null(),
            context,
            collect,
        )
    });
    assert_eq!(
        message(&exported, EventKind::ArchivePath)["path"],
        path.to_str().unwrap()
    );

    let request = serde_json::json!({ "path": path }).to_string();
    // SAFETY: as above.
    let preview = events(|context| unsafe {
        radix_archive_preview(
            request.as_ptr(),
            request.len(),
            std::ptr::null(),
            context,
            collect,
        )
    });
    assert_eq!(message(&preview, EventKind::ArchivePreview)["fileCount"], 1);
    // SAFETY: as above.
    let imported = events(|context| unsafe {
        radix_archive_import(
            request.as_ptr(),
            request.len(),
            std::ptr::null(),
            context,
            collect,
        )
    });
    let manifest = message(&imported, EventKind::ArchiveManifest);
    assert_eq!(manifest["snapshot"]["id"], "11111111-2222-3333-4444-555555555555");
    assert_eq!(
        message(&imported, EventKind::ArchiveContents)["warnings"],
        serde_json::json!([warning])
    );
    let (_, address) = imported
        .iter()
        .find(|(kind, _)| *kind == EventKind::Tree as u32)
        .unwrap();
    assert_eq!(Handle::new(address).info()[3..9], tree.info()[3..9]);
}

#[test]
fn marks_and_capacity_come_from_the_tree() {
    let root = TempDir::new();
    let id = |path: &str| format!("{}{path}", root.0.display());
    fs::create_dir(root.0.join("folder")).unwrap();
    fs::write(root.0.join("folder/file.dat"), vec![1; 50_000]).unwrap();
    let tree = scanned(&root);
    let request = serde_json::json!({
        "renderedNodeIds": [id("/folder"), id("/folder/file.dat")], "aggregateContainerNodeIds": [],
        "queuedRootNodeIds": [id("/folder")], "movingRootNodeIds": [],
    });
    let marks: serde_json::Value =
        serde_json::from_slice(&tree.call(Operation::MarkNodes, &request).unwrap()).unwrap();
    assert_eq!(marks["queued"].as_array().unwrap().len(), 2);
    assert_eq!(marks["queuedRoots"], serde_json::json!([id("/folder")]));

    let mut volume = target(root.0.to_str().unwrap());
    volume["isVolume"] = true.into();
    let used: u64 = 1 << 30;
    let request = serde_json::json!({
        "target": volume, "hasActiveExclusions": false,
        "capacity": { "totalCapacity": used, "availableCapacity": 0 },
    });
    let address = tree.call(Operation::ReconcileCapacity, &request).unwrap();
    let reconciled = Handle::new(&address);
    assert_eq!(reconciled.info()[0], tree.info()[0] + 1);
    assert_eq!(reconciled.info()[3], used);
}
