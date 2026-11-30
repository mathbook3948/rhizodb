use std::mem::size_of;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::storage::ReadTransaction;

use super::datum::Datum;
use super::datum::Limits;
use super::datum::heap_bytes;
use super::eval::Env;
use super::eval::Row;

/// The bytes `row` takes as a query holds it: its slots and what its strings, byte strings and
/// paths own, with each list and map counted deeply only when `deep` is set.
pub(crate) fn row_bytes(row: &[Datum], deep: bool) -> usize {
    row.iter().fold(
        size_of::<Row>().saturating_add(row.len().saturating_mul(size_of::<Datum>())),
        |bytes, value| bytes.saturating_add(heap_bytes(value, deep)),
    )
}

/// The bytes `rows` take, as [`row_bytes`] counts them shallowly.
pub(crate) fn rows_bytes(rows: &[Row]) -> usize {
    rows.iter()
        .fold(0, |bytes, row| bytes.saturating_add(row_bytes(row, false)))
}

fn check(limits: Limits, held: usize) -> Result<(), Error> {
    if held > limits.query_bytes {
        return Err(Error::new(
            ErrorKind::QueryMemoryExceeded,
            format!(
                "a query cannot hold more than {} bytes of rows at once",
                limits.query_bytes
            ),
        ));
    }
    Ok(())
}

impl<T: ReadTransaction> Env<'_, T> {
    /// Counts `bytes` more toward what the query holds, failing once it holds more than it may.
    pub(crate) fn charge(&self, bytes: usize) -> Result<(), Error> {
        let held = self.held.get().saturating_add(bytes);
        self.held.set(held);
        self.charged.set(self.charged.get().saturating_add(bytes));
        check(self.limits, held)
    }

    /// Counts `row`, which a clause adds to the rows it gives, as [`Env::charge`] does.
    pub(crate) fn hold(&self, row: &[Datum]) -> Result<(), Error> {
        self.charge(row_bytes(row, false))
    }

    /// Counts `rows`, which a clause is about to read, and says where to settle once it
    /// returns. It fails nothing, since the rows were counted as they were given, and leaves the
    /// recursive callers no error to carry, so their frames stay small.
    #[inline(never)]
    pub(crate) fn enter(&self, rows: &[Row]) -> Mark {
        let mark = Mark {
            base: self.held.get(),
            input: rows_bytes(rows),
        };
        self.held.set(mark.base.saturating_add(mark.input));
        mark
    }

    /// Counts the rows in `result` that a clause entered at `mark` gave, turning it into an error
    /// when they pass what the query may hold, and then forgets what the clause counted, since it
    /// held it only while it ran. The rows the clause read are gone by then, since it took them
    /// and either gave them on, as a projection does once it sets its items in them, or dropped
    /// them, so the rows it gave count alone.
    #[inline(never)]
    pub(crate) fn settle<A>(&self, mark: Mark, result: &mut Result<(Vec<Row>, A), Error>) {
        if let Ok((out, _)) = result {
            self.held.set(mark.base);
            if let Err(error) = self.charge(rows_bytes(out)) {
                *result = Err(error);
            }
        }
        self.held.set(mark.base);
    }

    /// [`Env::settle`] for a clause that gives rows alone.
    #[inline(never)]
    pub(crate) fn settle_rows(&self, mark: Mark, result: &mut Result<Vec<Row>, Error>) {
        if let Ok(out) = result {
            self.held.set(mark.base);
            if let Err(error) = self.charge(rows_bytes(out)) {
                *result = Err(error);
            }
        }
        self.held.set(mark.base);
    }

    /// Counts every one of `rows`, as [`Env::hold`] does, and says whether they pass what the
    /// query may hold, which [`Env::exceeded`] then reports.
    #[inline(never)]
    pub(crate) fn passes(&self, rows: &[Row]) -> bool {
        rows.iter().any(|row| self.hold(row).is_err())
    }

    /// The error of a query that holds more than it may.
    #[cold]
    #[inline(never)]
    pub(crate) fn exceeded(&self) -> Error {
        check(self.limits, usize::MAX).err().unwrap_or_else(|| {
            Error::new(
                ErrorKind::QueryMemoryExceeded,
                "a query held too many bytes of rows",
            )
        })
    }
}

/// What a query held before a clause began, and what the rows the clause reads add to it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Mark {
    base: usize,
    input: usize,
}
