//! Ports of `ChartLayoutPresentationStateTests.swift` and of the async
//! request tests in `SunburstChartModelTests.swift` and
//! `TreemapChartModelTests.swift` (stale results, superseded and cancelled
//! requests, failures and retries), run against the thread-based loader.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use radix_charts::loader::{
    ChartLayoutError, ChartLayoutFailure, ChartLayoutLoader, ChartLayoutPipeline,
    ChartLayoutPresentationState, ChartLayoutReadiness, LayoutCheck,
};

const WAIT: Duration = Duration::from_secs(5);

// MARK: - Presentation state

fn presentation(readiness: &ChartLayoutReadiness) -> ChartLayoutPresentationState {
    ChartLayoutPresentationState::new(readiness, "current")
}

fn failure() -> ChartLayoutFailure {
    ChartLayoutFailure {
        message: "Test layout failure".to_owned(),
    }
}

#[test]
fn initial_layout_awaits_and_obscures_rendering() {
    let state = presentation(&ChartLayoutReadiness::default());
    assert!(state.is_awaiting_layout);
    assert!(!state.can_use_rendered_layout);
    assert!(!state.shows_failure);
}

#[test]
fn pending_same_request_keeps_current_render_usable() {
    let mut readiness = ChartLayoutReadiness::default();
    readiness.succeed("current");
    readiness.start();
    let state = presentation(&readiness);
    assert!(!state.is_awaiting_layout);
    assert!(state.can_use_rendered_layout);
}

#[test]
fn pending_different_request_blocks_previous_render() {
    let mut readiness = ChartLayoutReadiness::default();
    readiness.succeed("stale");
    readiness.start();
    let state = presentation(&readiness);
    assert!(state.is_awaiting_layout);
    assert!(!state.can_use_rendered_layout);
}

#[test]
fn cancelled_same_layout_keeps_rendered_layout_usable() {
    let mut readiness = ChartLayoutReadiness::default();
    readiness.succeed("current");
    readiness.start();
    readiness.cancel();
    let state = presentation(&readiness);
    assert!(!state.is_awaiting_layout);
    assert!(state.can_use_rendered_layout);
}

#[test]
fn semantic_failure_obscures_stale_rendered_layout() {
    let mut readiness = ChartLayoutReadiness::default();
    readiness.succeed("stale");
    readiness.start();
    readiness.fail(failure(), "current");
    let state = presentation(&readiness);
    assert!(!state.is_awaiting_layout);
    assert!(!state.can_use_rendered_layout);
    assert!(state.shows_failure);
}

#[test]
fn same_layout_failure_keeps_rendered_layout_usable() {
    let mut readiness = ChartLayoutReadiness::default();
    readiness.succeed("current");
    readiness.start();
    readiness.fail(failure(), "current");
    let state = presentation(&readiness);
    assert!(!state.is_awaiting_layout);
    assert!(state.can_use_rendered_layout);
    assert!(state.shows_failure);
}

// MARK: - Controllable layout service

type Reply = Result<Vec<String>, String>;

/// Swift `ControllableSunburstLayoutService`: each request blocks until the
/// test completes or fails it. With `resumes_on_cancellation`, a request
/// also ends as soon as it is cancelled.
#[derive(Clone, Default)]
struct Service {
    requests: Arc<Mutex<Vec<Sender<Reply>>>>,
    cancelled: Arc<Mutex<Vec<usize>>>,
    resumes_on_cancellation: bool,
}

impl Service {
    fn operation(
        &self,
    ) -> impl FnOnce(LayoutCheck<'_>) -> Result<Vec<String>, ChartLayoutError> + Send + 'static {
        let (sender, receiver): (_, Receiver<Reply>) = mpsc::channel();
        let id = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(sender);
            requests.len() - 1
        };
        let cancelled = Arc::clone(&self.cancelled);
        let resumes = self.resumes_on_cancellation;
        move |check: LayoutCheck<'_>| loop {
            match receiver.recv_timeout(Duration::from_millis(5)) {
                Ok(Ok(segments)) => return Ok(segments),
                Ok(Err(message)) => return Err(ChartLayoutError::Failed(message)),
                Err(_) => {
                    if check().is_err() {
                        cancelled.lock().unwrap().push(id);
                        if resumes {
                            return Err(ChartLayoutError::Cancelled);
                        }
                    }
                }
            }
        }
    }

    fn complete(&self, id: usize, segments: &[&str]) {
        let segments = segments.iter().map(|segment| (*segment).to_owned()).collect();
        self.requests.lock().unwrap()[id].send(Ok(segments)).unwrap();
    }

    fn fail(&self, id: usize) {
        self.requests.lock().unwrap()[id]
            .send(Err("Test layout failure".to_owned()))
            .unwrap();
    }

    fn wait_for_cancelled(&self, id: usize) {
        let deadline = Instant::now() + WAIT;
        while !self.cancelled.lock().unwrap().contains(&id) {
            assert!(Instant::now() < deadline, "request {id} was not cancelled");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

/// The chart model's side of `loadLayout`: the rendered segments and version.
#[derive(Default)]
struct Chart {
    pipeline: ChartLayoutPipeline<Vec<String>>,
    rendered: Vec<String>,
    version: u64,
}

impl Chart {
    fn load(&mut self, service: &Service, layout_id: &str) {
        self.pipeline.load(layout_id, service.operation());
    }

    /// Waits for the current request; `true` when a layout was applied.
    fn settle(&mut self) -> bool {
        let applied = self.pipeline.wait(WAIT);
        if let Some(segments) = &applied {
            self.rendered.clone_from(segments);
            self.version += 1;
        }
        applied.is_some()
    }
}

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

// MARK: - Request tests

#[test]
fn starting_layout_publishes_pending_state() {
    let service = Service::default();
    let mut chart = Chart::default();
    chart.load(&service, "layout");
    assert!(chart.pipeline.readiness().is_pending());
    assert_eq!(chart.pipeline.readiness().rendered_layout_id(), None);
    service.complete(0, &["segment"]);
    assert!(chart.settle());
    assert!(!chart.pipeline.readiness().is_pending());
    assert_eq!(chart.rendered, ids(&["segment"]));
    assert_eq!(chart.pipeline.readiness().rendered_layout_id(), Some("layout"));
}

#[test]
fn starting_new_layout_cancels_previous_layout_work() {
    let service = Service {
        resumes_on_cancellation: true,
        ..Service::default()
    };
    let mut chart = Chart::default();
    chart.load(&service, "old");
    chart.load(&service, "new");
    service.wait_for_cancelled(0);
    service.complete(1, &["new-segment"]);
    assert!(chart.settle());
    assert_eq!(chart.rendered, ids(&["new-segment"]));
}

#[test]
fn stale_layout_result_does_not_replace_newer_segments() {
    let service = Service::default();
    let mut chart = Chart::default();
    chart.load(&service, "old");
    chart.load(&service, "new");
    service.complete(1, &["new-segment"]);
    assert!(chart.settle());
    assert_eq!(chart.rendered, ids(&["new-segment"]));
    // The old request finishes late; nothing is pending, so nothing lands.
    service.complete(0, &["old-segment"]);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(chart.pipeline.poll(), None);
    assert_eq!(chart.rendered, ids(&["new-segment"]));
}

#[test]
fn layout_failure_preserves_last_render_and_publishes_error() {
    let service = Service::default();
    let mut chart = Chart::default();
    chart.load(&service, "initial");
    service.complete(0, &["initial"]);
    assert!(chart.settle());
    let initial_version = chart.version;

    chart.load(&service, "failing");
    service.fail(1);
    assert!(!chart.settle());
    let readiness = chart.pipeline.readiness();
    assert_eq!(chart.rendered, ids(&["initial"]));
    assert_eq!(chart.version, initial_version);
    assert_eq!(
        readiness.failure().map(|failure| failure.message.as_str()),
        Some("Test layout failure")
    );
    assert!(!readiness.is_pending());
    assert_eq!(readiness.rendered_layout_id(), Some("initial"));
    assert_eq!(readiness.failed_layout_id(), Some("failing"));
}

#[test]
fn stale_layout_failure_does_not_replace_newer_success_or_publish_error() {
    let service = Service::default();
    let mut chart = Chart::default();
    chart.load(&service, "stale");
    chart.load(&service, "current");
    service.complete(1, &["current"]);
    assert!(chart.settle());
    service.fail(0);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(chart.pipeline.poll(), None);
    assert_eq!(chart.rendered, ids(&["current"]));
    assert!(chart.pipeline.readiness().failure().is_none());
    assert!(!chart.pipeline.readiness().is_pending());
}

#[test]
fn retry_clears_failure_and_applies_successful_layout() {
    let service = Service::default();
    let mut chart = Chart::default();
    chart.load(&service, "unchanged-layout");
    service.fail(0);
    assert!(!chart.settle());
    assert!(chart.pipeline.readiness().failure().is_some());

    chart.load(&service, "unchanged-layout");
    assert!(chart.pipeline.readiness().failure().is_none());
    assert!(chart.pipeline.readiness().is_pending());
    service.complete(1, &["retry"]);
    assert!(chart.settle());
    assert_eq!(chart.rendered, ids(&["retry"]));
    assert!(chart.pipeline.readiness().failure().is_none());
}

#[test]
fn cancellation_preserves_last_render_without_publishing_error() {
    let service = Service {
        resumes_on_cancellation: true,
        ..Service::default()
    };
    let mut chart = Chart::default();
    chart.load(&service, "initial");
    service.complete(0, &["initial"]);
    assert!(chart.settle());

    chart.load(&service, "cancelled");
    chart.pipeline.cancel();
    service.wait_for_cancelled(1);
    assert!(!chart.settle());
    assert_eq!(chart.rendered, ids(&["initial"]));
    assert!(chart.pipeline.readiness().failure().is_none());
    assert!(!chart.pipeline.readiness().is_pending());
}

#[test]
fn same_semantic_layout_cancellation_preserves_resolved_render() {
    let service = Service {
        resumes_on_cancellation: true,
        ..Service::default()
    };
    let mut chart = Chart::default();
    chart.load(&service, "initial");
    service.complete(0, &["initial"]);
    assert!(chart.settle());

    // A resize re-lays out the same layout ID, then is cancelled.
    chart.load(&service, "initial");
    assert!(chart.pipeline.presentation("initial").can_use_rendered_layout);
    chart.pipeline.cancel();
    service.wait_for_cancelled(1);
    assert!(!chart.settle());
    assert_eq!(chart.rendered, ids(&["initial"]));
    assert!(chart.pipeline.readiness().failure().is_none());
    assert!(!chart.pipeline.readiness().is_pending());
    assert!(chart.pipeline.presentation("initial").can_use_rendered_layout);
}

#[test]
fn finished_requests_notify_the_ui() {
    let (sender, receiver) = mpsc::channel();
    let sender = Mutex::new(sender);
    let mut loader: ChartLayoutLoader<u32> = ChartLayoutLoader::new().with_notify(move || {
        let _ = sender.lock().unwrap().send(());
    });
    loader.start(|_| Ok(7));
    receiver.recv_timeout(WAIT).expect("the UI is asked to repaint");
    assert_eq!(
        loader.poll(),
        Some(radix_charts::loader::ChartLayoutOutcome::Success(7))
    );
    assert!(!loader.is_active());
}
