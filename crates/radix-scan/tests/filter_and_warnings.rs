//! Entry filtering (`ScanDirectoryEntryFilter`) and warning construction
//! (`ScanWarningFactory`). Swift covers these through engine scans; these
//! cases pin the same rules directly.

mod common;

use std::io;

use common::{TempDir, never};
use radix_core::Cancelled;
use radix_core::exclusion::ScanExclusionMatcher;
use radix_core::record::WarningCategory;
use radix_fs::posix::PosixFileSystem;
use radix_fs::{ChildName, DirEntry, Directory, EntryHints, FileSystem};
use radix_scan::entry::DirectoryEntry;
use radix_scan::filter::{self, DirectoryEnumerationFailure};
use radix_scan::metadata::ScanMetadataLoader;
use radix_scan::policy::ScanBehavior;
use radix_scan::warnings;

fn name(value: &str) -> ChildName {
    ChildName::from_bytes(value.as_bytes()).unwrap()
}

fn entry(parent: &str, child: &str, is_directory: bool) -> DirectoryEntry {
    DirectoryEntry::new(parent, &name(child), None, None, Some(is_directory))
}

#[test]
fn filtered_entries_apply_namespace_and_exclusion_rules() {
    let matcher = ScanExclusionMatcher::new(&["*.log", "build/"], "/scan", None);
    let entries = vec![
        entry("/scan", "keep.txt", false),
        entry("/scan", "debug.log", false),
        entry("/scan", "build", true),
        entry("/scan", "build", false),
        entry("/scan", ".DS_Store", false),
    ];
    let kept =
        filter::filtered_entries(entries, "/scan", ScanBehavior::default(), &matcher, &mut never).unwrap();
    let names: Vec<&str> = kept.iter().map(DirectoryEntry::name).collect();
    // `.DS_Store` is only in the preset patterns, not excluded by default.
    assert_eq!(names, ["keep.txt", "build", ".DS_Store"]);
    assert!(!kept[1].is_directory());

    let startup = ScanBehavior {
        excludes_startup_volume_internals: true,
    };
    let empty = ScanExclusionMatcher::new::<&str>(&[], "/", None);
    let root_entries = vec![
        entry("/", "dev", true),
        entry("/", "Users", true),
        entry("/", ".nofollow", true),
    ];
    let kept = filter::filtered_entries(root_entries, "/", startup, &empty, &mut never).unwrap();
    assert_eq!(
        kept.iter().map(DirectoryEntry::path).collect::<Vec<_>>(),
        ["/Users"]
    );
}

#[test]
fn filtered_entries_check_for_cancellation_every_64_entries() {
    let matcher = ScanExclusionMatcher::new::<&str>(&[], "/scan", None);
    let entries: Vec<DirectoryEntry> = (0..130)
        .map(|n| entry("/scan", &format!("f{n}"), false))
        .collect();
    let mut checks = 0;
    let kept = filter::filtered_entries(
        entries.clone(),
        "/scan",
        ScanBehavior::default(),
        &matcher,
        &mut || {
            checks += 1;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(kept.len(), 130);
    assert_eq!(checks, 4, "entries 0, 64 and 128, then the final check");
    let result = filter::filtered_entries(entries, "/scan", ScanBehavior::default(), &matcher, &mut || {
        Err(Cancelled)
    });
    assert_eq!(result.unwrap_err(), Cancelled);
}

#[test]
fn localized_failures_become_entries_without_metadata() {
    let matcher = ScanExclusionMatcher::new(&["secret/"], "/scan", None);
    let failures = [
        DirectoryEnumerationFailure {
            name: name("locked"),
            error: libc::EACCES,
            is_directory_hint: Some(true),
        },
        DirectoryEnumerationFailure {
            name: name("secret"),
            error: libc::EACCES,
            is_directory_hint: Some(true),
        },
        DirectoryEnumerationFailure {
            name: name("secret"),
            error: libc::EIO,
            is_directory_hint: None,
        },
    ];
    let entries =
        filter::entries_for_localized_failures(&failures, "/scan", ScanBehavior::default(), &matcher);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].path(), "/scan/locked");
    assert_eq!(entries[0].enumeration_error, Some(libc::EACCES));
    assert!(entries[0].metadata.is_none() && entries[0].is_directory());
    assert_eq!(entries[1].enumeration_error, Some(libc::EIO));
    assert!(!entries[1].is_directory());
}

#[test]
fn listing_hints_drop_dataless_and_hidden_entries() {
    let hints = |is_hidden, is_dataless| EntryHints {
        is_directory: Some(false),
        is_hidden,
        is_dataless,
    };
    assert!(filter::includes_listed_entry(&hints(false, false), false));
    assert!(!filter::includes_listed_entry(&hints(true, false), false));
    assert!(filter::includes_listed_entry(&hints(true, false), true));
    assert!(!filter::includes_listed_entry(&hints(false, true), true));
}

#[test]
fn listed_entries_carry_metadata_or_their_error() {
    let root = TempDir::new("entries");
    std::fs::create_dir(root.join("sub")).unwrap();
    std::fs::write(root.join("file.txt"), b"data").unwrap();
    let fs = PosixFileSystem;
    let loader = ScanMetadataLoader::new();
    let mut directory = fs.open_directory(root.str()).unwrap();
    let mut entries = Vec::new();
    while let Some(batch) = directory.read_batch().unwrap() {
        for listed in &batch.entries {
            let metadata = listed.metadata.as_ref().ok().map(|metadata| {
                let path = radix_scan::child_path(root.str(), listed.name.as_str());
                loader.entry_metadata(&fs, &path, listed.name.as_str(), metadata, true)
            });
            entries.push(DirectoryEntry::from_dir_entry(root.str(), listed, metadata));
        }
    }
    entries.sort_by(|lhs, rhs| lhs.name().cmp(rhs.name()));
    assert_eq!(entries[0].path(), root.join("file.txt"));
    assert_eq!(entries[0].metadata.as_ref().unwrap().logical_size, 4);
    assert!(entries[1].is_directory() && entries[1].enumeration_error.is_none());
    assert_eq!(entries[1].child_name(), Some(name("sub")));

    let failed = DirEntry {
        name: name("gone"),
        metadata: Err(libc::ENOENT),
        hints: EntryHints {
            is_directory: Some(true),
            is_hidden: false,
            is_dataless: false,
        },
    };
    let entry = DirectoryEntry::from_dir_entry("/scan", &failed, None);
    assert_eq!(entry.enumeration_error, Some(libc::ENOENT));
    assert_eq!(entry.is_directory_hint, Some(true));
    assert!(entry.metadata.is_none());
}

#[test]
fn warnings_use_darwin_messages_and_permission_categories() {
    let denied = warnings::make_warning("/scan/locked", &io::Error::from_raw_os_error(libc::EACCES));
    assert_eq!(denied.path, "/scan/locked");
    assert_eq!(
        denied.message,
        "The operation couldn\u{2019}t be completed. Permission denied"
    );
    assert_eq!(denied.category, WarningCategory::PermissionDenied);
    assert!(denied.affects_coverage);
    let not_permitted = warnings::make_errno_warning("/scan/x", libc::EPERM);
    assert_eq!(
        not_permitted.message,
        "The operation couldn\u{2019}t be completed. Operation not permitted"
    );
    assert_eq!(not_permitted.category, WarningCategory::PermissionDenied);
    for (code, message) in [
        (libc::ENOENT, "No such file or directory"),
        (libc::ESTALE, "Stale NFS file handle"),
        (libc::EXDEV, "Cross-device link"),
        (libc::ELOOP, "Too many levels of symbolic links"),
        (libc::ENOTDIR, "Not a directory"),
        (libc::EMFILE, "Too many open files"),
        (libc::EIO, "Input/output error"),
    ] {
        let warning = warnings::make_errno_warning("/p", code);
        assert_eq!(
            warning.message,
            format!("{}{message}", warnings::FOUNDATION_POSIX_PREFIX)
        );
        assert_eq!(warnings::darwin_strerror(code), message);
        assert_eq!(warning.category, WarningCategory::FileSystem);
    }
    let other = warnings::make_warning("/p", &io::Error::other("custom failure"));
    assert_eq!(
        (other.message.as_str(), other.category),
        ("custom failure", WarningCategory::FileSystem)
    );
    assert_eq!(
        warnings::diagnostic_error_description(&io::Error::from_raw_os_error(libc::EACCES)),
        format!("NSPOSIXErrorDomain:{}", libc::EACCES)
    );
}

#[test]
fn duplicate_and_overlap_warnings() {
    let duplicate = warnings::make_duplicate_node_warning("/scan/a");
    assert_eq!(
        duplicate.message,
        "A duplicate filesystem path was collapsed in the scan results."
    );
    assert_eq!(duplicate.category, WarningCategory::FileSystem);
    assert!(duplicate.affects_coverage);
    let overlap = warnings::make_allocation_overlap_warning("/scan", 4_096);
    assert_eq!(
        overlap.message,
        "File allocations overlap by 4096 bytes; APFS clones or files changed during the scan may share physical storage."
    );
    assert!(!overlap.affects_coverage);
}
