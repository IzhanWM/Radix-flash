//! App preferences, saved as JSON next to the app's other state:
//! `~/Library/Application Support/Radix Flash/preferences.json` on macOS,
//! `$XDG_CONFIG_HOME/radix-flash/preferences.json` (or `~/.config/…`)
//! elsewhere. Unknown or missing fields fall back to defaults.

use std::path::{Path, PathBuf};

use radix_core::snapshot::{ScanOptions, ScanTarget, ScanTargetKind};
use serde::{Deserialize, Serialize};

/// Swift `RecentTargetStore`'s limit.
pub const RECENT_TARGET_LIMIT: usize = 10;

/// A scan target as stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredTarget {
    pub path: String,
    pub is_volume: bool,
}

impl StoredTarget {
    #[must_use]
    pub fn from_target(target: &ScanTarget) -> Self {
        Self {
            path: target.path.clone(),
            is_volume: target.kind == ScanTargetKind::Volume,
        }
    }

    #[must_use]
    pub fn target(&self) -> ScanTarget {
        let kind = if self.is_volume {
            ScanTargetKind::Volume
        } else {
            ScanTargetKind::Folder
        };
        ScanTarget::from_path(&self.path, Some(kind), None)
    }

    fn is_available(&self) -> bool {
        Path::new(&self.path).exists()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    /// Newest first.
    pub recent_targets: Vec<StoredTarget>,
}

impl Preferences {
    /// Swift `AppScanPreferences.defaults` as scan options: hidden files
    /// shown, packages not expanded, large folders auto-summarized, and no
    /// exclusions. (These become editable with the Settings window.)
    #[must_use]
    pub fn scan_options(&self) -> ScanOptions {
        let mut options = ScanOptions::default();
        options.include_hidden_files = true;
        options.treat_packages_as_directories = false;
        options.auto_summarize_directories = true;
        options.exclusion_patterns = Vec::new();
        options
    }

    /// The preferences file for this platform.
    #[must_use]
    pub fn default_path() -> Option<PathBuf> {
        let home = std::env::home_dir()?;
        if cfg!(target_os = "macos") {
            return Some(home.join("Library/Application Support/Radix Flash/preferences.json"));
        }
        let config = std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);
        Some(config.join("radix-flash/preferences.json"))
    }

    /// Reads `path`; defaults when missing or unreadable.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Writes `path` atomically (a temporary file renamed into place).
    ///
    /// # Errors
    /// File-system errors.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temporary = path.with_extension("json.tmp");
        std::fs::write(
            &temporary,
            serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?,
        )?;
        std::fs::rename(temporary, path)
    }

    /// Recent targets that still exist (Swift `availableTargets(from:)`).
    #[must_use]
    pub fn available_recent_targets(&self) -> Vec<StoredTarget> {
        self.recent_targets
            .iter()
            .filter(|target| target.is_available())
            .cloned()
            .collect()
    }

    /// Swift `RecentTargetStore.record(_:currentTargets:)`: moves `target`
    /// to the front, drops unavailable ones, keeps at most ten.
    pub fn record_recent_target(&mut self, target: &ScanTarget) {
        let stored = StoredTarget::from_target(target);
        self.recent_targets
            .retain(|existing| existing.path != stored.path && existing.is_available());
        if stored.is_available() {
            self.recent_targets.insert(0, stored);
            self.recent_targets.truncate(RECENT_TARGET_LIMIT);
        }
    }

    /// Swift `RecentTargetStore.remove(_:currentTargets:)`.
    pub fn remove_recent_target(&mut self, path: &str) {
        self.recent_targets
            .retain(|existing| existing.path != path && existing.is_available());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "radix-prefs-{label}-{}-{}",
            std::process::id(),
            radix_core::snapshot::new_snapshot_id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn folder(path: &Path) -> ScanTarget {
        ScanTarget::from_path(path.to_str().unwrap(), Some(ScanTargetKind::Folder), None)
    }

    #[test]
    fn recent_targets_are_newest_first_unique_available_and_limited() {
        let root = temp_dir("recents");
        let mut preferences = Preferences::default();
        let folders: Vec<PathBuf> = (0..12)
            .map(|index| {
                let path = root.join(format!("folder-{index}"));
                std::fs::create_dir_all(&path).unwrap();
                path
            })
            .collect();
        for path in &folders {
            preferences.record_recent_target(&folder(path));
        }
        assert_eq!(preferences.recent_targets.len(), RECENT_TARGET_LIMIT);
        assert_eq!(preferences.recent_targets[0].path, folders[11].to_str().unwrap());

        // Recording again moves it to the front without duplicating it.
        preferences.record_recent_target(&folder(&folders[5]));
        assert_eq!(preferences.recent_targets[0].path, folders[5].to_str().unwrap());
        assert_eq!(preferences.recent_targets.len(), RECENT_TARGET_LIMIT);

        // Missing folders disappear; removal drops one.
        std::fs::remove_dir_all(&folders[11]).unwrap();
        assert!(
            preferences
                .available_recent_targets()
                .iter()
                .all(|t| t.path != folders[11].to_str().unwrap())
        );
        preferences.remove_recent_target(folders[5].to_str().unwrap());
        assert!(
            preferences
                .recent_targets
                .iter()
                .all(|t| t.path != folders[5].to_str().unwrap())
        );

        // A missing target is not recorded.
        preferences.record_recent_target(&folder(&root.join("missing")));
        assert!(
            preferences
                .recent_targets
                .iter()
                .all(|t| !t.path.ends_with("missing"))
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn preferences_round_trip_through_the_file() {
        let root = temp_dir("file");
        let file = root.join("nested/preferences.json");
        let mut preferences = Preferences::default();
        preferences.record_recent_target(&folder(&root));
        preferences.save(&file).unwrap();
        assert_eq!(Preferences::load(&file), preferences);
        assert_eq!(
            Preferences::load(&root.join("absent.json")),
            Preferences::default()
        );
        std::fs::write(&file, b"{ not json").unwrap();
        assert_eq!(Preferences::load(&file), Preferences::default());
        let _ = std::fs::remove_dir_all(root);
    }
}
