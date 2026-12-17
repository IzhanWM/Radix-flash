//! Local usage stats (Swift `AppUsageStats` and
//! `UserDefaultsAppUsageStatsStore` in `AppUsageStatsStore.swift`), and the
//! Settings window's Stats tab (Swift `StatsSettingsPane`).
//!
//! Swift keeps the stats as a JSON blob under the `usageStats` defaults key,
//! apart from the preferences. Here they are a JSON file next to
//! `preferences.json` (`usage-stats.json`), written atomically. The JSON
//! keeps Swift's camel-case keys and its date encoding (seconds since the
//! reference date), so the Swift app's blob can be read as is when settings
//! are imported.

use std::path::{Path, PathBuf};

use eframe::egui;
use radix_core::format;
use radix_core::math::adding_clamped;
use radix_core::record::FileNodeRecord;
use radix_core::snapshot::{ScanSnapshot, now};
use radix_core::store::FileTreeStore;
use serde::{Deserialize, Serialize};

/// What the app has done so far (Swift `AppUsageStats`). Missing fields
/// decode as zero.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UsageStats {
    pub total_scans_run: i64,
    pub total_bytes_scanned: i64,
    pub largest_scan_bytes: i64,
    /// Seconds.
    pub total_scan_duration: f64,
    pub fastest_scan_bytes_per_second: f64,
    pub sunburst_segments_clicked: i64,
    pub files_deleted: i64,
    pub folders_deleted: i64,
    pub bytes_moved_to_trash: i64,
    pub largest_trash_move_bytes: i64,
    /// Seconds since 2001-01-01 (Swift's default `Date` encoding).
    pub last_updated_at: Option<f64>,
}

impl UsageStats {
    /// Swift `averageScanBytesPerSecond`.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn average_scan_bytes_per_second(&self) -> f64 {
        if self.total_scan_duration > 0.0 {
            self.total_bytes_scanned as f64 / self.total_scan_duration
        } else {
            0.0
        }
    }

    /// Swift `isEmpty`: nothing recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Swift `recordCompletedScan(_:)`: counts a complete scan, its size and
    /// its speed.
    #[allow(clippy::cast_precision_loss)]
    pub fn record_completed_scan(&mut self, snapshot: &ScanSnapshot) {
        if !snapshot.is_complete {
            return;
        }
        let scanned_bytes = snapshot.aggregate_stats().total_allocated_size.max(0);
        self.total_scans_run = adding_clamped(self.total_scans_run, 1);
        self.total_bytes_scanned = adding_clamped(self.total_bytes_scanned, scanned_bytes);
        self.largest_scan_bytes = self.largest_scan_bytes.max(scanned_bytes);
        if let Some(finished_at) = snapshot.finished_at {
            let duration =
                (finished_at.since_reference_date - snapshot.started_at.since_reference_date).max(0.0);
            if duration > 0.0 {
                self.total_scan_duration += duration;
                self.fastest_scan_bytes_per_second = self
                    .fastest_scan_bytes_per_second
                    .max(scanned_bytes as f64 / duration);
            }
        }
        self.touch();
    }

    /// Swift `recordSunburstSegmentClick()`.
    pub fn record_sunburst_segment_click(&mut self) {
        self.sunburst_segments_clicked = adding_clamped(self.sunburst_segments_clicked, 1);
        self.touch();
    }

    /// Swift `recordTrashMove(nodes:fileTreeStore:)`: `nodes` are the items
    /// moved, `store` the tree they were in (to count nested folders).
    pub fn record_trash_move(&mut self, nodes: &[FileNodeRecord], store: Option<&FileTreeStore>) {
        if nodes.is_empty() {
            return;
        }
        let mut bytes = 0_i64;
        let mut files = 0_i64;
        let mut folders = 0_i64;
        for node in nodes {
            bytes = adding_clamped(bytes, node.allocated_size.max(0));
            files = adding_clamped(files, deleted_file_count(node));
            folders = adding_clamped(folders, deleted_folder_count(node, store));
        }
        self.bytes_moved_to_trash = adding_clamped(self.bytes_moved_to_trash, bytes);
        self.files_deleted = adding_clamped(self.files_deleted, files);
        self.folders_deleted = adding_clamped(self.folders_deleted, folders);
        self.largest_trash_move_bytes = self.largest_trash_move_bytes.max(bytes);
        self.touch();
    }

    fn touch(&mut self) {
        self.last_updated_at = Some(now().since_reference_date);
    }

    /// Whether the stats can be written as JSON: Swift's encoder refuses
    /// non-finite numbers.
    fn is_encodable(&self) -> bool {
        self.total_scan_duration.is_finite()
            && self.fastest_scan_bytes_per_second.is_finite()
            && self.last_updated_at.is_none_or(f64::is_finite)
    }

    /// The stats file for this platform, next to the preferences.
    #[must_use]
    pub fn default_path() -> Option<PathBuf> {
        Some(crate::prefs::Preferences::default_path()?.with_file_name("usage-stats.json"))
    }

    /// Reads `path`; empty when missing or unreadable.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Writes `path` atomically. Stats that cannot be encoded remove the
    /// file instead, as Swift removes the defaults key.
    ///
    /// # Errors
    /// File-system errors.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if !self.is_encodable() {
            return Self::clear(path);
        }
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

    /// Removes the file at `path` (Swift `clearUsageStats`).
    ///
    /// # Errors
    /// File-system errors other than the file being absent.
    pub fn clear(path: &Path) -> std::io::Result<()> {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

fn deleted_file_count(node: &FileNodeRecord) -> i64 {
    if node.is_directory {
        node.descendant_file_count.max(0)
    } else {
        1
    }
}

fn deleted_folder_count(node: &FileNodeRecord, store: Option<&FileTreeStore>) -> i64 {
    if !node.is_directory {
        return 0;
    }
    let Some((store, root_index)) = store.and_then(|store| Some((store, store.node_index(&node.id)?))) else {
        return 1;
    };
    let mut count = 0_i64;
    let mut stack = vec![root_index];
    while let Some(index) = stack.pop() {
        let Some(current) = store.node(index) else {
            continue;
        };
        if current.is_directory {
            count = adding_clamped(count, 1);
        }
        stack.extend_from_slice(store.child_indices(index));
    }
    count.max(1)
}

/// The stats and where they are saved (Swift `AppModel.usageStats` with its
/// `updateUsageStats` and `clearUsageStats`).
#[derive(Debug, Default)]
pub struct UsageStatsStore {
    stats: UsageStats,
    path: Option<PathBuf>,
}

impl UsageStatsStore {
    /// Loads the stats from the platform's stats file.
    #[must_use]
    pub fn load_default() -> Self {
        let path = UsageStats::default_path();
        let stats = path.as_deref().map(UsageStats::load).unwrap_or_default();
        Self { stats, path }
    }

    #[must_use]
    pub const fn stats(&self) -> &UsageStats {
        &self.stats
    }

    /// Applies `update` and saves when something changed.
    ///
    /// # Errors
    /// Saving failed; the stats in memory are updated all the same.
    pub fn update(&mut self, update: impl FnOnce(&mut UsageStats)) -> std::io::Result<()> {
        let mut updated = self.stats.clone();
        update(&mut updated);
        if updated == self.stats {
            return Ok(());
        }
        self.stats = updated;
        match &self.path {
            Some(path) => self.stats.save(path),
            None => Ok(()),
        }
    }

    /// Forgets every stat (Swift `clearUsageStats`).
    ///
    /// # Errors
    /// Removing the file failed.
    pub fn clear(&mut self) -> std::io::Result<()> {
        self.stats = UsageStats::default();
        match &self.path {
            Some(path) => UsageStats::clear(path),
            None => Ok(()),
        }
    }
}

// MARK: - Stats tab

/// Swift `StatsSettingsPane.emptyValueText`.
const EMPTY_VALUE_TEXT: &str = "—";

/// Swift `countText`: a grouped count, or a dash for zero.
fn count_text(value: i64) -> String {
    if value <= 0 {
        return EMPTY_VALUE_TEXT.to_owned();
    }
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// Swift `sizeText`.
fn size_text(bytes: i64) -> String {
    if bytes <= 0 {
        return EMPTY_VALUE_TEXT.to_owned();
    }
    format::size(bytes)
}

/// Swift `rateText`.
#[allow(clippy::cast_possible_truncation)]
fn rate_text(bytes_per_second: f64) -> String {
    if !bytes_per_second.is_finite() || bytes_per_second <= 0.0 {
        return EMPTY_VALUE_TEXT.to_owned();
    }
    // `as` saturates, like Swift's conversion for any realistic rate.
    format!("{}/s", format::size(bytes_per_second.round() as i64))
}

fn stat_rows(ui: &mut egui::Ui, id: &str, rows: &[(&str, String)]) {
    egui::Grid::new(id).num_columns(2).striped(true).show(ui, |ui| {
        for (title, value) in rows {
            ui.label(*title);
            ui.label(egui::RichText::new(value).weak().monospace());
            ui.end_row();
        }
    });
}

/// Draws the Stats tab. `is_scanning` picks the empty state's text.
pub fn show_stats_tab(ui: &mut egui::Ui, stats: &UsageStats, is_scanning: bool) {
    if stats.total_scans_run == 0 {
        // Swift `StatsEmptyState` (its Start First Scan button opens the
        // folder panel, which arrives with the native panels).
        ui.vertical_centered(|ui| {
            ui.add_space(20.0);
            if is_scanning {
                ui.spinner();
                ui.strong("Scan in progress");
                ui.weak("Stats will appear when your first scan finishes.");
            } else {
                ui.strong("No Stats Yet");
                ui.weak("Run your first scan to start building local usage stats.");
            }
            ui.add_space(20.0);
        });
        return;
    }

    // Swift `SpaceExploredHero`, without the counting animation.
    ui.weak("Space explored");
    ui.label(
        egui::RichText::new(size_text(stats.total_bytes_scanned))
            .size(28.0)
            .strong(),
    );
    ui.add_space(8.0);

    ui.strong("Scanning");
    stat_rows(
        ui,
        "stats-scanning",
        &[
            ("Scans run", count_text(stats.total_scans_run)),
            ("Largest scan", size_text(stats.largest_scan_bytes)),
            (
                "Average scan speed",
                rate_text(stats.average_scan_bytes_per_second()),
            ),
            (
                "Fastest scan speed",
                rate_text(stats.fastest_scan_bytes_per_second),
            ),
        ],
    );
    ui.add_space(6.0);
    ui.strong("Interaction");
    stat_rows(
        ui,
        "stats-interaction",
        &[(
            "Sunburst segments clicked",
            count_text(stats.sunburst_segments_clicked),
        )],
    );
    ui.add_space(6.0);
    ui.strong("Trash");
    stat_rows(
        ui,
        "stats-trash",
        &[
            ("Files moved to Trash", count_text(stats.files_deleted)),
            ("Folders moved to Trash", count_text(stats.folders_deleted)),
            ("Bytes moved to Trash", size_text(stats.bytes_moved_to_trash)),
            ("Largest trash move", size_text(stats.largest_trash_move_bytes)),
        ],
    );
}

#[cfg(test)]
mod tests {
    //! Port of `RadixCoreTests/AppUsageStatsStoreTests.swift`.

    use std::collections::HashMap;

    use radix_core::snapshot::{ScanTarget, SnapshotSpec};
    use radix_core::{DirectorySpec, RecordSpec, Timestamp};

    use super::*;

    fn temp_file(label: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "radix-usage-stats-{label}-{}-{}",
            std::process::id(),
            radix_core::snapshot::new_snapshot_id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        directory.join("usage-stats.json")
    }

    fn file(id: &str, name: &str, size: i64) -> FileNodeRecord {
        FileNodeRecord::new(RecordSpec {
            id: id.to_owned(),
            path: id.to_owned(),
            name: name.to_owned(),
            is_directory: false,
            allocated_size: size,
            logical_size: size,
            descendant_file_count: 1,
            ..RecordSpec::default()
        })
    }

    fn directory(id: &str, name: &str, children: &[&FileNodeRecord]) -> FileNodeRecord {
        FileNodeRecord::directory(
            DirectorySpec {
                id: id.to_owned(),
                path: id.to_owned(),
                name: name.to_owned(),
                last_modified: None,
                file_identity: None,
                link_count: 1,
                is_package: false,
                is_accessible: true,
            },
            children.iter().copied(),
        )
    }

    #[test]
    fn records_scan_interaction_and_trash_stats() {
        let first = file("/stats/first.bin", "first.bin", 100);
        let second = file("/stats/second.bin", "second.bin", 200);
        let nested = directory("/stats/folder/nested", "nested", &[&first]);
        let folder = directory("/stats/folder", "folder", &[&nested, &second]);
        let root = directory("/stats", "stats", &[&folder]);
        let children_by_id = HashMap::from([
            (root.id.clone(), vec![folder.clone()]),
            (folder.id.clone(), vec![nested.clone(), second.clone()]),
            (nested.id.clone(), vec![first.clone()]),
        ]);
        let store = FileTreeStore::from_children(root.clone(), &children_by_id);
        let snapshot = ScanSnapshot::new(SnapshotSpec::new(
            ScanTarget::from_path(&root.path, None, None),
            store.clone(),
            Timestamp::from_reference_seconds(10.0),
            Some(Timestamp::from_reference_seconds(14.0)),
            Vec::new(),
            true,
        ));

        let mut stats = UsageStats::default();
        stats.record_completed_scan(&snapshot);
        stats.record_sunburst_segment_click();
        stats.record_sunburst_segment_click();
        stats.record_trash_move(std::slice::from_ref(&folder), Some(&store));

        assert_eq!(stats.total_scans_run, 1);
        assert_eq!(stats.total_bytes_scanned, 300);
        assert_eq!(stats.largest_scan_bytes, 300);
        assert!((stats.total_scan_duration - 4.0).abs() < f64::EPSILON);
        assert!((stats.average_scan_bytes_per_second() - 75.0).abs() < f64::EPSILON);
        assert!((stats.fastest_scan_bytes_per_second - 75.0).abs() < f64::EPSILON);
        assert_eq!(stats.sunburst_segments_clicked, 2);
        assert_eq!(stats.files_deleted, 2);
        assert_eq!(stats.folders_deleted, 2);
        assert_eq!(stats.bytes_moved_to_trash, 300);
        assert_eq!(stats.largest_trash_move_bytes, 300);
        assert!(stats.last_updated_at.is_some());
    }

    #[test]
    fn incomplete_scans_are_not_recorded() {
        let root = directory("/partial", "partial", &[]);
        let snapshot = ScanSnapshot::new(SnapshotSpec::new(
            ScanTarget::from_path(&root.path, None, None),
            FileTreeStore::from_children(root.clone(), &HashMap::new()),
            Timestamp::from_reference_seconds(10.0),
            None,
            Vec::new(),
            false,
        ));
        let mut stats = UsageStats::default();
        stats.record_completed_scan(&snapshot);
        assert!(stats.is_empty());
    }

    #[test]
    fn records_direct_file_trash_move_as_deleted_file() {
        let item = file("/stats/file.bin", "file.bin", 128);

        let mut stats = UsageStats::default();
        stats.record_trash_move(&[item], None);

        assert_eq!(stats.files_deleted, 1);
        assert_eq!(stats.folders_deleted, 0);
        assert_eq!(stats.bytes_moved_to_trash, 128);
        assert_eq!(stats.largest_trash_move_bytes, 128);
    }

    #[test]
    fn store_round_trips_and_clears_stats() {
        let path = temp_file("round-trip");
        let stats = UsageStats {
            total_scans_run: 3,
            total_bytes_scanned: 1024,
            sunburst_segments_clicked: 9,
            ..UsageStats::default()
        };
        stats.save(&path).unwrap();
        assert_eq!(UsageStats::load(&path), stats);

        UsageStats::clear(&path).unwrap();
        assert_eq!(UsageStats::load(&path), UsageStats::default());
        // Clearing what is already gone is fine.
        UsageStats::clear(&path).unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn store_clears_previous_data_when_stats_cannot_be_encoded() {
        for value in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
            let path = temp_file("non-finite");
            let mut stats = UsageStats {
                total_scans_run: 3,
                ..UsageStats::default()
            };
            stats.save(&path).unwrap();
            assert_eq!(UsageStats::load(&path), stats);
            assert!(path.exists());

            stats.total_scan_duration = value;
            stats.save(&path).unwrap();

            assert!(!path.exists());
            assert_eq!(UsageStats::load(&path), UsageStats::default());
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    #[test]
    fn missing_fields_default_to_zero_and_swift_keys_decode() {
        let stats: UsageStats =
            serde_json::from_str(r#"{"totalScansRun":1,"filesDeleted":2,"bytesMovedToTrash":300}"#).unwrap();
        assert_eq!(stats.total_scans_run, 1);
        assert_eq!(stats.files_deleted, 2);
        assert_eq!(stats.folders_deleted, 0);
        assert_eq!(stats.bytes_moved_to_trash, 300);
    }

    #[test]
    fn invalid_data_falls_back_to_empty() {
        let path = temp_file("invalid");
        std::fs::write(&path, b"not-json").unwrap();
        assert_eq!(UsageStats::load(&path), UsageStats::default());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn updates_save_only_changes_and_clear_empties() {
        let path = temp_file("store");
        let mut store = UsageStatsStore {
            stats: UsageStats {
                sunburst_segments_clicked: 4,
                ..UsageStats::default()
            },
            path: Some(path.clone()),
        };
        store.update(|_| {}).unwrap();
        assert!(!path.exists());

        store.update(UsageStats::record_sunburst_segment_click).unwrap();
        assert_eq!(store.stats().sunburst_segments_clicked, 5);
        assert_eq!(UsageStats::load(&path).sunburst_segments_clicked, 5);

        store.clear().unwrap();
        assert!(store.stats().is_empty());
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn stat_texts_match_swift() {
        assert_eq!(count_text(0), "—");
        assert_eq!(count_text(7), "7");
        assert_eq!(count_text(1_234), "1,234");
        assert_eq!(count_text(1_234_567), "1,234,567");
        assert_eq!(count_text(123_456), "123,456");
        assert_eq!(size_text(0), "—");
        assert_eq!(rate_text(f64::NAN), "—");
        assert_eq!(rate_text(0.0), "—");
        assert!(rate_text(75.0).ends_with("/s"));
    }
}
