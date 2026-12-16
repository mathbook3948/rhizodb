use std::fmt;
use std::iter::FusedIterator;

use crate::database::Backend;
use crate::error::Error;
use crate::query;
use crate::result::Value;
use crate::storage::Storage;

use self_cell::self_cell;

type Read<'tx> = <Backend as Storage>::Read<'tx>;

type Write<'tx> = <Backend as Storage>::Write<'tx>;

type OwnRun<'q> = query::Run<'q, Read<'q>>;

self_cell!(
    struct Running<'db> {
        owner: query::Own<'db, Read<'db>>,
        #[not_covariant]
        dependent: OwnRun,
    }
);

/// A read query bound to its parameters, made by
/// [`ReadTransaction::prepare`](crate::ReadTransaction::prepare),
/// [`WriteTransaction::prepare`](crate::WriteTransaction::prepare), or
/// [`Database::prepare`](crate::Database::prepare). [`Statement::rows`] runs it and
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
    query: Prepared<'tx>,
}

enum Prepared<'tx> {
    Read(query::Query<'tx, Read<'tx>>),
    Write(query::Query<'tx, Write<'tx>>),
    Database(query::Fresh<'tx, Backend>),
}

impl<'tx> Statement<'tx> {
    pub(crate) fn read(query: query::Query<'tx, Read<'tx>>) -> Self {
        Self {
            query: Prepared::Read(query),
        }
    }

    pub(crate) fn write(query: query::Query<'tx, Write<'tx>>) -> Self {
        Self {
            query: Prepared::Write(query),
        }
    }

    pub(crate) fn database(query: query::Fresh<'tx, Backend>) -> Self {
        Self {
            query: Prepared::Database(query),
        }
    }

    /// Column names in projection order.
    pub fn columns(&self) -> &[String] {
        match &self.query {
            Prepared::Read(query) => query.columns(),
            Prepared::Write(query) => query.columns(),
            Prepared::Database(query) => query.columns(),
        }
    }

    /// Runs the statement and gives its rows one at a time, in the order `execute` returns
    /// them where it was prepared. Each call runs it again from the start, with a statement time
    /// of its own, and a statement of a [`Database`](crate::Database) reads the graph as it is
    /// committed when the call is made.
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
        let run = match &mut self.query {
            Prepared::Read(query) => Run::Read(query.run()),
            Prepared::Write(query) => Run::Write(query.run()),
            Prepared::Database(query) => {
                let query = &*query;
                match query.take() {
                    Ok(own) => Run::Own {
                        columns: query.columns(),
                        run: Some(Running::new(own, |own| own.run(own.tx()))),
                    },
                    Err(error) => Run::Failed {
                        columns: query.columns(),
                        error: Some(error),
                    },
                }
            }
        };
        Rows { run }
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
/// Within the same limits, a run gives exactly the rows that `execute` returns for the query where
/// it was prepared, in the same order, and fails with the error `execute` fails with. A failing run can give rows before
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
    run: Run<'s>,
}

enum Run<'s> {
    Read(query::Run<'s, Read<'s>>),
    Write(query::Run<'s, Write<'s>>),
    Own {
        columns: &'s [String],
        run: Option<Running<'s>>,
    },
    Failed {
        columns: &'s [String],
        error: Option<Error>,
    },
}

impl Rows<'_> {
    /// Column names in projection order.
    pub fn columns(&self) -> &[String] {
        match &self.run {
            Run::Read(run) => run.columns(),
            Run::Write(run) => run.columns(),
            Run::Own { columns, .. } | Run::Failed { columns, .. } => columns,
        }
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
        match &mut self.run {
            Run::Read(run) => run.next().transpose(),
            Run::Write(run) => run.next().transpose(),
            Run::Own { run, .. } => {
                let next = run.as_mut()?.with_dependent_mut(|_, run| run.next());
                if !matches!(next, Ok(Some(_))) {
                    *run = None;
                }
                next.transpose()
            }
            Run::Failed { error, .. } => error.take().map(Err),
        }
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
