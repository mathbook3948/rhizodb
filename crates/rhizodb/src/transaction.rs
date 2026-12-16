use std::fmt;
use std::marker::PhantomData;

use crate::database::Backend;
use crate::error::Error;
use crate::error::ErrorKind;
use crate::graph::GraphError;
use crate::graph::GraphTx;
use crate::graph::IndexTarget;
use crate::graph::VectorMetric;
use crate::query;
use crate::query::Query;
use crate::query::Statements;
use crate::query::View;
use crate::query::WriteFailure;
use crate::result::Parameters;
use crate::result::QueryResult;
use crate::statement::Statement;
use crate::storage::Storage;
use crate::temporal;
use crate::temporal::DateTime;

/// A snapshot of the graph that several queries read, begun with
/// [`Database::begin_read`](crate::Database::begin_read). Commits made after it began stay out of
/// its view. Dropping it ends it. Threads can share it and run queries on it at once.
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::ErrorKind;
/// use rhizodb::Parameters;
///
/// let db = Database::in_memory()?;
/// let snapshot = db.begin_read()?;
/// let error = snapshot.execute("INSERT ()", &Parameters::new()).unwrap_err();
/// assert_eq!(error.kind(), ErrorKind::ReadOnlyTransaction);
/// assert!(snapshot.execute("MATCH (n) RETURN n", &Parameters::new())?.rows().is_empty());
/// # Ok::<(), rhizodb::Error>(())
/// ```
#[derive(Debug)]
pub struct ReadTransaction<'db> {
    tx: GraphTx<<Backend as Storage>::Read<'db>>,
    began: DateTime,
    statements: &'db Statements,
}

impl<'db> ReadTransaction<'db> {
    pub(crate) fn new(
        tx: GraphTx<<Backend as Storage>::Read<'db>>,
        statements: &'db Statements,
    ) -> Self {
        Self {
            tx,
            began: temporal::now(),
            statements,
        }
    }

    /// Runs one GQL query on the snapshot and returns its rows. A failed query leaves the
    /// transaction usable.
    ///
    /// Fails with the kind that names what is wrong with the query, such as a syntax, binding,
    /// type, or value error, and with
    /// [`ErrorKind::ReadOnlyTransaction`](crate::ErrorKind::ReadOnlyTransaction) for a query that
    /// updates the graph, before it reads data.
    /// It fails with
    /// [`ErrorKind::QueryMemoryExceeded`](crate::ErrorKind::QueryMemoryExceeded),
    /// [`ErrorKind::QueryTimedOut`](crate::ErrorKind::QueryTimedOut), or
    /// [`ErrorKind::QueryInterrupted`](crate::ErrorKind::QueryInterrupted) when a limit of
    /// [`OpenOptions`](crate::OpenOptions) or [`Database::interrupt`](crate::Database::interrupt)
    /// stops it.
    pub fn execute(&self, query: &str, parameters: &Parameters) -> Result<QueryResult, Error> {
        query::execute_read(&self.tx, &self.began, self.statements, query, parameters)
    }

    /// Parses and binds one GQL query with its parameters, to read its rows one at a time with
    /// [`Statement::rows`] instead of all at once.
    ///
    /// Fails as [`ReadTransaction::execute`] fails before it reads data: with the kind that
    /// names what is wrong with the query text or its parameters, and with
    /// [`ErrorKind::UpdatingStatement`](crate::ErrorKind::UpdatingStatement) for a query that
    /// updates the graph.
    pub fn prepare(&self, query: &str, parameters: &Parameters) -> Result<Statement<'_>, Error> {
        let (program, values) = query::prepare(self.statements, query, parameters)?;
        let view = View {
            tx: &self.tx,
            began: &self.began,
        };
        Ok(Statement::read(Query::new(
            view,
            self.statements,
            program,
            values,
        )))
    }
}

/// A transaction whose queries take effect together, begun with
/// [`Database::begin_write`](crate::Database::begin_write). Its queries see its own writes, and
/// other transactions see them only after [`WriteTransaction::commit`]. Dropping it without a
/// commit rolls it back.
///
/// It stays on the thread that began it, so a second write begun on that thread can fail
/// instead of waiting for itself. A host that holds a write across `.await` points runs it on
/// one thread, for example in `spawn_blocking`.
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::ErrorKind;
/// use rhizodb::Parameters;
///
/// let db = Database::in_memory()?;
/// let mut tx = db.begin_write()?;
/// tx.execute("INSERT (:Kept)", &Parameters::new())?;
/// assert!(tx.execute("RETURN 1 / 0", &Parameters::new()).is_err());
/// let error = tx.execute("INSERT (:Lost)", &Parameters::new()).unwrap_err();
/// assert_eq!(error.kind(), ErrorKind::TransactionAborted);
/// tx.rollback()?;
/// assert!(db.execute("MATCH (n) RETURN n", &Parameters::new())?.rows().is_empty());
/// # Ok::<(), rhizodb::Error>(())
/// ```
///
/// ```compile_fail
/// fn send<T: Send>(_: T) {}
/// let db = rhizodb::Database::in_memory()?;
/// send(db.begin_write()?);
/// # Ok::<(), rhizodb::Error>(())
/// ```
///
/// ```compile_fail
/// fn share<T: Sync>(_: &T) {}
/// let db = rhizodb::Database::in_memory()?;
/// share(&db.begin_write()?);
/// # Ok::<(), rhizodb::Error>(())
/// ```
#[must_use = "a write transaction rolls back when it is dropped without a commit"]
pub struct WriteTransaction<'db> {
    tx: Option<GraphTx<<Backend as Storage>::Write<'db>>>,
    began: DateTime,
    statements: &'db Statements,
    on_its_thread: PhantomData<*const ()>,
}

impl<'db> WriteTransaction<'db> {
    pub(crate) fn new(
        tx: GraphTx<<Backend as Storage>::Write<'db>>,
        statements: &'db Statements,
    ) -> Self {
        Self {
            tx: Some(tx),
            began: temporal::now(),
            statements,
            on_its_thread: PhantomData,
        }
    }

    /// Runs one GQL query in the transaction and returns its rows. A query that fails while it
    /// runs, or panics, rolls back the whole transaction. A query that fails before it runs,
    /// with a syntax or binding error or a missing or invalid parameter, leaves the transaction
    /// as it was, so the host fixes the query and carries on.
    ///
    /// Fails with the kind that names what is wrong with the query, such as a syntax, binding,
    /// type, or value error, and with
    /// [`ErrorKind::TransactionAborted`](crate::ErrorKind::TransactionAborted) on every call
    /// after a query rolled the transaction back.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::ErrorKind;
    /// use rhizodb::Parameters;
    /// use rhizodb::Value;
    ///
    /// let db = Database::in_memory()?;
    /// let mut tx = db.begin_write()?;
    /// tx.execute("INSERT (:Person {name: 'Ada'})", &Parameters::new())?;
    /// let typo = tx.execute("MATCH (p:Person RETURN p", &Parameters::new()).unwrap_err();
    /// assert!(matches!(typo.kind(), ErrorKind::Syntax(_)));
    /// tx.execute("INSERT (:Person {name: 'Grace'})", &Parameters::new())?;
    /// tx.commit()?;
    /// let count = db.execute("MATCH (p:Person) RETURN count(*)", &Parameters::new())?;
    /// assert_eq!(count.rows(), [vec![Value::Integer(2)]]);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    /// It fails with
    /// [`ErrorKind::QueryMemoryExceeded`](crate::ErrorKind::QueryMemoryExceeded),
    /// [`ErrorKind::QueryTimedOut`](crate::ErrorKind::QueryTimedOut), or
    /// [`ErrorKind::QueryInterrupted`](crate::ErrorKind::QueryInterrupted) when a limit of
    /// [`OpenOptions`](crate::OpenOptions) or [`Database::interrupt`](crate::Database::interrupt)
    /// stops it.
    pub fn execute(&mut self, query: &str, parameters: &Parameters) -> Result<QueryResult, Error> {
        let mut tx = self.tx.take().ok_or_else(aborted)?;
        match query::execute_write(&mut tx, &self.began, self.statements, query, parameters) {
            Ok(result) => {
                self.tx = Some(tx);
                Ok(result)
            }
            Err(WriteFailure::Untouched(error)) => {
                self.tx = Some(tx);
                Err(error)
            }
            Err(WriteFailure::Aborted(error)) => Err(error),
        }
    }

    /// Parses and binds one GQL query with its parameters, to read its rows one at a time with
    /// [`Statement::rows`] instead of all at once. Each run reads the graph as the transaction
    /// sees it then, with its own writes, and the transaction takes no other query until the
    /// statement is dropped. A run that fails leaves the transaction as it was, since it only
    /// reads. Like any statement it is [`Send`], so a scoped thread may read it while the
    /// transaction's own thread waits for it.
    ///
    /// Fails as [`WriteTransaction::execute`] fails before it reads data: with the kind that
    /// names what is wrong with the query text or its parameters, with
    /// [`ErrorKind::UpdatingStatement`](crate::ErrorKind::UpdatingStatement) for a query that
    /// updates the graph, and with
    /// [`ErrorKind::TransactionAborted`](crate::ErrorKind::TransactionAborted) after a query in
    /// the transaction has failed. A failure to prepare leaves the transaction as it was.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::Parameters;
    ///
    /// let db = Database::in_memory()?;
    /// let mut tx = db.begin_write()?;
    /// tx.execute("UNWIND range(1, 3) AS n INSERT (:Draft {n: n})", &Parameters::new())?;
    /// let mut statement = tx.prepare("MATCH (d:Draft) RETURN d.n", &Parameters::new())?;
    /// assert_eq!(statement.rows().count(), 3);
    /// drop(statement);
    /// tx.rollback()?;
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn prepare(&self, query: &str, parameters: &Parameters) -> Result<Statement<'_>, Error> {
        let tx = self.tx.as_ref().ok_or_else(aborted)?;
        let (program, values) = query::prepare(self.statements, query, parameters)?;
        let view = View {
            tx,
            began: &self.began,
        };
        Ok(Statement::write(Query::new(
            view,
            self.statements,
            program,
            values,
        )))
    }

    /// Creates the keyword index `name` in the transaction, as
    /// [`Database::create_keyword_index`](crate::Database::create_keyword_index) does, so it
    /// becomes durable with the transaction's other writes in one commit. Queries later in the
    /// transaction search it, and a rollback leaves no trace of it.
    ///
    /// Fails as that method does, except that it holds the thread's write transaction itself.
    /// A failure rolls back the whole transaction, and every call after it fails with
    /// [`ErrorKind::TransactionAborted`](crate::ErrorKind::TransactionAborted).
    pub fn create_keyword_index(
        &mut self,
        name: &str,
        target: IndexTarget<'_>,
        properties: &[&str],
    ) -> Result<(), Error> {
        self.define(|tx| tx.create_keyword_index(name, target, properties))
    }

    /// Creates the vector index `name` in the transaction, as
    /// [`Database::create_vector_index`](crate::Database::create_vector_index) does, so it
    /// becomes durable with the transaction's other writes in one commit. Queries later in the
    /// transaction search it, and a rollback leaves no trace of it.
    ///
    /// Fails as that method does, except that it holds the thread's write transaction itself.
    /// A failure rolls back the whole transaction, and every call after it fails with
    /// [`ErrorKind::TransactionAborted`](crate::ErrorKind::TransactionAborted).
    pub fn create_vector_index(
        &mut self,
        name: &str,
        target: IndexTarget<'_>,
        property: &str,
        dimension: usize,
        metric: VectorMetric,
    ) -> Result<(), Error> {
        self.define(|tx| tx.create_vector_index(name, target, property, dimension, metric))
    }

    /// Creates the property index `name` in the transaction, as
    /// [`Database::create_property_index`](crate::Database::create_property_index) does, so it
    /// becomes durable with the transaction's other writes in one commit. Queries later in the
    /// transaction look values up through it, and a rollback leaves no trace of it.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::IndexTarget;
    /// use rhizodb::Parameters;
    ///
    /// let db = Database::in_memory()?;
    /// let mut tx = db.begin_write()?;
    /// tx.execute("INSERT (:Settings {version: 1})", &Parameters::new())?;
    /// tx.create_property_index("person_id", IndexTarget::Label("Person"), "id")?;
    /// tx.create_property_index("place_id", IndexTarget::Label("Place"), "id")?;
    /// tx.commit()?;
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    ///
    /// Fails as that method does, except that it holds the thread's write transaction itself.
    /// A failure rolls back the whole transaction, and every call after it fails with
    /// [`ErrorKind::TransactionAborted`](crate::ErrorKind::TransactionAborted).
    pub fn create_property_index(
        &mut self,
        name: &str,
        target: IndexTarget<'_>,
        property: &str,
    ) -> Result<(), Error> {
        self.define(|tx| tx.create_property_index(name, target, property))
    }

    /// Creates the unique index `name` in the transaction, as
    /// [`Database::create_unique_index`](crate::Database::create_unique_index) does, so it
    /// becomes durable with the transaction's other writes in one commit. Queries later in the
    /// transaction look values up through it and may not give two elements one value, and a
    /// rollback leaves no trace of it.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::ErrorKind;
    /// use rhizodb::IndexTarget;
    /// use rhizodb::Parameters;
    ///
    /// let db = Database::in_memory()?;
    /// let mut tx = db.begin_write()?;
    /// tx.execute("INSERT (:Tag {name: 'rust'}), (:Tag {name: 'rust'})", &Parameters::new())?;
    /// let error = tx.create_unique_index("tag_name", IndexTarget::Label("Tag"), "name").unwrap_err();
    /// assert_eq!(error.kind(), ErrorKind::UniqueViolation);
    /// tx.rollback()?;
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    ///
    /// Fails as that method does, except that it holds the thread's write transaction itself.
    /// A failure rolls back the whole transaction, and every call after it fails with
    /// [`ErrorKind::TransactionAborted`](crate::ErrorKind::TransactionAborted).
    pub fn create_unique_index(
        &mut self,
        name: &str,
        target: IndexTarget<'_>,
        property: &str,
    ) -> Result<(), Error> {
        self.define(|tx| tx.create_unique_index(name, target, property))
    }

    fn define(
        &mut self,
        create: impl FnOnce(&mut GraphTx<<Backend as Storage>::Write<'db>>) -> Result<(), GraphError>,
    ) -> Result<(), Error> {
        let mut tx = self.tx.take().ok_or_else(aborted)?;
        create(&mut tx)?;
        self.tx = Some(tx);
        Ok(())
    }

    /// Makes the transaction's writes durable and visible to transactions that begin after it.
    ///
    /// Fails with [`ErrorKind::TransactionAborted`](crate::ErrorKind::TransactionAborted) when a
    /// query in the transaction failed, which rolled it back, and with
    /// [`ErrorKind::NotWriter`](crate::ErrorKind::NotWriter) when the database stopped being the
    /// writer while the transaction was open. A commit that fails with
    /// [`ErrorKind::Storage`](crate::ErrorKind::Storage) may or may not have taken effect, as
    /// the crate guide describes.
    pub fn commit(self) -> Result<(), Error> {
        Ok(self.tx.ok_or_else(aborted)?.commit()?)
    }

    /// Discards the transaction's writes. Rolling back a transaction that a failed query already
    /// rolled back succeeds. It adds no [`ErrorKind`]s of its own to the ones every call can fail
    /// with.
    pub fn rollback(self) -> Result<(), Error> {
        match self.tx {
            Some(tx) => Ok(tx.rollback()?),
            None => Ok(()),
        }
    }
}

impl fmt::Debug for WriteTransaction<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WriteTransaction")
            .field("aborted", &self.tx.is_none())
            .finish_non_exhaustive()
    }
}

fn aborted() -> Error {
    Error::new(
        ErrorKind::TransactionAborted,
        "the transaction was rolled back after a query in it failed",
    )
}
