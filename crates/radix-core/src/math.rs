//! Integer helpers matching `ScanIntegerMath` in the Swift app.

/// Adds two values, returning `i64::MAX` on any overflow.
///
/// Matches Swift's `ScanIntegerMath.addingClamped`, which clamps to the
/// maximum even when a negative addend overflows.
#[inline]
#[must_use]
pub fn adding_clamped(lhs: i64, rhs: i64) -> i64 {
    lhs.checked_add(rhs).unwrap_or(i64::MAX)
}

/// Adds two values, saturating towards the sign of `rhs`.
///
/// Matches Swift's `ScanIntegerMath.saturatingAdd`.
#[inline]
#[must_use]
pub fn saturating_add(lhs: i64, rhs: i64) -> i64 {
    lhs.saturating_add(rhs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adding_clamped_clamps_both_directions_to_max() {
        assert_eq!(adding_clamped(1, 2), 3);
        assert_eq!(adding_clamped(i64::MAX, 1), i64::MAX);
        assert_eq!(adding_clamped(i64::MIN, -1), i64::MAX);
    }

    #[test]
    fn saturating_add_follows_sign_of_rhs() {
        assert_eq!(saturating_add(i64::MAX, 1), i64::MAX);
        assert_eq!(saturating_add(i64::MIN, -1), i64::MIN);
        assert_eq!(saturating_add(-5, 3), -2);
    }
}
