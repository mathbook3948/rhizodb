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

/// Fails unless `rows` fit in what one query may hold.
pub(crate) fn check_rows(limits: Limits, rows: &[Row]) -> Result<(), Error> {
    check(limits, rows_bytes(rows))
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

    /// Runs `run` and then forgets what it counted, since what it held is gone once it returns.
    pub(crate) fn scoped<R>(&self, run: impl FnOnce() -> R) -> R {
        let base = self.held.get();
        let result = run();
        self.held.set(base);
        result
    }

    /// Applies `apply` to `rows`, counting `rows` while it runs and the rows it gives once it
    /// returns, beside what [`Env::hold`] counts as it gives them.
    pub(crate) fn counting<A>(
        &self,
        rows: Vec<Row>,
        apply: impl FnOnce(Vec<Row>) -> Result<(Vec<Row>, A), Error>,
    ) -> Result<(Vec<Row>, A), Error> {
        self.scoped(|| {
            let base = self.held.get();
            let input = rows_bytes(&rows);
            self.charge(input)?;
            let (out, applied) = apply(rows)?;
            self.held.set(base.saturating_add(input));
            self.charge(rows_bytes(&out))?;
            Ok((out, applied))
        })
    }
}
