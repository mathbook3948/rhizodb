use std::cmp::Ordering;

use super::datum::Datum;
use super::reap::reap;
use super::reap::reaping;

/// Rows of values of one width, which the first row sets, end to end in one buffer, so that
/// holding a row costs no allocation of its own and letting go of every row frees one buffer.
/// Dropped while its thread lets go of what a stopped query held, it hands its values to
/// [`reap`].
#[derive(Debug, Default)]
pub(crate) struct Packed {
    width: usize,
    rows: usize,
    values: Vec<Datum>,
}

impl Drop for Packed {
    fn drop(&mut self) {
        if !self.values.is_empty() && reaping() {
            reap(std::mem::take(&mut self.values));
        }
    }
}

impl Packed {
    /// Adds `row` after the rows held and gives its number.
    pub(crate) fn push(&mut self, row: impl IntoIterator<Item = Datum>) -> usize {
        let start = self.values.len();
        self.values.extend(row);
        let width = self.values.len() - start;
        if self.rows == 0 {
            self.width = width;
        }
        assert_eq!(width, self.width, "packed rows are all as wide");
        self.rows += 1;
        self.rows - 1
    }

    /// How many rows it holds.
    pub(crate) fn len(&self) -> usize {
        self.rows
    }

    /// The row numbered `at`.
    pub(crate) fn row(&self, at: usize) -> &[Datum] {
        let start = at * self.width;
        &self.values[start..start + self.width]
    }

    /// Sets the row numbered `at` to `row`, which is as wide.
    pub(crate) fn replace(&mut self, at: usize, row: impl IntoIterator<Item = Datum>) {
        let start = at * self.width;
        for (held, value) in self.values[start..start + self.width].iter_mut().zip(row) {
            *held = value;
        }
    }

    /// Takes the values of the row numbered `at`, leaving nulls in their place.
    pub(crate) fn take(&mut self, at: usize) -> impl Iterator<Item = Datum> + '_ {
        let start = at * self.width;
        self.values[start..start + self.width]
            .iter_mut()
            .map(|value| std::mem::replace(value, Datum::Null))
    }

    /// Takes the values of the row numbered `at` past its first `skip`, as [`Packed::take`]
    /// does.
    #[inline]
    pub(crate) fn take_past(&mut self, at: usize, skip: usize) -> impl Iterator<Item = Datum> + '_ {
        let start = at * self.width;
        self.values[start + skip.min(self.width)..start + self.width]
            .iter_mut()
            .map(|value| std::mem::replace(value, Datum::Null))
    }

    /// The values of its rows, one row after another in the order they were added.
    pub(crate) fn into_values(mut self) -> std::vec::IntoIter<Datum> {
        std::mem::take(&mut self.values).into_iter()
    }
}

/// Moves the last entry of `heap` up to its place, when the entries before it form a heap whose
/// top ranks last by `compare`.
pub(crate) fn sift_up<E: Copy>(heap: &mut [E], compare: impl Fn(E, E) -> Ordering) {
    let Some(mut at) = heap.len().checked_sub(1) else {
        return;
    };
    while let Some(parent) = at.checked_sub(1).map(|at| at / 2)
        && compare(heap[at], heap[parent]) == Ordering::Greater
    {
        heap.swap(at, parent);
        at = parent;
    }
}

/// Moves the first entry of `heap` down to its place, when the entries after it form a heap whose
/// top ranks last by `compare`.
pub(crate) fn sift_down<E: Copy>(heap: &mut [E], compare: impl Fn(E, E) -> Ordering) {
    let mut at = 0;
    loop {
        let mut last = at;
        for child in [2 * at + 1, 2 * at + 2] {
            if child < heap.len() && compare(heap[child], heap[last]) == Ordering::Greater {
                last = child;
            }
        }
        if last == at {
            return;
        }
        heap.swap(at, last);
        at = last;
    }
}

#[cfg(test)]
#[path = "packed.test.rs"]
mod tests;
