use std::io::Read;
use std::path::Path;

use crate::engine::any_fs;
use crate::engine::store::EngineOptions;
use crate::error::Error;
use crate::error::ErrorKind;
use crate::graph::Graph;
use crate::query::Limits;
use crate::query::Parallelism;
use crate::query::Statements;
use crate::storage::StorageError;

use super::Backend;
use super::Database;
use super::graph_on;
use super::holds_bytes;
use super::in_memory_backend;
use super::open_backend;
use super::open_backend_read_only;
use super::open_backend_shared;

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
    pub(super) engine: EngineOptions,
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

    /// How long a [`Snapshot`](crate::Snapshot) may hold the pages of its checkpoint, which
    /// defaults to one hour. While a snapshot lives the file cannot reuse the space of pages that
    /// later commits rewrite, so the file grows by what they rewrite;
    /// [`DatabaseStats::held_bytes`](super::DatabaseStats::held_bytes) reports that space. Past the
    /// limit the database may release the snapshot at any time, and does so at the latest at its
    /// next checkpoint, after which reading it fails with
    /// [`ErrorKind::SnapshotExpired`](crate::ErrorKind::SnapshotExpired). Set it above the longest
    /// transfer the host expects. A limit past what the clock can reach, such as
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
    /// exhausting the host's memory. A held row counts its slots and the bytes of its strings, byte
    /// strings and paths, while a list or map in it counts as one slot, since rows share lists and
    /// maps, and [`OpenOptions::max_value_items`] and [`OpenOptions::max_value_bytes`] bound each
    /// one. So rows that each hold a list or map of their own, such as `nodes(p)` of every path a
    /// match finds, can take more memory than this counts. The rows of the result count every list
    /// and map in them in full, since the result copies them, and the record of every node and
    /// relationship in them, with its labels and properties. The rows a clause gives count as it
    /// gives them, alongside the rows it reads, the sets of `DISTINCT`, the rows and keys of a
    /// sort, and the groups of an aggregate with the values its aggregates keep, such as the items
    /// of `collect`, the values a `DISTINCT` aggregate has seen, and the values of a percentile. A
    /// `COLLECT { }` subquery counts the values it has gathered while it runs, and the rows that a
    /// part of a `UNION` or another set operation gave count while the parts after it run. An
    /// updating clause counts the rows it gives the same way, and a `DELETE` counts the records of
    /// what it deleted for as long as the query can still return them, and the relationships a
    /// `DETACH DELETE` finds until it has deleted them. The tables that a query builds to join
    /// nodes by a property with no index do not count, and take at most a quarter of this in
    /// addition.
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
    /// clause reads or updates, the relationships a match follows, the rows a scan reads, the
    /// elements a schema command reads to fill its index, and the items `UNWIND` or a list
    /// expression goes through. A query that updates the graph then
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

    pub(super) fn database(&self, graph: Graph<Backend>) -> Result<Database, Error> {
        let mut database =
            Database::from_parts(graph, Statements::new(self.parallelism, self.limits));
        database.max_dump_line = self.max_dump_line;
        Ok(database)
    }
}
