//! Spreading independent chunks of work over the processors.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use crate::cancel::Cancelled;

/// How often the calling thread asks whether to stop while others work.
const CHECK_INTERVAL: Duration = Duration::from_millis(20);

/// `body` of every number below `count`, in order. `check` only runs on the
/// calling thread; after it cancels, chunks that have started still finish.
///
/// # Errors
/// [`Cancelled`] when `check` does.
pub fn map_chunks<T: Send>(
    count: usize,
    check: &mut dyn FnMut() -> Result<(), Cancelled>,
    body: impl Fn(usize) -> T + Sync,
) -> Result<Vec<T>, Cancelled> {
    let workers = thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(count);
    if workers < 2 {
        return (0..count)
            .map(|chunk| {
                check()?;
                Ok(body(chunk))
            })
            .collect();
    }
    let next = AtomicUsize::new(0);
    let stopped = AtomicBool::new(false);
    let mut results: Vec<Option<T>> = (0..count).map(|_| None).collect();
    let outcome = thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel();
        for _ in 0..workers {
            let (sender, next, stopped, body) = (sender.clone(), &next, &stopped, &body);
            scope.spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    let chunk = next.fetch_add(1, Ordering::Relaxed);
                    if chunk >= count || sender.send((chunk, body(chunk))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(sender);
        loop {
            if let Err(cancelled) = check() {
                stopped.store(true, Ordering::Relaxed);
                return Err(cancelled);
            }
            match receiver.recv_timeout(CHECK_INTERVAL) {
                Ok((chunk, value)) => results[chunk] = Some(value),
                Err(RecvTimeoutError::Timeout) => {}
                // Every worker is done; the scope passes on a panic.
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    });
    outcome?;
    Ok(results.into_iter().flatten().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_order_and_stops_when_asked() {
        let squares = map_chunks(100, &mut || Ok(()), |chunk| chunk * chunk).unwrap();
        assert_eq!(squares, (0..100).map(|chunk| chunk * chunk).collect::<Vec<_>>());
        assert_eq!(map_chunks(0, &mut || Ok(()), |chunk| chunk).unwrap(), []);
        assert_eq!(
            map_chunks(100, &mut || Err(Cancelled), |chunk| chunk),
            Err(Cancelled)
        );
    }
}
