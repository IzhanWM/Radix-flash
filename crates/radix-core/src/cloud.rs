//! Port of `CloudStorageLocation`: File Provider (`~/Library/CloudStorage`)
//! and iCloud Drive (`~/Library/Mobile Documents`) roots.

use crate::path::standardized_path;

/// How a scan target relates to cloud-managed storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CloudStorageImpact {
    /// The target is inside a cloud root.
    StoredInCloud,
    /// The target is an ancestor of a cloud root that exists.
    ContainsCloudStorage,
}

const USER_RELATIVE_ROOTS: [&str; 2] = ["Library/CloudStorage", "Library/Mobile Documents"];

fn managed_roots_for_current_user() -> Vec<String> {
    let Some(home) = std::env::home_dir() else {
        return Vec::new();
    };
    let home = home.to_string_lossy();
    USER_RELATIVE_ROOTS
        .iter()
        .map(|relative| standardized_path(&format!("{home}/{relative}")))
        .collect()
}

/// Cloud roots of the `/Users/<name>` home that `path` is in, if any.
fn generic_user_roots(path: &str) -> Vec<String> {
    let mut components = path.split('/').filter(|component| !component.is_empty());
    match (components.next(), components.next()) {
        (Some("Users"), Some(user)) => USER_RELATIVE_ROOTS
            .iter()
            .map(|relative| format!("/Users/{user}/{relative}"))
            .collect(),
        _ => Vec::new(),
    }
}

fn is_equal_or_descendant(path: &str, root: &str) -> bool {
    path == root || path.strip_prefix(root).is_some_and(|rest| rest.starts_with('/'))
}

/// Swift `normalizedPath(for:)`: the standardized path, with a path under
/// `/System/Volumes/Data/` seen through its firmlink (`/Users/...`), so
/// Data-volume paths match the cloud roots.
fn normalized_path(path: &str) -> String {
    let path = standardized_path(path);
    if !path.starts_with("/System/Volumes/Data/") {
        return path;
    }
    crate::firmlinks::alternate_startup_volume_path(&path).unwrap_or(path)
}

/// Classifies a scan target. `cloud_root_exists` is only asked about roots
/// below `path`, and only when `path` is not itself in a cloud root.
pub fn impact(path: &str, mut cloud_root_exists: impl FnMut(&str) -> bool) -> Option<CloudStorageImpact> {
    let path = normalized_path(path);
    let mut roots = managed_roots_for_current_user();
    for root in generic_user_roots(&path) {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    if roots.iter().any(|root| is_equal_or_descendant(&path, root)) {
        return Some(CloudStorageImpact::StoredInCloud);
    }
    roots
        .iter()
        .any(|root| is_equal_or_descendant(root, &path) && cloud_root_exists(root))
        .then_some(CloudStorageImpact::ContainsCloudStorage)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored_in_cloud(path: &str) -> bool {
        impact(path, |_| false) == Some(CloudStorageImpact::StoredInCloud)
    }

    #[test]
    fn recognizes_managed_roots_without_near_prefix_matches() {
        assert!(stored_in_cloud(
            "/Users/alex/Library/CloudStorage/Dropbox/file.bin"
        ));
        assert!(stored_in_cloud(
            "/Users/blair/Library/Mobile Documents/com~apple~CloudDocs/file.bin"
        ));
        assert!(!stored_in_cloud(
            "/Users/alex/Library/CloudStorageBackup/file.bin"
        ));
        assert!(!stored_in_cloud(
            "/Users/alex/Library/Mobile Documents Backup/file.bin"
        ));
        assert!(!stored_in_cloud("/Library/CloudStorage/file.bin"));
    }

    #[test]
    fn recognizes_cloud_roots_through_the_data_volume() {
        // Swift `testMovingResidentCloudFileToTrashRequiresSecondConfirmation`
        // runs with both `/Users` and `/System/Volumes/Data/Users`.
        assert!(stored_in_cloud(
            "/System/Volumes/Data/Users/alex/Library/CloudStorage/Dropbox/file.bin"
        ));
        assert!(!stored_in_cloud(
            "/System/Volumes/Data/Users/alex/Library/CloudStorageBackup/file.bin"
        ));
        assert_eq!(
            impact("/System/Volumes/Data/Users/alex/Library", |root| root
                == "/Users/alex/Library/CloudStorage"),
            Some(CloudStorageImpact::ContainsCloudStorage)
        );
    }

    #[test]
    fn classifies_direct_items_without_root_lookup() {
        let impact = impact("/Users/alex/Library/CloudStorage/Dropbox/file.bin", |_| {
            panic!("direct cloud items must not require a root existence check")
        });
        assert_eq!(impact, Some(CloudStorageImpact::StoredInCloud));
    }

    #[test]
    fn only_classifies_ancestors_when_managed_root_exists() {
        assert_eq!(impact("/Users/alex/Library/", |_| false), None);
        assert_eq!(
            impact("/Users/alex/Library", |root| root
                == "/Users/alex/Library/CloudStorage"),
            Some(CloudStorageImpact::ContainsCloudStorage)
        );
        assert_eq!(impact("/Users/alex/Documents", |_| true), None);
    }
}
