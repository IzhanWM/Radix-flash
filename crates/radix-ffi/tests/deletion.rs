//! Drives the deletion interface as the Swift app does.

use std::ffi::c_void;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

use radix_engine::deletion::{
    CANCELLED, CONTENTS_CHANGED, ENTRY_CHANGED, ItemIdentity, ItemInspection, radix_deletion_changes_free,
    radix_deletion_changes_new, radix_deletion_check, radix_deletion_close, radix_deletion_delete,
    radix_deletion_find, radix_deletion_folder, radix_deletion_inspect, radix_deletion_open,
};

extern "C" fn never(_: *mut c_void) -> bool {
    false
}

extern "C" fn always(_: *mut c_void) -> bool {
    true
}

extern "C" fn keep(context: *mut c_void, _: bool, bytes: *const u8, length: usize) {
    // SAFETY: the test passes a live vector and the engine valid bytes.
    unsafe { *context.cast::<Vec<u8>>() = std::slice::from_raw_parts(bytes, length).to_vec() };
}

fn inspect(folder: &Path, name: &str) -> (i32, ItemInspection) {
    let folder = folder.as_os_str().as_bytes();
    let mut inspection = ItemInspection::default();
    // SAFETY: everything passed is live for the call.
    let code = unsafe {
        radix_deletion_inspect(
            folder.as_ptr(),
            folder.len(),
            name.as_ptr(),
            name.len(),
            ptr::null_mut(),
            never,
            &raw mut inspection,
        )
    };
    (code, inspection)
}

#[test]
fn an_item_is_checked_and_deleted_step_by_step() {
    let folder = std::env::temp_dir().join(format!("radix-ffi-deletion-{}", std::process::id()));
    fs::create_dir_all(folder.join("selected/nested")).unwrap();
    fs::write(folder.join("selected/nested/file"), "x").unwrap();
    fs::write(folder.join("other"), "keep").unwrap();
    let folder = fs::canonicalize(folder).unwrap();
    let (code, inspection) = inspect(&folder, "selected");
    assert_eq!(code, 0);
    assert_eq!(inspect(&folder, "missing").0, ENTRY_CHANGED);

    let (seconds, nanoseconds) = (inspection.newest_seconds, inspection.newest_nanoseconds);
    let bytes = folder.as_os_str().as_bytes();
    let (mut item, mut identity) = (ptr::null_mut(), ItemIdentity::default());
    let mut path: Vec<u8> = Vec::new();
    let mut removed = true;
    // SAFETY: everything passed is live for the calls, and freed once.
    unsafe {
        let open = |name: &str, item: *mut _, identity: *mut _| {
            radix_deletion_open(
                bytes.as_ptr(),
                bytes.len(),
                name.as_ptr(),
                name.len(),
                item,
                identity,
            )
        };
        assert_eq!(open("missing", &raw mut item, &raw mut identity), ENTRY_CHANGED);
        assert!(item.is_null());
        assert_eq!(open("selected", &raw mut item, &raw mut identity), 0);
        assert_ne!(identity.inode, 0);
        assert_eq!(radix_deletion_folder(item, (&raw mut path).cast(), keep), 0);
        assert_eq!(path, bytes);
        let mut found = ItemIdentity::default();
        let mut find = |path: &str| radix_deletion_find(item, path.as_ptr(), path.len(), &raw mut found);
        assert!(find("nested/file") && find("") && !find("../other"));
        assert_eq!(found.inode, identity.inode);

        let changes = radix_deletion_changes_new();
        let check =
            |seconds| radix_deletion_check(item, changes, seconds, nanoseconds, ptr::null_mut(), never);
        assert_eq!(check(seconds), 0);
        assert_eq!(check(seconds - 1), CONTENTS_CHANGED);
        let mut delete = |seconds, is_cancelled| {
            let context = ptr::null_mut();
            radix_deletion_delete(
                item,
                changes,
                seconds,
                nanoseconds,
                context,
                is_cancelled,
                &raw mut removed,
            )
        };
        assert_eq!(delete(seconds, always), CANCELLED);
        assert_eq!(delete(seconds - 1, never), CONTENTS_CHANGED);
        assert!(folder.join("selected/nested/file").exists());
        assert_eq!(delete(seconds, never), 0);
        radix_deletion_changes_free(changes);
        radix_deletion_close(item);
    }
    assert!(!folder.join("selected").exists());
    assert_eq!(fs::read_to_string(folder.join("other")).unwrap(), "keep");
    fs::remove_dir_all(folder).unwrap();
}
