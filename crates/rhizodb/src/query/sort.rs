use std::cell::Cell;
use std::cmp::Ordering;

use crate::error::Error;

use super::stop::Stop;

const RUN: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Presorted {
    Ascending,
    Descending,
}

impl Stop {
    /// Sorts `items` by `compare`, keeping equal items in their order. Each pass places every
    /// item once and counts it as a step of work against `left`, as [`Stop::walk`] does, so a
    /// query stops within a few thousand steps while it sorts, and a stopped sort leaves `items`
    /// in some order.
    pub(crate) fn sort_by<T: Copy>(
        &self,
        left: &Cell<u32>,
        items: &mut [T],
        mut compare: impl FnMut(&T, &T) -> Ordering,
    ) -> Result<(), Error> {
        match self.presorted(left, items, &mut compare)? {
            Some(Presorted::Ascending) => return Ok(()),
            Some(Presorted::Descending) => {
                items.reverse();
                return Ok(());
            }
            None => {}
        }
        for run in items.chunks_mut(RUN) {
            for _ in 0..run.len() {
                self.tick(left, 1)?;
            }
            run.sort_by(&mut compare);
        }
        if items.len() <= RUN {
            return Ok(());
        }
        let mut spare = items.to_vec();
        let mut width = RUN;
        let mut in_items = true;
        while width < items.len() {
            if in_items {
                self.merge_runs(left, items, &mut spare, width, &mut compare)?;
            } else {
                self.merge_runs(left, &spare, items, width, &mut compare)?;
            }
            in_items = !in_items;
            width = width.saturating_mul(2);
        }
        if !in_items {
            items.copy_from_slice(&spare);
        }
        Ok(())
    }

    /// Moves the `count` least items of `items` by `compare` to its front, in some order, with
    /// the next least right after them when there is one, as `select_nth_unstable_by` does.
    /// Each item a pass looks at counts as a step of work, as in [`Stop::sort_by`].
    pub(crate) fn select_by<T: Copy>(
        &self,
        left: &Cell<u32>,
        items: &mut [T],
        count: usize,
        mut compare: impl FnMut(&T, &T) -> Ordering,
    ) -> Result<(), Error> {
        let (mut low, mut high) = (0, items.len());
        if count >= high || self.presorted(left, items, &mut compare)? == Some(Presorted::Ascending)
        {
            return Ok(());
        }
        let mut rounds = 2 * (usize::BITS - high.leading_zeros());
        while high - low > RUN {
            if rounds == 0 {
                return self.sort_by(left, &mut items[low..high], compare);
            }
            rounds -= 1;
            let pivot = low + self.partition(left, &mut items[low..high], &mut compare)?;
            match pivot.cmp(&count) {
                Ordering::Less => low = pivot + 1,
                Ordering::Greater => high = pivot,
                Ordering::Equal => return Ok(()),
            }
        }
        self.sort_by(left, &mut items[low..high], compare)
    }

    fn merge_runs<T: Copy>(
        &self,
        left: &Cell<u32>,
        from: &[T],
        to: &mut [T],
        width: usize,
        compare: &mut impl FnMut(&T, &T) -> Ordering,
    ) -> Result<(), Error> {
        let pair = width.saturating_mul(2);
        for (from, to) in from.chunks(pair).zip(to.chunks_mut(pair)) {
            let (first, second) = from.split_at(width.min(from.len()));
            let (Some(first_first), Some(first_last), Some(second_first), Some(second_last)) =
                (first.first(), first.last(), second.first(), second.last())
            else {
                self.copy(left, from, to)?;
                continue;
            };
            if compare(second_first, first_last) != Ordering::Less {
                self.copy(left, from, to)?;
                continue;
            }
            if compare(second_last, first_first) == Ordering::Less {
                let (low, high) = to.split_at_mut(second.len());
                self.copy(left, second, low)?;
                self.copy(left, first, high)?;
                continue;
            }
            let (mut a, mut b, mut at) = (0, 0, 0);
            while a < first.len() && b < second.len() {
                self.tick(left, 1)?;
                if compare(&second[b], &first[a]) == Ordering::Less {
                    to[at] = second[b];
                    b += 1;
                } else {
                    to[at] = first[a];
                    a += 1;
                }
                at += 1;
            }
            let (rest, done) = if a < first.len() {
                (&first[a..], at)
            } else {
                (&second[b..], at)
            };
            self.copy(left, rest, &mut to[done..])?;
        }
        Ok(())
    }

    fn copy<T: Copy>(&self, left: &Cell<u32>, from: &[T], to: &mut [T]) -> Result<(), Error> {
        for (from, to) in from.iter().zip(to) {
            self.tick(left, 1)?;
            *to = *from;
        }
        Ok(())
    }

    fn presorted<T>(
        &self,
        left: &Cell<u32>,
        items: &[T],
        compare: &mut impl FnMut(&T, &T) -> Ordering,
    ) -> Result<Option<Presorted>, Error> {
        let (mut ascending, mut descending) = (true, items.len() > 1);
        for pair in items.windows(2) {
            self.tick(left, 1)?;
            let ordering = compare(&pair[1], &pair[0]);
            ascending &= ordering != Ordering::Less;
            descending &= ordering == Ordering::Less;
            if !ascending && !descending {
                return Ok(None);
            }
        }
        Ok(Some(if ascending {
            Presorted::Ascending
        } else {
            Presorted::Descending
        }))
    }

    fn partition<T: Copy>(
        &self,
        left: &Cell<u32>,
        items: &mut [T],
        compare: &mut impl FnMut(&T, &T) -> Ordering,
    ) -> Result<usize, Error> {
        let last = items.len() - 1;
        let middle = items.len() / 2;
        let median = median_of_three(items, [0, middle, last], compare);
        items.swap(median, last);
        let mut store = 0;
        for at in 0..last {
            self.tick(left, 1)?;
            if compare(&items[at], &items[last]) == Ordering::Less {
                items.swap(at, store);
                store += 1;
            }
        }
        items.swap(store, last);
        Ok(store)
    }
}

fn median_of_three<T>(
    items: &[T],
    [a, b, c]: [usize; 3],
    compare: &mut impl FnMut(&T, &T) -> Ordering,
) -> usize {
    let less = |x: usize, y: usize, compare: &mut dyn FnMut(&T, &T) -> Ordering| {
        compare(&items[x], &items[y]) == Ordering::Less
    };
    match (
        less(a, b, compare),
        less(b, c, compare),
        less(a, c, compare),
    ) {
        (true, true, _) | (false, false, _) => b,
        (true, false, true) | (false, true, false) => c,
        _ => a,
    }
}

#[cfg(test)]
#[path = "sort.test.rs"]
mod tests;
