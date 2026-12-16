use std::io::Read;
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
use crate::graph::IndexInfo;
use crate::graph::IndexTarget;
use crate::graph::VectorMetric;
use crate::procedure::Procedure;
use crate::query;
use crate::query::Fresh;
use crate::query::Limits;
use crate::query::Parallelism;
use crate::query::Statements;
use crate::replication::Position;
use crate::result::Parameters;
use crate::result::QueryResult;
use crate::snapshot::Snapshot;
use crate::statement::Statement;
use crate::storage::Maintenance;
use crate::storage::StorageError;
use crate::transaction::ReadTransaction;
use crate::transaction::WriteTransaction;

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

fn peer_id(peer: &[u8]) -> Result<&[u8], Error> {
    if (1..=PEER_ID_LIMIT).contains(&peer.len()) {
        return Ok(peer);
    }
    Err(Error::new(
        ErrorKind::InvalidPeerId,
        format!(
            "a peer id holds 1 to {PEER_ID_LIMIT} bytes, not {}",
            peer.len()
        ),
    ))
}

const PEER_ID_LIMIT: usize = 64;

/// How to open a database file, for settings beyond what [`Database::open`] chooses. Settings
/// start at what [`Database::open`] uses, and later releases may add more.
///
/// ```
/// use rhizodb::ErrorKind;
/// use rhizodb::OpenOptions;
///
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("graph.rhizodb");
/// let missing = OpenOptions::new().create(false).open(&path).unwrap_err();
/// assert_eq!(missing.kind(), ErrorKind::DatabaseNotFound);
/// let created = OpenOptions::new().open(&path)?;
/// drop(created);
/// OpenOptions::new().create(false).open(&path)?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug)]
#[must_use]
pub struct OpenOptions {
    create: bool,
    read_only: bool,
    multi_process: bool,
    replica: bool,
    parallelism: Parallelism,
    engine: EngineOptions,
    force_install: bool,
    limits: Limits,
    max_dump_line: usize,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            create: true,
            read_only: false,
            multi_process: false,
            replica: false,
            parallelism: Parallelism::default(),
            engine: EngineOptions::default(),
            force_install: false,
            limits: Limits::default(),
            max_dump_line: usize::MAX,
        }
    }
}

impl OpenOptions {
    /// The settings [`Database::open`] uses.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether [`OpenOptions::open`] creates the file when there is none, which it does unless
    /// this is set to `false`. Without it, a path with no file or an empty file fails with
    /// [`ErrorKind::DatabaseNotFound`](crate::ErrorKind::DatabaseNotFound).
    pub fn create(mut self, create: bool) -> Self {
        self.create = create;
        self
    }

    /// Whether the database opens read-only, which it does not unless this is set to `true`. A
    /// read-only open takes a shared lock on the file, so any number of processes read the file
    /// at once, while an open that writes without [`OpenOptions::multi_process`] fails with
    /// [`ErrorKind::DatabaseAlreadyOpen`](crate::ErrorKind::DatabaseAlreadyOpen) until every one
    /// of them is dropped, and a read-only open fails the same way while such an open holds the
    /// file, but joins the session of processes that write with `multi_process` and reads every
    /// commit they make. A process holds one open of a file at a time, so a second read-only open
    /// in the same process fails with `DatabaseAlreadyOpen` too; share the one `Database`
    /// across threads instead.
    ///
    /// It never creates, writes, renames, or removes a file but one, whatever
    /// [`OpenOptions::create`] says: a path with no file or an empty file fails with
    /// [`ErrorKind::DatabaseNotFound`](crate::ErrorKind::DatabaseNotFound). After an unclean
    /// shutdown it replays the write-ahead log into memory and leaves the log as it is, so reads
    /// see every commit the log holds, once it has synced the log so that no power loss takes
    /// back a commit a read saw. On Windows, where only a handle with write access can sync a
    /// file, a read-only open of a file that was not closed cleanly fails with `ReadOnly`
    /// instead, and opening it once for writing recovers it. Reads, [`Database::export`],
    /// [`Database::snapshot`], [`Database::backup_to`], [`Database::stats`], and
    /// [`Database::check`] work, and every
    /// call that would change the file fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly): queries that update the graph, write
    /// transactions, index changes, [`Database::import`], [`Database::compact`], and the calls
    /// that write for replication. A file written in an older format, or whose keyword indexes
    /// another build's tokenizer made, fails to open with `ReadOnly`, since only an open that
    /// writes upgrades it. With [`OpenOptions::replica`], a writer's file still fails with
    /// [`ErrorKind::NotReplica`](crate::ErrorKind::NotReplica), and a file that holds no change
    /// fails with `ReadOnly`, since marking it a replica is a write. [`Database::role`] reports
    /// the role the file records, such as `Writer` for a writer's file, though every write fails.
    /// [`Database::snapshot`] fails with `ReadOnly` after a crash cut a checkpoint between its
    /// stages, until an open that writes finishes it.
    ///
    /// The one file it creates and writes is the side file named after the database file with
    /// `-shm`, which every process that has the file open read-only maps to share the state of
    /// their session, created with the database file's permissions and write access for each
    /// class that may read it, since every such process writes that state. The last of them to
    /// close removes it, and it is never needed to read the database. Where the directory refuses
    /// to create it, as on read-only media, or on a file system that is not local or cannot
    /// reserve the side file's blocks, the open reads the file alone instead, leaves no side
    /// file, and still shares the file with any number of such opens. A process of another
    /// build fails to
    /// join a running session with `DatabaseAlreadyOpen`, and an open that finds every slot of
    /// the session taken fails with
    /// [`ErrorKind::TooManyProcesses`](crate::ErrorKind::TooManyProcesses). A read-only open of
    /// an earlier release refuses a file while a side file lies beside it. On macOS, where these
    /// locks are classic `fcntl` locks, opening and closing the database file or its side file
    /// anywhere else in the process drops this process's locks on it, so copy an open database
    /// with [`Database::backup_to`] rather than through its path.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::ErrorKind;
    /// use rhizodb::OpenOptions;
    /// use rhizodb::Parameters;
    /// use rhizodb::Value;
    ///
    /// let directory = tempfile::tempdir()?;
    /// let path = directory.path().join("graph.rhizodb");
    /// Database::open(&path)?.execute("INSERT (:City {name: 'Oslo'})", &Parameters::new())?;
    /// let db = OpenOptions::new().read_only(true).open(&path)?;
    /// let result = db.execute("MATCH (c:City) RETURN c.name", &Parameters::new())?;
    /// assert_eq!(result.rows(), [vec![Value::String("Oslo".to_owned())]]);
    /// let error = db.execute("INSERT (:City)", &Parameters::new()).unwrap_err();
    /// assert_eq!(error.kind(), ErrorKind::ReadOnly);
    /// assert_eq!(Database::open(&path).unwrap_err().kind(), ErrorKind::DatabaseAlreadyOpen);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Whether a database opened for writing shares the file with other processes of this
    /// machine, which it does not unless this is set to `true`: any number of them read it, and
    /// any of them that opened it this way writes it.
    ///
    /// Such an open takes part in the file's multi-process session, as every read-only open
    /// does, through the side file named after the database file with `-shm`. Every process of
    /// the session that opened the file for writing may write, one write transaction at a time
    /// across the session: a write transaction waits while one in another process is open, until
    /// it commits or rolls back. An open for writing without this setting fails with
    /// [`ErrorKind::DatabaseAlreadyOpen`](crate::ErrorKind::DatabaseAlreadyOpen) while any process
    /// of the session has the file open. Every process reads every commit made in the session
    /// before each of its reads begins, and no checkpoint reuses space that another process
    /// still reads.
    ///
    /// The file must lie on a local file system of this machine that takes byte-range locks
    /// and shared mappings, and the directory must be able to hold its side file, or the open
    /// fails with [`ErrorKind::Storage`](crate::ErrorKind::Storage). An open that finds every
    /// slot of the session taken fails with
    /// [`ErrorKind::TooManyProcesses`](crate::ErrorKind::TooManyProcesses). A writer that
    /// closes while read-only processes still have the file open leaves its log for the next
    /// open that writes, which replays it, and writes nothing else. On macOS, where the
    /// session's locks are classic `fcntl` locks, opening and closing the database file or its
    /// side file anywhere else in the process drops this process's locks on it, so copy an open
    /// database with [`Database::backup_to`] rather than through its path. It has no effect on
    /// a database in memory or one opened read-only.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::ErrorKind;
    /// use rhizodb::OpenOptions;
    /// use rhizodb::Parameters;
    ///
    /// let directory = tempfile::tempdir()?;
    /// let path = directory.path().join("graph.rhizodb");
    /// let writer = OpenOptions::new().multi_process(true).open(&path)?;
    /// writer.execute("INSERT (:City {name: 'Oslo'})", &Parameters::new())?;
    /// assert_eq!(Database::open(&path).unwrap_err().kind(), ErrorKind::DatabaseAlreadyOpen);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn multi_process(mut self, multi_process: bool) -> Self {
        self.multi_process = multi_process;
        self
    }

    /// Whether the database opens as a replica, which it does not unless this is set to
    /// `true`. A replica serves reads as any database does, and refuses every local write for
    /// the whole file with [`ErrorKind::NotWriter`](crate::ErrorKind::NotWriter): queries that
    /// update the graph, write transactions, index changes, and imports.
    ///
    /// A file remembers its [role](crate::Role), so this setting matters only for a file that
    /// holds no change yet, which becomes a replica and stays one, without writing the graph's
    /// format version, until it applies its writer's first change. A file that already holds a
    /// writer's changes fails to open with [`ErrorKind::NotReplica`](crate::ErrorKind::NotReplica)
    /// unless that writer was demoted, and a file written in an older format opens as a replica
    /// that waits for its writer's upgrade, refusing graph reads with
    /// [`ErrorKind::FormatUpgradePending`](crate::ErrorKind::FormatUpgradePending) until it
    /// applies that upgrade, since the upgrade is a write. Data that belongs to the node itself
    /// goes in a database file of its own.
    ///
    /// ```
    /// use rhizodb::ErrorKind;
    /// use rhizodb::OpenOptions;
    /// use rhizodb::Parameters;
    /// use rhizodb::Role;
    ///
    /// let replica = OpenOptions::new().replica(true).in_memory()?;
    /// assert_eq!(replica.role(), Role::Replica);
    /// assert!(replica.execute("MATCH (n) RETURN n", &Parameters::new())?.rows().is_empty());
    /// let error = replica.execute("INSERT ()", &Parameters::new()).unwrap_err();
    /// assert_eq!(error.kind(), ErrorKind::NotWriter);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn replica(mut self, replica: bool) -> Self {
        self.replica = replica;
        self
    }

    /// How many threads one read query may run on, which defaults to what
    /// [`std::thread::available_parallelism`] reports. A query that reads enough start nodes
    /// splits them across these threads, the calling thread among them, and returns the same rows
    /// in the same order, and fails the same way, as on one thread. A query that calls a procedure
    /// the host registered, updates the graph, or runs in a write transaction stays on the calling
    /// thread. Zero and one keep every query on the calling thread. The threads are a budget the
    /// database's read queries share: a query splits only across the threads that other read
    /// queries of the database leave idle, so many concurrent queries each stay on their own
    /// thread instead of crowding the cores. The database starts the other threads at its first
    /// split and keeps them waiting for the next one until it drops, so every open database
    /// holds `threads - 1` parked threads with 2 MiB stacks for its whole life, and a host that
    /// keeps many databases open should lower this.
    ///
    /// ```
    /// use rhizodb::OpenOptions;
    /// use rhizodb::Parameters;
    /// use rhizodb::Value;
    ///
    /// let db = OpenOptions::new().threads(4).parallel_threshold(2).in_memory()?;
    /// db.execute("UNWIND range(1, 100) AS i INSERT (:N {i: i})", &Parameters::new())?;
    /// let result = db.execute("MATCH (n:N) RETURN sum(n.i)", &Parameters::new())?;
    /// assert_eq!(result.rows(), [vec![Value::Integer(5050)]]);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn threads(mut self, threads: usize) -> Self {
        self.parallelism.threads = threads;
        self
    }

    /// How many start nodes a match must read before a read query splits them across
    /// [threads](OpenOptions::threads), so that a small query does not pay to hand work to
    /// them. A split takes every idle thread whatever its start nodes, so a lower threshold
    /// speeds up matches that do much work per start node, such as traversals of several hops,
    /// and a higher one keeps matches that do little, such as a filter over one property, from
    /// paying more to coordinate threads than they save. It defaults to 8192. Zero and one act as
    /// two, since a match of one start node has nothing to split.
    pub fn parallel_threshold(mut self, nodes: usize) -> Self {
        self.parallelism.threshold = nodes;
        self
    }

    /// How many bytes of write-ahead log the database keeps beyond what its own recovery needs,
    /// for peers that [acknowledged](Database::acknowledge) a position. It defaults to 1 GiB.
    /// When the kept log passes it, the database stops keeping the log for the peers furthest
    /// behind, oldest first, until the rest fits, and those peers then need a new snapshot. Zero
    /// keeps no log for peers at all. The log that [snapshots](Database::snapshot) still being
    /// read hold is kept apart from this limit, until [`OpenOptions::snapshot_time_limit`]
    /// releases them.
    pub fn max_retained_bytes(mut self, bytes: u64) -> Self {
        self.engine.max_retained_bytes = bytes;
        self
    }

    /// How many bytes the cache of pages and long values that reads took from the database file
    /// may hold, which defaults to 1 GiB. A read the cache serves reads no file, and the cache
    /// drops the pages read least recently once it holds this much. It fills only as reads and
    /// checkpoints touch pages, so a small database holds less. A size below 256 KiB acts as
    /// 256 KiB, since each of the cache's 64 parts holds at least one 4 KiB page. Each process of
    /// a [multi-process](OpenOptions::multi_process) session keeps a cache of its own of this size.
    /// An [in-memory](OpenOptions::in_memory) database keeps this cache on the heap beside its
    /// file, so lowering it bounds how much memory it takes, as [`Database::in_memory`] describes.
    ///
    /// ```
    /// use rhizodb::OpenOptions;
    /// use rhizodb::Parameters;
    ///
    /// let db = OpenOptions::new().cache_bytes(16 << 20).in_memory()?;
    /// db.execute("INSERT (:Person {name: 'Ada'})", &Parameters::new())?;
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn cache_bytes(mut self, bytes: usize) -> Self {
        self.engine.cache_bytes = bytes;
        self
    }

    /// How many bytes of commits the memtable may hold before a checkpoint writes them into the
    /// database file, which defaults to 64 MiB. The memtable holds every commit since the last
    /// checkpoint on the heap, a file-backed database's as much as an
    /// [in-memory](OpenOptions::in_memory) one's. Commits go on into a new memtable while a
    /// checkpoint writes out the old one, and a commit waits for the checkpoint once the new one
    /// holds twice this, so the two together take at most about four times this, plus one
    /// commit. A smaller size bounds that memory, at the cost of more checkpoints, each of which
    /// writes and syncs a header. A size below 1 MiB acts as 1 MiB, since below it those writes
    /// and syncs take most of the time a write spends. Each process of a
    /// [multi-process](OpenOptions::multi_process) session keeps a memtable of its own of this
    /// size.
    ///
    /// ```
    /// use rhizodb::OpenOptions;
    /// use rhizodb::Parameters;
    ///
    /// let db = OpenOptions::new().memtable_bytes(4 << 20).in_memory()?;
    /// db.execute("INSERT (:Person {name: 'Ada'})", &Parameters::new())?;
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn memtable_bytes(mut self, bytes: usize) -> Self {
        self.engine = self.engine.with_memtable_limit(bytes as u64);
        self
    }

    /// How many bytes of write-ahead log written since the last checkpoint start the next one,
    /// which defaults to 256 MiB. Every commit adds at least 4 KiB to the log, so many small
    /// commits reach this before they fill the [memtable](OpenOptions::memtable_bytes). The log
    /// lives on the heap of an [in-memory](OpenOptions::in_memory) database and on disk beside
    /// the file of any other, and goes on growing while a checkpoint runs. A smaller size bounds
    /// it, at the cost of more checkpoints, and the log holds up to about this size plus one
    /// segment. The log is kept in segments of a sixteenth of this size, at least 1 MiB and at
    /// most 16 MiB, since a checkpoint gives the log back only by whole segments, so the log
    /// that [`OpenOptions::max_retained_bytes`] keeps for peers, which does not count toward
    /// this size, spans at most one segment file per MiB. A size below 1 MiB acts as 1 MiB, one
    /// segment of the least size, since a checkpoint always keeps the segment that takes the next
    /// commit. Each process of a
    /// [multi-process](OpenOptions::multi_process) session starts checkpoints by this size of its
    /// own.
    ///
    /// ```
    /// use rhizodb::OpenOptions;
    /// use rhizodb::Parameters;
    ///
    /// let db = OpenOptions::new().checkpoint_log_bytes(8 << 20).in_memory()?;
    /// db.execute("INSERT (:Person {name: 'Ada'})", &Parameters::new())?;
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn checkpoint_log_bytes(mut self, bytes: u64) -> Self {
        self.engine = self.engine.with_log_limit(bytes);
        self
    }

    /// Whether [`OpenOptions::install_snapshot`] replaces a database it would otherwise keep,
    /// which it does not unless this is set to `true`: one that has seen a newer term of its
    /// history than the snapshot holds, refused with
    /// [`ErrorKind::Fenced`](crate::ErrorKind::Fenced), and one that holds the changes of
    /// another database, refused with
    /// [`ErrorKind::DifferentDatabase`](crate::ErrorKind::DifferentDatabase), and one whose
    /// history of terms cannot be read, refused with
    /// [`ErrorKind::CorruptData`](crate::ErrorKind::CorruptData). A forced install keeps nothing
    /// of the database it replaces, not even the terms it had seen, so the node follows the
    /// writer of the snapshot's history as any install does. A snapshot of an older term comes
    /// from a writer that a later one replaced, so a host forces it only to roll a node back to
    /// that writer on purpose, forces another database only to reuse the file for it, and
    /// forces a damaged database to resync it from the snapshot. The node no longer remembers
    /// the newer terms it had seen, so a host that later promotes it picks a term higher than
    /// any writer has used.
    pub fn force_install(mut self, force: bool) -> Self {
        self.force_install = force;
        self
    }

    /// How long a [`Snapshot`] may hold the pages of its checkpoint, which defaults to one hour.
    /// While a snapshot lives the file cannot reuse the space of pages that later commits
    /// rewrite, so the file grows by what they rewrite; [`DatabaseStats::held_bytes`] reports
    /// that space. Past the limit the database may release the snapshot at any time, and does
    /// so at the latest at its next checkpoint, after which reading it fails with
    /// [`ErrorKind::SnapshotExpired`](crate::ErrorKind::SnapshotExpired). Set it above the
    /// longest transfer the host expects. A limit past what the clock can reach, such as
    /// [`Duration::MAX`](std::time::Duration::MAX), never releases a snapshot.
    pub fn snapshot_time_limit(mut self, limit: std::time::Duration) -> Self {
        self.engine.pin_limit = limit;
        self
    }

    /// How many list items and map entries one value that a query builds may hold, counted
    /// through every list and map nested in it, which defaults to 10,000,000. It also caps how
    /// many elements `range()` gives. An operator, function, list comprehension, or `collect()`
    /// whose value would pass it fails with
    /// [`ErrorKind::NumberOutOfRange`](crate::ErrorKind::NumberOutOfRange), so one query cannot
    /// exhaust the host's memory by growing a value. Values the host passes as parameters or
    /// stores as properties are not limited by it until a query builds a larger value from them.
    ///
    /// ```
    /// use rhizodb::ErrorKind;
    /// use rhizodb::OpenOptions;
    /// use rhizodb::Parameters;
    ///
    /// let db = OpenOptions::new().max_value_items(1_000).in_memory()?;
    /// let none = Parameters::new();
    /// db.execute("RETURN [x IN range(1, 10) | range(1, 99)]", &none)?;
    /// let error = db
    ///     .execute("RETURN [x IN range(1, 10) | range(1, 100)]", &none)
    ///     .unwrap_err();
    /// assert_eq!(error.kind(), ErrorKind::NumberOutOfRange);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn max_value_items(mut self, items: usize) -> Self {
        self.limits.items = items;
        self
    }

    /// How many bytes of strings and byte strings one value that a query builds may hold,
    /// counted through every list and map nested in it, which defaults to 256 MiB. A value that
    /// would pass it fails as [`OpenOptions::max_value_items`] describes.
    pub fn max_value_bytes(mut self, bytes: usize) -> Self {
        self.limits.bytes = bytes;
        self
    }

    /// How many bytes of rows one query may hold at once, which defaults to 1 GiB. A query that
    /// would hold more fails with
    /// [`ErrorKind::QueryMemoryExceeded`](crate::ErrorKind::QueryMemoryExceeded) instead of
    /// exhausting the host's memory. A held row counts its slots and the bytes of its strings,
    /// byte strings and paths, while a list or map in it counts as one slot, since rows share
    /// lists and maps, and [`OpenOptions::max_value_items`] and
    /// [`OpenOptions::max_value_bytes`] bound each one. So rows that each hold a list or map of
    /// their own, such as `nodes(p)` of every path a match finds, can take more memory than
    /// this counts. The rows of the result count every list and map in them in full, since the
    /// result copies them. The rows a clause gives count as it gives them, alongside the rows it
    /// reads, the sets of `DISTINCT`, the rows and keys of a sort, and the groups of an
    /// aggregate with the values its aggregates keep, such as the items of `collect`, the values
    /// a `DISTINCT` aggregate has seen, and the values of a percentile.
    ///
    /// ```
    /// use rhizodb::ErrorKind;
    /// use rhizodb::OpenOptions;
    /// use rhizodb::Parameters;
    ///
    /// let db = OpenOptions::new().max_query_bytes(1 << 20).in_memory()?;
    /// let none = Parameters::new();
    /// db.execute("UNWIND range(1, 10) AS i RETURN i", &none)?;
    /// let error = db
    ///     .execute("UNWIND range(1, 100000) AS i RETURN i", &none)
    ///     .unwrap_err();
    /// assert_eq!(error.kind(), ErrorKind::QueryMemoryExceeded);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn max_query_bytes(mut self, bytes: usize) -> Self {
        self.limits.query_bytes = bytes;
        self
    }

    /// How long one query may run, counted from when it starts to run, which is not limited by
    /// default. A query still running then fails with
    /// [`ErrorKind::QueryTimedOut`](crate::ErrorKind::QueryTimedOut) at its next look at the
    /// clock, which comes at least every few thousand steps of its work, such as each row a
    /// clause reads or updates, the relationships a match follows, the rows a scan reads, and
    /// the items `UNWIND` or a list expression goes through. A query that updates the graph then
    /// rolls back as any failed query does. A sort and the body of a host procedure run to their
    /// end before the query looks again, and a query that must stop by then still fails rather
    /// than return its rows, while the commit of a query that updates comes after its last look
    /// and is never stopped. A zero time fails every query before it reads anything.
    ///
    /// ```
    /// use std::time::Duration;
    ///
    /// use rhizodb::ErrorKind;
    /// use rhizodb::OpenOptions;
    /// use rhizodb::Parameters;
    ///
    /// let db = OpenOptions::new().max_query_time(Duration::ZERO).in_memory()?;
    /// let error = db.execute("RETURN 1", &Parameters::new()).unwrap_err();
    /// assert_eq!(error.kind(), ErrorKind::QueryTimedOut);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn max_query_time(mut self, time: std::time::Duration) -> Self {
        self.limits.query_time = Some(time);
        self
    }

    /// How many bytes one line of a dump may hold for [`Database::import`], counting a carriage
    /// return before its line feed but not the line feed, which is not limited by default. A
    /// line that passes it fails with [`ErrorKind::InvalidDump`](crate::ErrorKind::InvalidDump)
    /// once that many bytes are read, before the rest of it is read or parsed. Importing a line
    /// takes up to about 100 times its length in memory at its peak, as for a node with many
    /// short property names or a long list of one-element lists, so a host that imports dumps it
    /// did not write sets this to what it can afford divided by about 100, and one that imports
    /// only its own exports leaves it.
    pub fn max_dump_line_bytes(mut self, bytes: usize) -> Self {
        self.max_dump_line = bytes;
        self
    }

    /// Creates a database with these settings that lives in memory and is gone when dropped, as
    /// [`Database::in_memory`] describes. Its file, its write-ahead log, its memtables, and its
    /// [cache](OpenOptions::cache_bytes) all live on the heap, so under sustained writes even a
    /// small graph grows to about the cache size plus the
    /// [log that starts a checkpoint](OpenOptions::checkpoint_log_bytes) plus the
    /// [memtables](OpenOptions::memtable_bytes), 1 GiB, 256 MiB, and up to 256 MiB by default,
    /// and lowering those three settings bounds it.
    ///
    /// Fails with [`ErrorKind::DatabaseNotFound`](crate::ErrorKind::DatabaseNotFound) when
    /// [`OpenOptions::read_only`] is `true`, since a database in memory starts with nothing to
    /// read.
    pub fn in_memory(&self) -> Result<Database, Error> {
        if self.read_only {
            return Err(Error::new(
                ErrorKind::DatabaseNotFound,
                "a database in memory starts empty, so there is none to open read-only",
            ));
        }
        self.database(graph_on(in_memory_backend(self.engine)?, self.replica)?)
    }

    /// Opens the database file at `path` with these settings, as [`Database::open`] describes.
    ///
    /// Fails with [`ErrorKind::DatabaseNotFound`](crate::ErrorKind::DatabaseNotFound) when
    /// [`OpenOptions::create`] is `false` or [`OpenOptions::read_only`] is `true` and there is
    /// no file at `path` or the file there is empty, and with the kinds [`Database::open`]
    /// lists.
    pub fn open(&self, path: impl AsRef<Path>) -> Result<Database, Error> {
        let path = path.as_ref();
        if (!self.create || self.read_only) && !holds_bytes(path)? {
            return Err(Error::new(
                ErrorKind::DatabaseNotFound,
                format!("there is no database file at {}", path.display()),
            ));
        }
        let engine = crate::engine::crash_point::tuned(EngineOptions {
            build: crate::graph::build_identity(),
            admit_after_open: self.read_only || self.multi_process,
            ..self.engine
        });
        let backend = if self.read_only {
            open_backend_read_only(path, engine)?
        } else if self.multi_process {
            open_backend_shared(path, engine)?
        } else {
            open_backend(path, engine)?
        };
        self.database(graph_on(backend, self.replica)?)
    }

    /// Writes the snapshot that `input` streams to the database file at `path` with these
    /// settings and opens it, as [`Database::install_snapshot`] describes. It always opens the
    /// file as a replica held by this process alone, whatever [`OpenOptions::replica`],
    /// [`OpenOptions::multi_process`], and [`OpenOptions::create`] say.
    ///
    /// Fails with [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) when
    /// [`OpenOptions::read_only`] is `true`, since an install writes the file.
    pub fn install_snapshot(
        &self,
        path: impl AsRef<Path>,
        input: impl Read,
    ) -> Result<Database, Error> {
        if self.read_only {
            return Err(Error::new(
                ErrorKind::ReadOnly,
                "a snapshot cannot be installed read-only, since the install writes the file",
            ));
        }
        let installed = any_fs::install_path(path.as_ref(), input, self.engine, self.force_install)
            .map_err(StorageError::from)?;
        self.database(graph_on(installed, true)?)
    }

    fn database(&self, graph: Graph<Backend>) -> Result<Database, Error> {
        let mut database =
            Database::from_parts(graph, Statements::new(self.parallelism, self.limits));
        database.max_dump_line = self.max_dump_line;
        Ok(database)
    }
}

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
    /// [`ReadTransaction`] or a [`Snapshot`] still reads them.
    pub held_bytes: u64,
}

/// A peer that the database keeps write-ahead log for, from [`Database::peers`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Peer {
    /// The name [`Database::acknowledge`] recorded the peer by.
    pub name: Vec<u8>,
    /// The [`Position::lsn`] the peer last acknowledged, after which the log is kept for it.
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
    /// transaction on another thread.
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
    /// that share the file, and it does not stop a commit or the body of a host procedure.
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
    /// error's [`source`](std::error::Error::source).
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

    /// Pins the database as its last checkpoint left it and returns it as a [`Snapshot`] to
    /// stream to another node, which installs it with [`Database::install_snapshot`] and then
    /// follows the log from the snapshot's position. Commits after that checkpoint stay out of
    /// the snapshot and reach the receiver through the log. Taking a snapshot forces no
    /// checkpoint, and readers and writers carry on while it is read.
    ///
    /// While the snapshot lives, the database keeps every page of its checkpoint and the log
    /// after its position, as [`OpenOptions::max_retained_bytes`] bounds, so the file and the log
    /// grow by what commits rewrite meanwhile. A database that serves as a replica takes
    /// snapshots the same way, so a replica can seed further replicas.
    ///
    /// On a database opened read-only it fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) while a crash has left its last
    /// checkpoint cut between its stages, until an open that writes finishes it.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::Parameters;
    /// use rhizodb::Value;
    ///
    /// let directory = tempfile::tempdir()?;
    /// let source = Database::open(directory.path().join("source.rhizodb"))?;
    /// source.execute("INSERT (:Person {name: 'Ada'})", &Parameters::new())?;
    /// source.compact()?;
    ///
    /// let snapshot = source.snapshot()?;
    /// let mut stream = vec![0; snapshot.len() as usize];
    /// let mut offset = 0;
    /// while offset < stream.len() {
    ///     offset += snapshot.read_at(offset as u64, &mut stream[offset..])?;
    /// }
    ///
    /// let replica = Database::install_snapshot(directory.path().join("replica.rhizodb"), stream.as_slice())?;
    /// let result = replica.execute("MATCH (p:Person) RETURN p.name", &Parameters::new())?;
    /// assert_eq!(result.rows(), [vec![Value::String("Ada".to_owned())]]);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn snapshot(&self) -> Result<Snapshot<'_>, Error> {
        let export = self
            .graph
            .storage()
            .export(&[])
            .map_err(StorageError::from)?;
        Ok(Snapshot::new(export))
    }

    /// Writes the snapshot that `input` streams, as [`Snapshot::read_at`] reads it, to the
    /// database file at `path`, and opens that file as a replica with the default settings, as
    /// [`OpenOptions::replica`] describes, since it holds its writer's changes up to the
    /// snapshot's position and follows them from there.
    ///
    /// The snapshot is written under a staging name beside `path`, synced, and checked page by
    /// page before it is renamed over `path`, so after a crash or a failure `path` holds the
    /// database it held before, or none, or the whole snapshot. A database at `path` is replaced
    /// together with its log, and must not be open: the install then fails with
    /// [`ErrorKind::DatabaseAlreadyOpen`](crate::ErrorKind::DatabaseAlreadyOpen) and leaves it as
    /// it was.
    ///
    /// It fails with [`ErrorKind::CorruptData`](crate::ErrorKind::CorruptData) when a chunk of
    /// the stream fails its checksum, comes from another offset or another snapshot, or the
    /// stream ends early, or when the database at `path` or its log is too damaged to tell
    /// which terms it has seen, which [`OpenOptions::force_install`] resyncs, with
    /// [`ErrorKind::UnsupportedFormatVersion`](crate::ErrorKind::UnsupportedFormatVersion) when
    /// the stream is in a snapshot format this build cannot read, and with
    /// [`ErrorKind::Io`](crate::ErrorKind::Io) when reading `input` fails. It fails with
    /// [`ErrorKind::Fenced`](crate::ErrorKind::Fenced) when the database at `path` has seen a
    /// newer term than the snapshot holds, and with
    /// [`ErrorKind::DifferentDatabase`](crate::ErrorKind::DifferentDatabase) when it holds the
    /// changes of another database, which only [`OpenOptions::force_install`] replaces. A
    /// transfer that was cut off can be retried with a reader that resumes from the
    /// offset it reached, since the snapshot gives the same bytes at every offset.
    ///
    /// On Unix the rename is synced into its directory before this returns. On other platforms
    /// the directory cannot be synced, so a crash right after an install may leave the database
    /// that was there before, and on Windows another open may take the file between the rename
    /// and this open, which then fails with
    /// [`ErrorKind::DatabaseAlreadyOpen`](crate::ErrorKind::DatabaseAlreadyOpen).
    ///
    /// It is the same as [`OpenOptions::new`] followed by [`OpenOptions::install_snapshot`].
    pub fn install_snapshot(path: impl AsRef<Path>, input: impl Read) -> Result<Self, Error> {
        OpenOptions::new().install_snapshot(path, input)
    }

    /// Keeps the write-ahead log after `position` for the peer named `peer`, replacing the
    /// position it kept for that peer before, so the peer can read the changes after it with
    /// `changes_since`. Call it with the position a peer reports once it holds the changes up to
    /// there, and with a snapshot's position before that snapshot is dropped.
    /// Peers are named by 1 to 64 bytes the host chooses. The database file records each
    /// peer's position with every checkpoint and when it closes, so the peers and the log kept
    /// for them survive a restart. After a crash the file keeps each peer at the position the
    /// last checkpoint recorded, and a peer first acknowledged after it is forgotten. The log
    /// after a recorded position is kept until a later checkpoint records a newer one, so a crash
    /// never leaves a peer recorded at a position whose changes are gone.
    ///
    /// The kept log is bounded by [`OpenOptions::max_retained_bytes`], past which the peers
    /// furthest behind are released and need a new snapshot. Call
    /// [`Database::forget_peer`] for a peer that is gone, so it keeps nothing.
    ///
    /// A position of a newer term than this database has seen tells it that another writer
    /// took over, so a writer becomes fenced, as [`Database::promote`] describes for a newer
    /// term.
    ///
    /// Fails with [`ErrorKind::InvalidPeerId`](crate::ErrorKind::InvalidPeerId) for an empty
    /// peer id or one longer than 64 bytes, and with
    /// [`ErrorKind::TooManyPeers`](crate::ErrorKind::TooManyPeers) for a new peer when 32 are
    /// kept. It fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only, and
    /// with
    /// [`ErrorKind::WriteTransactionOnThisThread`](crate::ErrorKind::WriteTransactionOnThisThread)
    /// for a position of a newer term on the thread that holds a write transaction, once it has
    /// fenced the writer, since the term cannot become durable before that transaction ends.
    pub fn acknowledge(&self, peer: &[u8], position: &Position) -> Result<(), Error> {
        let peer = peer_id(peer)?;
        let storage = self.graph.storage();
        storage
            .observe_term(position.term())
            .map_err(StorageError::from)?;
        Ok(storage
            .acknowledge(peer, position.lsn())
            .map_err(StorageError::from)?)
    }

    /// Stops keeping the write-ahead log for the peer named `peer`, and returns whether it kept
    /// any.
    ///
    /// Fails with [`ErrorKind::InvalidPeerId`](crate::ErrorKind::InvalidPeerId) for an empty
    /// peer id or one longer than 64 bytes. It fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only.
    pub fn forget_peer(&self, peer: &[u8]) -> Result<bool, Error> {
        let peer = peer_id(peer)?;
        let storage = self.graph.storage();
        storage
            .writable("forget a peer")
            .map_err(StorageError::from)?;
        Ok(storage.forget(peer))
    }

    /// Lists the peers that the database keeps write-ahead log for, by name, as
    /// [`Database::acknowledge`] recorded them and [`Database::forget_peer`] leaves them, so a
    /// host can find a peer it lost track of, see which peer holds the log, and forget one that
    /// is gone. In a multi-process session it lists the peers of every process, and on a
    /// database opened read-only the peers its file recorded.
    ///
    /// ```
    /// use rhizodb::Database;
    ///
    /// let db = Database::in_memory()?;
    /// db.acknowledge(b"replica-1", &db.position())?;
    ///
    /// let peers = db.peers()?;
    /// assert_eq!(peers.len(), 1);
    /// assert_eq!(peers[0].name, b"replica-1");
    /// assert_eq!(peers[0].acknowledged_lsn, db.position().lsn());
    /// assert_eq!(peers[0].retained_bytes, 0);
    ///
    /// db.forget_peer(b"replica-1")?;
    /// assert!(db.peers()?.is_empty());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn peers(&self) -> Result<Vec<Peer>, Error> {
        self.graph.catch_up()?;
        let peers = self.graph.storage().peers().map_err(StorageError::from)?;
        Ok(peers
            .into_iter()
            .map(|(name, acknowledged_lsn, retained_bytes)| Peer {
                name,
                acknowledged_lsn,
                retained_bytes,
            })
            .collect())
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

    /// Creates the keyword index `name` over the string properties `properties` of every node
    /// or relationship that `target` covers, and fills it from the ones already there, in one
    /// write transaction. Text is put in Unicode normalization form NFKC, split into words at
    /// Unicode word boundaries, and lowercased, so a composed accent matches its decomposed
    /// form, and a ligature or a full-width letter matches its plain form. Hangul, Han, kana,
    /// and scripts written without spaces between words, such as Thai, are indexed as
    /// overlapping pairs of letters, so a query finds a word inside a longer run. A letter here
    /// is a grapheme cluster, or in Hangul a syllable or a loose jamo. A property that holds a
    /// list of strings is indexed string by string.
    ///
    /// Search an index over a label with
    /// `CALL db.index.keyword.queryNodes(name, text, limit) YIELD node, score`, and one over a
    /// relationship type with
    /// `CALL db.index.keyword.queryRelationships(name, text, limit) YIELD relationship, score`.
    /// Both match an element that holds any term of `text`, ranked by BM25. Text between two
    /// `"`, as in `"new york" pizza`, is a phrase, which matches only its terms in order and
    /// next to each other inside one string. A word directly followed by `*` outside quotes, as
    /// in `graph*`, matches every term that starts with it. There is no fuzzy matching.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::IndexTarget;
    /// use rhizodb::Parameters;
    ///
    /// let db = Database::in_memory()?;
    /// db.execute(
    ///     "INSERT (:Person)-[:WROTE {note: 'a graph store'}]->(:Paper)",
    ///     &Parameters::new(),
    /// )?;
    /// db.create_keyword_index("notes", IndexTarget::RelationshipType("WROTE"), &["note"])?;
    /// let result = db.execute(
    ///     "CALL db.index.keyword.queryRelationships('notes', 'graph', 10) YIELD relationship \
    ///      RETURN relationship.note",
    ///     &Parameters::new(),
    /// )?;
    /// assert_eq!(result.rows().len(), 1);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    ///
    /// Creating an index that exists with the same definition changes nothing. Fails with
    /// [`ErrorKind::IndexAlreadyExists`](crate::ErrorKind::IndexAlreadyExists) when an index of
    /// another definition holds the name, with
    /// [`ErrorKind::InvalidIndexDefinition`](crate::ErrorKind::InvalidIndexDefinition) for an
    /// empty name or no properties, and with
    /// [`ErrorKind::WriteTransactionOnThisThread`](crate::ErrorKind::WriteTransactionOnThisThread)
    /// when the calling thread holds a write transaction. Like any write, it fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only and
    /// with [`ErrorKind::NotWriter`](crate::ErrorKind::NotWriter) on a replica or a fenced writer.
    pub fn create_keyword_index(
        &self,
        name: &str,
        target: IndexTarget<'_>,
        properties: &[&str],
    ) -> Result<(), Error> {
        let mut tx = self.graph.write()?;
        tx.create_keyword_index(name, target, properties)?;
        Ok(tx.commit()?)
    }

    /// Creates the vector index `name` over the property `property` of every node or
    /// relationship that `target` covers, and fills it from the ones already there, in one
    /// write transaction. An element is indexed when the property is a list of `dimension`
    /// finite numbers whose length leaves every score finite, and under
    /// [`VectorMetric::Cosine`] not zero.
    ///
    /// Search an index over a label with
    /// `CALL db.index.vector.queryNodes(name, vector, limit) YIELD node, score`, and one over a
    /// relationship type with
    /// `CALL db.index.vector.queryRelationships(name, vector, limit) YIELD relationship, score`.
    /// Search is exact: each query reads and scores every vector in the index, so its cost
    /// grows with the number of indexed vectors times their dimension. There is no approximate
    /// index. A host with more vectors than one query can scan keeps an approximate index of
    /// its own outside the database and reads the elements it returns by ID, for example with
    /// `MATCH (n) WHERE id(n) IN $ids` or `MATCH ()-[r]->() WHERE id(r) IN $ids`.
    ///
    /// Creating an index that exists with the same definition changes nothing. Fails with
    /// [`ErrorKind::IndexAlreadyExists`](crate::ErrorKind::IndexAlreadyExists) when an index of
    /// another definition holds the name, with
    /// [`ErrorKind::InvalidIndexDefinition`](crate::ErrorKind::InvalidIndexDefinition) for an
    /// empty name or a dimension of zero or above `u32::MAX`, and with
    /// [`ErrorKind::WriteTransactionOnThisThread`](crate::ErrorKind::WriteTransactionOnThisThread)
    /// when the calling thread holds a write transaction. Like any write, it fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only and
    /// with [`ErrorKind::NotWriter`](crate::ErrorKind::NotWriter) on a replica or a fenced writer.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::IndexTarget;
    /// use rhizodb::Parameters;
    /// use rhizodb::Value;
    /// use rhizodb::VectorMetric;
    ///
    /// let db = Database::in_memory()?;
    /// db.create_vector_index("embedding", IndexTarget::Label("Doc"), "vec", 3, VectorMetric::Euclidean)?;
    /// db.execute(
    ///     "INSERT (:Doc {title: 'near', vec: [1.0, 1.0, 1.0]}), (:Doc {title: 'far', vec: [9, 9, 9]})",
    ///     &Parameters::new(),
    /// )?;
    /// let result = db.execute(
    ///     "CALL db.index.vector.queryNodes('embedding', [1.0, 1.0, 0.0], 1) YIELD node, score \
    ///      RETURN node.title, score",
    ///     &Parameters::new(),
    /// )?;
    /// assert_eq!(result.rows(), [vec![Value::String("near".to_owned()), Value::Float(-1.0)]]);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn create_vector_index(
        &self,
        name: &str,
        target: IndexTarget<'_>,
        property: &str,
        dimension: usize,
        metric: VectorMetric,
    ) -> Result<(), Error> {
        let mut tx = self.graph.write()?;
        tx.create_vector_index(name, target, property, dimension, metric)?;
        Ok(tx.commit()?)
    }

    /// Creates the property index `name` over the property `property` of every node or
    /// relationship that `target` covers, and fills it from the ones already there, in one
    /// write transaction. A query that looks a property up by value reads the elements the
    /// index holds for that value instead of every element of the label or type, when it names
    /// the property in the pattern, as in `MATCH (p:Person {id: $id})`, or compares it in the
    /// `WHERE` of the `MATCH` with `=`, `IN`, `<`, `<=`, `>`, or `>=`, as in
    /// `MATCH (p:Person) WHERE p.age >= 18 AND p.age < 30`, against a value that the pattern
    /// does not bind. A pattern that starts at a node of the label, or at a relationship of the
    /// type, uses it.
    ///
    /// Values are found under the same rules as `=` and `<`: an integer finds the float of the
    /// same number, a string sorts by its bytes, and a time or datetime compares by its instant.
    /// NaN, which equals nothing, is not indexed.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::IndexTarget;
    /// use rhizodb::Parameters;
    /// use rhizodb::Value;
    ///
    /// let db = Database::in_memory()?;
    /// db.create_property_index("person_id", IndexTarget::Label("Person"), "id")?;
    /// db.execute("INSERT (:Person {id: 1, name: 'Ada'}), (:Person {id: 2.0, name: 'Grace'})", &Parameters::new())?;
    /// let parameters = Parameters::from([("id".to_owned(), Value::Integer(2))]);
    /// let result = db.execute("MATCH (p:Person {id: $id}) RETURN p.name", &parameters)?;
    /// assert_eq!(result.rows(), [vec![Value::String("Grace".to_owned())]]);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    ///
    /// Creating an index that exists with the same definition changes nothing. Fails with
    /// [`ErrorKind::IndexAlreadyExists`](crate::ErrorKind::IndexAlreadyExists) when an index of
    /// another definition holds the name, with
    /// [`ErrorKind::InvalidIndexDefinition`](crate::ErrorKind::InvalidIndexDefinition) for an
    /// empty name, and with
    /// [`ErrorKind::WriteTransactionOnThisThread`](crate::ErrorKind::WriteTransactionOnThisThread)
    /// when the calling thread holds a write transaction. Like any write, it fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only and
    /// with [`ErrorKind::NotWriter`](crate::ErrorKind::NotWriter) on a replica or a fenced writer.
    pub fn create_property_index(
        &self,
        name: &str,
        target: IndexTarget<'_>,
        property: &str,
    ) -> Result<(), Error> {
        let mut tx = self.graph.write()?;
        tx.create_property_index(name, target, property)?;
        Ok(tx.commit()?)
    }

    /// Creates the unique index `name` over the property `property` of every node or
    /// relationship that `target` covers, in one write transaction. It is a property index
    /// that queries use as they use any other, and it also holds each value for at most one
    /// element: two elements hold the same value when `=` holds between their values, so the
    /// integer 1 and the float 1.0 are the same value. An element without the property, or
    /// with NaN, holds no value, so any number of them may exist.
    ///
    /// Each statement, and each commit, checks the values it wrote. A statement that leaves
    /// two elements with one value fails with
    /// [`ErrorKind::UniqueViolation`](crate::ErrorKind::UniqueViolation) and rolls back the
    /// whole transaction, as any failed query does, while one that only passes through a shared
    /// value, as a swap of two values does, succeeds.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::ErrorKind;
    /// use rhizodb::IndexTarget;
    /// use rhizodb::Parameters;
    ///
    /// let db = Database::in_memory()?;
    /// db.create_unique_index("person_email", IndexTarget::Label("Person"), "email")?;
    /// db.execute("INSERT (:Person {email: 'ada@example.com'})", &Parameters::new())?;
    /// let error = db
    ///     .execute("INSERT (:Person {email: 'ada@example.com'})", &Parameters::new())
    ///     .unwrap_err();
    /// assert_eq!(error.kind(), ErrorKind::UniqueViolation);
    /// let people = db.execute("MATCH (p:Person) RETURN count(p)", &Parameters::new())?;
    /// assert_eq!(people.rows(), [vec![rhizodb::Value::Integer(1)]]);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    ///
    /// Fails with [`ErrorKind::UniqueViolation`](crate::ErrorKind::UniqueViolation) when two
    /// of the elements already there hold one value, and otherwise as
    /// [`Database::create_property_index`] does. A unique index and a property index are
    /// different definitions, so one name cannot hold both.
    pub fn create_unique_index(
        &self,
        name: &str,
        target: IndexTarget<'_>,
        property: &str,
    ) -> Result<(), Error> {
        let mut tx = self.graph.write()?;
        tx.create_unique_index(name, target, property)?;
        Ok(tx.commit()?)
    }

    /// Writes every committed transaction into the database file, moves the live data into as
    /// little of the file as it needs, and shortens the file to fit.
    ///
    /// Once it returns, no file of the database holds a value that a commit finished before the
    /// call removed or replaced, with two exceptions. The log kept for a peer, as
    /// [`Database::acknowledge`] keeps it, still holds the commits after the peer's position
    /// until [`Database::forget_peer`] or a newer position lets them go and `compact` runs
    /// again. The older state that a [`Snapshot`] or a read transaction holds, which
    /// [`DatabaseStats::held_bytes`] counts, stays until it is dropped and `compact` runs again.
    /// The names of labels, relationship types, and property keys are kept, and what the file
    /// system or the device keeps of removed files and overwritten blocks is beyond it.
    ///
    /// Reads go on while it runs, and writing transactions wait for it. While a [`Snapshot`] or a
    /// read transaction of this process, or of another process of its
    /// [multi-process](OpenOptions::multi_process) session, holds an older state, the space that
    /// state reaches stays in use, so when the free space it leaves cannot hold the live data,
    /// the move waits for a checkpoint after that state is let go, rather than growing the file.
    /// In a session it first waits up to 300 ms for the other processes to adopt its
    /// checkpoints, which an idle process does within that time. It still returns `Ok(())` then,
    /// having written every commit into the file and cut off the free space at its end, and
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

    /// Drops the index `name` and all its entries in one write transaction. Returns whether an
    /// index of that name existed, so a missing index is not an error.
    ///
    /// Fails with
    /// [`ErrorKind::WriteTransactionOnThisThread`](crate::ErrorKind::WriteTransactionOnThisThread)
    /// when the calling thread holds a write transaction. Like any write, it fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only and
    /// with [`ErrorKind::NotWriter`](crate::ErrorKind::NotWriter) on a replica or a fenced writer.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::IndexTarget;
    ///
    /// let db = Database::in_memory()?;
    /// db.create_property_index("by_id", IndexTarget::Label("Item"), "id")?;
    /// assert!(db.drop_index("by_id")?);
    /// assert!(!db.drop_index("by_id")?);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn drop_index(&self, name: &str) -> Result<bool, Error> {
        let mut tx = self.graph.write()?;
        let dropped = tx.drop_index(name)?;
        tx.commit()?;
        Ok(dropped)
    }

    /// Every index of the database, in ascending byte order of name, as the last commit left
    /// them. Each names its kind, the label or relationship type it covers, its properties, and
    /// the settings of its kind. Queries list them with `CALL db.indexes()`, which also sees the
    /// indexes its own transaction created or dropped.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::IndexDetails;
    /// use rhizodb::IndexTarget;
    ///
    /// let db = Database::in_memory()?;
    /// db.create_property_index("by_id", IndexTarget::RelationshipType("PAID"), "id")?;
    /// db.create_keyword_index("bios", IndexTarget::Label("Person"), &["bio", "name"])?;
    /// let names: Vec<_> = db.indexes()?.iter().map(|index| index.name().to_owned()).collect();
    /// assert_eq!(names, ["bios", "by_id"]);
    /// let bios = &db.indexes()?[0];
    /// assert_eq!(bios.target(), IndexTarget::Label("Person"));
    /// assert!(matches!(bios.details(), IndexDetails::Keyword { properties, .. } if properties == &["bio", "name"]));
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn indexes(&self) -> Result<Vec<IndexInfo>, Error> {
        Ok(self.graph.read()?.index_infos()?)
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
