use std::path::Path;
use std::sync::Mutex;

use crate::engine::Role;
use crate::engine::any_fs;
use crate::engine::any_fs::AnyFs;
use crate::engine::store::Engine;
use crate::engine::store::EngineOptions;
use crate::error::Error;
use crate::error::ErrorKind;
use crate::graph::Access;
use crate::graph::Graph;
use crate::procedure::Procedure;
use crate::query;
use crate::query::Fresh;
use crate::query::Statements;
use crate::result::Parameters;
use crate::result::QueryResult;
use crate::statement::Statement;
use crate::storage::Maintenance;
use crate::storage::StorageError;
use crate::transaction::ReadTransaction;
use crate::transaction::WriteTransaction;
pub use options::OpenOptions;

mod indexes;
mod options;
mod replication;

pub(crate) type Backend = Engine<AnyFs>;

fn open_backend(path: &Path, options: EngineOptions) -> Result<Backend, Error> {
    any_fs::open_path_deferred(path, options).map_err(|error| {
        StorageError::from(error)
            .in_context(|| format!("cannot open the database at {}", path.display()))
            .into()
    })
}

fn open_backend_shared(path: &Path, options: EngineOptions) -> Result<Backend, Error> {
    any_fs::open_path_shared(path, options).map_err(|error| {
        StorageError::from(error)
            .in_context(|| format!("cannot open the database at {}", path.display()))
            .into()
    })
}

fn open_backend_read_only(path: &Path, options: EngineOptions) -> Result<Backend, Error> {
    Ok(any_fs::open_path_read_only(path, options).map_err(StorageError::from)?)
}

fn in_memory_backend(options: EngineOptions) -> Result<Backend, Error> {
    Ok(any_fs::in_memory(options).map_err(StorageError::from)?)
}

const PEER_ID_LIMIT: usize = 64;

/// A database in memory built once and closed, whose copies start with everything it holds,
/// for fuzz targets that would otherwise build the same graph again for every input.
#[cfg(any(test, fuzzing))]
#[derive(Debug)]
pub(crate) struct Template(std::sync::Arc<AnyFs>);

#[cfg(any(test, fuzzing))]
impl Template {
    /// Runs `setup` on a new database in memory and closes it.
    pub(crate) fn build(setup: impl FnOnce(&Database) -> Result<(), Error>) -> Result<Self, Error> {
        let fs = std::sync::Arc::new(AnyFs::Memory(crate::engine::mem_fs::MemFs::default()));
        let db = Self::open_on(std::sync::Arc::clone(&fs))?;
        setup(&db)?;
        drop(db);
        Ok(Self(fs))
    }

    /// A new database in memory that holds what the template held when it closed. Writes to it
    /// leave the template and its other copies as they were.
    pub(crate) fn copy(&self) -> Result<Database, Error> {
        let AnyFs::Memory(fs) = &*self.0 else {
            return Err(Error::new(ErrorKind::Storage, "a template lives in memory"));
        };
        Self::open_on(std::sync::Arc::new(AnyFs::Memory(fs.duplicate())))
    }

    fn open_on(fs: std::sync::Arc<AnyFs>) -> Result<Database, Error> {
        let options = OpenOptions::new();
        let backend = any_fs::in_memory_on(fs, options.engine).map_err(StorageError::from)?;
        options.database(graph_on(backend, false)?)
    }
}

/// Opens the graph on `backend`, as a replica when `replica` is true. A backend whose open
/// deferred its writes refuses a file the graph cannot read, or a writer's file asked for as a
/// replica, before it makes them.
pub(crate) fn graph_on(backend: Backend, replica: bool) -> Result<Graph<Backend>, Error> {
    if replica {
        backend
            .refuse_unless_replica()
            .map_err(StorageError::from)?;
    }
    Graph::check_readable(&backend)?;
    let refuses_import = !replica && backend.role() != Role::Replica;
    let joined = backend.joined_session();
    if refuses_import && !joined {
        Graph::refuse_incomplete_import(&backend)?;
    }
    backend.finish_open().map_err(StorageError::from)?;
    if refuses_import
        && joined
        && let Some(refused) = backend
            .without_import(|| Graph::refuse_incomplete_import(&backend))
            .map_err(StorageError::from)?
    {
        refused?;
    }
    if replica {
        backend.declare_replica().map_err(StorageError::from)?;
    }
    let access = if backend.is_read_only() {
        Access::ReadOnly
    } else if backend.role() != Role::Writer {
        Access::Replica
    } else {
        Access::Writer
    };
    let graph = Graph::open_as(backend, access)?;
    graph.storage().admit_others().map_err(StorageError::from)?;
    Ok(graph)
}

fn holds_bytes(path: &Path) -> Result<bool, Error> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len() > 0),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Error::caused_by(
            ErrorKind::Storage,
            format!("cannot read whether {} exists", path.display()),
            Box::new(error),
        )),
    }
}

/// The size of a database on disk and how well its cache serves reads, from
/// [`Database::stats`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DatabaseStats {
    /// The bytes of the database file.
    pub file_bytes: u64,
    /// The bytes of the pages and values that the file's last checkpoint reaches. The rest of
    /// the file is free space that later checkpoints fill and [`Database::compact`] gives back.
    pub live_bytes: u64,
    /// The extents of the file that hold data.
    pub live_extents: u64,
    /// The extents inside the file that hold nothing, which later writes reuse and
    /// [`Database::compact`] cuts off when they end the file.
    pub free_extents: u64,
    /// The bytes the write-ahead log beside the file takes on disk. A checkpoint removes the
    /// segments it no longer needs, and the segment in use keeps up to 1 MiB allocated ahead.
    pub wal_bytes: u64,
    /// The reads of pages and long values that the cache served since the database was opened.
    pub cache_hits: u64,
    /// The reads of pages and long values that the cache could not serve, which read the file,
    /// since the database was opened.
    pub cache_misses: u64,
    /// The bytes of pages that checkpoints have replaced but the file cannot reuse yet, since a
    /// [`ReadTransaction`] or a [`Snapshot`](crate::Snapshot) still reads them.
    pub held_bytes: u64,
}

/// A peer that the database keeps write-ahead log for, from [`Database::peers`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Peer {
    /// The name [`Database::acknowledge`] recorded the peer by.
    pub name: Vec<u8>,
    /// The [`Position::lsn`](crate::Position::lsn) the peer last acknowledged, after which the log
    /// is kept for it.
    pub acknowledged_lsn: u64,
    /// The bytes of log this peer still needs beyond what recovery needs, which count toward
    /// [`OpenOptions::max_retained_bytes`]. Peers share the log they both need, so the bytes of
    /// several peers do not add up. A peer that is caught up with the last checkpoint keeps
    /// none, and so does one whose next change the log no longer holds.
    pub retained_bytes: u64,
}

/// An embedded graph database. Share one `Database` across threads: reads run concurrently, and
/// writing queries run one at a time.
#[derive(Debug)]
pub struct Database {
    pub(crate) graph: Graph<Backend>,
    statements: Statements,
    pub(crate) roles: Mutex<()>,
    max_dump_line: usize,
}

impl Database {
    pub(crate) fn from_parts(graph: Graph<Backend>, statements: Statements) -> Self {
        Self {
            graph,
            statements,
            roles: Mutex::new(()),
            max_dump_line: usize::MAX,
        }
    }

    /// Opens the database file at `path`, creating it when it does not exist.
    ///
    /// Fails with
    /// [`ErrorKind::DatabaseAlreadyOpen`](crate::ErrorKind::DatabaseAlreadyOpen) when another
    /// `Database`, in this process or another, holds the file on a file system with file locks,
    /// and with
    /// [`ErrorKind::UnsupportedFormatVersion`](crate::ErrorKind::UnsupportedFormatVersion) when
    /// the file records a format version newer than this build reads, or older than the oldest
    /// it upgrades. A damaged file fails with
    /// [`ErrorKind::CorruptData`](crate::ErrorKind::CorruptData), on open or on the operation that
    /// reads the damage, since every page carries a checksum. A file that holds an import that
    /// did not finish fails with
    /// [`ErrorKind::ImportIncomplete`](crate::ErrorKind::ImportIncomplete), as
    /// [`Database::import`] describes.
    ///
    /// The log segments beside the file are named after it, found through `path` with every
    /// symlink and `..` resolved and under the name the file system stores for the file, so
    /// every path to the file finds the same log, in any letter case where names ignore it. A
    /// file with more than one hard link fails with
    /// [`ErrorKind::Storage`](crate::ErrorKind::Storage), since each of its names would find its
    /// own log.
    ///
    /// It is the same as [`OpenOptions::new`] followed by [`OpenOptions::open`].
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::ErrorKind;
    /// use rhizodb::Parameters;
    ///
    /// let directory = tempfile::tempdir()?;
    /// let path = directory.path().join("graph.rhizodb");
    /// let db = Database::open(&path)?;
    /// db.execute("INSERT (:Person {name: 'Ada'})", &Parameters::new())?;
    /// assert_eq!(Database::open(&path).unwrap_err().kind(), ErrorKind::DatabaseAlreadyOpen);
    /// drop(db);
    /// let reopened = Database::open(&path)?;
    /// let result = reopened.execute("MATCH (p:Person) RETURN count(p)", &Parameters::new())?;
    /// assert_eq!(result.rows(), [vec![rhizodb::Value::Integer(1)]]);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        OpenOptions::new().open(path)
    }

    #[cfg(test)]
    pub(crate) fn graph(&self) -> &Graph<Backend> {
        &self.graph
    }

    /// Creates a database that lives in memory and is gone when dropped. It adds no
    /// [`ErrorKind`]s of its own to the ones every call can fail with.
    ///
    /// The database keeps its file, its write-ahead log, its memtables, and its page cache on
    /// the heap, so under sustained writes even a small graph grows to about the cache size,
    /// 1 GiB by default, plus the 256 MiB of log that starts a checkpoint plus up to 256 MiB of
    /// memtables. [`OpenOptions::cache_bytes`], [`OpenOptions::checkpoint_log_bytes`], and
    /// [`OpenOptions::memtable_bytes`] lower them, through [`OpenOptions::in_memory`].
    ///
    /// ```
    /// let db = rhizodb::Database::in_memory()?;
    /// db.execute("INSERT ()", &rhizodb::Parameters::new())?;
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn in_memory() -> Result<Self, Error> {
        OpenOptions::new().in_memory()
    }

    /// Runs one GQL query in its own transaction and returns its rows. To run several queries in
    /// one transaction, use [`Database::begin_read`] or [`Database::begin_write`].
    ///
    /// A query without updating clauses reads a snapshot. A query with updating clauses commits
    /// when it succeeds and leaves no trace when it fails. It waits for an open write
    /// transaction on another thread. A query with `CALL { ... } IN TRANSACTIONS` instead commits
    /// each batch of the call in a transaction of its own, which every batch after it sees, and
    /// a failure keeps the batches committed before it.
    ///
    /// Fails with the kind that names what is wrong with the query, such as a syntax, binding,
    /// type, or value error, and with
    /// [`ErrorKind::WriteTransactionOnThisThread`](crate::ErrorKind::WriteTransactionOnThisThread)
    /// when a query with updating clauses runs on a thread that holds a write transaction. A
    /// query with updating clauses, like any write, fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only and
    /// with [`ErrorKind::NotWriter`](crate::ErrorKind::NotWriter) on a replica or a fenced writer.
    /// It fails with
    /// [`ErrorKind::QueryMemoryExceeded`](crate::ErrorKind::QueryMemoryExceeded),
    /// [`ErrorKind::QueryTimedOut`](crate::ErrorKind::QueryTimedOut), or
    /// [`ErrorKind::QueryInterrupted`](crate::ErrorKind::QueryInterrupted) when a limit of
    /// [`OpenOptions`](crate::OpenOptions) or [`Database::interrupt`](crate::Database::interrupt)
    /// stops it.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::ErrorKind;
    /// use rhizodb::Parameters;
    /// use rhizodb::Value;
    ///
    /// let db = Database::in_memory()?;
    /// let created = db.execute("INSERT (n:Task {done: false}) RETURN id(n)", &Parameters::new())?;
    /// assert_eq!(created.rows(), [vec![Value::Integer(0)]]);
    /// let error = db.execute("INSERT (:Task {done: 1 / 0})", &Parameters::new()).unwrap_err();
    /// assert_eq!(error.kind(), ErrorKind::DivisionByZero);
    /// let count = db.execute("MATCH (t:Task) RETURN count(t)", &Parameters::new())?;
    /// assert_eq!(count.rows(), [vec![Value::Integer(1)]]);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn execute(&self, query: &str, parameters: &Parameters) -> Result<QueryResult, Error> {
        query::execute(&self.graph, &self.statements, query, parameters)
    }

    /// Parses and binds one GQL query with its parameters, to read its rows one at a time with
    /// [`Statement::rows`] instead of all at once. Each run reads the graph as it is committed
    /// when the run starts, as a read transaction begun then would, and holds that snapshot
    /// until the run ends or its [`Rows`](crate::Rows) drop, so a statement prepared once reads
    /// the latest graph each time it runs and holds nothing between runs.
    ///
    /// Fails as [`Database::execute`] fails before it reads data: with the kind that names what
    /// is wrong with the query text or its parameters, and with
    /// [`ErrorKind::UpdatingStatement`](crate::ErrorKind::UpdatingStatement) for a query that
    /// updates the graph. A run fails in place of its first row as
    /// [`Database::begin_read`] fails.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::Parameters;
    ///
    /// let db = Database::in_memory()?;
    /// let mut statement = db.prepare("MATCH (t:Task) RETURN t.title", &Parameters::new())?;
    /// assert_eq!(statement.rows().count(), 0);
    /// db.execute("INSERT (:Task {title: 'write'})", &Parameters::new())?;
    /// assert_eq!(statement.rows().count(), 1);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn prepare(&self, query: &str, parameters: &Parameters) -> Result<Statement<'_>, Error> {
        let (program, values) = query::prepare(&self.statements, query, parameters)?;
        Ok(Statement::database(Fresh::new(
            &self.graph,
            &self.statements,
            program,
            values,
        )))
    }

    /// Stops every query running on this handle when it is called, in any thread and
    /// transaction: each fails with
    /// [`ErrorKind::QueryInterrupted`](crate::ErrorKind::QueryInterrupted) at its next look,
    /// which [`OpenOptions::max_query_time`] describes, and a query that updates the graph rolls
    /// back as any failed query does. A query that starts after the call runs as usual. It
    /// reaches only the queries of this `Database` in this process, not those of other processes
    /// that share the file, and it does not stop a commit or the body of a host procedure. It
    /// also stops an index that a `create_*_index` method of this handle or of its write
    /// transactions is filling, which then fails the same way and leaves no index behind.
    pub fn interrupt(&self) {
        self.statements.interrupt();
    }

    /// Makes the queries that start from now on stop after `steps` steps of work, or never with
    /// `None`, and gives the steps left, which every step of every query counts down.
    #[cfg(test)]
    pub(crate) fn interrupt_after(
        &self,
        steps: Option<i64>,
    ) -> Option<std::sync::Arc<std::sync::atomic::AtomicI64>> {
        self.statements.interrupt_after(steps)
    }

    /// Begins a read transaction, which sees the graph as it was committed at this moment for as
    /// long as it lives. Read transactions run alongside each other and alongside a writer. It
    /// adds no [`ErrorKind`]s of its own to the ones every call can fail with.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::Parameters;
    /// use rhizodb::Value;
    ///
    /// let db = Database::in_memory()?;
    /// let snapshot = db.begin_read()?;
    /// db.execute("INSERT (:Late)", &Parameters::new())?;
    /// let seen = snapshot.execute("MATCH (n:Late) RETURN count(n)", &Parameters::new())?;
    /// assert_eq!(seen.rows(), [vec![Value::Integer(0)]]);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn begin_read(&self) -> Result<ReadTransaction<'_>, Error> {
        Ok(ReadTransaction::new(self.graph.read()?, &self.statements))
    }

    /// Begins a write transaction. Only one is open at a time, so this waits until any open write
    /// transaction ends, including the one a writing [`Database::execute`] call opens.
    ///
    /// Fails with
    /// [`ErrorKind::WriteTransactionOnThisThread`](crate::ErrorKind::WriteTransactionOnThisThread)
    /// on the thread that already holds the open write transaction, instead of waiting for
    /// itself. Like any write, it fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only and
    /// with [`ErrorKind::NotWriter`](crate::ErrorKind::NotWriter) on a replica or a fenced writer.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::ErrorKind;
    /// use rhizodb::Parameters;
    ///
    /// let db = Database::in_memory()?;
    /// let mut tx = db.begin_write()?;
    /// tx.execute("INSERT (:Draft)", &Parameters::new())?;
    /// assert_eq!(db.begin_write().unwrap_err().kind(), ErrorKind::WriteTransactionOnThisThread);
    /// tx.commit()?;
    /// db.begin_write()?.rollback()?;
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn begin_write(&self) -> Result<WriteTransaction<'_>, Error> {
        Ok(WriteTransaction::new(self.graph.write()?, &self.statements))
    }

    /// Writes a copy of the committed database to a new file at `path`, which
    /// [`Database::open`] then opens as this database, so restoring a backup is opening it.
    ///
    /// The copy holds exactly the commits that finished before the backup began, read from one
    /// snapshot as a [`ReadTransaction`] reads it. Readers and writers carry on while it runs,
    /// and commits made meanwhile stay out of the copy. The copy is written under a staging name
    /// that starts with `.` and the file name of `path`, in the same directory, synced, and then
    /// renamed to `path` by a rename that fails when `path` exists, on Linux, Android, Apple
    /// platforms, and Windows, so after a crash or a failure `path` holds either nothing or the
    /// whole copy. Where there is no such rename, on other platforms and on file systems that
    /// lack it, the staging file is linked to `path` and its staging name then removed. Once the
    /// link exists the backup succeeds, and a removal that keeps failing, or a crash between the
    /// two, leaves `path` with a second hard link, which [`Database::open`] refuses, naming the
    /// staging file, until that file is removed. A crash can leave the staging file behind, together with its log
    /// segments, named after it with `-wal-` and a sequence number, and the file that creates
    /// it, named `.` and the staging name and `.creating`. The staging name holds the process
    /// id, and once that process stopped, removing all of them is safe. An in-memory database
    /// backs up to a file the same way.
    ///
    /// Fails with [`ErrorKind::BackupTargetExists`](crate::ErrorKind::BackupTargetExists) when a
    /// file or directory already exists at `path`, which is never replaced. A `path` that names
    /// no file, one whose directory cannot be written, or one on a file system with neither such
    /// a rename nor hard links fails with
    /// [`ErrorKind::Storage`](crate::ErrorKind::Storage), and the I/O error behind it is the
    /// error's [`source`](std::error::Error::source). So does a `path` in this database's
    /// directory under a name this database keeps for a file of its own, which opening it may
    /// remove: its file name followed by `-shm`, or by `-wal-` and 16 hexadecimal digits, or
    /// between `.` and `.creating`, in any letter case. The same holds the other way around,
    /// when this database's file has such a name of the database at `path`.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::Parameters;
    /// use rhizodb::Value;
    ///
    /// let directory = tempfile::tempdir()?;
    /// let db = Database::in_memory()?;
    /// db.execute("INSERT (:Person {name: 'Ada'})", &Parameters::new())?;
    ///
    /// let backup = directory.path().join("backup.rhizodb");
    /// db.backup_to(&backup)?;
    ///
    /// let restored = Database::open(&backup)?;
    /// let result = restored.execute("MATCH (p:Person) RETURN p.name", &Parameters::new())?;
    /// assert_eq!(result.rows(), [vec![Value::String("Ada".to_owned())]]);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn backup_to(&self, path: impl AsRef<Path>) -> Result<(), Error> {
        Ok(self.graph.backup_to(path.as_ref())?)
    }

    /// Writes every index definition, node, and relationship of the committed database to `out`
    /// as a dump: UTF-8 text with one JSON object per line, read back by [`Database::import`].
    ///
    /// The dump holds exactly the commits that finished before the export began, read from one
    /// snapshot as a [`ReadTransaction`] reads it, while readers and writers carry on. It keeps
    /// node and relationship IDs, and the next ID of each, so references a host keeps by ID
    /// stay valid after an import. It keeps every value's exact type: an integer apart from a
    /// float of the same number, `-0.0` apart from `0.0`, NaN and the infinities by their bits,
    /// and each temporal value with its offset or zone. The crate's guide describes the format
    /// and how its versions stay compatible.
    ///
    /// Fails with [`ErrorKind::Io`](crate::ErrorKind::Io) when writing to `out` fails, and `out`
    /// may then hold part of a dump, which [`Database::import`] refuses because its end line is
    /// missing. Fails with [`ErrorKind::ImportIncomplete`](crate::ErrorKind::ImportIncomplete)
    /// on a database that holds an unfinished import, a replica that has not applied its
    /// writer's last batch of it included, so a partial import never becomes a dump that passes
    /// for whole.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::Parameters;
    /// use rhizodb::Value;
    ///
    /// let db = Database::in_memory()?;
    /// db.execute("INSERT (:Person {name: 'Ada', born: 1815})", &Parameters::new())?;
    /// let mut dump = Vec::new();
    /// db.export(&mut dump)?;
    ///
    /// let copy = Database::in_memory()?;
    /// copy.import(dump.as_slice())?;
    /// let result = copy.execute("MATCH (p:Person) RETURN p.name, p.born", &Parameters::new())?;
    /// assert_eq!(
    ///     result.rows(),
    ///     [vec![Value::String("Ada".to_owned()), Value::Integer(1815)]]
    /// );
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn export(&self, out: impl std::io::Write) -> Result<(), Error> {
        let tx = self.graph.read()?;
        tx.refuse_incomplete_import()?;
        crate::dump::export(&tx, out)
    }

    /// Reads a dump that [`Database::export`] wrote into this database, which must be new: it
    /// must hold no index and never have held a node or a relationship.
    ///
    /// Nodes and relationships keep their IDs, and the next IDs are those of the exported
    /// database, so an ID deleted before the export is not given again. Indexes are created
    /// first and filled as the elements arrive.
    ///
    /// The import commits a batch of lines at a time, so its memory stays bounded by the batch
    /// and the longest line, however large the dump. [`OpenOptions::max_dump_line_bytes`]
    /// bounds that line. Write transactions and writing queries on other threads, and in the
    /// other processes of a multi-process session, wait until the import ends, so none lands
    /// between two batches, while
    /// reads go on and see the batches committed so far. A failed import therefore leaves the
    /// batches before the failure committed. A reader that panics fails the import the same way, and the panic goes on
    /// unwinding out of this method. Import into a new file and delete it when the
    /// import fails, rather than into a database other code uses.
    ///
    /// The first batch marks the file as holding an unfinished import, and the last batch clears
    /// the mark. So a file whose import failed, or whose process died during the import, fails
    /// every later open and every later import with
    /// [`ErrorKind::ImportIncomplete`](crate::ErrorKind::ImportIncomplete), and is never taken
    /// for a whole database: [`Database::export`] and [`Database::promote`] refuse it too. A
    /// replica opens such a file all the same, since the mark is its writer's and clears when
    /// the replica applies the import's last batch, and so does a process that joins a
    /// multi-process session while another of its processes is still importing. Once that
    /// process dies, later opens refuse the file.
    ///
    /// A `Database` whose import failed stays open and serves the batches it committed, so drop
    /// it and delete the file rather than read from it.
    ///
    /// Fails with [`ErrorKind::DatabaseNotEmpty`](crate::ErrorKind::DatabaseNotEmpty) when the
    /// database is not new, with
    /// [`ErrorKind::ImportIncomplete`](crate::ErrorKind::ImportIncomplete) when an earlier import
    /// into it did not finish, with [`ErrorKind::InvalidDump`](crate::ErrorKind::InvalidDump) for a
    /// malformed or truncated dump, with
    /// [`ErrorKind::UnsupportedDumpVersion`](crate::ErrorKind::UnsupportedDumpVersion) for one
    /// written in a newer format version, with [`ErrorKind::Io`](crate::ErrorKind::Io) when
    /// reading `input` fails, and with
    /// [`ErrorKind::WriteTransactionOnThisThread`](crate::ErrorKind::WriteTransactionOnThisThread)
    /// when the calling thread holds a write transaction. Like any write, it fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only and
    /// with [`ErrorKind::NotWriter`](crate::ErrorKind::NotWriter) on a replica or a fenced writer.
    ///
    /// ```
    /// use std::io::BufReader;
    ///
    /// use rhizodb::Database;
    /// use rhizodb::ErrorKind;
    /// use rhizodb::Parameters;
    /// use rhizodb::Value;
    ///
    /// let directory = tempfile::tempdir()?;
    /// let path = directory.path().join("graph.jsonl");
    /// let db = Database::in_memory()?;
    /// db.execute("INSERT (:A)-[:R]->(:B)", &Parameters::new())?;
    /// db.export(std::fs::File::create(&path)?)?;
    ///
    /// let restored = Database::in_memory()?;
    /// restored.import(BufReader::new(std::fs::File::open(&path)?))?;
    /// let result = restored.execute("MATCH (a:A)-[r:R]->(b:B) RETURN id(a), id(r), id(b)", &Parameters::new())?;
    /// assert_eq!(result.rows(), [vec![Value::Integer(0), Value::Integer(0), Value::Integer(1)]]);
    /// let again = restored.import(BufReader::new(std::fs::File::open(&path)?)).unwrap_err();
    /// assert_eq!(again.kind(), ErrorKind::DatabaseNotEmpty);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn import(&self, input: impl std::io::BufRead) -> Result<(), Error> {
        self.graph.refuse_on_writer_thread()?;
        let _importing = self
            .graph
            .storage()
            .importing()
            .map_err(StorageError::from)?;
        crate::dump::import(&self.graph, input, self.max_dump_line)
    }

    /// Makes `procedure` callable with `CALL` by its name, replacing any procedure registered
    /// under the same name. Registration lasts as long as this `Database` value. Queries that
    /// already started keep the procedures they began with.
    ///
    /// Fails with [`ErrorKind::ReservedProcedureName`](crate::ErrorKind::ReservedProcedureName)
    /// for a name in the `db` namespace, which the built-in procedures reserve, and with no other
    /// kind, since it touches no data.
    pub fn register_procedure(&self, procedure: Procedure) -> Result<(), Error> {
        let name = &procedure.signature.name;
        if query::is_reserved(name) {
            return Err(Error::new(
                ErrorKind::ReservedProcedureName,
                format!("procedure `{name}` is in the reserved `db` namespace"),
            ));
        }
        self.statements.register(procedure);
        Ok(())
    }

    /// Writes every committed transaction into the database file, moves the live data into as
    /// little of the file as it needs, and shortens the file to fit.
    ///
    /// Once it returns, no file of the database holds a value that a commit finished before the
    /// call removed or replaced, with two exceptions. The log kept for a peer, as
    /// [`Database::acknowledge`] keeps it, still holds the commits after the peer's position until
    /// [`Database::forget_peer`] or a newer position lets them go and `compact` runs again. The
    /// older state that a [`Snapshot`](crate::Snapshot) or a read transaction holds, which
    /// [`DatabaseStats::held_bytes`] counts, stays until it is dropped and `compact` runs again.
    /// The names of labels, relationship types, and property keys are kept, and what the file
    /// system or the device keeps of removed files and overwritten blocks is beyond it.
    ///
    /// Reads go on while it runs, and writing transactions wait for it. While a
    /// [`Snapshot`](crate::Snapshot) or a read transaction of this process, or of another process
    /// of its [multi-process](OpenOptions::multi_process) session, holds an older state, the space
    /// that state reaches stays in use, so when the free space it leaves cannot hold the live data,
    /// the move waits for a checkpoint after that state is let go, rather than growing the file. In
    /// a session it first waits up to 300 ms for the other processes to adopt its checkpoints,
    /// which an idle process does within that time. It still returns `Ok(())` then, having written
    /// every commit into the file and cut off the free space at its end, and
    /// [`DatabaseStats::held_bytes`] above zero tells that such a state kept space from it, so
    /// calling it again once that state is dropped gives the space back.
    ///
    /// Fails with
    /// [`ErrorKind::WriteTransactionOnThisThread`](crate::ErrorKind::WriteTransactionOnThisThread)
    /// when the calling thread holds a write transaction. It fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only.
    pub fn compact(&self) -> Result<(), Error> {
        self.graph.refuse_on_writer_thread()?;
        self.graph.fold_deltas()?;
        self.graph.drop_emptied_adjacency()?;
        Ok(self.graph.maintain(Maintenance::compact)??)
    }

    /// The size of the database on disk and how well its cache serves reads. It waits for no
    /// transaction, so it also answers on a thread that holds a write transaction.
    pub fn stats(&self) -> Result<DatabaseStats, Error> {
        let stats = self.graph.inspect(Maintenance::stats)?;
        Ok(DatabaseStats {
            file_bytes: stats.file_bytes,
            live_bytes: stats.live_bytes,
            live_extents: stats.live_extents,
            free_extents: stats.free_extents,
            wal_bytes: stats.wal_bytes,
            cache_hits: stats.cache_hits,
            cache_misses: stats.cache_misses,
            held_bytes: stats.held_bytes,
        })
    }

    /// Reads every page that the database file's last checkpoint reaches and checks its
    /// checksum, its key order, and every count the file records. Commits since that checkpoint
    /// are checked as they are read back from the log. Then it checks every committed
    /// relationship record against the checksum of the chunk that stores it. Last it checks that
    /// the graph's tables agree: every index entry against the elements it covers, adjacency
    /// against relationships, property columns against live nodes, label sets and their counts,
    /// tokens, and counters, holding a fixed number of row groups, chunks, and segments at once,
    /// so its memory does not grow with the database.
    ///
    /// Fails with [`ErrorKind::CorruptData`](crate::ErrorKind::CorruptData) on the first page,
    /// count, or chunk that does not hold, or naming how many of the graph's invariants do not
    /// hold and the first of them, and with
    /// [`ErrorKind::WriteTransactionOnThisThread`](crate::ErrorKind::WriteTransactionOnThisThread)
    /// when the calling thread holds a write transaction.
    ///
    /// It also checks a database that waits for its writer's upgrade, as
    /// [`ErrorKind::FormatUpgradePending`](crate::ErrorKind::FormatUpgradePending) describes. It
    /// skips the graph's invariants while the graph format or the keyword index tokenizer waits
    /// for that upgrade, and the relationship chunks only while the graph format does, since an
    /// older format stored them otherwise.
    pub fn check(&self) -> Result<(), Error> {
        self.graph.maintain(Maintenance::check)??;
        self.graph.check_relationship_chunks()?;
        let violations = self.graph.check_graph()?;
        match violations.first() {
            None => Ok(()),
            Some(first) => Err(Error::new(
                ErrorKind::CorruptData,
                format!(
                    "the graph breaks {} of its invariants, the first {first:?}",
                    violations.len()
                ),
            )),
        }
    }
}

#[cfg(test)]
#[path = "database_crash.test.rs"]
mod crash_tests;

#[cfg(test)]
#[path = "database_backup.test.rs"]
mod backup_tests;

#[cfg(test)]
#[path = "database_format.test.rs"]
mod format_tests;

#[cfg(test)]
#[path = "database_read_only.test.rs"]
mod read_only_tests;

#[cfg(test)]
#[path = "database_open.test.rs"]
mod open_tests;

#[cfg(test)]
#[path = "database_upgrade_faults.test.rs"]
mod upgrade_fault_tests;

#[cfg(test)]
#[path = "database_errors.test.rs"]
mod error_tests;

#[cfg(test)]
#[path = "database_compaction.test.rs"]
mod compaction_tests;

#[cfg(test)]
#[path = "database_limits.test.rs"]
mod limits_tests;
