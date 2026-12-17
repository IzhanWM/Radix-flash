//! Export and import of `.radixscan` snapshots (Swift
//! `ScanArchiveService` behind File > Export Snapshot… and Import
//! Snapshot…). The work runs on a background thread; a small sheet asks
//! for the path until M7 brings the native save and open panels.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;

use eframe::egui;
use radix_archive::{
    FILE_EXTENSION, ScanArchiveError, ScanArchiveExportOptions, ScanArchiveProgress, ScanArchiveService,
    default_export_file_name,
};
use radix_core::Cancelled;
use radix_core::snapshot::ScanSnapshot;

/// How an archive operation ended.
#[derive(Debug)]
pub enum ArchiveOutcome {
    Exported(PathBuf),
    Imported(Box<ScanSnapshot>),
    Cancelled,
    Failed(String),
}

#[derive(Debug)]
enum Update {
    Progress(ScanArchiveProgress),
    Finished(ArchiveOutcome),
}

#[derive(Debug)]
struct Running {
    cancel: Arc<AtomicBool>,
    receiver: Receiver<Update>,
    thread: Option<JoinHandle<()>>,
    /// "Exporting…" or "Importing…".
    title: &'static str,
}

/// One archive operation at a time, on a worker thread.
#[derive(Debug, Default)]
pub struct ArchiveController {
    running: Option<Running>,
    progress: Option<ScanArchiveProgress>,
}

fn outcome<T>(
    result: Result<T, ScanArchiveError>,
    success: impl FnOnce(T) -> ArchiveOutcome,
) -> ArchiveOutcome {
    match result {
        Ok(value) => success(value),
        Err(ScanArchiveError::Cancelled) => ArchiveOutcome::Cancelled,
        Err(error) => ArchiveOutcome::Failed(error.to_string()),
    }
}

impl ArchiveController {
    #[must_use]
    pub const fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// Writes `snapshot` to `destination`, keeping any existing package
    /// (a ` (n)` suffix is added instead).
    pub fn export(
        &mut self,
        snapshot: Arc<ScanSnapshot>,
        destination: PathBuf,
        notify: impl Fn() + Send + Sync + 'static,
    ) {
        self.launch("Exporting Snapshot…", notify, move |report, check| {
            let options = ScanArchiveExportOptions {
                app_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                keep_both: true,
                ..ScanArchiveExportOptions::default()
            };
            let result =
                ScanArchiveService::new().export(&snapshot, &destination, &options, Some(report), check);
            outcome(result, |exported| ArchiveOutcome::Exported(exported.archive_path))
        });
    }

    /// Reads the package at `source` into a snapshot.
    pub fn import(&mut self, source: PathBuf, notify: impl Fn() + Send + Sync + 'static) {
        self.launch("Importing Snapshot…", notify, move |report, check| {
            let result = ScanArchiveService::new().import_snapshot(&source, Some(report), check);
            outcome(result, |imported| {
                ArchiveOutcome::Imported(Box::new(imported.snapshot))
            })
        });
    }

    fn launch(
        &mut self,
        title: &'static str,
        notify: impl Fn() + Send + Sync + 'static,
        work: impl FnOnce(
            &mut dyn FnMut(&ScanArchiveProgress),
            &mut dyn FnMut() -> Result<(), Cancelled>,
        ) -> ArchiveOutcome
        + Send
        + 'static,
    ) {
        if self.running.is_some() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel();
        let thread_cancel = Arc::clone(&cancel);
        let thread = std::thread::Builder::new()
            .name("radix-archive".to_owned())
            .spawn(move || {
                let progress_sender = sender.clone();
                let mut report = |progress: &ScanArchiveProgress| {
                    let _ = progress_sender.send(Update::Progress(progress.clone()));
                    notify();
                };
                let mut check = || {
                    if thread_cancel.load(Ordering::Relaxed) {
                        Err(Cancelled)
                    } else {
                        Ok(())
                    }
                };
                let finished = work(&mut report, &mut check);
                let _ = sender.send(Update::Finished(finished));
                notify();
            })
            .expect("spawning the archive thread");
        self.progress = None;
        self.running = Some(Running {
            cancel,
            receiver,
            thread: Some(thread),
            title,
        });
    }

    pub fn cancel(&self) {
        if let Some(running) = &self.running {
            running.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Takes the updates that arrived; the outcome once the work ends.
    pub fn poll(&mut self) -> Option<ArchiveOutcome> {
        let running = self.running.as_mut()?;
        let mut finished = None;
        while let Ok(update) = running.receiver.try_recv() {
            match update {
                Update::Progress(progress) => self.progress = Some(progress),
                Update::Finished(outcome) => finished = Some(outcome),
            }
        }
        let outcome = finished?;
        if let Some(thread) = running.thread.take() {
            let _ = thread.join();
        }
        self.running = None;
        self.progress = None;
        Some(outcome)
    }

    /// A progress window while an operation runs, with Stop.
    pub fn show_progress(&self, ctx: &egui::Context) {
        let Some(running) = &self.running else { return };
        egui::Modal::new(egui::Id::unique("archive-progress")).show(ctx, |ui| {
            ui.set_width(360.0);
            ui.heading(running.title);
            ui.add_space(6.0);
            let (fraction, message) = self.progress.as_ref().map_or((None, ""), |progress| {
                (progress.fraction_completed(), progress.message.as_str())
            });
            #[allow(clippy::cast_possible_truncation)]
            let bar = match fraction {
                Some(fraction) => egui::ProgressBar::new(fraction as f32).show_percentage(),
                None => egui::ProgressBar::new(0.0).animate(true),
            };
            ui.add(bar.text(message));
            ui.add_space(8.0);
            if ui.button("Stop").clicked() {
                running.cancel.store(true, Ordering::Relaxed);
            }
        });
    }
}

/// Which sheet is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SheetKind {
    Export,
    Import,
}

/// What the path sheet asks the app to do.
#[derive(Debug, PartialEq, Eq)]
pub enum ArchiveRequest {
    Export(PathBuf),
    Import(PathBuf),
}

/// The path sheet for Export Snapshot… and Import Snapshot….
#[derive(Debug, Default)]
pub struct ArchiveSheet {
    open: Option<SheetKind>,
    path: String,
    error: Option<String>,
    focus: bool,
}

/// The local time zone's offset from UTC in seconds, now.
pub fn local_utc_offset_seconds() -> i64 {
    let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return 0;
    };
    let Ok(time) = libc::time_t::try_from(now.as_secs()) else {
        return 0;
    };
    // SAFETY: `libc::tm` is plain data (integers and a nullable pointer),
    // so all zero bytes is a valid value.
    let mut fields: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are to live locals for the duration of the
    // call; `localtime_r` writes only into `fields`.
    let result = unsafe { libc::localtime_r(&raw const time, &raw mut fields) };
    if result.is_null() {
        0
    } else {
        i64::from(fields.tm_gmtoff)
    }
}

/// `~/Desktop/<Swift default name>.radixscan`.
fn default_export_path(snapshot: &ScanSnapshot) -> String {
    let folder = std::env::home_dir().map_or_else(|| PathBuf::from("/"), |home| home.join("Desktop"));
    let name = default_export_file_name(snapshot, radix_core::snapshot::now(), local_utc_offset_seconds());
    folder
        .join(format!("{name}.{FILE_EXTENSION}"))
        .display()
        .to_string()
}

/// Why `path` cannot be used, if it cannot.
fn path_problem(kind: SheetKind, path: &Path) -> Option<String> {
    let has_extension = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case(FILE_EXTENSION));
    if !path.is_absolute() {
        return Some("Enter a full path, starting with /.".to_owned());
    }
    if !has_extension {
        return Some(format!("The file name must end in .{FILE_EXTENSION}."));
    }
    match kind {
        SheetKind::Export => path
            .parent()
            .filter(|parent| !parent.is_dir())
            .map(|parent| format!("The folder {} does not exist.", parent.display())),
        SheetKind::Import => (!path.exists()).then(|| format!("Nothing exists at {}.", path.display())),
    }
}

impl ArchiveSheet {
    pub fn open_export(&mut self, snapshot: &ScanSnapshot) {
        self.open = Some(SheetKind::Export);
        self.path = default_export_path(snapshot);
        self.error = None;
        self.focus = true;
    }

    pub fn open_import(&mut self) {
        self.open = Some(SheetKind::Import);
        if !self.path.ends_with(FILE_EXTENSION) {
            self.path = std::env::home_dir()
                .map(|home| format!("{}/", home.join("Desktop").display()))
                .unwrap_or_default();
        }
        self.error = None;
        self.focus = true;
    }

    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Shows a failure in the sheet (reopening it) after the work ended.
    pub fn show_failure(&mut self, import: bool, message: String) {
        self.open = Some(if import {
            SheetKind::Import
        } else {
            SheetKind::Export
        });
        self.error = Some(message);
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Option<ArchiveRequest> {
        let kind = self.open?;
        let (title, action) = match kind {
            SheetKind::Export => ("Export Snapshot", "Export"),
            SheetKind::Import => ("Import Snapshot", "Import"),
        };
        let mut submitted = false;
        let mut cancelled = false;
        egui::Modal::new(egui::Id::unique("archive-sheet")).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.heading(title);
            ui.add_space(6.0);
            let field = ui.add(egui::TextEdit::singleline(&mut self.path).desired_width(f32::INFINITY));
            if self.focus {
                field.request_focus();
                self.focus = false;
            }
            if field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                submitted = true;
            }
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button(action).clicked() {
                    submitted = true;
                }
                if ui.button("Cancel").clicked() {
                    cancelled = true;
                }
            });
        });
        if cancelled || ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.open = None;
            return None;
        }
        if !submitted {
            return None;
        }
        let path = PathBuf::from(self.path.trim());
        if let Some(problem) = path_problem(kind, &path) {
            self.error = Some(problem);
            return None;
        }
        self.open = None;
        Some(match kind {
            SheetKind::Export => ArchiveRequest::Export(path),
            SheetKind::Import => ArchiveRequest::Import(path),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_must_be_absolute_packages_in_existing_folders() {
        let temp = std::env::temp_dir();
        let good = temp.join(format!("snapshot.{FILE_EXTENSION}"));
        assert_eq!(path_problem(SheetKind::Export, &good), None);
        assert!(path_problem(SheetKind::Export, Path::new("relative.radixscan")).is_some());
        assert!(path_problem(SheetKind::Export, &temp.join("snapshot.zip")).is_some());
        assert!(path_problem(SheetKind::Export, &temp.join("missing-folder/a.radixscan")).is_some());
        assert!(path_problem(SheetKind::Import, &temp.join("missing.radixscan")).is_some());
    }
}
