//! Port of `CancellableSort`: stable sorts that check for cancellation.
//!
//! Inputs up to [`CHUNK_SIZE`] use the standard library's stable sort with a
//! check before and after. Larger inputs are sorted in chunks and merged
//! bottom-up, with a check between chunks and every 256 merged items, so a
//! cancellation waits for at most one chunk sort. Every path is stable, so the
//! result equals one stable sort of the whole input.

use std::cmp::Ordering;

use crate::cancel::{Cancelled, check_every_256};

/// Elements per independently sorted chunk.
pub const CHUNK_SIZE: usize = 16_384;

/// Sorts `elements` stably by `compare`.
///
/// # Errors
/// Returns [`Cancelled`] when `check` does; `elements` is then left in an unspecified order.
pub fn sort_by<T: Clone>(
    elements: &mut Vec<T>,
    mut check: impl FnMut() -> Result<(), Cancelled>,
    mut compare: impl FnMut(&T, &T) -> Ordering,
) -> Result<(), Cancelled> {
    check()?;
    if elements.len() <= CHUNK_SIZE {
        elements.sort_by(&mut compare);
        return check();
    }
    for chunk in elements.chunks_mut(CHUNK_SIZE) {
        check()?;
        chunk.sort_by(&mut compare);
    }
    check()?;

    let mut source = std::mem::take(elements);
    let mut destination = source.clone();
    let mut run = CHUNK_SIZE;
    while run < source.len() {
        let len = source.len();
        let mut start = 0;
        while start < len {
            let middle = (start + run).min(len);
            let end = (start + 2 * run).min(len);
            merge(
                &source,
                &mut destination,
                start,
                middle,
                end,
                &mut check,
                &mut compare,
            )?;
            start = end;
        }
        std::mem::swap(&mut source, &mut destination);
        run *= 2;
    }
    *elements = source;
    Ok(())
}

fn merge<T: Clone>(
    source: &[T],
    destination: &mut [T],
    start: usize,
    middle: usize,
    end: usize,
    check: &mut impl FnMut() -> Result<(), Cancelled>,
    compare: &mut impl FnMut(&T, &T) -> Ordering,
) -> Result<(), Cancelled> {
    let (mut lhs, mut rhs) = (start, middle);
    for (offset, slot) in destination[start..end].iter_mut().enumerate() {
        check_every_256(offset, check)?;
        // Take from the left run unless the right element is strictly smaller (stability).
        let take_lhs = lhs < middle && (rhs == end || compare(&source[rhs], &source[lhs]) != Ordering::Less);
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
    let mut indices: Vec<usize> = (0..elements.len()).collect();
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

    #[test]
    fn large_sorts_are_stable_and_match_std() {
        let len = CHUNK_SIZE * 3 + 17;
        let mut values: Vec<(u32, usize)> = (0..len)
            .map(|i| (u32::try_from((i * 7919) % 1000).unwrap(), i))
            .collect();
        let mut expected = values.clone();
        expected.sort_by_key(|value| value.0);
        sort_by(&mut values, never, |lhs, rhs| lhs.0.cmp(&rhs.0)).unwrap();
        assert_eq!(values, expected);
        let by_index = sorted_by_index(expected.clone(), never, |lhs, rhs| rhs.1.cmp(&lhs.1)).unwrap();
        assert_eq!(by_index.first().map(|value| value.1), Some(len - 1));
    }

    #[test]
    fn cancellation_stops_the_merge() {
        let mut values: Vec<u32> = (0..u32::try_from(CHUNK_SIZE * 2).unwrap()).rev().collect();
        let mut calls = 0;
        let result = sort_by(
            &mut values,
            || {
                calls += 1;
                if calls > 4 { Err(Cancelled) } else { Ok(()) }
            },
            Ord::cmp,
        );
        assert_eq!(result, Err(Cancelled));
        let mut small = vec![3, 1, 2];
        assert_eq!(sort_by(&mut small, || Err(Cancelled), Ord::cmp), Err(Cancelled));
    }
}
