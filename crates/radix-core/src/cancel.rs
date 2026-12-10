//! Cooperative cancellation, the Rust form of Swift's `cancellationCheck: () throws -> Void`.

use std::fmt;

/// Returned when a cancellation check stops long-running work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("operation cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// A check that never cancels.
pub fn never() -> Result<(), Cancelled> {
    Ok(())
}

/// Calls `check` before every 256th item, as the Swift loops do with `offset.isMultiple(of: 256)`.
#[inline]
pub(crate) fn check_every_256(
    offset: usize,
    check: &mut (impl FnMut() -> Result<(), Cancelled> + ?Sized),
) -> Result<(), Cancelled> {
    if offset.is_multiple_of(256) {
        check()
    } else {
        Ok(())
    }
}
