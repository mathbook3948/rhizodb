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
    /// stable sort gives without paying for stability within a run. Each pass places every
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
            run.sort_unstable_by(&mut compare);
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
            let (mut a, mut b, mut at) = (0, 0, 0);
            let (mut streak, mut second_wins, mut gallop) = (0, false, GALLOP);
            while a < first.len() && b < second.len() {
                if streak >= gallop {
                    let taken = if second_wins {
                        let ahead = &first[a];
                        let taken = leading(&second[b..], |item| compare(item, ahead).is_lt());
                        self.copy(left, &second[b..b + taken], &mut to[at..at + taken])?;
                        b += taken;
                        taken
                    } else {
                        let ahead = &second[b];
                        let taken = leading(&first[a..], |item| compare(ahead, item).is_ge());
                        self.copy(left, &first[a..a + taken], &mut to[at..at + taken])?;
                        a += taken;
                        taken
                    };
                    at += taken;
                    gallop = if taken >= GALLOP {
                        gallop.saturating_sub(1).max(1)
                    } else {
                        gallop + 2
                    };
                    streak = 0;
                    continue;
                }
                self.tick(left, 1)?;
                let takes_second = compare(&second[b], &first[a]) == Ordering::Less;
                streak = if takes_second == second_wins {
                    streak + 1
                } else {
                    1
                };
                second_wins = takes_second;
                if takes_second {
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
