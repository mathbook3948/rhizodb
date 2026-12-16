use std::fmt;
use std::iter::FusedIterator;

use crate::database::Backend;
use crate::error::Error;
use crate::query;
use crate::result::Value;
use crate::storage::Storage;

type Read<'tx> = <Backend as Storage>::Read<'tx>;

/// A read query bound to its parameters in a [`ReadTransaction`](crate::ReadTransaction), made by
/// [`ReadTransaction::prepare`](crate::ReadTransaction::prepare). [`Statement::rows`] runs it and
/// gives its rows one at a time, so a host reads a result of any size without holding it whole,
/// and stops reading whenever it likes.
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::Parameters;
/// use rhizodb::Value;
///
/// let db = Database::in_memory()?;
/// db.execute("UNWIND range(1, 1000) AS n INSERT (:Item {n: n})", &Parameters::new())?;
/// let tx = db.begin_read()?;
/// let mut statement = tx.prepare("MATCH (i:Item) RETURN i.n AS n", &Parameters::new())?;
/// let mut total = 0;
/// for row in statement.rows() {
///     total += row?[0].as_i64().unwrap_or(0);
/// }
/// assert_eq!(total, 500_500);
/// let first = statement.rows().next().transpose()?;
/// assert!(first.is_some());
/// # Ok::<(), rhizodb::Error>(())
/// ```
///
/// A statement is [`Send`] but not [`Sync`], and the [`Rows`] it gives are neither, so a host
/// that reads rows across `.await` points reads them on one thread, for example in
/// `spawn_blocking`.
///
/// ```compile_fail
/// fn share<T: Sync>(_: &T) {}
/// let db = rhizodb::Database::in_memory()?;
/// let tx = db.begin_read()?;
/// share(&tx.prepare("RETURN 1", &rhizodb::Parameters::new())?);
/// # Ok::<(), rhizodb::Error>(())
/// ```
pub struct Statement<'tx> {
    query: query::Query<'tx, Read<'tx>>,
}

impl<'tx> Statement<'tx> {
    pub(crate) fn new(query: query::Query<'tx, Read<'tx>>) -> Self {
        Self { query }
    }

    /// Column names in projection order.
    pub fn columns(&self) -> &[String] {
        self.query.columns()
    }

    /// Runs the statement and gives its rows one at a time, in the order
    /// [`ReadTransaction::execute`](crate::ReadTransaction::execute) returns them. Each call runs
    /// it again from the start, with a statement time of its own.
    ///
    /// The run holds only what its clauses need to hold, such as the rows a sort or an aggregate
    /// collects, and not the rows it has yet to give, so the result counts toward
    /// [`OpenOptions::max_query_bytes`](crate::OpenOptions::max_query_bytes) only as far as it
    /// is held, and a row it gave belongs to the host. The run reads on the calling thread, and
    /// stops reading as soon as the host drops it.
    ///
    /// The run is a running query from this call until it ends or drops, so
    /// [`OpenOptions::max_query_time`](crate::OpenOptions::max_query_time) counts the time the
    /// host spends between rows, and [`Database::interrupt`](crate::Database::interrupt) stops
    /// it.
    pub fn rows(&mut self) -> Rows<'_> {
        Rows {
            run: self.query.run(),
        }
    }
}

impl fmt::Debug for Statement<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Statement")
            .field("columns", &self.columns())
            .finish_non_exhaustive()
    }
}

/// The rows of one run of a [`Statement`], given one at a time as an [`Iterator`].
///
/// Within the same limits, a run gives exactly the rows that
/// [`ReadTransaction::execute`](crate::ReadTransaction::execute) returns for the query, in the
/// same order, and fails with the error `execute` fails with. A failing run can give rows before
/// its error, since it reads only as far as the rows asked for, and the error comes in place of
/// the next row. After an error or the last row it gives `None`.
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::ErrorKind;
/// use rhizodb::Parameters;
/// use rhizodb::Value;
///
/// let db = Database::in_memory()?;
/// let tx = db.begin_read()?;
/// let mut statement = tx.prepare("UNWIND [2, 1, 0] AS x RETURN 2 / x AS y", &Parameters::new())?;
/// let mut rows = statement.rows();
/// assert_eq!(rows.columns(), ["y"]);
/// assert_eq!(rows.next().transpose()?, Some(vec![Value::Integer(1)]));
/// assert_eq!(rows.next().transpose()?, Some(vec![Value::Integer(2)]));
/// let error = rows.next().and_then(Result::err).map(|error| error.kind());
/// assert_eq!(error, Some(ErrorKind::DivisionByZero));
/// assert!(rows.next().is_none());
/// # Ok::<(), rhizodb::Error>(())
/// ```
///
/// ```compile_fail
/// fn send<T: Send>(_: T) {}
/// let db = rhizodb::Database::in_memory()?;
/// let tx = db.begin_read()?;
/// let mut statement = tx.prepare("RETURN 1", &rhizodb::Parameters::new())?;
/// send(statement.rows());
/// # Ok::<(), rhizodb::Error>(())
/// ```
#[must_use = "a run reads nothing until its rows are read"]
pub struct Rows<'s> {
    run: query::Run<'s, Read<'s>>,
}

impl Rows<'_> {
    /// Column names in projection order.
    pub fn columns(&self) -> &[String] {
        self.run.columns()
    }

    /// The position of the column `name` in each row, or `None` when no column has that name.
    /// When two columns share the name, the first.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns().iter().position(|column| column == name)
    }
}

impl Iterator for Rows<'_> {
    type Item = Result<Vec<Value>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.run.next().transpose()
    }
}

impl FusedIterator for Rows<'_> {}

impl fmt::Debug for Rows<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Rows")
            .field("columns", &self.columns())
            .finish_non_exhaustive()
    }
}
