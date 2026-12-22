//! Runs a scan on a background thread and hands its progress and result
//! to the UI, which polls once per frame.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;

use radix_core::Cancelled;
use radix_core::progress::ScanMetrics;
use radix_core::snapshot::{ScanOptions, ScanSnapshot, ScanTarget};
use radix_scan::ScanError;
use radix_scan::engine::{
    ScanDirectoryMaterialization, ScanEngine, ScanProgressEvent, default_mounted_file_systems,
};
use radix_scan::incremental::IncrementalScanService;
use radix_scan::summary::SharedCancellationCheck;

/// What a running scan reports.
#[derive(Debug)]
enum Update {
    Progress(Box<ScanMetrics>),
    Finished(Result<Box<ScanSnapshot>, String>),
}

/// How a scan ended.
#[derive(Debug)]
pub enum ScanOutcome {
    Finished(Box<ScanSnapshot>),
    Cancelled,
    Failed(String),
}

/// One scan at a time, run on a worker thread.
#[derive(Debug, Default)]
pub struct ScanController {
    running: Option<RunningScan>,
    progress: Option<ScanMetrics>,
}

#[derive(Debug)]
struct RunningScan {
    cancel: Arc<AtomicBool>,
    receiver: Receiver<Update>,
    thread: Option<JoinHandle<()>>,
}

/// The target for a folder or volume path, with mount points resolved.
#[must_use]
pub fn scan_target(path: &str) -> ScanTarget {
    let mounts: Vec<String> = default_mounted_file_systems()
        .into_iter()
        .map(|mount| mount.mount_path)
        .collect();
    ScanTarget::from_path(path, None, Some(&mounts))
}

impl ScanController {
    /// Starts scanning `target`, cancelling any running scan. `notify` is
    /// called on the scan thread after each update (egui's repaint request).
    pub fn start(
        &mut self,
        target: ScanTarget,
        options: ScanOptions,
        notify: impl Fn() + Send + Sync + 'static,
    ) {
        self.spawn(
            move |events, check| {
                // The service records the event checkpoint that a later
                // rescan replays from.
                scan_service().scan(
                    &target,
                    &options,
                    ScanDirectoryMaterialization::Automatic,
                    events,
                    &check,
                )
            },
            notify,
        );
    }

    /// Starts scanning `target`, a folder inside the scan of
    /// `behavior_target`, with that scan's namespace behavior (Swift
    /// `scanSubtree`).
    pub fn start_preserving(
        &mut self,
        target: ScanTarget,
        options: ScanOptions,
        behavior_target: ScanTarget,
        notify: impl Fn() + Send + Sync + 'static,
    ) {
        self.spawn(
            move |events, check| {
                platform_engine().scan_preserving(
                    &target,
                    &options,
                    &behavior_target,
                    ScanDirectoryMaterialization::Automatic,
                    events,
                    move || check(),
                )
            },
            notify,
        );
    }

    /// Scans `target` again from `baseline` through the incremental scan
    /// service (Swift `ScanCoordinator.startScan` with a baseline): changed
    /// folders are relisted and unchanged ones reused where the event
    /// history allows, and everything else falls back to a full scan that
    /// keeps the baseline's expanded folders.
    pub fn start_rescan(
        &mut self,
        target: ScanTarget,
        options: ScanOptions,
        baseline: Arc<ScanSnapshot>,
        notify: impl Fn() + Send + Sync + 'static,
    ) {
        self.spawn(
            move |events, check| {
                let no_relists: &[&str] = &[];
                scan_service().rescan(&target, &options, &baseline, no_relists, events, &check)
            },
            notify,
        );
    }

    /// Runs `job` on a scan thread, forwarding its progress. `job` gets the
    /// event sink and the cancellation check.
    fn spawn(
        &mut self,
        job: impl FnOnce(
            &mut dyn FnMut(ScanProgressEvent),
            SharedCancellationCheck,
        ) -> Result<ScanSnapshot, ScanError>
        + Send
        + 'static,
        notify: impl Fn() + Send + Sync + 'static,
    ) {
        self.cancel();
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel();
        let thread_cancel = Arc::clone(&cancel);
        let thread = std::thread::Builder::new()
            .name("radix-scan".to_owned())
            .spawn(move || {
                let check: SharedCancellationCheck = Arc::new(move || {
                    if thread_cancel.load(Ordering::Relaxed) {
                        Err(Cancelled)
                    } else {
                        Ok(())
                    }
                });
                let progress_sender = sender.clone();
                let mut events = |event: ScanProgressEvent| {
                    if let ScanProgressEvent::Progress(metrics) = event {
                        let _ = progress_sender.send(Update::Progress(Box::new(metrics)));
                        notify();
                    }
                };
                let result = job(&mut events, check);
                let _ = sender.send(Update::Finished(
                    result.map(Box::new).map_err(|error| error.to_string()),
                ));
                notify();
            })
            .expect("spawning the scan thread");
        self.progress = None;
        self.running = Some(RunningScan {
            cancel,
            receiver,
            thread: Some(thread),
        });
    }

    /// Asks the running scan to stop; its outcome arrives as
    /// [`ScanOutcome::Cancelled`].
    pub fn cancel(&mut self) {
        if let Some(running) = &self.running {
            running.cancel.store(true, Ordering::Relaxed);
        }
    }

    #[must_use]
    pub const fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// The latest progress of the running scan.
    #[must_use]
    pub const fn progress(&self) -> Option<&ScanMetrics> {
        self.progress.as_ref()
    }

    /// Takes the updates that arrived; the outcome once the scan ends.
    pub fn poll(&mut self) -> Option<ScanOutcome> {
        let running = self.running.as_mut()?;
        let mut finished = None;
        while let Ok(update) = running.receiver.try_recv() {
            match update {
                Update::Progress(metrics) => self.progress = Some(*metrics),
                Update::Finished(result) => finished = Some(result),
            }
        }
        let result = finished?;
        let cancelled = running.cancel.load(Ordering::Relaxed);
        if let Some(thread) = running.thread.take() {
            let _ = thread.join();
        }
        self.running = None;
        self.progress = None;
        Some(match result {
            Ok(snapshot) => ScanOutcome::Finished(snapshot),
            Err(_) if cancelled => ScanOutcome::Cancelled,
            Err(message) => ScanOutcome::Failed(message),
        })
    }

    /// [`Self::poll`] until the scan ends.
    #[cfg(test)]
    pub fn wait(&mut self, timeout: std::time::Duration) -> Option<ScanOutcome> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(outcome) = self.poll() {
                return Some(outcome);
            }
            if !self.is_running() || std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

impl Drop for ScanController {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(target_os = "macos")]
type PlatformFileSystem = radix_fs::macos::MacFileSystem;
#[cfg(not(target_os = "macos"))]
type PlatformFileSystem = radix_fs::posix::PosixFileSystem;

fn scan_service() -> IncrementalScanService<PlatformFileSystem> {
    IncrementalScanService::new(platform_engine(), radix_platform::event_history_provider())
}

#[cfg(target_os = "macos")]
fn platform_engine() -> ScanEngine<radix_fs::macos::MacFileSystem> {
    configured(ScanEngine::new(Arc::new(radix_fs::macos::MacFileSystem)))
}

#[cfg(not(target_os = "macos"))]
fn platform_engine() -> ScanEngine<radix_fs::posix::PosixFileSystem> {
    configured(ScanEngine::new(Arc::new(radix_fs::posix::PosixFileSystem)))
}

fn configured<F: radix_fs::FileSystem + 'static>(engine: ScanEngine<F>) -> ScanEngine<F> {
    engine
        .with_metadata_loader(radix_platform::scan_metadata_loader())
        .with_conditions(radix_platform::system_conditions())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn temp_tree() -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "radix-app-scan-{}-{}",
            std::process::id(),
            radix_core::snapshot::new_snapshot_id()
        ));
        std::fs::create_dir_all(root.join("folder")).unwrap();
        std::fs::write(root.join("folder/a.bin"), vec![1u8; 10_000]).unwrap();
        std::fs::write(root.join("b.txt"), b"hello").unwrap();
        root
    }

    #[test]
    fn scans_on_a_worker_thread_and_reports_the_snapshot() {
        let root = temp_tree();
        let notified = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&notified);
        let mut controller = ScanController::default();
        controller.start(
            scan_target(root.to_str().unwrap()),
            ScanOptions::default(),
            move || flag.store(true, Ordering::Relaxed),
        );
        assert!(controller.is_running());
        let outcome = controller.wait(Duration::from_secs(20)).expect("the scan ends");
        let ScanOutcome::Finished(snapshot) = outcome else {
            panic!("expected a snapshot, got {outcome:?}");
        };
        assert_eq!(snapshot.aggregate_stats().file_count, 2);
        assert!(notified.load(Ordering::Relaxed));
        assert!(!controller.is_running());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cancelling_ends_with_cancelled() {
        let root = temp_tree();
        let mut controller = ScanController::default();
        controller.start(scan_target(root.to_str().unwrap()), ScanOptions::default(), || {});
        controller.cancel();
        let outcome = controller.wait(Duration::from_secs(20)).expect("the scan ends");
        // A tiny tree may finish before the flag is seen.
        assert!(
            matches!(outcome, ScanOutcome::Cancelled | ScanOutcome::Finished(_)),
            "{outcome:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
