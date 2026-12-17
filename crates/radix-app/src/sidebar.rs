//! The sidebar (Swift `SidebarView` and `SidebarModel`): Smart Locations
//! and Recent Scans; choosing one scans it.

use std::path::Path;

use eframe::egui;
use radix_core::format;
use radix_core::snapshot::{ScanTarget, ScanTargetKind};
use radix_fs::FileSystem;
use radix_scan::engine::default_mounted_file_systems;

use crate::discard_pile::PileDrag;
use crate::prefs::StoredTarget;

/// What the user did in the sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidebarAction {
    Scan(ScanTarget),
    RemoveRecent(String),
    ReviewPile,
    /// Items dropped on the Discard Pile button.
    AddToPile(Vec<String>),
}

/// A row: the target and its subtitle (path, or a volume's free space).
#[derive(Clone, Debug)]
struct Row {
    target: ScanTarget,
    subtitle: String,
}

#[derive(Debug, Default)]
pub struct Sidebar {
    smart: Vec<Row>,
}

/// Swift `SystemIntegration.defaultTargets()`: the startup disk, the home
/// folder and its standard folders that exist, Applications, then other
/// mounted volumes.
fn smart_targets() -> Vec<ScanTarget> {
    let mut targets = vec![ScanTarget::from_path("/", Some(ScanTargetKind::Volume), None)];
    if let Some(home) = std::env::home_dir() {
        targets.push(ScanTarget::from_path(
            &home.to_string_lossy(),
            Some(ScanTargetKind::Folder),
            None,
        ));
        for name in ["Desktop", "Documents", "Downloads", "Library"] {
            let path = home.join(name);
            if path.is_dir() {
                targets.push(ScanTarget::from_path(
                    &path.to_string_lossy(),
                    Some(ScanTargetKind::Folder),
                    None,
                ));
            }
        }
    }
    if Path::new("/Applications").is_dir() {
        targets.push(ScanTarget::from_path(
            "/Applications",
            Some(ScanTargetKind::Folder),
            None,
        ));
    }
    // Other volumes: what macOS shows in /Volumes (removable media and disk
    // images elsewhere), not the startup volume's internal mounts.
    for mount in default_mounted_file_systems() {
        let path = mount.mount_path;
        let is_user_volume = ["/Volumes/", "/media/", "/mnt/", "/run/media/"]
            .iter()
            .any(|prefix| path.starts_with(prefix));
        if is_user_volume && !targets.iter().any(|target| target.path == path) {
            targets.push(ScanTarget::from_path(&path, Some(ScanTargetKind::Volume), None));
        }
    }
    targets
}

/// Swift `capacityDescription(totalCapacity:freeCapacity:availableCapacityForImportantUsage:)`.
fn capacity_description(path: &str) -> Option<String> {
    #[cfg(target_os = "macos")]
    let capacity = radix_fs::macos::MacFileSystem.volume_capacity(path).ok()?;
    #[cfg(not(target_os = "macos"))]
    let capacity = radix_fs::posix::PosixFileSystem.volume_capacity(path).ok()?;
    Some(format!(
        "{} free of {}",
        format::size(capacity.available),
        format::size(capacity.total)
    ))
}

fn row(target: ScanTarget) -> Row {
    let subtitle = if target.kind == ScanTargetKind::Volume {
        capacity_description(&target.path).unwrap_or_else(|| target.path.clone())
    } else {
        target.path.clone()
    };
    Row { target, subtitle }
}

impl Sidebar {
    #[must_use]
    pub fn new() -> Self {
        Self {
            smart: smart_targets().into_iter().map(row).collect(),
        }
    }

    /// Draws the sidebar; `active_path` is the scanned target's path.
    pub fn show(
        &self,
        ui: &mut egui::Ui,
        recent: &[StoredTarget],
        active_path: Option<&str>,
        pile_summary: Option<Option<String>>,
    ) -> Option<SidebarAction> {
        let mut action = None;
        // Swift `DiscardPileSidebarButton`, shown once there is a scan.
        if let Some(summary) = pile_summary {
            egui::Panel::bottom("discard-pile").show(ui, |ui| {
                ui.add_space(6.0);
                let subtitle = summary.unwrap_or_else(|| "Empty".to_owned());
                let text = format!("Discard Pile\n{subtitle}");
                let button = egui::Button::new(text).min_size(egui::vec2(ui.available_width(), 40.0));
                let response = ui.add(button).on_hover_text("Review the Discard Pile");
                if response.clicked() {
                    action = Some(SidebarAction::ReviewPile);
                }
                // Dragged table rows drop here.
                if response.dnd_hover_payload::<PileDrag>().is_some() {
                    ui.painter().rect_stroke(
                        response.rect,
                        6.0,
                        egui::Stroke::new(2.0, ui.visuals().selection.stroke.color),
                        egui::StrokeKind::Inside,
                    );
                }
                if let Some(drag) = response.dnd_release_payload::<PileDrag>() {
                    action = Some(SidebarAction::AddToPile(drag.0.clone()));
                }
                ui.add_space(6.0);
            });
        }
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.add_space(6.0);
            ui.label(egui::RichText::new("Smart Locations").small().strong().weak());
            for row in &self.smart {
                if Self::target_row(ui, row, active_path).clicked() {
                    action = Some(SidebarAction::Scan(row.target.clone()));
                }
            }
            // Swift hides recents that are already Smart Locations.
            let recent_rows: Vec<Row> = recent
                .iter()
                .filter(|stored| !self.smart.iter().any(|row| row.target.path == stored.path))
                .map(|stored| row(stored.target()))
                .collect();
            if !recent_rows.is_empty() {
                ui.add_space(10.0);
                ui.label(egui::RichText::new("Recent Scans").small().strong().weak());
                for row in &recent_rows {
                    let response = Self::target_row(ui, row, active_path);
                    if response.clicked() {
                        action = Some(SidebarAction::Scan(row.target.clone()));
                    }
                    response.context_menu(|ui| {
                        if ui.button("Remove from Recent Scans").clicked() {
                            action = Some(SidebarAction::RemoveRecent(row.target.path.clone()));
                            ui.close();
                        }
                    });
                }
            }
        });
        action
    }

    /// A selectable row: the name over a dimmed subtitle, each truncated
    /// on one line.
    fn target_row(ui: &mut egui::Ui, row: &Row, active_path: Option<&str>) -> egui::Response {
        let is_active = active_path == Some(row.target.path.as_str());
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 38.0), egui::Sense::click());
        if ui.is_rect_visible(rect) {
            let visuals = ui.visuals();
            if is_active {
                ui.painter().rect_filled(rect, 6.0, visuals.selection.bg_fill);
            } else if response.hovered() {
                ui.painter()
                    .rect_filled(rect, 6.0, visuals.widgets.hovered.weak_bg_fill);
            }
            let text_color = if is_active {
                visuals.selection.stroke.color
            } else {
                visuals.strong_text_color()
            };
            let width = rect.width() - 16.0;
            let line = |text: &str, size: f32, color: egui::Color32| {
                let mut job = egui::text::LayoutJob::single_section(
                    text.to_owned(),
                    egui::TextFormat::simple(egui::FontId::proportional(size), color),
                );
                job.wrap = egui::text::TextWrapping::truncate_at_width(width);
                ui.fonts_mut(|fonts| fonts.layout_job(job))
            };
            let name = line(&row.target.display_name, 13.0, text_color);
            let subtitle = line(&row.subtitle, 10.5, visuals.weak_text_color());
            let painter = ui.painter();
            painter.galley(rect.min + egui::vec2(8.0, 4.0), name, text_color);
            painter.galley(
                rect.min + egui::vec2(8.0, 21.0),
                subtitle,
                visuals.weak_text_color(),
            );
        }
        response.on_hover_text(&row.target.path)
    }
}
