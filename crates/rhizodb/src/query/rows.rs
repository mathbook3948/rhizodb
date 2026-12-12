use std::ops::Deref;
use std::ops::DerefMut;

use super::eval::Row;
use super::reap::reap;
use super::reap::reaping;

/// The rows a clause holds. Dropped while its thread lets go of what a stopped query held, it
/// hands them to [`reap`], so the query returns without freeing them first.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Rows(Vec<Row>);

impl Rows {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self(Vec::with_capacity(capacity))
    }

    /// Holds only `row`.
    pub(crate) fn one(row: Row) -> Self {
        Self(vec![row])
    }

    /// Splits off the rows from `at` on, leaving the ones before it.
    pub(crate) fn split_off(&mut self, at: usize) -> Self {
        Self(self.0.split_off(at))
    }

    /// The rows as a plain vector, which a stop no longer hands to [`reap`].
    pub(crate) fn into_vec(mut self) -> Vec<Row> {
        std::mem::take(&mut self.0)
    }
}

impl Drop for Rows {
    fn drop(&mut self) {
        if !self.0.is_empty() && reaping() {
            reap(std::mem::take(&mut self.0));
        }
    }
}

impl Deref for Rows {
    type Target = Vec<Row>;

    fn deref(&self) -> &Vec<Row> {
        &self.0
    }
}

impl DerefMut for Rows {
    fn deref_mut(&mut self) -> &mut Vec<Row> {
        &mut self.0
    }
}

impl FromIterator<Row> for Rows {
    fn from_iter<I: IntoIterator<Item = Row>>(rows: I) -> Self {
        Self(rows.into_iter().collect())
    }
}

impl Extend<Row> for Rows {
    fn extend<I: IntoIterator<Item = Row>>(&mut self, rows: I) {
        self.0.extend(rows);
    }
}

impl IntoIterator for Rows {
    type Item = Row;
    type IntoIter = Taken;

    fn into_iter(self) -> Taken {
        Taken(self.into_vec().into_iter())
    }
}

/// The rows of [`Rows`] taken one at a time. The rows not yet taken go to [`reap`] as
/// [`Rows`] would.
#[derive(Debug, Default)]
pub(crate) struct Taken(std::vec::IntoIter<Row>);

impl Iterator for Taken {
    type Item = Row;

    #[inline]
    fn next(&mut self) -> Option<Row> {
        self.0.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl ExactSizeIterator for Taken {}

impl DoubleEndedIterator for Taken {
    fn next_back(&mut self) -> Option<Row> {
        self.0.next_back()
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        if self.0.len() > 0 && reaping() {
            reap(std::mem::take(&mut self.0));
        }
    }
}

impl<'r> IntoIterator for &'r Rows {
    type Item = &'r Row;
    type IntoIter = std::slice::Iter<'r, Row>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<'r> IntoIterator for &'r mut Rows {
    type Item = &'r mut Row;
    type IntoIter = std::slice::IterMut<'r, Row>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter_mut()
    }
}
