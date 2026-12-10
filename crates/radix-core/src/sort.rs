//! Port of `CancellableSort`: stable sorts that check for cancellation.
//!
//! The standard library's sort cannot stop part-way, so this is a stable
//! bottom-up merge sort: insertion-sorted runs of [`RUN`] elements, then
//! merge passes through one buffer. The check runs before the sort, after
//! it, and every 256 comparisons, as in Swift, so cancelling a sort of a
//! huge directory returns promptly.

use std::cmp::Ordering;

use crate::cancel::{Cancelled, check_every_256};

/// Elements per insertion-sorted run.
const RUN: usize = 32;

/// Sorts `elements` stably by `compare`.
///
/// # Errors
/// Returns [`Cancelled`] when `check` does; `elements` then holds the same
/// values in an unspecified order.
pub fn sort_by<T: Clone>(
    elements: &mut Vec<T>,
    mut check: impl FnMut() -> Result<(), Cancelled>,
    mut compare: impl FnMut(&T, &T) -> Ordering,
) -> Result<(), Cancelled> {
    check()?;
    let mut comparisons = 0usize;
    let mut less = |lhs: &T, rhs: &T| -> Result<bool, Cancelled> {
        check_every_256(comparisons, &mut check)?;
        comparisons += 1;
        Ok(compare(lhs, rhs) == Ordering::Less)
    };

    let len = elements.len();
    for run in elements.chunks_mut(RUN) {
        for i in 1..run.len() {
            let mut j = i;
            while j > 0 && less(&run[j], &run[j - 1])? {
                run.swap(j, j - 1);
                j -= 1;
            }
        }
    }

    if len > RUN {
        let mut source = std::mem::take(elements);
        let mut destination = source.clone();
        let mut width = RUN;
        let mut result = Ok(());
        while width < len && result.is_ok() {
            let mut start = 0;
            while start < len {
                let middle = (start + width).min(len);
                let end = (start + 2 * width).min(len);
                if let Err(error) = merge(&source, &mut destination, start, middle, end, &mut less) {
                    result = Err(error);
                    break;
                }
                start = end;
            }
            if result.is_ok() {
                std::mem::swap(&mut source, &mut destination);
            }
            width *= 2;
        }
        *elements = source;
        result?;
    }
    check()
}

fn merge<T: Clone>(
    source: &[T],
    destination: &mut [T],
    start: usize,
    middle: usize,
    end: usize,
    less: &mut impl FnMut(&T, &T) -> Result<bool, Cancelled>,
) -> Result<(), Cancelled> {
    let (mut lhs, mut rhs) = (start, middle);
    for slot in &mut destination[start..end] {
        // Take from the left run unless the right element is strictly smaller (stability).
        let take_lhs = lhs < middle && (rhs == end || !less(&source[rhs], &source[lhs])?);
        if take_lhs {
            *slot = source[lhs].clone();
            lhs += 1;
        } else {
            *slot = source[rhs].clone();
            rhs += 1;
        }
    }
    Ok(())
}

/// Sorts large values by sorting their indices, then moving each value once.
///
/// # Errors
/// Returns [`Cancelled`] when `check` does.
pub fn sorted_by_index<T>(
    elements: Vec<T>,
    mut check: impl FnMut() -> Result<(), Cancelled>,
    mut compare: impl FnMut(&T, &T) -> Ordering,
) -> Result<Vec<T>, Cancelled> {
    let mut indices: Vec<usize> = Vec::with_capacity(elements.len());
    for offset in 0..elements.len() {
        check_every_256(offset, &mut check)?;
        indices.push(offset);
    }
    sort_by(&mut indices, &mut check, |lhs, rhs| {
        compare(&elements[*lhs], &elements[*rhs])
    })?;
    let mut slots: Vec<Option<T>> = elements.into_iter().map(Some).collect();
    let mut result = Vec::with_capacity(slots.len());
    for (offset, index) in indices.into_iter().enumerate() {
        check_every_256(offset, &mut check)?;
        result.push(slots[index].take().expect("each index appears once"));
    }
    check()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cancel::never;

    type Entry = (usize, usize);

    fn run(
        indexed: bool,
        input: Vec<Entry>,
        check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Vec<Entry>, Cancelled> {
        if indexed {
            sorted_by_index(input, check, |lhs, rhs| lhs.0.cmp(&rhs.0))
        } else {
            let mut values = input;
            sort_by(&mut values, check, |lhs, rhs| lhs.0.cmp(&rhs.0))?;
            Ok(values)
        }
    }

    #[test]
    fn stable_sort_preserves_every_element() {
        for indexed in [false, true] {
            for count in [0, 1, 255, 256, 16_383, 16_384, 16_385, 32_769, 50_000] {
                let input: Vec<Entry> = (0..count)
                    .map(|position| ((position * 13) % 7, position))
                    .collect();
                let sorted = run(indexed, input.clone(), never).unwrap();
                assert_eq!(sorted.len(), input.len());
                let mut positions: Vec<usize> = sorted.iter().map(|entry| entry.1).collect();
                assert!(sorted.iter().all(|entry| entry.0 == input[entry.1].0));
                assert!(
                    sorted.windows(2).all(
                        |pair| pair[0].0 < pair[1].0 || (pair[0].0 == pair[1].0 && pair[0].1 < pair[1].1)
                    ),
                    "unstable for count {count}"
                );
                positions.sort_unstable();
                assert!(positions.iter().copied().eq(0..count));
            }
        }
    }

    #[test]
    fn already_cancelled_sort_does_not_return_results() {
        for indexed in [false, true] {
            for count in [0, 1, 20_000] {
                let input: Vec<Entry> = (0..count).map(|value| (value, value)).collect();
                assert_eq!(run(indexed, input, || Err(Cancelled)), Err(Cancelled));
            }
        }
    }

    #[test]
    fn sort_checks_cancellation_during_comparisons() {
        for count in [4_096u32, 40_000, 100_000] {
            let mut values: Vec<u32> = (0..count).rev().collect();
            let comparisons = std::cell::Cell::new(0usize);
            let result = sort_by(
                &mut values,
                || {
                    if comparisons.get() > 0 {
                        Err(Cancelled)
                    } else {
                        Ok(())
                    }
                },
                |lhs, rhs| {
                    comparisons.set(comparisons.get() + 1);
                    lhs.cmp(rhs)
                },
            );
            assert_eq!(result, Err(Cancelled));
            assert!(comparisons.get() > 0);
            assert!(comparisons.get() < 1_024);
            assert_eq!(values.len(), count as usize);
        }
    }
}
