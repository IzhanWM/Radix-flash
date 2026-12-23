//! Permanent deletion must remove what was confirmed and nothing else (after
//! `PermanentDeletionTests.swift`, which also runs against this code).

use std::cell::Cell;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::Duration;

use radix_core::Cancelled;
use radix_core::snapshot::new_snapshot_id;
use radix_platform::deletion::{
    ConfirmedItem, DeletionError, IncompleteDeletion, Inspection, OwnChanges, StatusTime, inspect,
};

struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "radix-deletion-{}-{}",
            std::process::id(),
            new_snapshot_id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(fs::canonicalize(&path).unwrap())
    }

    fn path(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }

    fn write(&self, path: &str, contents: &str) -> PathBuf {
        let path = self.path(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Status times can be as coarse as the kernel's clock tick.
fn tick() {
    sleep(Duration::from_millis(30));
}

fn split(path: &Path) -> (CString, CString) {
    (
        CString::new(path.parent().unwrap().as_os_str().as_bytes()).unwrap(),
        CString::new(path.file_name().unwrap().as_bytes()).unwrap(),
    )
}

fn inspected(path: &Path) -> Result<Inspection, DeletionError> {
    let (parent, name) = split(path);
    inspect(&parent, &name, &mut || Ok(()))
}

fn opened(path: &Path) -> ConfirmedItem {
    let (parent, name) = split(path);
    ConfirmedItem::open(&parent, &name).unwrap()
}

/// Deletes the item as confirmed now.
fn delete(path: &Path) -> Result<(), IncompleteDeletion> {
    let limit = inspected(path).unwrap().newest_change;
    opened(path).delete(limit, &mut OwnChanges::default(), &mut || Ok(()))
}

fn untouched(error: DeletionError) -> Result<(), IncompleteDeletion> {
    Err(IncompleteDeletion {
        error,
        removed_contents: false,
    })
}

#[test]
fn a_folder_goes_without_what_its_links_lead_to() {
    let root = Folder::new();
    root.write("selected/nested/child", "");
    root.write("selected/nested/deeper/other", "x");
    let sentinel = root.write("outside/sentinel", "keep this");
    symlink(root.path("outside"), root.path("selected/nested/link")).unwrap();
    symlink("../../outside/sentinel", root.path("selected/nested/file link")).unwrap();
    let item = opened(&root.path("selected"));
    assert!(item.status_inside(b"nested/child").is_some());
    for path in [
        "missing",
        "nested/link/sentinel",
        "../outside",
        "nested//child",
        "/",
    ] {
        assert!(item.status_inside(path.as_bytes()).is_none(), "{path}");
    }

    assert_eq!(delete(&root.path("selected")), Ok(()));
    assert_eq!(root.names(), ["outside"]);
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "keep this");
}

#[test]
fn a_link_goes_without_its_target() {
    let root = Folder::new();
    root.write("target/file", "keep");
    symlink("target", root.path("link")).unwrap();
    assert_eq!(delete(&root.path("link")), Ok(()));
    assert_eq!(root.names(), ["target"]);
    assert!(root.path("target/file").exists());
}

#[test]
fn a_folder_reached_through_a_link_is_refused() {
    let root = Folder::new();
    root.write("real/selected/file", "keep");
    symlink("real", root.path("alias")).unwrap();
    let (parent, name) = split(&root.path("alias/selected"));
    assert!(ConfirmedItem::open(&parent, &name).is_err());
    for name in [c"..", c".", c"", c"real/selected"] {
        let (parent, _) = split(&root.path("real"));
        assert!(ConfirmedItem::open(&parent, name).is_err());
    }
    assert!(root.path("real/selected/file").exists());
}

#[test]
fn other_links_to_a_file_stay() {
    let root = Folder::new();
    root.write("selected", "shared");
    fs::hard_link(root.path("selected"), root.path("retained")).unwrap();
    assert_eq!(delete(&root.path("selected")), Ok(()));
    assert_eq!(root.names(), ["retained"]);
    assert_eq!(fs::read_to_string(root.path("retained")).unwrap(), "shared");
}

#[test]
fn a_replaced_file_stays() {
    let root = Folder::new();
    let selected = root.write("selected", "original");
    let limit = inspected(&selected).unwrap().newest_change;
    let item = opened(&selected);
    fs::rename(&selected, root.path("moved")).unwrap();
    root.write("selected", "replacement");
    let result = item.delete(limit, &mut OwnChanges::default(), &mut || Ok(()));
    assert_eq!(result, untouched(DeletionError::EntryChanged));
    assert_eq!(root.names(), ["moved", "selected"]);
}

#[test]
fn a_moved_folder_stays_intact() {
    for moves_parent in [false, true] {
        let root = Folder::new();
        root.write("parent/selected/child", "keep");
        let selected = root.path("parent/selected");
        let limit = inspected(&selected).unwrap().newest_change;
        let item = opened(&selected);
        let original = if moves_parent {
            root.path("parent")
        } else {
            selected.clone()
        };
        fs::rename(&original, root.path("moved")).unwrap();
        if moves_parent {
            fs::create_dir(&original).unwrap();
        }
        let result = item.delete(limit, &mut OwnChanges::default(), &mut || Ok(()));
        assert_eq!(result, untouched(DeletionError::EntryChanged));
        let survivor = if moves_parent {
            "moved/selected/child"
        } else {
            "moved/child"
        };
        assert!(root.path(survivor).exists());
    }
}

/// Moves a folder while its contents are being deleted: nothing may be
/// removed at its new place.
#[test]
fn a_folder_that_moves_during_deletion_keeps_the_rest() {
    let root = Folder::new();
    for index in 0..20 {
        root.write(&format!("selected/{index}"), "");
    }
    let selected = root.path("selected");
    let limit = inspected(&selected).unwrap().newest_change;
    let item = opened(&selected);
    let checks = Cell::new(0);
    let result = item.delete(limit, &mut OwnChanges::default(), &mut || {
        checks.set(checks.get() + 1);
        // Twice per entry: before it is read and before it is removed.
        if checks.get() == 10 {
            fs::rename(&selected, root.path("moved")).unwrap();
        }
        Ok(())
    });
    let failure = result.unwrap_err();
    assert_eq!(failure.error, DeletionError::EntryChanged);
    assert!(failure.removed_contents);
    assert!(fs::read_dir(root.path("moved")).unwrap().count() >= 15);
}

#[test]
fn deletion_stops_when_cancelled() {
    let root = Folder::new();
    root.write("selected/a", "");
    root.write("selected/b", "");
    let selected = root.path("selected");
    let limit = inspected(&selected).unwrap().newest_change;
    let item = opened(&selected);
    let result = item.delete(limit, &mut OwnChanges::default(), &mut || Err(Cancelled));
    assert_eq!(result, untouched(DeletionError::Cancelled));
    assert_eq!(fs::read_dir(&selected).unwrap().count(), 2);
    assert_eq!(
        item.is_unchanged(limit, &OwnChanges::default(), &mut || Err(Cancelled)),
        Err(DeletionError::Cancelled)
    );
}

/// Longer than one lookup accepts, and deeper than the usual descriptor limit.
#[test]
fn very_deep_folders_are_deleted() {
    let root = Folder::new();
    let selected = root.path("selected");
    fs::create_dir(&selected).unwrap();
    // Build from the inside out, since the whole path is too long to name.
    let long_name = "x".repeat(255);
    let mut inner = root.path("0");
    fs::create_dir(&inner).unwrap();
    fs::write(inner.join("short"), "").unwrap();
    fs::write(inner.join(&long_name), "").unwrap();
    for depth in 1..=600 {
        let outer = root.path(&depth.to_string());
        fs::create_dir(&outer).unwrap();
        fs::rename(&inner, outer.join("nested")).unwrap();
        fs::write(outer.join("sibling"), "").unwrap();
        inner = outer;
    }
    fs::rename(&inner, selected.join("nested")).unwrap();
    assert_eq!(delete(&selected), Ok(()));
    assert!(root.names().is_empty());
}

#[test]
fn inspection_sees_changes_deep_in_the_tree() {
    type Change = fn(&Path);
    let changes: [Change; 4] = [
        |folder| fs::write(folder.join("added"), "").unwrap(),
        |folder| fs::remove_file(folder.join("file")).unwrap(),
        |folder| fs::write(folder.join("file"), "changed").unwrap(),
        |folder| fs::rename(folder.join("file"), folder.join("renamed")).unwrap(),
    ];
    for change in changes {
        let root = Folder::new();
        root.write("selected/a/b/c/file", "1");
        root.write("selected/sibling/file", "1");
        let selected = root.path("selected");
        let confirmed = inspected(&selected).unwrap();
        assert!(confirmed.uses_local_clock && !confirmed.moved_while_read);
        let item = opened(&selected);
        let is_unchanged = || {
            item.is_unchanged(confirmed.newest_change, &OwnChanges::default(), &mut || Ok(()))
                .unwrap()
        };
        assert!(is_unchanged());
        tick();
        change(&root.path("selected/a/b/c"));
        assert!(!is_unchanged());
        assert!(inspected(&selected).unwrap().newest_change > confirmed.newest_change);
    }
}

#[test]
fn inspection_ignores_what_links_lead_to_and_rejects_missing_items() {
    let root = Folder::new();
    root.write("outside/file", "");
    root.write("selected/file", "");
    symlink(root.path("outside"), root.path("selected/link")).unwrap();
    let selected = root.path("selected");
    let confirmed = inspected(&selected).unwrap();
    tick();
    root.write("outside/added", "");
    assert_eq!(inspected(&selected), Ok(confirmed));
    assert_eq!(inspected(&root.path("missing")), Err(DeletionError::EntryChanged));
}

/// The check before a deletion can't cover what arrives during it.
#[test]
fn entries_added_after_the_confirmation_stay() {
    for location in ["selected", "selected/nested"] {
        let root = Folder::new();
        root.write("selected/nested/scanned", "1");
        let selected = root.path("selected");
        let limit = inspected(&selected).unwrap().newest_change;
        let item = opened(&selected);
        tick();
        let added = root.write(&format!("{location}/added"), "added during deletion");
        let failure = item
            .delete(limit, &mut OwnChanges::default(), &mut || Ok(()))
            .unwrap_err();
        assert!(matches!(
            failure.error,
            DeletionError::ContentsChanged | DeletionError::EntryChanged
        ));
        assert_eq!(fs::read_to_string(added).unwrap(), "added during deletion");
    }
}

/// Only macOS can look a file up by its number, which tells the batch's own
/// changes from others. Elsewhere it stops at the second link.
#[test]
#[cfg(target_os = "macos")]
fn two_links_to_one_file_are_both_deleted() {
    let root = Folder::new();
    root.write("selected/first", "1");
    fs::hard_link(root.path("selected/first"), root.path("selected/second")).unwrap();
    assert_eq!(delete(&root.path("selected")), Ok(()));
    assert!(root.names().is_empty());
}

#[test]
fn a_link_written_after_the_batch_removed_another_stays() {
    let root = Folder::new();
    let first = root.write("first", "1");
    fs::create_dir(root.path("selected")).unwrap();
    let second = root.path("selected/second");
    fs::hard_link(&first, &second).unwrap();
    let selected = root.path("selected");
    let limits = [&first, &selected].map(|path| inspected(path).unwrap().newest_change);
    let mut own = OwnChanges::default();
    tick();
    assert_eq!(opened(&first).delete(limits[0], &mut own, &mut || Ok(())), Ok(()));
    let item = opened(&selected);
    let is_unchanged = |own: &OwnChanges| item.is_unchanged(limits[1], own, &mut || Ok(())).unwrap();
    // The removal itself is no reason to stop, where the system can tell.
    assert_eq!(is_unchanged(&own), cfg!(target_os = "macos"));
    tick();
    fs::write(&second, "written later").unwrap();
    assert!(!is_unchanged(&own));
    assert_eq!(fs::read_to_string(&second).unwrap(), "written later");
}

#[test]
fn a_disk_error_leaves_the_rest_in_place() {
    let root = Folder::new();
    root.write("selected/locked/writable/child", "");
    let locked = root.path("selected/locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    // Permissions don't stop the superuser.
    if fs::write(locked.join("probe"), "").is_ok() {
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let failure = delete(&root.path("selected"));
    let is_in_place = root.path("selected/locked/writable").exists();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    let failure = failure.unwrap_err();
    assert!(matches!(
        failure.error,
        DeletionError::Os(libc::EACCES | libc::EPERM)
    ));
    assert!(failure.removed_contents && is_in_place);
    assert!(!root.path("selected/locked/writable/child").exists());
}

#[test]
fn times_compare_by_seconds_first() {
    let time = |seconds, nanoseconds| StatusTime { seconds, nanoseconds };
    assert!(time(1, 999) < time(2, 0) && time(2, 0) < time(2, 1));
}
