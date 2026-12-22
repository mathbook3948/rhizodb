use std::mem::size_of;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::storage::ReadTransaction;

use super::datum::Datum;
use super::datum::Holder;
use super::datum::Limits;
use super::datum::heap_bytes;
use super::eval::Env;
use super::eval::Row;
use super::rows::Rows;

/// The bytes `row` takes as `holder` holds it: its slots and what its values own, as
/// [`heap_bytes`] counts them.
pub(crate) fn row_bytes(row: &[Datum], holder: Holder) -> usize {
    #[cfg(test)]
    tests::visited(row.len());
    walked_bytes(row, holder)
}

/// The bytes a row of the result takes before it becomes values: [`row_bytes`] of its slots,
/// and the spare slots its buffer holds past them, so a row that kept a wider buffer counts
/// the memory it holds.
pub(crate) fn result_row_bytes(row: &Row) -> usize {
    let spare = row.capacity().saturating_sub(row.len());
    #[cfg(test)]
    tests::spared(spare);
    row_bytes(row, Holder::Row).saturating_add(spare.saturating_mul(size_of::<Datum>()))
}

fn walked_bytes(row: &[Datum], holder: Holder) -> usize {
    row.iter().fold(
        size_of::<Row>().saturating_add(row.len().saturating_mul(size_of::<Datum>())),
        |bytes, value| bytes.saturating_add(heap_bytes(value, holder)),
    )
}

/// The bytes `rows` take, as [`row_bytes`] counts them shallowly.
pub(crate) fn rows_bytes(rows: &[Row]) -> usize {
    rows.iter().fold(0, |bytes, row| {
        bytes.saturating_add(row_bytes(row, Holder::Row))
    })
}

/// Fails when `held` bytes are more than a query may hold.
pub(crate) fn within(limits: Limits, held: usize) -> Result<(), Error> {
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
    /// Counts `bytes` more toward what the query holds, failing once that and the shared strings
    /// the query made pass what it may hold.
    pub(crate) fn charge(&self, bytes: usize) -> Result<(), Error> {
        let held = self.held.get().saturating_add(bytes);
        self.held.set(held);
        self.charged.set(self.charged.get().saturating_add(bytes));
        within(self.limits, held.saturating_add(self.now.ledger.live()))
    }

    /// Fails when the query could not also hold `bytes` that a step keeps only while it runs,
    /// without counting them.
    pub(crate) fn fits(&self, bytes: usize) -> Result<(), Error> {
        within(
            self.limits,
            self.held
                .get()
                .saturating_add(bytes)
                .saturating_add(self.now.ledger.live()),
        )
    }

    /// Counts `row`, which a clause adds to the rows it gives, as [`Env::charge`] does.
    pub(crate) fn hold(&self, row: &[Datum]) -> Result<(), Error> {
        self.charge(row_bytes(row, Holder::Row))
    }

    /// Counts `rows`, which a clause is about to read, and says where to settle once it
    /// returns. It fails nothing, since the rows were counted as they were given, and leaves the
    /// recursive callers no error to carry, so their frames stay small.
    #[inline(never)]
    pub(crate) fn enter(&self, rows: &[Row]) -> Mark {
        self.enter_counted(rows_bytes(rows))
    }

    /// [`Env::enter`] for rows that [`Env::settle`] already counted as the bytes it returned, so
    /// a clause that reads the rows of the clause before it does not walk them again.
    pub(crate) fn enter_counted(&self, input: usize) -> Mark {
        let mark = Mark {
            base: self.held.get(),
            input,
        };
        self.held.set(mark.base.saturating_add(mark.input));
        mark
    }

    /// Counts the rows in `result` that a clause entered at `mark` gave, turning it into an error
    /// when they pass what the query may hold, and then forgets what the clause counted, since it
    /// held it only while it ran. The rows the clause read are gone by then, since it took them
    /// and either gave them on, as a projection does once it sets its items in them, or dropped
    /// them, so the rows it gave count alone.
    /// Says how many bytes the rows it gave count for, which [`Env::enter_counted`] takes for the
    /// clause that reads them next, or nothing once the clause failed.
    /// When `changed` is given, the clause gave the rows it read with `changed` bytes added or
    /// taken, as a `LET` or a filter does, so the rows it gave count for what the rows it read
    /// did plus that, without a walk over every slot of every row.
    #[inline(never)]
    pub(crate) fn settle<A>(
        &self,
        mark: Mark,
        result: &mut Result<(Rows, A), Error>,
        changed: Option<isize>,
    ) -> Option<usize> {
        let mut counted = None;
        if let Ok((out, _)) = result {
            self.held.set(mark.base);
            let bytes = match changed {
                Some(changed) => mark.input.saturating_add_signed(changed),
                None => rows_bytes(out),
            };
            #[cfg(test)]
            assert_eq!(
                bytes,
                out.iter().fold(0, |bytes: usize, row| bytes
                    .saturating_add(walked_bytes(row, Holder::Row))),
                "the bytes a clause's rows were counted for differ from what they hold"
            );
            match self.charge(bytes) {
                Ok(()) => counted = Some(bytes),
                Err(error) => *result = Err(error),
            }
        }
        self.held.set(mark.base);
        counted
    }

    /// [`Env::settle`] for a clause that gives rows alone.
    #[inline(never)]
    pub(crate) fn settle_rows(&self, mark: Mark, result: &mut Result<Rows, Error>) {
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

    /// The error of a query that holds more than it may, as the whole result, which a caller
    /// returns as it is without keeping an error of its own on the stack.
    #[cold]
    #[inline(never)]
    pub(crate) fn exceeded<R>(&self) -> Result<R, Error> {
        Err(within(self.limits, usize::MAX).err().unwrap_or_else(|| {
            Error::new(
                ErrorKind::QueryMemoryExceeded,
                "a query held too many bytes of rows",
            )
        }))
    }
}

const RUN: u32 = 64;

/// The bytes of the rows a scan keeps, counted toward what the query may hold a run of rows at
/// a time, so keeping a row costs an addition and the query holds at most one run of 64 rows
/// that it has not counted.
#[derive(Debug, Default)]
pub(crate) struct Tally {
    bytes: usize,
    rows: u32,
}

impl Tally {
    /// Adds the `bytes` of one row kept, and counts the run it ends, as [`Env::charge`] does.
    #[inline(always)]
    pub(crate) fn keep<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        bytes: usize,
    ) -> Result<(), Error> {
        self.bytes = self.bytes.saturating_add(bytes);
        self.rows += 1;
        if self.rows < RUN {
            return Ok(());
        }
        self.count(env)
    }

    /// Counts the rows kept since the last run ended.
    #[inline(never)]
    pub(crate) fn count<T: ReadTransaction>(&mut self, env: &Env<'_, T>) -> Result<(), Error> {
        self.rows = 0;
        env.charge(std::mem::take(&mut self.bytes))
    }
}

/// What a query held before a clause began, and what the rows the clause reads add to it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Mark {
    base: usize,
    input: usize,
}

#[cfg(test)]
pub(crate) use tests::walked;

#[cfg(test)]
#[path = "budget.test.rs"]
mod tests;
