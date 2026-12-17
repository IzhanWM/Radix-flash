//! The Settings window (Swift `SettingsView`): Scanning, Disk Maps, Stats
//! and General. Changes are saved at once; scan options apply from the next scan.

use eframe::egui;
use radix_core::exclusion::COMMON_PRESET_PATTERNS;

use crate::prefs::{Appearance, Preferences, ScanSettings};
use crate::usage_stats::{UsageStatsStore, show_stats_tab};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Scanning,
    DiskMaps,
    Stats,
    General,
}

/// What a reset button is asking to confirm (Swift `SettingsResetAction`,
/// without Clear Recent Scans).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResetAction {
    Settings,
    Stats,
}

#[derive(Debug, Default)]
pub struct SettingsWindow {
    pub is_open: bool,
    tab: Tab,
    new_pattern: String,
    confirming_reset: Option<ResetAction>,
    /// Why resetting the stats failed.
    reset_error: Option<String>,
    /// The snapshot folder being typed, applied when the field loses focus.
    autosave_folder_text: String,
    autosave_error: Option<String>,
    /// Set by Show Welcome Screen; the app takes it and opens the welcome
    /// screen (Swift `presentOnboarding`).
    pub show_welcome_requested: bool,
}

/// Where autosave starts when it is turned on (Swift asks with a folder
/// panel; that arrives with the native panels in M7).
fn default_snapshot_folder() -> String {
    std::env::home_dir().map_or_else(
        || "/".to_owned(),
        |home| home.join("Desktop").display().to_string(),
    )
}

/// Swift `SettingsToggle`: a switch with a line of explanation.
fn toggle(ui: &mut egui::Ui, value: &mut bool, title: &str, detail: &str) -> bool {
    let changed = ui.checkbox(value, title).changed();
    ui.indent(title, |ui| {
        ui.label(egui::RichText::new(detail).small().weak());
    });
    ui.add_space(4.0);
    changed
}

impl SettingsWindow {
    /// Draws the window; `true` when a setting changed. The Stats tab shows
    /// `usage`, and Reset Stats clears it.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        preferences: &mut Preferences,
        usage: &mut UsageStatsStore,
        is_scanning: bool,
    ) -> bool {
        if !self.is_open {
            return false;
        }
        let mut open = true;
        let mut changed = false;
        egui::Window::new("Settings")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .default_width(460.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.tab, Tab::Scanning, "Scanning");
                    ui.selectable_value(&mut self.tab, Tab::DiskMaps, "Disk Maps");
                    ui.selectable_value(&mut self.tab, Tab::Stats, "Stats");
                    ui.selectable_value(&mut self.tab, Tab::General, "General");
                });
                ui.separator();
                changed = match self.tab {
                    Tab::Scanning => self.scanning(ui, &mut preferences.scan),
                    Tab::DiskMaps => Self::disk_maps(ui, &mut preferences.scan),
                    Tab::Stats => {
                        show_stats_tab(ui, usage.stats(), is_scanning);
                        false
                    }
                    Tab::General => self.general(ui, preferences, usage),
                };
            });
        if !open {
            self.is_open = false;
        }
        changed
    }

    fn scanning(&mut self, ui: &mut egui::Ui, scan: &mut ScanSettings) -> bool {
        let mut changed = false;
        ui.strong("Scan Options");
        changed |= toggle(
            ui,
            &mut scan.include_hidden_files,
            "Include hidden files",
            "Include dotfiles and hidden folders. Volume scans always include them.",
        );
        changed |= toggle(
            ui,
            &mut scan.expand_packages,
            "Expand packages",
            "Explore app bundles and other packages as folders.",
        );
        changed |= toggle(
            ui,
            &mut scan.summarize_large_folders,
            "Summarize large folders",
            "Group folders with thousands of tiny files.",
        );
        ui.add_space(6.0);
        ui.strong("Snapshots");
        let mut autosaves = scan.snapshot_autosave_folder.is_some();
        if toggle(
            ui,
            &mut autosaves,
            "Save a snapshot after each scan",
            "Partial rescans and automatic refreshes are skipped.",
        ) {
            scan.snapshot_autosave_folder = autosaves.then(default_snapshot_folder);
            self.autosave_folder_text = scan.snapshot_autosave_folder.clone().unwrap_or_default();
            self.autosave_error = None;
            changed = true;
        }
        if let Some(folder) = scan.snapshot_autosave_folder.clone() {
            changed |= ui
                .checkbox(&mut scan.autosave_volumes_only, "Only save volume scans")
                .changed();
            if self.autosave_folder_text.is_empty() {
                self.autosave_folder_text.clone_from(&folder);
            }
            ui.horizontal(|ui| {
                ui.label("Folder");
                let field =
                    ui.add(egui::TextEdit::singleline(&mut self.autosave_folder_text).desired_width(300.0));
                if field.lost_focus() {
                    let entered = self.autosave_folder_text.trim().to_owned();
                    if entered != folder {
                        if std::path::Path::new(&entered).is_dir() {
                            scan.snapshot_autosave_folder = Some(entered);
                            self.autosave_error = None;
                            changed = true;
                        } else {
                            self.autosave_error = Some(format!("The folder “{entered}” does not exist."));
                        }
                    }
                }
            });
            if let Some(error) = &self.autosave_error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
        }

        ui.add_space(6.0);
        ui.strong("Exclusions");
        changed |= toggle(
            ui,
            &mut scan.use_exclusions,
            "Use exclusions",
            "Skip matching files and folders when scanning.",
        );
        // Swift `ExclusionPatternsEditor`.
        ui.add_enabled_ui(scan.use_exclusions, |ui| {
            let mut removed = None;
            for (index, pattern) in scan.exclusion_patterns.iter().enumerate() {
                ui.horizontal(|ui| {
                    if ui.small_button("−").on_hover_text("Remove Pattern").clicked() {
                        removed = Some(index);
                    }
                    ui.monospace(pattern);
                });
            }
            if let Some(index) = removed {
                scan.exclusion_patterns.remove(index);
                changed = true;
            }
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_pattern)
                        .hint_text("Pattern, such as node_modules"),
                );
                let pattern = self.new_pattern.trim().to_owned();
                if ui
                    .add_enabled(!pattern.is_empty(), egui::Button::new("Add Pattern"))
                    .clicked()
                    && !scan.exclusion_patterns.contains(&pattern)
                {
                    scan.exclusion_patterns.push(pattern);
                    self.new_pattern.clear();
                    changed = true;
                }
            });
            if ui.small_button("Restore Common Patterns").clicked() {
                scan.exclusion_patterns = COMMON_PRESET_PATTERNS
                    .iter()
                    .map(|pattern| (*pattern).to_owned())
                    .collect();
                changed = true;
            }
        });
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new("Scan options apply to the next scan.")
                .small()
                .weak(),
        );
        changed
    }

    fn disk_maps(ui: &mut egui::Ui, scan: &mut ScanSettings) -> bool {
        let mut changed = false;
        ui.strong("Display");
        egui::ComboBox::from_label("Detail depth")
            .selected_text(format!("{} levels", scan.max_rendered_depth))
            .show_ui(ui, |ui| {
                for depth in 3..=10 {
                    changed |= ui
                        .selectable_value(&mut scan.max_rendered_depth, depth, format!("{depth} levels"))
                        .changed();
                }
            });
        ui.add_space(4.0);
        changed |= ui
            .checkbox(&mut scan.show_free_space, "Show free space in volume scans")
            .changed();
        changed
    }

    fn general(
        &mut self,
        ui: &mut egui::Ui,
        preferences: &mut Preferences,
        usage: &mut UsageStatsStore,
    ) -> bool {
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.label("Appearance");
            for (value, title) in [
                (Appearance::System, "System"),
                (Appearance::Light, "Light"),
                (Appearance::Dark, "Dark"),
            ] {
                changed |= ui
                    .selectable_value(&mut preferences.appearance, value, title)
                    .changed();
            }
        });
        ui.add_space(10.0);
        ui.strong("File Cleanup");
        changed |= toggle(
            ui,
            &mut preferences.read_only_mode,
            "Read-only mode",
            "Disable file cleanup actions while browsing.",
        );
        ui.add_space(6.0);
        ui.strong("Welcome");
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label("Get to know Radix");
                ui.label(
                    egui::RichText::new("Revisit the welcome screen and guided tour.")
                        .small()
                        .weak(),
                );
            });
            ui.add_space(12.0);
            if ui.button("Show Welcome Screen").clicked() {
                self.show_welcome_requested = true;
            }
        });
        ui.add_space(10.0);
        match self.confirming_reset {
            Some(ResetAction::Settings) => {
                ui.label("Reset all settings to their defaults? Recent scans and stats are kept.");
                ui.horizontal(|ui| {
                    if ui.button("Reset Settings").clicked() {
                        preferences.scan = ScanSettings::default();
                        self.autosave_folder_text.clear();
                        self.autosave_error = None;
                        preferences.appearance = Appearance::default();
                        // Swift `restoreDefaultPreferences` turns read-only
                        // mode off too.
                        preferences.read_only_mode = false;
                        self.confirming_reset = None;
                        changed = true;
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirming_reset = None;
                    }
                });
            }
            Some(ResetAction::Stats) => {
                // Swift's Reset Stats alert.
                ui.strong("Reset stats?");
                ui.label(
                    "Clears the aggregate usage stats stored on this computer. Preferences and recent scans are kept.",
                );
                ui.horizontal(|ui| {
                    if ui.button("Reset Stats").clicked() {
                        self.reset_error = usage
                            .clear()
                            .err()
                            .map(|error| format!("Could not reset stats: {error}"));
                        self.confirming_reset = None;
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirming_reset = None;
                    }
                });
            }
            None => {
                if ui
                    .add_enabled(!usage.stats().is_empty(), egui::Button::new("Reset Stats…"))
                    .clicked()
                {
                    self.reset_error = None;
                    self.confirming_reset = Some(ResetAction::Stats);
                }
                if ui.button("Reset Settings…").clicked() {
                    self.confirming_reset = Some(ResetAction::Settings);
                }
            }
        }
        if let Some(error) = &self.reset_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        changed
    }
}

/// egui's theme for the appearance setting.
#[must_use]
pub const fn theme_preference(appearance: Appearance) -> egui::ThemePreference {
    match appearance {
        Appearance::System => egui::ThemePreference::System,
        Appearance::Light => egui::ThemePreference::Light,
        Appearance::Dark => egui::ThemePreference::Dark,
    }
}
