use std::cell::Cell;
use std::cmp::Ordering;

use crate::error::Error;

use super::stop::Stop;

const RUN: usize = 4096;

const GALLOP: usize = 7;

/// What [`Stop::select_by`] leaves in the items it selects from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Selected {
    /// The items were already in order, so every one is in its place.
    Sorted,
    /// Only the items up to the one selected are in their place.
    Through,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Presorted {
    Ascending,
    Descending,
}

impl Stop {
    /// Sorts `items` by `compare`, which must tell any two items apart that are not the same,
    /// as a sort of rows does by breaking ties on their position, so the order is the one a
    /// stable sort gives without paying for stability within a run. Runs of up to twice
    /// `RUN` items sort unchecked, then each merge pass places every item once and counts it as
    /// a step of work against `left`, as [`Stop::walk`] does, so a query stops within a few
    /// thousand steps while it sorts, and a stopped sort may leave `items` in any state, with some
    /// items twice and others gone, since every caller discards them on that error.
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
        let halvings = (items.len() / RUN).checked_ilog2().unwrap_or(0);
        let run = items.len().div_ceil(1 << halvings);
        let passes = items.len().div_ceil(run.max(1)).next_power_of_two().ilog2();
        let (Some(&first), 1..) = (items.first(), passes) else {
            return self.sort_run(left, items, &mut compare);
        };
        let starts_in_spare = !passes.is_multiple_of(2);
        let mut spare = if starts_in_spare {
            items.to_vec()
        } else {
            vec![first; items.len()]
        };
        let sorted: &mut [T] = if starts_in_spare { &mut spare } else { items };
        for run in sorted.chunks_mut(run) {
            self.sort_run(left, run, &mut compare)?;
        }
        let mut width = run;
        let mut in_items = !starts_in_spare;
        while width < items.len() {
            if in_items {
                self.merge_runs(left, items, &mut spare, width, &mut compare)?;
            } else {
                self.merge_runs(left, &spare, items, width, &mut compare)?;
            }
            in_items = !in_items;
            width = width.saturating_mul(2);
        }
        Ok(())
    }

    fn sort_run<T>(
        &self,
        left: &Cell<u32>,
        run: &mut [T],
        compare: &mut impl FnMut(&T, &T) -> Ordering,
    ) -> Result<(), Error> {
        for _ in 0..run.len() {
            self.tick(left, 1)?;
        }
        run.sort_unstable_by(compare);
        Ok(())
    }

    /// Moves the `count` least items of `items` by `compare` to its front, in some order, with
    /// the next least right after them when there is one, as `select_nth_unstable_by` does.
    /// Each item a pass looks at counts as a step of work, as in [`Stop::sort_by`]. Items equal
    /// to a pivot gather in one range, so many equal items end the search early.
    pub(crate) fn select_by<T: Copy>(
        &self,
        left: &Cell<u32>,
        items: &mut [T],
        count: usize,
        mut compare: impl FnMut(&T, &T) -> Ordering,
    ) -> Result<Selected, Error> {
        let (mut low, mut high) = (0, items.len());
        if count >= high {
            return Ok(Selected::Through);
        }
        if self.presorted(left, items, &mut compare)? == Some(Presorted::Ascending) {
            return Ok(Selected::Sorted);
        }
        let mut rounds = 2 * (usize::BITS - high.leading_zeros());
        while high - low > RUN && rounds > 0 {
            rounds -= 1;
            let (less, more) = self.partition(left, &mut items[low..high], &mut compare)?;
            if count < low + less {
                high = low + less;
            } else if count >= low + more {
                low += more;
            } else {
                return Ok(Selected::Through);
            }
        }
        self.sort_by(left, &mut items[low..high], compare)?;
        Ok(Selected::Through)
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
            self.merge_pair(left, first, second, to, compare)?;
        }
        Ok(())
    }

    fn merge_pair<T: Copy>(
        &self,
        left: &Cell<u32>,
        mut first: &[T],
        mut second: &[T],
        to: &mut [T],
        compare: &mut impl FnMut(&T, &T) -> Ordering,
    ) -> Result<(), Error> {
        let mut out = to;
        let (mut streak, mut second_wins, mut gallop) = (0, false, GALLOP);
        while let (Some((ahead_first, rest_first)), Some((ahead_second, rest_second))) =
            (first.split_first(), second.split_first())
        {
            if streak >= gallop {
                let taken = if second_wins {
                    let taken = leading(second, |item| compare(item, ahead_first).is_lt());
                    let (run, rest) = second.split_at(taken);
                    second = rest;
                    run
                } else {
                    let taken = leading(first, |item| compare(ahead_second, item).is_ge());
                    let (run, rest) = first.split_at(taken);
                    first = rest;
                    run
                };
                let (filled, rest) = std::mem::take(&mut out).split_at_mut(taken.len());
                self.copy(left, taken, filled)?;
                out = rest;
                gallop = if taken.len() >= GALLOP {
                    gallop.saturating_sub(1).max(1)
                } else {
                    gallop + 2
                };
                streak = 0;
                continue;
            }
            self.tick(left, 1)?;
            let takes_second = compare(ahead_second, ahead_first).is_lt();
            let Some((slot, rest)) = std::mem::take(&mut out).split_first_mut() else {
                break;
            };
            if takes_second {
                *slot = *ahead_second;
                second = rest_second;
            } else {
                *slot = *ahead_first;
                first = rest_first;
            }
            out = rest;
            streak = if takes_second == second_wins {
                streak + 1
            } else {
                1
            };
            second_wins = takes_second;
        }
        let (rest_first, rest_second) = out.split_at_mut(first.len());
        self.copy(left, first, rest_first)?;
        self.copy(left, second, rest_second)
    }

    fn copy<T: Copy>(&self, left: &Cell<u32>, from: &[T], to: &mut [T]) -> Result<(), Error> {
        for (from, to) in from.chunks(RUN).zip(to.chunks_mut(RUN)) {
            self.tick(left, from.len() as u32)?;
            to.copy_from_slice(from);
        }
        Ok(())
    }

    fn presorted<T>(
        &self,
        left: &Cell<u32>,
        items: &[T],
        compare: &mut impl FnMut(&T, &T) -> Ordering,
    ) -> Result<Option<Presorted>, Error> {
        let Some((first, second)) = items.first().zip(items.get(1)) else {
            return Ok(Some(Presorted::Ascending));
        };
        self.tick(left, 1)?;
        let rest = &items[1..];
        let ordered = if compare(second, first).is_lt() {
            self.ordered(left, rest, compare, Ordering::is_lt)?
                .then_some(Presorted::Descending)
        } else {
            self.ordered(left, rest, compare, Ordering::is_ge)?
                .then_some(Presorted::Ascending)
        };
        Ok(ordered)
    }

    fn ordered<T>(
        &self,
        left: &Cell<u32>,
        items: &[T],
        compare: &mut impl FnMut(&T, &T) -> Ordering,
        holds: impl Fn(Ordering) -> bool,
    ) -> Result<bool, Error> {
        for pair in items.windows(2) {
            self.tick(left, 1)?;
            if !holds(compare(&pair[1], &pair[0])) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn partition<T: Copy>(
        &self,
        left: &Cell<u32>,
        items: &mut [T],
        compare: &mut impl FnMut(&T, &T) -> Ordering,
    ) -> Result<(usize, usize), Error> {
        let middle = items.len() / 2;
        let pivot = items[median_of_three(items, [0, middle, items.len() - 1], compare)];
        let (mut less, mut at, mut more) = (0, 0, items.len());
        while at < more {
            self.tick(left, 1)?;
            match compare(&items[at], &pivot) {
                Ordering::Less => {
                    items.swap(less, at);
                    less += 1;
                    at += 1;
                }
                Ordering::Greater => {
                    more -= 1;
                    items.swap(at, more);
                }
                Ordering::Equal => at += 1,
            }
        }
        Ok((less, more))
    }
}

fn leading<T>(items: &[T], mut holds: impl FnMut(&T) -> bool) -> usize {
    let mut end = 1;
    while end <= items.len() && holds(&items[end - 1]) {
        end *= 2;
    }
    let start = end / 2;
    start + items[start..(end - 1).min(items.len())].partition_point(holds)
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
