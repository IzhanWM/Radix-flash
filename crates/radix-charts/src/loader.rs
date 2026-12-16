//! Port of `ChartLayoutRequestCoordinator.swift`: chart layouts computed on
//! a background thread, where only the newest request may land.
//!
//! Swift runs layouts as cancellable tasks and awaits their outcome; here a
//! [`ChartLayoutLoader`] runs each request on its own thread with a
//! cancellation flag, and the UI polls it once per frame. Starting a request
//! cancels the previous one, and results of older requests are dropped.
//! [`ChartLayoutReadiness`] and [`ChartLayoutPresentationState`] are the
//! Swift types unchanged; [`ChartLayoutPipeline`] ties loader and readiness
//! together as `loadLayout(...)` does.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use radix_core::Cancelled;

/// Swift `ChartLayoutFailure`: why a layout failed, for display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChartLayoutFailure {
    pub message: String,
}

/// Swift `ChartLayoutReadiness`: whether a layout is pending, which layout ID
/// is rendered, and which one failed (and why).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChartLayoutReadiness {
    is_pending: bool,
    failure: Option<ChartLayoutFailure>,
    rendered_layout_id: Option<String>,
    failed_layout_id: Option<String>,
}

impl ChartLayoutReadiness {
    #[must_use]
    pub const fn is_pending(&self) -> bool {
        self.is_pending
    }

    #[must_use]
    pub const fn failure(&self) -> Option<&ChartLayoutFailure> {
        self.failure.as_ref()
    }

    #[must_use]
    pub fn rendered_layout_id(&self) -> Option<&str> {
        self.rendered_layout_id.as_deref()
    }

    #[must_use]
    pub fn failed_layout_id(&self) -> Option<&str> {
        self.failed_layout_id.as_deref()
    }

    pub fn start(&mut self) {
        self.is_pending = true;
        self.failure = None;
        self.failed_layout_id = None;
    }

    pub fn succeed(&mut self, layout_id: &str) {
        self.is_pending = false;
        self.rendered_layout_id = Some(layout_id.to_owned());
    }

    pub fn fail(&mut self, failure: ChartLayoutFailure, layout_id: &str) {
        self.is_pending = false;
        self.failure = Some(failure);
        self.failed_layout_id = Some(layout_id.to_owned());
    }

    pub fn cancel(&mut self) {
        self.is_pending = false;
    }

    /// Records how the current request ended; its output on success.
    pub fn finish<T>(&mut self, outcome: ChartLayoutOutcome<T>, layout_id: &str) -> Option<T> {
        match outcome {
            ChartLayoutOutcome::Success(output) => {
                self.succeed(layout_id);
                Some(output)
            }
            ChartLayoutOutcome::Failure(failure) => {
                self.fail(failure, layout_id);
                None
            }
            ChartLayoutOutcome::Cancelled => {
                self.cancel();
                None
            }
        }
    }
}

/// Swift `ChartLayoutPresentationState`: what the chart view shows for the
/// layout it wants (`layout_id`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChartLayoutPresentationState {
    /// Show the progress state instead of the rendered layout.
    pub is_awaiting_layout: bool,
    /// The rendered layout is this one, so it may be drawn and hit-tested.
    pub can_use_rendered_layout: bool,
    /// Show the failure message.
    pub shows_failure: bool,
}

impl ChartLayoutPresentationState {
    #[must_use]
    pub fn new(readiness: &ChartLayoutReadiness, layout_id: &str) -> Self {
        let has_current_render = readiness.rendered_layout_id() == Some(layout_id);
        let has_current_failure = readiness.failed_layout_id() == Some(layout_id);
        Self {
            // A rendered layout stays valid during same-layout resize work.
            is_awaiting_layout: !has_current_render && (readiness.is_pending() || !has_current_failure),
            can_use_rendered_layout: has_current_render,
            shows_failure: !readiness.is_pending() && has_current_failure && readiness.failure().is_some(),
        }
    }
}

/// Swift `ChartLayoutRequestOutcome`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChartLayoutOutcome<T> {
    Success(T),
    Failure(ChartLayoutFailure),
    Cancelled,
}

/// Why a layout operation stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChartLayoutError {
    Cancelled,
    Failed(String),
}

impl From<Cancelled> for ChartLayoutError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

/// The cancellation check handed to a layout operation.
pub type LayoutCheck<'a> = &'a mut dyn FnMut() -> Result<(), Cancelled>;

type Notify = Arc<dyn Fn() + Send + Sync>;

/// Swift `ChartLayoutRequestCoordinator`.
pub struct ChartLayoutLoader<T: Send + 'static> {
    generation: u64,
    active_cancel: Option<Arc<AtomicBool>>,
    sender: Sender<(u64, ChartLayoutOutcome<T>)>,
    receiver: Receiver<(u64, ChartLayoutOutcome<T>)>,
    notify: Option<Notify>,
}

impl<T: Send + 'static> std::fmt::Debug for ChartLayoutLoader<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChartLayoutLoader")
            .field("generation", &self.generation)
            .field("is_active", &self.active_cancel.is_some())
            .finish_non_exhaustive()
    }
}

impl<T: Send + 'static> Default for ChartLayoutLoader<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Send + 'static> ChartLayoutLoader<T> {
    #[must_use]
    pub fn new() -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            generation: 0,
            active_cancel: None,
            sender,
            receiver,
            notify: None,
        }
    }

    /// Calls `notify` (for example egui's `request_repaint`) whenever a
    /// request finishes, on the layout thread.
    #[must_use]
    pub fn with_notify(mut self, notify: impl Fn() + Send + Sync + 'static) -> Self {
        self.notify = Some(Arc::new(notify));
        self
    }

    /// Starts `operation` on a new thread, cancelling the previous request.
    /// Returns the request's generation.
    pub fn start(
        &mut self,
        operation: impl FnOnce(LayoutCheck<'_>) -> Result<T, ChartLayoutError> + Send + 'static,
    ) -> u64 {
        self.cancel_current();
        self.generation += 1;
        let generation = self.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_cancel = Some(Arc::clone(&cancel));
        let sender = self.sender.clone();
        let notify = self.notify.clone();
        std::thread::Builder::new()
            .name("radix-chart-layout".to_owned())
            .spawn(move || {
                let mut check = || {
                    if cancel.load(Ordering::Relaxed) {
                        Err(Cancelled)
                    } else {
                        Ok(())
                    }
                };
                let result = operation(&mut check);
                // Swift checks cancellation once more after the work returns.
                let outcome = match result {
                    _ if cancel.load(Ordering::Relaxed) => ChartLayoutOutcome::Cancelled,
                    Ok(output) => ChartLayoutOutcome::Success(output),
                    Err(ChartLayoutError::Cancelled) => ChartLayoutOutcome::Cancelled,
                    Err(ChartLayoutError::Failed(message)) => {
                        ChartLayoutOutcome::Failure(ChartLayoutFailure { message })
                    }
                };
                let _ = sender.send((generation, outcome));
                if let Some(notify) = notify {
                    notify();
                }
            })
            .expect("spawning a chart layout thread");
        generation
    }

    /// Cancels the current request (Swift cancelling the `loadLayout` task);
    /// its outcome arrives as [`ChartLayoutOutcome::Cancelled`].
    pub fn cancel_current(&mut self) {
        if let Some(cancel) = &self.active_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    /// The current request's outcome if it has finished; outcomes of older
    /// requests are discarded.
    pub fn poll(&mut self) -> Option<ChartLayoutOutcome<T>> {
        while let Ok((generation, outcome)) = self.receiver.try_recv() {
            if let Some(outcome) = self.accept(generation, outcome) {
                return Some(outcome);
            }
        }
        None
    }

    /// Waits up to `timeout` for the current request's outcome (tests and
    /// shutdown).
    pub fn wait(&mut self, timeout: Duration) -> Option<ChartLayoutOutcome<T>> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let (generation, outcome) = self.receiver.recv_timeout(remaining).ok()?;
            if let Some(outcome) = self.accept(generation, outcome) {
                return Some(outcome);
            }
        }
    }

    fn accept(&mut self, generation: u64, outcome: ChartLayoutOutcome<T>) -> Option<ChartLayoutOutcome<T>> {
        (generation == self.generation && self.active_cancel.is_some()).then(|| {
            self.active_cancel = None;
            outcome
        })
    }

    /// Whether a request is running.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.active_cancel.is_some()
    }
}

impl<T: Send + 'static> Drop for ChartLayoutLoader<T> {
    fn drop(&mut self) {
        self.cancel_current();
    }
}

/// Swift `loadLayout(...)`'s bookkeeping: one loader with its readiness.
#[derive(Debug, Default)]
pub struct ChartLayoutPipeline<T: Send + 'static> {
    loader: ChartLayoutLoader<T>,
    readiness: ChartLayoutReadiness,
    pending_layout_id: Option<String>,
}

impl<T: Send + 'static> ChartLayoutPipeline<T> {
    #[must_use]
    pub fn new(loader: ChartLayoutLoader<T>) -> Self {
        Self {
            loader,
            readiness: ChartLayoutReadiness::default(),
            pending_layout_id: None,
        }
    }

    #[must_use]
    pub const fn readiness(&self) -> &ChartLayoutReadiness {
        &self.readiness
    }

    /// The presentation of `layout_id` given the current readiness.
    #[must_use]
    pub fn presentation(&self, layout_id: &str) -> ChartLayoutPresentationState {
        ChartLayoutPresentationState::new(&self.readiness, layout_id)
    }

    /// Starts laying out `layout_id`, superseding any running request.
    pub fn load(
        &mut self,
        layout_id: &str,
        operation: impl FnOnce(LayoutCheck<'_>) -> Result<T, ChartLayoutError> + Send + 'static,
    ) {
        self.loader.start(operation);
        self.readiness.start();
        self.pending_layout_id = Some(layout_id.to_owned());
    }

    /// Cancels the running request.
    pub fn cancel(&mut self) {
        self.loader.cancel_current();
    }

    /// The finished layout to apply, if the current request just succeeded;
    /// failures and cancellation update the readiness.
    pub fn poll(&mut self) -> Option<T> {
        let outcome = self.loader.poll()?;
        self.finish(outcome)
    }

    /// [`Self::poll`], waiting up to `timeout`.
    pub fn wait(&mut self, timeout: Duration) -> Option<T> {
        let outcome = self.loader.wait(timeout)?;
        self.finish(outcome)
    }

    fn finish(&mut self, outcome: ChartLayoutOutcome<T>) -> Option<T> {
        let layout_id = self.pending_layout_id.take()?;
        self.readiness.finish(outcome, &layout_id)
    }
}
