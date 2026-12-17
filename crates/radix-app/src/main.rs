//! Radix Flash app entry point.
//!
//!     radix-flash [PATH]
//!
//! With a path, scanning starts at launch.

mod app;
mod archive;
mod build_info;
mod chart_view;
mod comparison;
mod discard_pile;
mod file_table;
mod go_to_path;
mod inspector;
mod menus;
mod onboarding;
mod prefs;
mod scan;
mod scan_cache;
mod selection;
mod settings;
mod sidebar;
mod usage_stats;

use eframe::egui;

const APP_NAME: &str = "Radix Flash";

fn main() -> eframe::Result {
    // Sizes, dates and percentages in the user's locale (Foundation on macOS).
    radix_platform::install_formatting();
    let initial_path = std::env::args().nth(1);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(APP_NAME)
            // Same window sizes as the Swift app's main window.
            .with_inner_size([1480.0, 820.0])
            .with_min_inner_size([1180.0, 620.0]),
        ..Default::default()
    };
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |creation| Ok(Box::new(app::RadixApp::new(creation, initial_path)))),
    )
}
