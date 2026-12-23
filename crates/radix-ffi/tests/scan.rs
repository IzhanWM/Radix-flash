//! Drives the C interface as the Swift app does.

use std::ffi::c_void;
use std::fs;
use std::path::PathBuf;

use radix_engine::handle::{
    INFO_WORDS, NO_NODE, NODE_WORDS, Operation, Tree, radix_tree_call, radix_tree_children, radix_tree_find,
    radix_tree_free, radix_tree_info, radix_tree_node, radix_tree_parent,
};
use radix_engine::tree::{HAS_PATH, IS_DIRECTORY, MAGIC, WIDE_COLUMNS};
use radix_engine::{
    ABI_VERSION, EventKind, Status, radix_engine_abi_version, radix_engine_cancellation_cancel,
    radix_engine_cancellation_free, radix_engine_cancellation_new, radix_engine_scan,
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

fn request(path: &str) -> String {
    let target = serde_json::json!({
        "id": path, "path": path, "displayName": "scan", "isVolume": false,
    });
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
        let request = request.to_string();
        let mut output: Option<(bool, Vec<u8>)> = None;
        // SAFETY: everything passed is live for the call.
        let status = unsafe {
            radix_tree_call(
                self.0,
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
    let (status, events) = run(&request(root.0.to_str().unwrap()), false);
    assert_eq!(status, Status::Finished as i32);
    let (kind, address) = &events[events.len() - 2];
    assert_eq!(*kind, EventKind::Tree as u32);
    Handle::new(address)
}

fn u64_at(block: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(block[offset..offset + 8].try_into().unwrap())
}

fn u32_at(block: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(block[offset..offset + 4].try_into().unwrap())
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
    let block = &tree.call(Operation::Copy, &serde_json::Value::Null).unwrap();
    let count = 4;
    assert_eq!(u64_at(block, 0), MAGIC);
    assert_eq!(u64_at(block, 8), count as u64);
    assert_eq!(u64_at(block, 4 * 8), 2, "files");
    let flags = 8 * 8 + WIDE_COLUMNS.len() * count * 8;
    let parents = flags + count * 4;
    let starts = parents + count * 4;
    let child_counts = starts + count * 4;
    let children = child_counts + count * 4;
    // Preorder: root, folder (larger), big.dat, small.txt.
    let column = |start: usize, length: usize| -> Vec<u32> {
        (0..length).map(|row| u32_at(block, start + row * 4)).collect()
    };
    let is_directory: Vec<bool> = column(flags, count)
        .iter()
        .map(|flags| flags & IS_DIRECTORY != 0)
        .collect();
    assert_eq!(is_directory, [true, true, false, false]);
    assert!(column(flags, count).iter().all(|flags| flags & HAS_PATH == 0));
    assert_eq!(column(parents, count), [u32::MAX, 0, 1, 0]);
    assert_eq!(column(starts, count), [0, 2, 3, 3]);
    assert_eq!(column(child_counts, count), [2, 1, 0, 0]);
    assert_eq!(column(children, count - 1), [1, 3, 2]);

    let ids = children + (count - 1) * 4;
    let text = ids + count * 8;
    let end = |row: usize| usize::try_from(u64_at(block, ids + row * 8)).unwrap();
    assert_eq!(&block[text..text + end(0)], root.0.to_str().unwrap().as_bytes());
    assert!(block[text + end(1)..text + end(2)].ends_with(b"/folder/big.dat"));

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
    assert!(tree.call(Operation::Subtree, &request).is_none());

    let request = serde_json::json!({
        "text": "BIG", "itemKind": "file", "sizeRelation": "atLeast", "sizeBytes": 1,
        "sort": [{ "field": "name", "isReversed": true }], "hiddenNodeIds": [],
    });
    let found = tree.call(Operation::Search, &request).unwrap();
    assert_eq!(found, tree.find(&id("/folder/big.dat")).to_le_bytes());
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
