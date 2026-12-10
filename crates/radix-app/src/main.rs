//! Radix Flash app entry point.
//!
//! M0 shell: an eframe window on the wgpu renderer that reports how the
//! running binary was built (architecture, CPU tuning) and which GPU backend
//! it got. It is the first thing to launch on both reference Macs to confirm
//! the universal binary's slices run natively on Metal.

mod build_info;

use eframe::egui;

const APP_NAME: &str = "Radix Flash";

fn main() -> eframe::Result {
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
        Box::new(|creation| Ok(Box::new(ShellApp::new(creation)))),
    )
}

#[derive(Debug)]
struct ShellApp {
    renderer: String,
}

impl ShellApp {
    fn new(creation: &eframe::CreationContext<'_>) -> Self {
        let renderer = creation.wgpu_render_state.as_ref().map_or_else(
            || "unknown".to_owned(),
            |state| {
                let info = state.adapter.get_info();
                format!("{} ({:?})", info.name, info.backend)
            },
        );
        Self { renderer }
    }
}

impl eframe::App for ShellApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading(APP_NAME);
            ui.label("Rust rewrite: milestone M0 shell");
            ui.add_space(12.0);
            egui::Grid::new("build-info")
                .num_columns(2)
                .spacing([24.0, 6.0])
                .striped(true)
                .show(ui, |ui| {
                    for (label, value) in build_info::rows(&self.renderer) {
                        ui.label(label);
                        ui.monospace(value);
                        ui.end_row();
                    }
                });
        });
    }
}
