use std::error::Error as StdError;
use std::fmt;

use crate::gql::error::SyntaxError;
use crate::gql::error::SyntaxErrorKind;
use crate::graph::GraphError;
use crate::storage::StorageError;

/// The condition that made a query fail. Callers branch on this, never on the message.
///
/// New kinds may be added in any release, so a match needs a catch-all arm. The crate's guide
/// lists the kinds a host may retry, and a retry helps only once the cause is gone: an
/// [`ErrorKind::Storage`] error from a file system that lacks what the call needs, such as the
/// byte-range locks of [multi-process](crate::OpenOptions::multi_process) access or the rename
/// or hard link of a backup, fails the same way every time.
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::ErrorKind;
/// use rhizodb::Parameters;
/// use rhizodb::SyntaxErrorKind;
///
/// let db = Database::in_memory()?;
/// let kind = db.execute("MATCH (n RETURN n", &Parameters::new()).unwrap_err().kind();
/// assert!(matches!(kind, ErrorKind::Syntax(SyntaxErrorKind::UnexpectedToken)));
/// let retry = match kind {
///     ErrorKind::Storage
///     | ErrorKind::TransactionAborted
///     | ErrorKind::Io
///     | ErrorKind::DatabaseAlreadyOpen
///     | ErrorKind::TooManyProcesses
///     | ErrorKind::WriterBusy => true,
///     _ => false,
/// };
/// assert!(!retry);
/// # Ok::<(), rhizodb::Error>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The parser rejected the query text.
    Syntax(SyntaxErrorKind),
    /// A variable is used where it is not in scope.
    UndefinedVariable,
    /// A variable is introduced again where it is already bound.
    VariableAlreadyBound,
    /// A variable is used as a node, relationship, or path when it is bound to something else.
    VariableTypeConflict,
    /// Two projected columns share a name.
    ColumnNameConflict,
    /// A `WITH` item that is not a plain variable has no alias.
    NoExpressionAlias,
    /// `RETURN *` with no variable in scope.
    NoVariablesInScope,
    /// Clauses in an order the language does not allow, such as `RETURN` before another clause or
    /// a query that ends with a reading clause.
    InvalidClauseComposition,
    /// The parts of a `UNION` project different columns.
    DifferentColumnsInUnion,
    /// An aggregate appears where aggregation is not allowed.
    InvalidAggregation,
    /// An aggregate appears inside another aggregate.
    NestedAggregation,
    /// An aggregating projection uses a variable that is neither a grouping key nor aggregated.
    AmbiguousAggregationExpression,
    /// `SKIP` or `LIMIT` refers to a variable, or an aggregate argument calls `rand()`.
    NonConstantExpression,
    /// `SKIP` or `LIMIT` is negative.
    NegativeIntegerArgument,
    /// A relationship to create names no type or more than one.
    NoSingleRelationshipType,
    /// A node to create, or a `SET` or `REMOVE` label item, has a label expression other than a
    /// label or a conjunction of labels, such as `A|B` or `!A`.
    NoLabelSet,
    /// A relationship to create has no direction.
    RequiresDirectedRelationship,
    /// A variable-length relationship in a pattern that creates.
    CreatingVarLength,
    /// A parameter is used where only a literal map is allowed.
    InvalidParameterUse,
    /// A `MERGE` pattern property evaluated to null, which can never match what the pattern creates.
    NullMergeProperty,
    /// `DELETE` names a label expression, such as `DELETE n:Person`, instead of an element. A
    /// target that is not an element fails with [`ErrorKind::InvalidArgumentType`] when the
    /// query text shows it, and with [`ErrorKind::TypeMismatch`] when the data gives it; a
    /// null target deletes nothing.
    InvalidDelete,
    /// One relationship variable appears twice in one pattern.
    RelationshipUniquenessViolation,
    /// A function name that does not exist.
    UnknownFunction,
    /// A function or procedure called with the wrong number of arguments.
    InvalidNumberOfArguments,
    /// `CALL` names a procedure that is not registered.
    ProcedureNotFound,
    /// `YIELD` names an output the procedure does not declare.
    UnknownProcedureOutput,
    /// A `CALL` inside a larger query leaves out the arguments of a procedure that takes some.
    /// Only a query that is a single `CALL` reads them from the query parameters.
    InvalidArgumentPassingMode,
    /// A procedure body failed, or returned a row whose length differs from its outputs.
    ProcedureFailed,
    /// A query refers to a parameter that was not supplied.
    MissingParameter,
    /// The query text itself applies an operator or clause to a value of a type it does not
    /// accept, so it fails before reading any data: `RETURN 1 AND 'a'`, `SKIP 1.5`.
    InvalidArgumentType,
    /// An operator or clause got a value of a type it does not accept from the data it read.
    TypeMismatch,
    /// A function, aggregate, or procedure got an argument it cannot use, found by evaluating the
    /// query rather than read off its text: an argument of the wrong type, such as `toUpper(x)`
    /// for a number `x`, a percentile that differs between the rows of one group, a negative
    /// limit for an index search, or a query vector of another dimension than its index.
    /// [`Database::promote`](crate::Database::promote) fails with it too for a term of 0 or a
    /// writer id that is empty or longer than 64 bytes.
    InvalidArgumentValue,
    /// An argument of `range()`, which takes only integers, is a value of another type. Like
    /// [`ErrorKind::InvalidArgumentType`], it fails before any data is read when the query text
    /// decides the argument.
    NonIntegerArgument,
    /// A property was read from a value that is not a node, relationship, or map.
    PropertyAccessOnNonEntity,
    /// A list was indexed with something that is not an integer.
    ListElementAccessByNonInteger,
    /// A map was indexed with something that is not a string.
    MapElementAccessByNonString,
    /// A list or map nests deeper than a value in a query may: a parameter, a value a procedure
    /// returned, or a value the query builds.
    NestingTooDeep,
    /// A value cannot be stored as a property: a map, a graph element, a list holding null, or a
    /// list nested past the stored limit.
    InvalidPropertyType,
    /// Integer arithmetic left the 64-bit signed range.
    IntegerOverflow,
    /// Integer division or modulo by zero, or a duration divided by zero.
    DivisionByZero,
    /// The pattern of `=~` is not a valid regular expression, or compiles past the size limit.
    InvalidRegex,
    /// A numeric argument outside the range the function accepts, or a value a query builds
    /// that passes [`OpenOptions::max_value_items`](crate::OpenOptions::max_value_items) or
    /// [`OpenOptions::max_value_bytes`](crate::OpenOptions::max_value_bytes).
    NumberOutOfRange,
    /// A query would hold more bytes of rows at once than
    /// [`OpenOptions::max_query_bytes`](crate::OpenOptions::max_query_bytes) allows.
    QueryMemoryExceeded,
    /// A query ran longer than [`OpenOptions::max_query_time`](crate::OpenOptions::max_query_time)
    /// allows.
    QueryTimedOut,
    /// [`Database::interrupt`](crate::Database::interrupt) stopped a query while it ran.
    QueryInterrupted,
    /// A `VALUE { ... }` subquery returned more than one row.
    CardinalityViolation,
    /// `CAST` got a value it cannot convert to the target type, such as text that does not read
    /// as a number, or a value of a type with no conversion to the target.
    InvalidCast,
    /// A temporal value that cannot be built or read: a malformed date or duration string, a
    /// component out of range, an unknown time zone, or a result past the supported years.
    InvalidTemporalValue,
    /// A node to delete still has relationships and the delete is not `DETACH`.
    DeleteConnectedNode,
    /// A node or relationship deleted earlier in the query was read.
    DeletedEntityAccess,
    /// A query that updates the graph ran in a read transaction.
    ReadOnlyTransaction,
    /// A query that updates the graph was prepared as a [`Statement`](crate::Statement), which
    /// only reads.
    UpdatingStatement,
    /// A query with `CALL { ... } IN TRANSACTIONS`, which commits transactions of its own, ran in
    /// a read or write transaction instead of on its own through
    /// [`Database::execute`](crate::Database::execute).
    ImplicitTransactionRequired,
    /// A write transaction was used after a query that failed in it rolled it back.
    TransactionAborted,
    /// A call that begins a write, or that runs upkeep such as [`Database::compact`], ran on a
    /// thread that already holds the open write transaction, which it would otherwise wait for
    /// forever. [`Database::acknowledge`] and [`Database::changes_since`] fail with it on that
    /// thread for a position of a newer term, after it has fenced the writer.
    ///
    /// [`Database::compact`]: crate::Database::compact
    /// [`Database::acknowledge`]: crate::Database::acknowledge
    /// [`Database::changes_since`]: crate::Database::changes_since
    WriteTransactionOnThisThread,
    /// An index search names an index that does not exist, one of another kind, or one over the
    /// other kind of element.
    IndexNotFound,
    /// An index is created under a name that an index with another definition already holds.
    IndexAlreadyExists,
    /// An index definition cannot be built: no name, no keyword property, or a vector dimension
    /// of zero or above `u32::MAX`.
    InvalidIndexDefinition,
    /// A write left two elements that a unique index covers with equal values of its property,
    /// or a unique index was created over elements that already do. The statement or commit
    /// that found it rolls back the whole transaction.
    UniqueViolation,
    /// A host procedure was registered in the `db` namespace, which built-in procedures reserve.
    ReservedProcedureName,
    /// A write transaction's changes pass the 1 GiB that the log holds in one record. The commit
    /// wrote nothing and the database keeps accepting writes, but the same transaction fails the
    /// same way every time, so split it into smaller transactions.
    TransactionTooLarge,
    /// The storage engine failed. In a multi-process session, an open, a read, a snapshot, an
    /// export, or a backup that the checkpoints of other processes keep outrunning fails with it
    /// too, and succeeds when called again.
    Storage,
    /// Stored data, or the bytes of a position, a history, changes, or a snapshot stream, do not
    /// decode or break an invariant, or stored data makes the storage engine fail.
    CorruptData,
    /// The database was written in a format version this build cannot read, of the graph layer
    /// or of the storage engine, [`Database::apply`](crate::Database::apply) refused a change
    /// that records a graph format newer than this build reads, or a snapshot stream given to
    /// [`Database::install_snapshot`](crate::Database::install_snapshot) is in a format this
    /// build does not read.
    UnsupportedFormatVersion,
    /// No node, relationship, or token identifiers are left. Node and relationship IDs stop below
    /// `i64::MAX`, so each one fits an [`Value::Integer`](crate::Value::Integer).
    IdSpaceExhausted,
    /// [`OpenOptions::open`](crate::OpenOptions::open) found no database file, or an empty one,
    /// at the path, and its settings do not create one, or
    /// [`OpenOptions::in_memory`](crate::OpenOptions::in_memory) was asked to open read-only.
    DatabaseNotFound,
    /// The database file is already open, in this process or another, so it cannot be opened
    /// again until that `Database` is dropped, unless every open of the file that writes it uses
    /// [`OpenOptions::multi_process`](crate::OpenOptions::multi_process). A process of another
    /// build that would join a running session of the file fails with this kind too. A file
    /// system that does not support file locks gives no such check, and a second open of a file
    /// there succeeds. [`Database::install_snapshot`](crate::Database::install_snapshot) fails
    /// with this kind too when a `Database` holds the file it would replace.
    DatabaseAlreadyOpen,
    /// Every slot of the multi-process session that holds the database file is taken by a
    /// process that has it open, so another process can open it only once one of them closes it.
    TooManyProcesses,
    /// A database opened with [`OpenOptions::read_only`](crate::OpenOptions::read_only) was
    /// asked to change its file: a query that updates the graph, a write transaction, an index
    /// change, an import, a compaction, a call that writes for replication, or an install of a
    /// snapshot. It also fails to open, or to take a snapshot, when only an open that writes can
    /// finish what the file needs first: an upgrade of a file written in an older format or
    /// keyword tokenizer, the recovery of an unclean shutdown, or marking an empty file a
    /// replica.
    ReadOnly,
    /// [`Database::backup_to`](crate::Database::backup_to) found a file or directory at the
    /// path, which a backup never replaces.
    BackupTargetExists,
    /// The reader or writer the host passed to [`Database::import`], [`Database::export`], or
    /// [`Database::install_snapshot`] failed.
    ///
    /// [`Database::import`]: crate::Database::import
    /// [`Database::export`]: crate::Database::export
    /// [`Database::install_snapshot`]: crate::Database::install_snapshot
    Io,
    /// A dump given to [`Database::import`](crate::Database::import) is malformed: a line that
    /// is not the JSON the format defines, lines out of order, an ID out of order, a
    /// relationship to a node the dump has not created, or a dump cut short before its end line.
    InvalidDump,
    /// A dump was written in a format version newer than this build reads.
    UnsupportedDumpVersion,
    /// A dump was imported into a database that holds an index or has ever held a node or a
    /// relationship.
    DatabaseNotEmpty,
    /// An import into the database began and never finished, as when its process died, so the
    /// database holds only part of the dump. Opening the file fails with it, unless the open is a
    /// replica's or joins a multi-process session while another of its processes is still
    /// importing, and so do a later import into it, an export of it on any role, and its
    /// promotion. When the import's process died, delete the file and import the dump into a
    /// new one. On a replica, or in a session whose import is still running, the call succeeds
    /// once the import's last batch is applied.
    ImportIncomplete,
    /// A database that is not the writer was asked to write: a query that updates the graph, a
    /// write transaction or its commit, an index change, or an import. A
    /// [replica](crate::Role::Replica) changes only through its writer's changes, and a
    /// [fenced](crate::Role::Fenced) writer takes writes again only once the host promotes it.
    NotWriter,
    /// A database that is not the writer holds a graph format or keyword index tokenizer older
    /// than this build's, which only its writer can upgrade, so it serves no read of the graph
    /// yet, and refuses writes with [`ErrorKind::NotWriter`] as any database that is not the
    /// writer does. It still applies and serves changes, takes snapshots and backups, and runs
    /// [`Database::check`](crate::Database::check), and it serves reads again once it applies
    /// its writer's upgrade, or once the host promotes it, which upgrades it.
    FormatUpgradePending,
    /// A change, a promotion, or a snapshot to install carries a term lower than the highest
    /// term this database has seen, so it comes from a writer that a later one replaced. A
    /// promotion fails with it too for the highest term seen when the history does not hold that
    /// term yet, and when another call fenced the database while it ran.
    Fenced,
    /// Two databases hold different changes at the same place of their history: a change, or
    /// a [`Position`](crate::Position), names another writer, term, or chain hash than this
    /// database holds at that log sequence number, or a promotion reuses a term this database
    /// cannot take again. Neither side is chosen, and the host decides which one installs a
    /// snapshot of the other.
    Diverged,
    /// The changes after a [`Position`](crate::Position) are no longer kept, so the database
    /// behind it must install a snapshot instead.
    TooFarBehind,
    /// Changes to apply follow a change that the database does not hold yet.
    Gap,
    /// A peer id given to [`Database::acknowledge`](crate::Database::acknowledge) or
    /// [`Database::forget_peer`](crate::Database::forget_peer) is empty or longer than 64
    /// bytes.
    InvalidPeerId,
    /// A [`Snapshot`](crate::Snapshot) was read after it outlived
    /// [`OpenOptions::snapshot_time_limit`](crate::OpenOptions::snapshot_time_limit), when the
    /// database had already released the pages it held. Take a new snapshot.
    SnapshotExpired,
    /// [`Database::acknowledge`](crate::Database::acknowledge) named a new peer when the
    /// database already keeps the log for 32 peers. Forget a peer that is gone with
    /// [`Database::forget_peer`](crate::Database::forget_peer), or relay through a replica.
    TooManyPeers,
    /// Changes were given to [`Database::apply`](crate::Database::apply) of a database that is
    /// a writer, which takes no changes of another writer until it is demoted. An open with
    /// [`OpenOptions::replica`](crate::OpenOptions::replica) fails with it too on a file that
    /// holds a writer's changes and was never demoted.
    NotReplica,
    /// [`Database::demote`](crate::Database::demote) waited for an open write transaction longer
    /// than it was given, in which case the database takes no write meanwhile and a later
    /// demotion finishes, or another call changed the role while
    /// [`Database::promote`](crate::Database::promote) ran, in which case promoting again may
    /// succeed.
    WriterBusy,
    /// A position, changes, or a snapshot to install belong to another database than this one
    /// follows, as when a replica is pointed at the writer of an unrelated database. Unlike
    /// [`ErrorKind::Diverged`], installing a snapshot of the other side is not the answer.
    DifferentDatabase,
}

impl ErrorKind {
    /// Whether the failure is decided by the types of its operands alone. Evaluating an
    /// expression that has no variables or parameters can only fail this way when the query text
    /// is wrong, so such a failure is reported before any data is read. Every other kind depends
    /// on values and is reported only when a row reaches the expression.
    pub(crate) fn is_type_error(self) -> bool {
        matches!(
            self,
            Self::InvalidArgumentType
                | Self::NonIntegerArgument
                | Self::TypeMismatch
                | Self::PropertyAccessOnNonEntity
                | Self::ListElementAccessByNonInteger
                | Self::MapElementAccessByNonString
        )
    }
}

/// A failed query or database operation. Its `Display` is a message for people, and
/// [`Error::kind`] is what code branches on.
///
/// The message states each cause once. A cause the host can name, such as the error a
/// procedure body returned or an I/O error, is left out of the message and returned from
/// [`source`](std::error::Error::source). A failure inside the database has no source, and its message
/// carries the whole account.
///
/// A method's docs name the [`ErrorKind`]s it adds to the ones every call can fail with, which
/// the [Errors section of the crate guide](crate#errors) lists.
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::ErrorKind;
/// use rhizodb::Parameters;
///
/// let db = Database::in_memory()?;
/// let error = db.execute("RETURN $missing", &Parameters::new()).unwrap_err();
/// assert_eq!(error.kind(), ErrorKind::MissingParameter);
/// assert!(!error.to_string().is_empty());
/// # Ok::<(), rhizodb::Error>(())
/// ```
pub struct Error(Box<Details>);

#[derive(Debug)]
struct Details {
    kind: ErrorKind,
    message: String,
    source: Option<Box<dyn StdError + Send + Sync>>,
    rejects_type: bool,
    byte_offset: Option<usize>,
    storage: Option<StorageError>,
}

impl fmt::Debug for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Details {
            kind,
            message,
            source,
            rejects_type,
            byte_offset,
            storage,
        } = &*self.0;
        formatter
            .debug_struct("Error")
            .field("kind", kind)
            .field("message", message)
            .field("source", source)
            .field("rejects_type", rejects_type)
            .field("byte_offset", byte_offset)
            .field("storage", storage)
            .finish()
    }
}

impl Error {
    pub(crate) fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self(Box::new(Details {
            kind,
            message: message.into(),
            source: None,
            rejects_type: false,
            byte_offset: None,
            storage: None,
        }))
    }

    /// A failure caused by `source`, such as an error a procedure body returned.
    pub(crate) fn caused_by(
        kind: ErrorKind,
        message: impl Into<String>,
        source: Box<dyn StdError + Send + Sync>,
    ) -> Self {
        let mut error = Self::new(kind, message);
        error.0.source = Some(source);
        error
    }

    /// A failure that rejects the type of a value but is reported as `kind`, such as a function
    /// argument of a type the function does not take.
    pub(crate) fn rejecting_type(kind: ErrorKind, message: impl Into<String>) -> Self {
        let mut error = Self::new(kind, message);
        error.0.rejects_type = true;
        error
    }

    /// Whether the failure is decided by the types of the values alone, as
    /// [`ErrorKind::is_type_error`] describes.
    pub(crate) fn is_type_error(&self) -> bool {
        self.0.rejects_type || self.0.kind.is_type_error()
    }

    /// The storage failure behind this one. `source` returns only the I/O error inside it,
    /// when there is one, and the message holds the rest.
    pub(crate) fn storage(&self) -> Option<&StorageError> {
        self.0.storage.as_ref()
    }

    /// The condition that caused the failure.
    pub fn kind(&self) -> ErrorKind {
        self.0.kind
    }

    /// The byte offset into the query text where the parser noticed a syntax error, so a host
    /// can point at the bad spot. It is `Some` exactly when [`Error::kind`] is
    /// [`ErrorKind::Syntax`], and `None` for every other failure.
    ///
    /// The offset counts bytes of the UTF-8 text, not characters, and may equal the length of
    /// the query when the query ends too soon. It always falls on a character boundary.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::Parameters;
    ///
    /// let db = Database::in_memory()?;
    /// let query = "RETURN 'é' +";
    /// let error = db.execute(query, &Parameters::new()).unwrap_err();
    /// assert_eq!(error.byte_offset(), Some(query.len()));
    ///
    /// let error = db.execute("RETURN $missing", &Parameters::new()).unwrap_err();
    /// assert_eq!(error.byte_offset(), None);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn byte_offset(&self) -> Option<usize> {
        self.0.byte_offset
    }

    /// The same failure, classified as `kind` instead. A failure reclassified away from a syntax
    /// error loses its offset, and no failure is reclassified into one.
    pub(crate) fn with_kind(mut self, kind: ErrorKind) -> Self {
        self.0.kind = kind;
        self.0.byte_offset = None;
        self
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0.message)
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match (&self.0.source, &self.0.storage) {
            (Some(source), _) => Some(source.as_ref()),
            (None, Some(storage)) => storage
                .io_cause()
                .map(|(_, io)| io as &(dyn StdError + 'static)),
            (None, None) => None,
        }
    }
}

impl From<SyntaxError> for Error {
    fn from(error: SyntaxError) -> Self {
        let mut failure = Self::new(ErrorKind::Syntax(error.kind), error.to_string());
        failure.0.byte_offset = Some(error.offset);
        failure
    }
}

impl From<StorageError> for Error {
    fn from(error: StorageError) -> Self {
        let message = match error.io_cause() {
            Some((context, _)) => context.to_owned(),
            None => error.to_string(),
        };
        let mut failure = Self::new(error.kind(), message);
        failure.0.storage = Some(error);
        failure
    }
}

impl From<GraphError> for Error {
    fn from(error: GraphError) -> Self {
        let kind = match error {
            GraphError::Storage(error) => return error.into(),
            GraphError::Decode(_) | GraphError::Corrupt(_) => ErrorKind::CorruptData,
            GraphError::UnsupportedFormatVersion(_) => ErrorKind::UnsupportedFormatVersion,
            GraphError::UpgradePending(_) => ErrorKind::FormatUpgradePending,
            GraphError::IdSpaceExhausted => ErrorKind::IdSpaceExhausted,
            GraphError::NodeNotFound(_) | GraphError::RelationshipNotFound(_) => {
                ErrorKind::DeletedEntityAccess
            }
            GraphError::NodeHasRelationships(_) => ErrorKind::DeleteConnectedNode,
            GraphError::WriterOnThisThread => ErrorKind::WriteTransactionOnThisThread,
            GraphError::IndexNotFound(..) => ErrorKind::IndexNotFound,
            GraphError::IndexExists(_) => ErrorKind::IndexAlreadyExists,
            GraphError::InvalidIndex(_) => ErrorKind::InvalidIndexDefinition,
            GraphError::UniqueViolation { .. } => ErrorKind::UniqueViolation,
            GraphError::InvalidQueryVector(_) => ErrorKind::InvalidArgumentValue,
            GraphError::NotWriter(_) => ErrorKind::NotWriter,
            GraphError::ReadOnly(_) => ErrorKind::ReadOnly,
            GraphError::ImportIncomplete => ErrorKind::ImportIncomplete,
            GraphError::Stopped => ErrorKind::QueryInterrupted,
        };
        Self::new(kind, error.to_string())
    }
}
