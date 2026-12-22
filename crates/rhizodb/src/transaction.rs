use std::fmt;
use std::marker::PhantomData;

use crate::database::Backend;
use crate::error::Error;
use crate::error::ErrorKind;
use crate::graph::GraphError;
use crate::graph::GraphTx;
use crate::graph::IndexTarget;
use crate::graph::Label;
use crate::graph::NodeId;
use crate::graph::NodeRecord;
use crate::graph::Properties;
use crate::graph::PropertyKey;
use crate::graph::RelationshipId;
use crate::graph::RelationshipRecord;
use crate::graph::RelationshipType;
use crate::graph::Token;
use crate::graph::TokenKind;
use crate::graph::VectorMetric;
use crate::query;
use crate::query::Query;
use crate::query::Statements;
use crate::query::View;
use crate::query::WriteFailure;
use crate::result::Parameters;
use crate::result::QueryResult;
use crate::result::Value;
use crate::statement::Statement;
use crate::storage::Storage;
use crate::temporal;
use crate::temporal::DateTime;
use crate::value::MAX_DEPTH;
use crate::value::PropertyValue;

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
    /// updates the graph, or
    /// [`ErrorKind::ImplicitTransactionRequired`](crate::ErrorKind::ImplicitTransactionRequired)
    /// for one with `CALL { ... } IN TRANSACTIONS`, before it reads data.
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
    recent: RecentTokens,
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
            recent: RecentTokens::default(),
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
    /// after a query rolled the transaction back. A query with `CALL { ... } IN TRANSACTIONS`,
    /// which commits transactions of its own, fails with
    /// [`ErrorKind::ImplicitTransactionRequired`](crate::ErrorKind::ImplicitTransactionRequired)
    /// before it runs.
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
        let mut held = Held {
            tx: &mut self.tx,
            kept: false,
        };
        let tx = held.tx.as_mut().ok_or_else(aborted)?;
        match query::execute_write(tx, &self.began, self.statements, query, parameters) {
            Ok(result) => {
                held.kept = true;
                Ok(result)
            }
            Err(WriteFailure::Untouched(error)) => {
                held.kept = true;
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

    /// Creates a node with `labels` and `properties` in the transaction and returns its ID, as
    /// `INSERT (:Label {key: $value})` does without a query to parse and plan, so a host that
    /// loads many nodes calls it once for each.
    ///
    /// A property whose value is [`Value::Null`] is left out, and a later entry for a key
    /// replaces an earlier one.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::Parameters;
    /// use rhizodb::Value;
    ///
    /// let db = Database::in_memory()?;
    /// let mut tx = db.begin_write()?;
    /// let ann = tx.create_node(&["Person"], [("name", Value::from("Ann")), ("age", Value::from(41))])?;
    /// let bob = tx.create_node(&["Person"], [("name", Value::from("Bob"))])?;
    /// tx.create_relationship(ann, "KNOWS", bob, [("since", Value::from(2019))])?;
    /// tx.commit()?;
    ///
    /// let knows = "MATCH (:Person {name: 'Ann'})-[k:KNOWS]->(b) RETURN b.name, k.since";
    /// let result = db.execute(knows, &Parameters::new())?;
    /// assert_eq!(result.rows(), [[Value::from("Bob"), Value::from(2019)]]);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    ///
    /// Fails with [`ErrorKind::InvalidPropertyType`](crate::ErrorKind::InvalidPropertyType) when
    /// a value cannot be stored as a property, such as a map, a graph element, a null inside a
    /// list, or a list nested deeper than 64 levels, and with
    /// [`ErrorKind::UniqueViolation`](crate::ErrorKind::UniqueViolation) when a unique index
    /// already holds one of its values for another element.
    /// A failure rolls back the whole transaction, and every call after it fails with
    /// [`ErrorKind::TransactionAborted`](crate::ErrorKind::TransactionAborted).
    pub fn create_node<'p>(
        &mut self,
        labels: &[&str],
        properties: impl IntoIterator<Item = (&'p str, Value)>,
    ) -> Result<NodeId, Error> {
        self.write(|tx, recent| {
            let mut record = NodeRecord {
                properties: recent.properties(tx, properties)?,
                ..NodeRecord::default()
            };
            for label in labels {
                record.labels.insert(recent.token::<Label, _>(tx, label)?);
            }
            let node = tx.create_node(record)?;
            tx.check_unique()?;
            Ok(node)
        })
    }

    /// Creates a relationship of type `rel_type` from `source` to `target` with `properties` in
    /// the transaction and returns its ID, as `CREATE (a)-[:TYPE {key: $value}]->(b)` does for
    /// two nodes it found by ID, without a query to parse and plan.
    ///
    /// Takes `properties` as [`WriteTransaction::create_node`] does.
    ///
    /// Fails with [`ErrorKind::DeletedEntityAccess`](crate::ErrorKind::DeletedEntityAccess) when
    /// `source` or `target` is not a node of the graph, and with
    /// [`ErrorKind::InvalidPropertyType`](crate::ErrorKind::InvalidPropertyType) and
    /// [`ErrorKind::UniqueViolation`](crate::ErrorKind::UniqueViolation) as
    /// [`WriteTransaction::create_node`] does.
    /// A failure rolls back the whole transaction, and every call after it fails with
    /// [`ErrorKind::TransactionAborted`](crate::ErrorKind::TransactionAborted).
    pub fn create_relationship<'p>(
        &mut self,
        source: NodeId,
        rel_type: &str,
        target: NodeId,
        properties: impl IntoIterator<Item = (&'p str, Value)>,
    ) -> Result<RelationshipId, Error> {
        self.write(|tx, recent| {
            let record = RelationshipRecord {
                rel_type: recent.token::<RelationshipType, _>(tx, rel_type)?,
                source,
                target,
                properties: recent.properties(tx, properties)?,
            };
            let relationship = tx.create_relationship(&record)?;
            tx.check_unique()?;
            Ok(relationship)
        })
    }

    fn define(
        &mut self,
        create: impl FnOnce(&mut GraphTx<<Backend as Storage>::Write<'db>>) -> Result<(), GraphError>,
    ) -> Result<(), Error> {
        let pace = self.statements.build_pace();
        self.write(|tx, _| {
            tx.pace_builds(Some(pace));
            let created = create(tx);
            tx.pace_builds(None);
            Ok(created?)
        })
    }

    fn write<T>(
        &mut self,
        change: impl FnOnce(
            &mut GraphTx<<Backend as Storage>::Write<'db>>,
            &mut RecentTokens,
        ) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut held = Held {
            tx: &mut self.tx,
            kept: false,
        };
        let tx = held.tx.as_mut().ok_or_else(aborted)?;
        let changed = change(tx, &mut self.recent);
        held.kept = changed.is_ok();
        changed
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

struct Held<'a, T> {
    tx: &'a mut Option<T>,
    kept: bool,
}

impl<T> Drop for Held<'_, T> {
    fn drop(&mut self) {
        if !self.kept {
            *self.tx = None;
        }
    }
}

const RECENT_TOKENS: usize = 16;

#[derive(Default)]
struct RecentTokens {
    names: Vec<(u8, Box<str>, u32)>,
    oldest: usize,
}

impl RecentTokens {
    fn token<K: TokenKind, W: crate::storage::WriteTransaction>(
        &mut self,
        tx: &mut GraphTx<W>,
        name: &str,
    ) -> Result<Token<K>, GraphError> {
        let held = self
            .names
            .iter()
            .find(|(tag, held, _)| *tag == K::TAG && **held == *name);
        if let Some((_, _, id)) = held {
            return Ok(Token::new(*id));
        }
        let token = tx.intern_token::<K>(name)?;
        let entry = (K::TAG, name.into(), token.id());
        if self.names.len() < RECENT_TOKENS {
            self.names.push(entry);
        } else {
            self.names[self.oldest] = entry;
            self.oldest = (self.oldest + 1) % RECENT_TOKENS;
        }
        Ok(token)
    }

    fn properties<'p, W: crate::storage::WriteTransaction>(
        &mut self,
        tx: &mut GraphTx<W>,
        entries: impl IntoIterator<Item = (&'p str, Value)>,
    ) -> Result<Properties, Error> {
        let mut properties = Properties::new();
        for (name, value) in entries {
            match value {
                Value::Null => {
                    if let Some(key) = tx.lookup_token::<PropertyKey>(name)? {
                        properties.remove(&key);
                    }
                }
                value => {
                    let stored = stored(value, 0)?;
                    properties.insert(self.token::<PropertyKey, _>(tx, name)?, stored);
                }
            }
        }
        Ok(properties)
    }
}

fn stored(value: Value, depth: usize) -> Result<PropertyValue, Error> {
    Ok(match value {
        Value::Boolean(value) => PropertyValue::Boolean(value),
        Value::Integer(value) => PropertyValue::Integer(value),
        Value::Float(value) => PropertyValue::Float(value),
        Value::String(value) => PropertyValue::String(value),
        Value::Bytes(value) => PropertyValue::Bytes(value),
        Value::Temporal(value) => PropertyValue::Temporal(value),
        Value::Point(value) => PropertyValue::Point(value),
        Value::Uuid(value) => PropertyValue::Uuid(value),
        Value::Vector(value) => PropertyValue::Vector(value),
        Value::List(items) => {
            if depth >= MAX_DEPTH {
                return Err(Error::new(
                    ErrorKind::InvalidPropertyType,
                    format!("a property list cannot nest deeper than {MAX_DEPTH} levels"),
                ));
            }
            let mut stored_items = Vec::with_capacity(items.len());
            for item in items {
                stored_items.push(match item {
                    Value::Integer(value) => PropertyValue::Integer(value),
                    Value::Float(value) => PropertyValue::Float(value),
                    Value::Vector(_) => {
                        return Err(Error::new(
                            ErrorKind::InvalidPropertyType,
                            "a list that holds a vector cannot be stored as a property",
                        ));
                    }
                    other => stored(other, depth + 1)?,
                });
            }
            PropertyValue::List(stored_items)
        }
        Value::Null => return Err(unstorable("a null")),
        Value::Map(_) => return Err(unstorable("a map")),
        Value::Node(_) => return Err(unstorable("a node")),
        Value::Relationship(_) => return Err(unstorable("a relationship")),
        Value::Path(_) => return Err(unstorable("a path")),
    })
}

fn unstorable(phrase: &str) -> Error {
    Error::new(
        ErrorKind::InvalidPropertyType,
        format!("{phrase} cannot be stored as a property"),
    )
}
