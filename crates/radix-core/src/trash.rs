//! Port of `TrashSafetyPolicy.swift`: locations Radix never moves to the
//! Trash or deletes, because removing them would break the system or the
//! user's account.
//!
//! The protected roots are the system folders, every startup-volume
//! firmlink in both namespaces (`/Users` and `/System/Volumes/Data/Users`),
//! the home folder in both namespaces, and every mounted volume. Only the
//! roots themselves are protected from the Trash; permanent deletion also
//! refuses a folder that contains one.

use std::collections::HashSet;
use std::path::Path;

use crate::firmlinks::{self, FirmlinkEntry};
use crate::path::standardized_path;

const STATIC_PROTECTED_ROOT_PATHS: [&str; 19] = [
    "/",
    "/Applications",
    "/Library",
    "/System",
    "/System/Volumes",
    "/System/Volumes/Data",
    "/Users",
    "/Volumes",
    "/bin",
    "/dev",
    "/etc",
    "/private",
    "/private/etc",
    "/private/tmp",
    "/private/var",
    "/sbin",
    "/tmp",
    "/usr",
    "/var",
];

/// Swift `TrashSafetyBlockReason`: the protected path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashSafetyBlockReason {
    pub path: String,
}

/// Swift `TrashSafetyPolicy`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashSafetyPolicy {
    protected_root_paths: HashSet<String>,
}

impl TrashSafetyPolicy {
    /// The policy for `home` and the mounted volumes, with the firmlinks in
    /// `entries`.
    #[must_use]
    pub fn new(home: &str, mounted_volumes: &[String], entries: &[FirmlinkEntry]) -> Self {
        let mut paths: HashSet<String> = STATIC_PROTECTED_ROOT_PATHS
            .iter()
            .map(|path| standardized_path(path))
            .collect();
        for entry in entries {
            paths.insert(standardized_path(&entry.visible_path));
            if let Some(data) = firmlinks::data_volume_path_for(&entry.data_relative_path) {
                paths.insert(data);
            }
        }
        let home = standardized_path(home);
        if let Some(data_home) = firmlinks::data_volume_path_for(home.trim_start_matches('/')) {
            paths.insert(data_home);
        }
        paths.insert(home);
        for volume in mounted_volumes {
            paths.insert(standardized_path(volume));
        }
        Self {
            protected_root_paths: paths,
        }
    }

    /// The policy with firmlinks read from `firmlink_file` (falling back to
    /// the built-in list).
    #[must_use]
    pub fn with_firmlink_file(home: &str, mounted_volumes: &[String], firmlink_file: &Path) -> Self {
        Self::new(
            home,
            mounted_volumes,
            &firmlinks::entries_from_file(firmlink_file),
        )
    }

    /// The live policy: the current home folder, the given mounts, and the
    /// system's firmlinks.
    #[must_use]
    pub fn live(mounted_volumes: &[String]) -> Self {
        let home =
            std::env::home_dir().map_or_else(|| "/".to_owned(), |home| home.to_string_lossy().into_owned());
        Self::new(&home, mounted_volumes, firmlinks::system_entries())
    }

    /// Why `path` may not be moved to the Trash, if it is a protected root.
    #[must_use]
    pub fn block_reason(&self, path: &str) -> Option<TrashSafetyBlockReason> {
        let path = standardized_path(path);
        self.protected_root_paths
            .contains(&path)
            .then_some(TrashSafetyBlockReason { path })
    }

    /// Whether deleting `path` permanently is refused: it is a protected root,
    /// or a folder containing one.
    #[must_use]
    pub fn blocks_permanent_deletion(&self, path: &str, is_directory: bool) -> bool {
        let path = standardized_path(path);
        if self.protected_root_paths.contains(&path) {
            return true;
        }
        let prefix = if path == "/" {
            "/".to_owned()
        } else {
            format!("{path}/")
        };
        is_directory
            && self
                .protected_root_paths
                .iter()
                .any(|root| root.starts_with(&prefix))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanent_deletion_protects_roots_inside_marked_folders() {
        let parent = "/Volumes/External/Homes";
        let home = "/Volumes/External/Homes/alex";
        let policy = TrashSafetyPolicy::new(home, &[], &[]);
        assert!(policy.blocks_permanent_deletion(parent, true));
        assert!(!policy.blocks_permanent_deletion(parent, false));
        assert!(policy.blocks_permanent_deletion(home, true));
        assert!(!policy.blocks_permanent_deletion(&format!("{home}/Downloads"), true));
        assert_eq!(policy.block_reason(parent), None);
    }

    #[test]
    fn system_folders_are_protected_under_both_spellings() {
        let policy = TrashSafetyPolicy::new("/Users/alex", &[], &[]);
        for path in [
            "/etc",
            "/tmp",
            "/var",
            "/private/etc",
            "/private/tmp",
            "/private/var",
        ] {
            assert!(policy.block_reason(path).is_some(), "{path}");
            assert!(policy.blocks_permanent_deletion(path, true), "{path}");
        }
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "radix-trash-{label}-{}-{}",
            std::process::id(),
            crate::snapshot::new_snapshot_id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn firmlink_file_protects_both_namespaces_without_protecting_descendants() {
        let fixture = temp_dir("firmlinks");
        let file = fixture.join("firmlinks");
        std::fs::write(&file, "/Visible Custom/Data\n/Default\n").unwrap();
        let policy = TrashSafetyPolicy::with_firmlink_file("/Users/example", &[], &file);
        for path in [
            "/Visible",
            "/System/Volumes/Data/Custom/Data",
            "/Default",
            "/System/Volumes/Data/Default",
        ] {
            assert_eq!(
                policy.block_reason(path),
                Some(TrashSafetyBlockReason {
                    path: path.to_owned()
                })
            );
        }
        assert_eq!(policy.block_reason("/Visible/child"), None);
        assert_eq!(policy.block_reason("/opt"), None);
        let _ = std::fs::remove_dir_all(fixture);
    }

    #[test]
    fn unreadable_or_empty_firmlink_files_retain_fallback_protection() {
        let fixture = temp_dir("fallback");
        let cases: [(&str, Option<&[u8]>, bool); 5] = [
            ("missing", None, false),
            ("empty", Some(b""), false),
            ("comments", Some(b"# no mappings\n \t\n/\n"), false),
            ("invalid-utf8", Some(&[0xff, 0xfe]), false),
            ("directory", None, true),
        ];
        for (name, contents, is_directory) in cases {
            let file = fixture.join(name);
            if is_directory {
                std::fs::create_dir_all(&file).unwrap();
            } else if let Some(contents) = contents {
                std::fs::write(&file, contents).unwrap();
            }
            let policy = TrashSafetyPolicy::with_firmlink_file("/Users/example", &[], &file);
            assert_eq!(
                policy.block_reason("/opt"),
                Some(TrashSafetyBlockReason {
                    path: "/opt".to_owned()
                }),
                "{name}"
            );
            assert!(
                policy.block_reason("/System/Volumes/Data/opt").is_some(),
                "{name}"
            );
        }
        let _ = std::fs::remove_dir_all(fixture);
    }

    #[test]
    fn default_firmlinks_protect_system_roots_in_both_namespaces() {
        let entries = firmlinks::fallback_entries();
        let policy = TrashSafetyPolicy::new("/Users/example", &["/Volumes/External".to_owned()], &entries);
        let mut protected: Vec<String> = [
            "/",
            "/Users",
            "/Applications",
            "/Library",
            "/System/Volumes/Data",
            "/System/Volumes/Data/Users",
            "/System/Volumes/Data/Applications",
            "/System/Volumes/Data/Library",
            "/Users/example",
            "/System/Volumes/Data/Users/example",
            "/Volumes/External",
        ]
        .iter()
        .map(|path| (*path).to_owned())
        .collect();
        for entry in &entries {
            protected.push(entry.visible_path.clone());
            protected.push(format!("/System/Volumes/Data/{}", entry.data_relative_path));
        }
        for path in &protected {
            assert!(policy.block_reason(path).is_some(), "{path}");
        }
        for path in [
            "/Users/example/Downloads",
            "/Applications/Example.app",
            "/System/Volumes/Data/Users/example/Downloads",
        ] {
            assert_eq!(policy.block_reason(path), None, "{path}");
        }

        let other = TrashSafetyPolicy::new("/Users/other", &[], &entries);
        assert!(other.block_reason("/System/Volumes/Data/Users").is_some());
        assert_eq!(other.block_reason("/Users/example"), None);
        assert_eq!(other.block_reason("/Volumes/External"), None);
    }
}
