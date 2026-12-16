use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::hash::Hasher;
use std::io;
use std::ops::Bound;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::TryLockError;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use super::blob::BlobRef;
use super::blob::RunRef;
use super::block_file::BlockFile;
use super::block_file::BlockSize;
use super::block_file::FileSystem;
use super::cache::Access;
use super::catalog::Root;
use super::changes::EpochId;
use super::check;
use super::check::CheckReport;
use super::checkpoint::Checkpointer;
use super::checkpoint::Finished;
use super::checkpoint::LongValues;
use super::checkpoint::load_catalog;
use super::crash_point;
use super::error::EngineError;
use super::extent::Blocks;
use super::extent::ExtentTable;
use super::header;
use super::header::FORMAT_MINOR;
use super::header::Header;
use super::header::PEER_LIMIT;
use super::header::Replication;
use super::header::Retained;
use super::header::WalIdentity;
use super::layout::BLOCK;
use super::layout::EXTENT_BLOCKS;
use super::layout::ExtentId;
use super::layout::TableId;
use super::memtable::Bytes;
use super::memtable::Memtable;
use super::memtable::Slot;
use super::node::CellValue;
use super::page::page_seed;
use super::pages::PageSource;
use super::pages::Pages;
use super::session;
use super::session::Identity as SessionIdentity;
use super::session::Joined;
use super::session::ReplicationRecord;
use super::session::RoleWord;
use super::session::Session;
use super::session::Tail;
use super::session::side_name;
use super::staged::Staged;
use super::staged::StagedOp;
use super::tree::Tree;
use super::view::Layers;
use super::view::View;
use super::view::Visit;
use super::view::prefix_end;
use super::wal::Detached;
use super::wal::LogIdentity;
use super::wal::Segment;
use super::wal::TornTail;
use super::wal::Wal;
use super::wal::retained_segments;
use super::wal::segment_files;
use super::wal::segment_name;
use super::wal_format::Body;
use super::wal_format::RECORD_LIMIT;
use super::wal_format::Step;
use super::wal_format::chain_after;
use super::wal_format::encode_record;
use super::wal_format::term_batch_record;
use crate::error::ErrorKind;
use crate::storage::Entry;
use crate::storage::Maintenance;
use crate::storage::Peek;
use crate::storage::ReadTransaction;
use crate::storage::Storage;
use crate::storage::StorageError;
use crate::storage::StorageStats;
use crate::storage::Table;
use crate::storage::WriteTransaction;

#[derive(Clone, Copy, Debug)]
enum Stage {
    Partial,
    Whole { clean: bool },
}

const STAGE_SHARE: u64 = 8;

fn parts(changes: &[(Bytes, Slot)], blocks: u64) -> Vec<&[(Bytes, Slot)]> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut held = 0;
    for (index, (key, slot)) in changes.iter().enumerate() {
        held += (key.len() + slot.as_ref().map_or(0, |value| value.len())) as u64;
        if held >= blocks.saturating_mul(BLOCK as u64) || (index + 1 - start) as u64 >= blocks {
            parts.push(&changes[start..=index]);
            start = index + 1;
            held = 0;
        }
    }
    if start < changes.len() {
        parts.push(&changes[start..]);
    }
    parts
}

/// Where checkpoints run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CheckpointMode {
    /// On a thread of the engine's own, while commits go on.
    Background,
    /// On the committing thread, so a test sees the same operations every run.
    #[cfg(any(test, fuzzing))]
    Inline,
}

/// How the engine is tuned. The defaults suit a database on disk.
#[derive(Clone, Copy, Debug)]
pub(crate) struct EngineOptions {
    /// The size a log segment grows to before the next record starts a new one.
    pub(crate) segment_target: u64,
    /// The memtable size that starts a checkpoint.
    pub(crate) memtable_limit: u64,
    /// The log size that starts a checkpoint.
    pub(crate) wal_limit: u64,
    pub(crate) checkpoint: CheckpointMode,
    /// The bytes of pages and values the block cache holds.
    pub(crate) cache_bytes: usize,
    /// The bytes of free space the file may hold beyond twice its live data and one extent
    /// before a checkpoint compacts it.
    pub(crate) reclaim_slack: u64,
    /// The fewest blocks a stage of a checkpoint frees before its header is written.
    pub(crate) stage_floor: u64,
    /// The most bytes of log segments that recovery no longer needs and that acknowledged peers
    /// keep.
    pub(crate) max_retained_bytes: u64,
    /// How long an export may pin a checkpoint before the engine releases it.
    pub(crate) pin_limit: Duration,
    /// The graph format and tokenizer of this build, hashed, which every process of a
    /// multi-process session must share.
    pub(crate) build: u64,
    /// Whether the first process of a multi-process session keeps every other open out until
    /// [`Engine::admit_others`], so that what its open still does above the engine, such as a
    /// graph format upgrade, ends before another process joins.
    pub(crate) admit_after_open: bool,
    /// The most bytes the log record of one commit may hold.
    pub(crate) record_limit: usize,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            segment_target: 16 << 20,
            memtable_limit: 64 << 20,
            wal_limit: 256 << 20,
            checkpoint: CheckpointMode::Background,
            cache_bytes: 1 << 30,
            reclaim_slack: 0,
            stage_floor: 256,
            max_retained_bytes: 1 << 30,
            pin_limit: Duration::from_secs(3600),
            build: 0,
            admit_after_open: false,
            record_limit: RECORD_LIMIT,
        }
    }
}

/// The least memtable size that starts a checkpoint which [`EngineOptions::with_memtable_limit`]
/// takes, since below it each checkpoint writes so few commits that its header writes and syncs
/// take most of the time a write spends.
pub(crate) const MIN_MEMTABLE_LIMIT: u64 = 1 << 20;

/// The least log segment size that [`EngineOptions::with_log_limit`] picks, the step a segment
/// grows by, so a segment holds hundreds of small commits and the log a peer keeps, which
/// [`EngineOptions::max_retained_bytes`] bounds, spans at most one file per MiB.
pub(crate) const MIN_SEGMENT_TARGET: u64 = 1 << 20;

/// The least log size that starts a checkpoint which [`EngineOptions::with_log_limit`] takes,
/// one segment of the least size, since a checkpoint releases the log only by whole segments and
/// keeps the one that takes the next commit, so a smaller log would start a checkpoint after
/// every commit once that segment outgrew it.
pub(crate) const MIN_WAL_LIMIT: u64 = MIN_SEGMENT_TARGET;

impl EngineOptions {
    /// These options with `bytes`, or [`MIN_MEMTABLE_LIMIT`] when that is more, as the memtable
    /// size that starts a checkpoint.
    pub(crate) fn with_memtable_limit(self, bytes: u64) -> Self {
        Self {
            memtable_limit: bytes.max(MIN_MEMTABLE_LIMIT),
            ..self
        }
    }

    /// These options with `bytes`, or [`MIN_WAL_LIMIT`] when that is more, as the log size that
    /// starts a checkpoint, and log segments a sixteenth of it, from [`MIN_SEGMENT_TARGET`] up
    /// to the default 16 MiB, since a checkpoint releases the log only by whole segments and so
    /// never brings the log below the segment that takes the next commit.
    pub(crate) fn with_log_limit(self, bytes: u64) -> Self {
        let wal_limit = bytes.max(MIN_WAL_LIMIT);
        Self {
            wal_limit,
            segment_target: (wal_limit / 16)
                .clamp(MIN_SEGMENT_TARGET, Self::default().segment_target),
            ..self
        }
    }
}

pub(crate) fn block_size() -> Result<BlockSize, EngineError> {
    BlockSize::new(BLOCK).ok_or(EngineError::TooLarge)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn random_u64() -> u64 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u128(now_nanos());
    hasher.write_u32(std::process::id());
    hasher.finish()
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos())
}

fn hybrid_clock_after(last: u64) -> u64 {
    let wall = u64::try_from(now_nanos() / 1000).unwrap_or(u64::MAX);
    wall.max(last.saturating_add(1))
}

#[derive(Debug)]
struct Published {
    view: View,
    chain: u64,
    readers: BTreeMap<u64, usize>,
}

#[derive(Debug)]
struct Writer<F: FileSystem> {
    wal: Option<Wal<F>>,
    last_lsn: u64,
    last_hlc: u64,
    term: u64,
    chain: u64,
}

// ast-grep-ignore
// The writer mutex and, in a session, the session's write lock, caught up with every process's commits.
#[derive(Debug)]
struct Writing<'a, F: FileSystem> {
    writer: MutexGuard<'a, Writer<F>>,
    session: Option<&'a Session>,
    thread: Option<&'a Mutex<Option<thread::ThreadId>>>,
}

impl<F: FileSystem> std::ops::Deref for Writing<'_, F> {
    type Target = Writer<F>;

    fn deref(&self) -> &Writer<F> {
        &self.writer
    }
}

impl<F: FileSystem> std::ops::DerefMut for Writing<'_, F> {
    fn deref_mut(&mut self) -> &mut Writer<F> {
        &mut self.writer
    }
}

impl<F: FileSystem> Drop for Writing<'_, F> {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            *lock(thread) = None;
        }
        if let Some(session) = self.session.take() {
            let _ = session.unlock_write();
        }
    }
}

#[derive(Debug)]
struct Durable {
    header: Header,
    extents: ExtentTable,
    catalog: Vec<RunRef>,
    tree: Arc<Tree>,
}

#[derive(Debug)]
struct Job {
    frozen: Arc<Memtable>,
    lsn: u64,
    hlc: u64,
    chain: u64,
    first_segment: u64,
}

#[derive(Debug)]
enum Task<F: FileSystem> {
    Checkpoint(Job),
    Remove(Detached<F>),
}

#[derive(Clone, Copy, Debug)]
struct Identity {
    database_id: u128,
    replication: Replication,
}

#[derive(Debug)]
struct Shared<F: FileSystem> {
    options: EngineOptions,
    read_only: bool,
    fs: Arc<F>,
    name: String,
    epochs: Mutex<Vec<Epoch>>,
    local_role: AtomicU64,
    local_observed: AtomicU64,
    pages: Arc<Pages<F::File>>,
    published: Mutex<Published>,
    writer: Mutex<Writer<F>>,
    durable: Mutex<Durable>,
    identity: Mutex<Identity>,
    droppable: Mutex<Option<u64>>,
    releases_seen: AtomicU64,
    release_held: AtomicBool,
    running: Mutex<bool>,
    finished: Condvar,
    failure: Mutex<Option<(bool, String)>>,
    trees: Mutex<Vec<Weak<Tree>>>,
    quarantine: Mutex<BTreeMap<u64, u64>>,
    freed: Mutex<BTreeMap<u64, Vec<(ExtentId, Blocks)>>>,
    poisoned: AtomicBool,
    keeping_free_space: AtomicBool,
    wal_bytes: AtomicU64,
    compacted_bytes: AtomicU64,
    needed: AtomicU64,
    log_first: AtomicU64,
    retention: Mutex<Retention>,
    // ast-grep-ignore
    // The writes a deferred open has yet to make, which keep every write and checkpoint out until finish_open makes them.
    opening: Mutex<Option<Opening>>,
    compaction_due: AtomicBool,
    #[cfg(test)]
    adoption_wait: Mutex<Option<AdoptionHook>>,
    session: Option<Session>,
    left_to_session: AtomicBool,
    follow: Mutex<replica::Cursor>,
    follow_gate: std::sync::RwLock<()>,
    follow_epoch: AtomicU64,
    follow_failed: AtomicBool,
    #[cfg(test)]
    clock_ahead: Mutex<Duration>,
    took_checkpoint_lock: AtomicBool,
    writing_thread: Mutex<Option<thread::ThreadId>>,
    #[cfg(test)]
    keeping_retired: AtomicBool,
    #[cfg(test)]
    checkpoint_gate: Mutex<()>,
    #[cfg(test)]
    role_steps: Mutex<Option<RoleStep>>,
}

#[cfg(test)]
struct RoleStep(Box<dyn FnMut(&str) + Send>);

#[cfg(test)]
impl std::fmt::Debug for RoleStep {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RoleStep")
    }
}

#[derive(Debug, Default)]
struct Retention {
    peers: BTreeMap<Vec<u8>, u64>,
    pins: BTreeMap<u64, Pin>,
    next_pin: u64,
    reading: Option<u64>,
}

#[derive(Debug)]
struct Pin {
    tree: Arc<Tree>,
    lsn: u64,
    deadline: Option<Instant>,
}

impl Retention {
    fn oldest_pin(&self) -> Option<u64> {
        self.pins
            .values()
            .map(|pin| pin.lsn)
            .chain(self.reading)
            .min()
    }

    fn expire(&mut self, now: Instant) -> bool {
        let before = self.pins.len();
        self.pins
            .retain(|_, pin| pin.deadline.is_none_or(|deadline| deadline > now));
        self.pins.len() != before
    }
}

/// RhizoDB's own storage engine over one database file and its write-ahead log.
#[derive(Debug)]
pub(crate) struct Engine<F: FileSystem + 'static> {
    shared: Arc<Shared<F>>,
    jobs: Option<mpsc::Sender<Task<F>>>,
    worker: Option<thread::JoinHandle<()>>,
    follower: Option<(mpsc::Sender<()>, thread::JoinHandle<()>)>,
}

pub(crate) fn read_header(file: &impl BlockFile) -> Result<(Header, Retained), EngineError> {
    if file.block_count()? < 2 {
        return Err(EngineError::corrupt(
            "the database file is shorter than its two header slots",
        ));
    }
    let mut slots = [vec![0; BLOCK], vec![0; BLOCK]];
    for (slot, block) in slots.iter_mut().enumerate() {
        file.read(slot as u64, block)?;
    }
    let header = header::choose(
        header::decode_slot(&slots[0], 0),
        header::decode_slot(&slots[1], 1),
    )?;
    let chosen = slots
        .get(usize::from(header.slot() == 1))
        .ok_or_else(|| EngineError::corrupt("a header slot is missing"))?;
    Ok((header, header::decode_retained(chosen)?))
}

fn write_new_database<F: BlockFile>(file: &F) -> Result<(), EngineError> {
    let database_id = (u128::from(random_u64()) << 64) | u128::from(random_u64());
    let header = Header {
        minor: FORMAT_MINOR,
        database_id,
        generation: 1,
        next_extent: ExtentId(1),
        clean: true,
        replication: Replication {
            incarnation: new_incarnation(),
            ..Replication::default()
        },
        ..Header::default()
    };
    file.set_block_count(0)?;
    file.write(0, &vec![0; BLOCK])?;
    file.write(header.slot(), &header.encode())?;
    file.sync()?;
    Ok(())
}

/// A random id for a new database file or a newly installed copy, which tells the writer that
/// began a term from a copy of it.
pub(crate) fn new_incarnation() -> u128 {
    (u128::from(random_u64()) << 64) | u128::from(random_u64())
}

pub(crate) fn staging_name(name: &str) -> String {
    format!(".{name}.creating")
}

fn ignore_missing(outcome: io::Result<()>) -> io::Result<()> {
    match outcome {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        outcome => outcome,
    }
}

const CREATION_WAIT: Duration = Duration::from_secs(10);

enum Existing<File> {
    Database(File),
    Missing,
}

fn existing_database<F: FileSystem>(fs: &F, name: &str) -> Result<Existing<F::File>, EngineError> {
    match fs.open(name, block_size()?) {
        Ok(file) if file.is_empty()? && segment_files(fs, name)?.is_empty() => {
            Ok(Existing::Missing)
        }
        Ok(file) => Ok(Existing::Database(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Existing::Missing),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn open_or_create_staging<F: FileSystem>(
    fs: &F,
    staging: &str,
) -> Result<Option<F::File>, EngineError> {
    match fs.create(staging, block_size()?) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            match fs.open(staging, block_size()?) {
                Ok(file) => Ok(Some(file)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) if is_being_removed(&error) => Ok(None),
                Err(error) => Err(error.into()),
            }
        }
        Err(error) if is_being_removed(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn is_being_removed(error: &io::Error) -> bool {
    cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied
}

fn open_or_create_whole_or_not_at_all<F: FileSystem>(
    fs: &F,
    name: &str,
) -> Result<F::File, EngineError> {
    let staging = staging_name(name);
    let deadline = Instant::now() + CREATION_WAIT;
    loop {
        match try_open_or_create(fs, name, &staging) {
            Ok(Some(file)) => return Ok(file),
            Ok(None) => {}
            Err(EngineError::Io(error)) if is_being_removed(&error) => {}
            Err(error) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "another open kept creating the database file",
            )
            .into());
        }
        thread::sleep(Duration::from_millis(2));
    }
}

/// Creates the new database file `name` on `fs`, as an open that finds none does, unless a
/// database already lies there, which it neither opens for longer than a look nor locks, so an
/// open that creates the file at the same moment as others never holds an existing one
/// exclusively.
pub(crate) fn create_database_if_missing<F: FileSystem>(
    fs: &F,
    name: &str,
) -> Result<(), EngineError> {
    let staging = staging_name(name);
    let deadline = Instant::now() + CREATION_WAIT;
    loop {
        match try_create(fs, name, &staging) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(EngineError::Io(error)) if is_being_removed(&error) => {}
            Err(error) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "another open kept creating the database file",
            )
            .into());
        }
        thread::sleep(Duration::from_millis(2));
    }
}

// ast-grep-ignore
// Whether a database lies at `name`, read without a descriptor of it, since another thread of this process may hold a session on it whose classic `fcntl` locks closing one drops: one holding any byte, or an empty one beside its log.
fn database_lies_at<F: FileSystem>(fs: &F, name: &str) -> Result<bool, EngineError> {
    match fs.holds_bytes(name) {
        Ok(true) => Ok(true),
        Ok(false) => Ok(!segment_files(fs, name)?.is_empty()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

// ast-grep-ignore
// Whether a database now lies at `name`, either one this call created or one it found, without locking or opening a database it found. Once the new file carries the name, its staging descriptor is a descriptor of the database, so the call keeps every other open of the file in this process out until it has closed it. Its `fs` claims no database name, since a file system that claims `name` claims the staging file when the rename gives it that name, which the claim this call holds would refuse.
fn try_create<F: FileSystem>(fs: &F, name: &str, staging: &str) -> Result<bool, EngineError> {
    if database_lies_at(fs, name)? {
        return Ok(true);
    }
    let Some(file) = open_or_create_staging(fs, staging)? else {
        return Ok(false);
    };
    match file.lock() {
        Ok(()) => {
            if database_lies_at(fs, name)? {
                drop(file);
                ignore_missing(fs.remove(staging))?;
                return Ok(true);
            }
            write_new_database(&file)?;
            let alone = fs.hold_alone(staging)?;
            let named = fs.rename(staging, name).and_then(|()| {
                crash_point::reached("new-database-named");
                fs.sync_names()
            });
            drop(file);
            crash_point::reached("new-database-closed");
            drop(alone);
            named?;
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn try_open_or_create<F: FileSystem>(
    fs: &F,
    name: &str,
    staging: &str,
) -> Result<Option<F::File>, EngineError> {
    if let Existing::Database(file) = existing_database(fs, name)? {
        file.lock()?;
        ignore_missing(fs.remove(staging))?;
        return Ok(Some(file));
    }
    let Some(file) = open_or_create_staging(fs, staging)? else {
        return Ok(None);
    };
    match file.lock() {
        Ok(()) => {
            if let Existing::Database(_) = existing_database(fs, name)? {
                drop(file);
                ignore_missing(fs.remove(staging))?;
                return Ok(None);
            }
            write_new_database(&file)?;
            fs.rename(staging, name)?;
            crash_point::reached("new-database-named");
            fs.sync_names()?;
            Ok(Some(file))
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn find_live_blocks(
    header: &Header,
    extents: &mut ExtentTable,
    counts: &BTreeMap<ExtentId, u32>,
    catalog: &[RunRef],
    tree: &Tree,
) -> Result<(), EngineError> {
    let mut reached = check::reachable(header, extents, catalog, tree)?;
    for (id, entry) in &mut extents.entries {
        let used = reached.remove(id).unwrap_or_default();
        if Some(&used.count()) != counts.get(id) {
            return Err(EngineError::corrupt(format!(
                "extent {} counts other live blocks than its trees reach",
                id.0
            )));
        }
        entry.used = used;
    }
    if !reached.is_empty() {
        return Err(EngineError::corrupt(
            "a tree reaches an extent that is not in the table",
        ));
    }
    Ok(())
}

#[derive(Debug)]
enum Log {
    /// In its own log, which it replays or recovers.
    Own,
    /// In its own log, which it replays without changing any file, leaving every write an open
    /// makes for [`Engine::finish_open`].
    Deferred,
    /// In the published log of its session, which it already replayed into `layers`.
    Replayed {
        layers: Arc<Layers>,
        replayed: Replayed,
        tail: Option<Tail>,
    },
}

// ast-grep-ignore
// What an open whose writes were deferred still writes in finish_open.
#[derive(Debug)]
enum Opening {
    /// A cleanly closed file starts a new log, keeping the log it kept for peers.
    Clean(Retained),
    /// A file after an unclean shutdown cuts off its log's torn tail, writes every replayed
    /// commit into the file, and starts a new log.
    Recovered(TornTail),
}

pub(crate) const JOIN_TRIES: usize = 1000;

// ast-grep-ignore
// A loop that kept losing to the session's checkpoints ran out of tries: nothing is damaged, and the same call made again may succeed, so a host sees Storage rather than CorruptData.
fn outrun(message: &'static str) -> EngineError {
    io::Error::new(io::ErrorKind::TimedOut, message).into()
}

type PublishedReplay<B> = (Loaded<B>, Arc<Layers>, Replayed);

// ast-grep-ignore
// What a unit test runs in place of each pause of a compaction that waits for the other processes to adopt its checkpoint.
#[cfg(test)]
#[derive(Clone)]
struct AdoptionHook(Arc<dyn Fn() + Send + Sync>);

#[cfg(test)]
impl std::fmt::Debug for AdoptionHook {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AdoptionHook")
    }
}

#[cfg(not(test))]
const FOLLOW_POLL: Duration = Duration::from_millis(100);

// ast-grep-ignore
// The simulated processes of a unit test poll more often, so a compaction that waits for them to adopt its checkpoints costs a test little.
#[cfg(test)]
const FOLLOW_POLL: Duration = Duration::from_millis(10);

// ast-grep-ignore
// A copy stops waiting as soon as every other process adopted its checkpoint, so this bound only ends the wait for a process whose follow thread does not run, ten polls past the one it missed.
#[cfg(not(test))]
const ADOPTION_WAIT: Duration = Duration::from_secs(1);

// ast-grep-ignore
// In a unit test the wait counts its pauses rather than time, so how long a loaded machine takes over each pause decides nothing: a test that has a peer adopt after some of the pauses sees the same outcome on every run. Fifty pauses of at least 1 ms each still span five of the 10 ms polls.
#[cfg(test)]
pub(crate) const ADOPTION_PAUSES: u32 = 50;

// ast-grep-ignore
// How long a copy has waited for the other processes to adopt its checkpoint.
#[cfg(not(test))]
struct AdoptionWait(Instant);

#[cfg(not(test))]
impl AdoptionWait {
    fn start() -> Self {
        Self(Instant::now() + ADOPTION_WAIT)
    }

    fn is_over(&self) -> bool {
        Instant::now() >= self.0
    }

    fn paused(&mut self) {}
}

#[cfg(test)]
struct AdoptionWait(u32);

#[cfg(test)]
impl AdoptionWait {
    fn start() -> Self {
        Self(0)
    }

    fn is_over(&self) -> bool {
        self.0 >= ADOPTION_PAUSES
    }

    fn paused(&mut self) {
        self.0 += 1;
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static ADOPTED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
    pub(crate) static STAGE_PLACED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

type FreedByGeneration = BTreeMap<u64, Vec<(ExtentId, Blocks)>>;

// ast-grep-ignore
// Another process's earlier checkpoints freed these, for trees this process cannot see (rule 118).
fn held_free_space(
    extents: &ExtentTable,
    generation: u64,
) -> (BTreeMap<u64, u64>, FreedByGeneration) {
    let quarantine = extents
        .free_slots()
        .into_iter()
        .map(|slot| (slot, generation))
        .collect();
    let free: Vec<(ExtentId, Blocks)> = extents
        .entries
        .iter()
        .filter_map(|(id, entry)| {
            let free = entry.free();
            (!free.is_empty()).then_some((*id, free))
        })
        .collect();
    let freed = if free.is_empty() {
        BTreeMap::new()
    } else {
        BTreeMap::from([(generation, free)])
    };
    (quarantine, freed)
}

fn identity(
    options: &EngineOptions,
    header: &Header,
    file: &impl BlockFile,
) -> Result<SessionIdentity, EngineError> {
    Ok(SessionIdentity {
        build: options.build,
        database_id: header.database_id,
        file: file.identity()?,
    })
}

// ast-grep-ignore
// Holding the generation before checking it is still published pairs with a checkpoint's fence.
pub(crate) fn held_header(session: &Session) -> Result<Header, EngineError> {
    loop {
        let header = session
            .published_header()?
            .ok_or_else(|| EngineError::corrupt("a multi-process session published no header"))?;
        crash_point::reached("header-loaded");
        debug_assert!(
            (1..=header.generation).contains(&session.held_generation()),
            "a joiner's slot holds generation {} as it loads header {}, so a checkpoint may \
             reuse that header's blocks before the joiner holds it",
            session.held_generation(),
            header.generation
        );
        session.hold_generation(header.generation);
        let still = session.published_header()?.map(|newest| newest.generation);
        if still == Some(header.generation) {
            return Ok(header);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Replayed {
    lsn: u64,
    hlc: u64,
    chain: u64,
}

/// A database file read up to its tree: the header, the catalog, and the extent table.
#[derive(Debug)]
pub(crate) struct Loaded<B: BlockFile> {
    pages: Arc<Pages<B>>,
    header: Header,
    retained: Retained,
    tree: Arc<Tree>,
    extents: ExtentTable,
    catalog: Vec<RunRef>,
}

impl<B: BlockFile + 'static> Loaded<B> {
    /// Checks every invariant of the loaded file, as [`Engine::check`] does.
    pub(crate) fn check(&self) -> Result<CheckReport, EngineError> {
        check::check(&self.header, &self.extents, &self.catalog, &self.tree)
    }

    pub(crate) fn header(&self) -> &Header {
        &self.header
    }

    /// The newest term the loaded tree's replication history records.
    pub(crate) fn newest_term(&self) -> Result<u64, EngineError> {
        let layers = Arc::new(Layers {
            active: Arc::new(Memtable::default()),
            frozen: None,
            tree: Arc::clone(&self.tree),
        });
        Ok(replica::load_epochs(&layers)?
            .last()
            .map_or(0, |epoch| epoch.term))
    }

    /// Writes `header` over the loaded file's current header slot, with no log kept for peers,
    /// and syncs it.
    pub(crate) fn rewrite_header(&mut self, header: Header) -> Result<(), EngineError> {
        if header.generation != self.header.generation {
            return Err(EngineError::corrupt(
                "a rewritten header changed its generation",
            ));
        }
        self.pages.write_header(&header, &Retained::default())?;
        self.header = header;
        self.retained = Retained::default();
        Ok(())
    }
}

/// Reads the header, catalog, and extent table of `file`.
pub(crate) fn load<B: BlockFile + 'static>(
    file: B,
    options: &EngineOptions,
) -> Result<Loaded<B>, EngineError> {
    let (header, retained) = read_header(&file)?;
    load_with(file, header, retained, options)
}

fn load_with<B: BlockFile + 'static>(
    file: B,
    header: Header,
    retained: Retained,
    options: &EngineOptions,
) -> Result<Loaded<B>, EngineError> {
    let pages = Arc::new(Pages::new(
        file,
        page_seed(header.database_id),
        options.cache_bytes,
    ));
    load_pages(pages, header, retained)
}

fn load_pages<B: BlockFile + 'static>(
    pages: Arc<Pages<B>>,
    header: Header,
    retained: Retained,
) -> Result<Loaded<B>, EngineError> {
    let source: Arc<dyn PageSource> = Arc::clone(&pages) as Arc<dyn PageSource>;
    let (tree, extents, catalog) = if header.catalog.is_null() {
        if header.open.iter().any(|open| !open.id.is_none()) || header.checkpoint_lsn != 0 {
            return Err(EngineError::corrupt(
                "a header without a catalog records extents",
            ));
        }
        let extents = ExtentTable {
            next_extent: header.next_extent,
            ..ExtentTable::default()
        };
        let tree = Tree::new(header.generation, BTreeMap::new(), Arc::clone(&source));
        (Arc::new(tree), extents, Vec::new())
    } else {
        for open in header.open.iter().filter(|open| !open.id.is_none()) {
            pages.place_extent(open.id, open.slot);
        }
        let first = RunRef {
            at: header.catalog,
            blocks: 1,
            lsn: header.catalog_lsn,
        };
        let (catalog, runs) =
            load_catalog(&source, first, &|id, slot| pages.place_extent(id, slot))?;
        if catalog.extents.next_extent != header.next_extent {
            return Err(EngineError::corrupt(
                "the header and catalog disagree on extents",
            ));
        }
        catalog.extents.check_open(&header.open)?;
        for (id, entry) in &catalog.extents.entries {
            pages.place_extent(*id, entry.slot);
        }
        let tree = Tree::new(header.generation, catalog.roots, Arc::clone(&source));
        let mut extents = catalog.extents;
        extents.fit_file(pages.file_bytes()? / BLOCK as u64)?;
        if let Some(counts) = catalog.live_counts {
            find_live_blocks(&header, &mut extents, &counts, &runs, &tree)?;
        }
        (Arc::new(tree), extents, runs)
    };
    Ok(Loaded {
        pages,
        header,
        retained,
        tree,
        extents,
        catalog,
    })
}

fn replay_into(
    layers: &Arc<Layers>,
    replayed: &mut Replayed,
    record: super::wal_format::Record,
) -> Result<(), EngineError> {
    if record.prev.is_some_and(|prev| prev != replayed.chain) {
        return Err(EngineError::corrupt(format!(
            "the log record at LSN {} does not follow the record before it",
            record.lsn
        )));
    }
    let chain = chain_after(replayed.chain, &encode_record(&record)?);
    let mut staged = Staged::new(View::new(replayed.lsn, Arc::clone(layers)));
    stage_record(&mut staged, record.lsn, record.term, record.body)?;
    layers
        .active
        .apply(record.lsn, staged.into_changes(), record.lsn);
    *replayed = Replayed {
        lsn: record.lsn,
        hlc: replayed.hlc.max(record.hlc),
        chain,
    };
    Ok(())
}

const RETIRED_POLL: Duration = Duration::from_millis(50);

fn remove_segments_before<F: FileSystem>(
    fs: &F,
    name: &str,
    sequence: u64,
) -> Result<(), EngineError> {
    for earlier in segment_files(fs, name)?
        .into_iter()
        .filter(|earlier| *earlier < sequence)
    {
        fs.remove(&segment_name(name, earlier))?;
    }
    Ok(())
}

// ast-grep-ignore
// Starts a new log after `header`, keeping `retained` for peers, removing every segment of the file's name at or past its first number and then any file that a probe of that first name alone still finds there, which on a volume that ignores letter case may be a segment of a damaged stray set under another letter case of the name that no listing of the file's own name finds.
#[expect(
    clippy::too_many_arguments,
    reason = "a new log takes the header, the log kept for peers, and where it starts at once"
)]
fn start_log<F: FileSystem>(
    fs: &Arc<F>,
    name: &str,
    pages: &Pages<F::File>,
    header: &Header,
    retained: &Retained,
    last_lsn: u64,
    hlc: u64,
    segment_target: u64,
) -> Result<(Wal<F>, Header), EngineError> {
    let identity = LogIdentity {
        database_id: header.database_id,
        shard_id: header.shard_id,
        salt: random_u64(),
    };
    let kept = if retained.from == 0 {
        Vec::new()
    } else {
        let until = segment_files(&**fs, name)?
            .last()
            .map_or(0, |sequence| sequence + 1);
        retained_segments(&**fs, name, identity, retained.from, until, last_lsn + 1)?
    };
    let sequence = kept
        .last()
        .map_or(header.wal.first_segment, Segment::sequence)
        .max(header.wal.first_segment)
        + 1;
    for later in segment_files(&**fs, name)?
        .into_iter()
        .filter(|later| *later >= sequence)
    {
        fs.remove(&segment_name(name, later))?;
    }
    let first = segment_name(name, sequence);
    match fs.holds_bytes(&first) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
        Ok(_) => fs.remove(&first)?,
    }
    let wal = Wal::create(
        Arc::clone(fs),
        name,
        identity,
        sequence,
        last_lsn + 1,
        hlc,
        segment_target,
        kept,
    )?;
    let header = Header {
        generation: header.generation + 1,
        wal: WalIdentity {
            first_segment: sequence,
            salt: identity.salt,
        },
        clean: false,
        replication: Replication {
            incarnation: match header.replication.incarnation {
                0 => new_incarnation(),
                incarnation => incarnation,
            },
            ..header.replication
        },
        ..*header
    };
    let kept = Retained {
        from: if wal.first_sequence() < sequence {
            wal.first_sequence()
        } else {
            0
        },
        peers: retained.peers.clone(),
    };
    pages.write_header(&header, &kept)?;
    remove_segments_before(&**fs, name, wal.first_sequence())?;
    Ok((wal, header))
}

// ast-grep-ignore
// The first process of a session publishes the header it loads, which later writers take as durable, and a process that died between a header's write and its sync can leave one that only the kernel's cache holds. Windows syncs a file only through a handle with write access, so a read-only first process there publishes the header as it found it.
fn sync_where_supported(file: &impl BlockFile) -> Result<(), EngineError> {
    match file.sync() {
        Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(()),
        synced => Ok(synced?),
    }
}

// ast-grep-ignore
// Windows cannot sync a file opened without write access, so recovery there fails instead.
fn make_replayed_log_durable<F: FileSystem>(fs: &F, wal: &Wal<F>) -> Result<(), EngineError> {
    let synced = wal.sync_segments().and_then(|()| Ok(fs.sync_names()?));
    match synced {
        Err(EngineError::Io(error)) if error.kind() == io::ErrorKind::Unsupported => {
            Err(EngineError::ReadOnly(
                "make the log of an unclean shutdown durable on this platform, so open it once \
                 for writing",
            ))
        }
        synced => synced,
    }
}

// ast-grep-ignore
// Starts the new log after the durable clean header, keeping `retained` for peers, and makes it the writer's.
fn begin_log<F: FileSystem + 'static>(
    shared: &Shared<F>,
    writer: &mut Writer<F>,
    durable: &mut Durable,
    retained: &Retained,
) -> Result<(), EngineError> {
    let (wal, header) = start_log(
        &shared.fs,
        &shared.name,
        &shared.pages,
        &durable.header,
        retained,
        writer.last_lsn,
        writer.last_hlc,
        shared.options.segment_target,
    )?;
    shared.publish_header(&header);
    shared
        .needed
        .store(header.wal.first_segment, Ordering::Relaxed);
    *lock(&shared.identity) = Identity {
        database_id: header.database_id,
        replication: header.replication,
    };
    durable.header = header;
    shared.wal_bytes.store(wal.size(), Ordering::Relaxed);
    shared
        .log_first
        .store(wal.first_sequence(), Ordering::Relaxed);
    let mut wal = wal;
    if shared.session.is_some() {
        wal.share();
    }
    writer.wal = Some(wal);
    Ok(())
}

fn make_recovery_durable<F: FileSystem + 'static>(
    shared: &Shared<F>,
    torn: Option<TornTail>,
) -> Result<(), EngineError> {
    let mut writer = lock(&shared.writer);
    shared.keeping_free_space.store(true, Ordering::Release);
    for _ in 0..2 {
        if lock(&shared.durable).header.clean {
            break;
        }
        if let Some(job) = shared.freeze(&mut writer, true) {
            shared.run_checkpoint(job, true);
        }
        if shared.is_poisoned() {
            return Err(shared.refusal());
        }
    }
    shared.keeping_free_space.store(false, Ordering::Release);
    let mut durable = lock(&shared.durable);
    if !durable.header.clean {
        return Err(EngineError::Poisoned);
    }
    shared.keep_droppable();
    if let (Some(torn), Some(wal)) = (torn, writer.wal.as_mut()) {
        wal.repair(torn)?;
    }
    let recovered_from = writer.wal.take().map_or(0, |wal| wal.first_sequence());
    writer.last_hlc = hybrid_clock_after(writer.last_hlc);
    let retained = Retained {
        from: recovered_from,
        peers: shared.retained_area(&durable.header).peers,
    };
    begin_log(shared, &mut writer, &mut durable, &retained)?;
    drop(durable);
    if shared.holds_too_much_free_space() {
        shared.compact_unless_held();
    }
    if shared.is_poisoned() {
        return Err(shared.refusal());
    }
    Ok(())
}

fn checkpoint_worker<F: FileSystem + 'static>(
    shared: &Shared<F>,
    receiver: &mpsc::Receiver<Task<F>>,
) {
    let mut retired: Vec<Arc<Memtable>> = Vec::new();
    loop {
        let task = if retired.is_empty() && !shared.compaction_due.load(Ordering::Acquire) {
            receiver.recv().ok()
        } else {
            match receiver.recv_timeout(RETIRED_POLL) {
                Ok(task) => Some(task),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    free_retired(shared, &mut retired);
                    shared.compact_when_due();
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => None,
            }
        };
        let Some(task) = task else {
            return;
        };
        match task {
            Task::Checkpoint(job) => {
                retired.push(Arc::clone(&job.frozen));
                shared.run_checkpoint(job, false);
            }
            Task::Remove(detached) => detached.remove(),
        }
        free_retired(shared, &mut retired);
    }
}

fn free_retired<F: FileSystem>(shared: &Shared<F>, retired: &mut Vec<Arc<Memtable>>) {
    #[cfg(test)]
    if shared.keeping_retired.load(Ordering::Acquire) {
        return;
    }
    #[cfg(not(test))]
    let _ = shared;
    retired.retain(|memtable| Arc::strong_count(memtable) > 1);
}

impl<F: FileSystem + 'static> Engine<F> {
    /// Opens the database file `name` on `fs`, creating it when there is none, and replays the
    /// log of an unclean shutdown before it returns.
    pub(crate) fn open(
        fs: Arc<F>,
        name: &str,
        options: EngineOptions,
    ) -> Result<Self, EngineError> {
        let file = open_or_create_whole_or_not_at_all(&*fs, name)?;
        session::remove_left_side(&*fs, name);
        Self::open_loaded(fs, name, load(file, &options)?, options)
    }

    /// Opens the database file `name` on `fs` as [`Engine::open`] does, but writes nothing to
    /// an existing file: it reads the file and replays its log into memory, and starts the new
    /// log or makes the replayed commits durable only in [`Engine::finish_open`], which the
    /// caller runs once it found the database readable. Dropping it before then writes nothing.
    pub(crate) fn open_deferred(
        fs: Arc<F>,
        name: &str,
        options: EngineOptions,
    ) -> Result<Self, EngineError> {
        let file = open_or_create_whole_or_not_at_all(&*fs, name)?;
        let loaded = load(file, &options)?;
        Self::start(fs, name, loaded, options, false, None, Log::Deferred)
    }

    /// Makes the writes [`Engine::open_deferred`] left: a new log after a clean header, or the
    /// recovery of the log an unclean shutdown left, which cuts the file back to the blocks it
    /// had when its checkpoint fails before it writes a header. Does nothing for an engine
    /// opened any other way, or a second time. A failure poisons the engine, which then writes
    /// nothing more.
    pub(crate) fn finish_open(&self) -> Result<(), EngineError> {
        let shared = &*self.shared;
        let Some(opening) = lock(&shared.opening).take() else {
            return Ok(());
        };
        let finished = match opening {
            Opening::Clean(retained) => {
                let mut writer = lock(&shared.writer);
                let mut durable = lock(&shared.durable);
                writer.last_hlc = hybrid_clock_after(writer.last_hlc);
                begin_log(shared, &mut writer, &mut durable, &retained)
                    .map(|()| shared.pages.note_synced(durable.header.generation))
            }
            Opening::Recovered(torn) => Self::recover_or_cut_back(shared, torn),
        };
        let finished = finished.and_then(|()| match &shared.session {
            Some(session) => {
                shared.publish_open(false, false)?;
                session.unlock_checkpoint()?;
                session.unlock_write()
            }
            None => {
                session::remove_left_side(&*shared.fs, &shared.name);
                Ok(())
            }
        });
        if let Err(error) = &finished {
            shared.poison_with(error);
        }
        finished
    }

    // ast-grep-ignore
    // No header reaches the blocks a recovery checkpoint that wrote none appended, so cutting them off leaves the file as the open found it; a header whose write landed but whose sync failed leaves the in-memory generation unchanged yet reaches those blocks, so the cut also needs the file's newest header to be the one the open found.
    fn recover_or_cut_back(shared: &Shared<F>, torn: TornTail) -> Result<(), EngineError> {
        let blocks = shared.pages.file().block_count()?;
        let generation = lock(&shared.durable).header.generation;
        let recovered = make_recovery_durable(shared, Some(torn));
        if recovered.is_err()
            && lock(&shared.durable).header.generation == generation
            && read_header(shared.pages.file())
                .is_ok_and(|(found, _)| found.generation == generation)
        {
            let _ = shared
                .pages
                .file()
                .set_block_count(blocks)
                .and_then(|()| shared.pages.file().sync());
        }
        recovered
    }

    /// Opens the existing database file `name` on `fs` under a shared lock, which any number of
    /// read-only opens hold at once and which keeps out every open that writes except one that
    /// joins its multi-process session. It writes no
    /// file: the log of an unclean shutdown is replayed into memory alone, and every write,
    /// checkpoint, and compaction is refused.
    pub(crate) fn open_read_only(
        fs: Arc<F>,
        name: &str,
        options: EngineOptions,
    ) -> Result<Self, EngineError> {
        let file = fs.open(name, block_size()?)?;
        let elected = match session::join(&*fs, name, &file)? {
            alone @ (Joined::Alone { .. } | Joined::SideRefused) => {
                let recheck = !matches!(alone, Joined::Alone { recheck: false });
                file.lock_shared()?;
                if recheck && fs.names()?.contains(&side_name(name)) {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "a multi-process session may hold the database file, since its -shm \
                         file exists, and this open cannot take part in it",
                    )
                    .into());
                }
                if file.held_elsewhere()? {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "a multi-process session holds the database file through another path, \
                         or an older build holds it where a lock test cannot tell the two apart",
                    )
                    .into());
                }
                return Self::start(
                    fs,
                    name,
                    load(file, &options)?,
                    options,
                    true,
                    None,
                    Log::Own,
                );
            }
            Joined::Session(elected) => elected,
        };
        if elected.is_first() {
            sync_where_supported(&file)?;
            let (header, _) = read_header(&file)?;
            let session = elected.finish(
                &file,
                identity(&options, &header, &file)?,
                header.generation,
            )?;
            let loaded = load(file, &options)?;
            return Self::start(fs, name, loaded, options, true, Some(session), Log::Own);
        }
        let header = elected
            .published_header()?
            .ok_or_else(|| EngineError::corrupt("a multi-process session published no header"))?;
        let session = elected.finish(
            &file,
            identity(&options, &header, &file)?,
            header.generation,
        )?;
        let pages = Arc::new(Pages::new(
            file,
            page_seed(header.database_id),
            options.cache_bytes,
        ));
        let (loaded, layers, replayed) = Self::replay_published(&fs, name, &session, &pages)?;
        let log = Log::Replayed {
            layers,
            replayed,
            tail: None,
        };
        Self::start(fs, name, loaded, options, true, Some(session), log)
    }

    // ast-grep-ignore
    // Loads the header the session published and replays its log up to the published end, again when a checkpoint released that log meanwhile. It clears its slot's pin straight away rather than through the retention mutex, since it runs before this process has an engine whose snapshot pins share that word.
    fn replay_published(
        fs: &Arc<F>,
        name: &str,
        session: &Session,
        pages: &Arc<Pages<F::File>>,
    ) -> Result<PublishedReplay<F::File>, EngineError> {
        let replayed = Self::replay_held(fs, name, session, pages);
        session.hold_pin(None);
        replayed
    }

    // ast-grep-ignore
    // Holds the log after the first header it loads in this process's slot before it reads that log, so every checkpoint whose release begins after that keeps it, and only one already under way can make a replay start again from a newer header.
    fn replay_held(
        fs: &Arc<F>,
        name: &str,
        session: &Session,
        pages: &Arc<Pages<F::File>>,
    ) -> Result<PublishedReplay<F::File>, EngineError> {
        let mut holding = false;
        for _ in 0..JOIN_TRIES {
            let header = held_header(session)?;
            if !holding {
                session.hold_pin(Some(header.checkpoint_lsn));
                holding = true;
            }
            let until = session.log_end();
            crash_point::reached("bound-read");
            let last_segment = session
                .published_tail()
                .map_or(u64::MAX, |tail| tail.segment);
            pages.forget_cached();
            let loaded = load_pages(Arc::clone(pages), header, Retained::default())?;
            let layers = Arc::new(Layers {
                active: Arc::new(Memtable::default()),
                frozen: None,
                tree: Arc::clone(&loaded.tree),
            });
            let mut replayed = Replayed {
                lsn: header.checkpoint_lsn,
                hlc: header.checkpoint_hlc,
                chain: header.replication.checkpoint_chain,
            };
            let bounds = (until, last_segment);
            let complete =
                replica::replay_published(&**fs, name, &header, bounds, &mut |record| {
                    replay_into(&layers, &mut replayed, record)
                })?;
            if complete {
                return Ok((loaded, layers, replayed));
            }
            thread::sleep(Duration::from_millis(1));
        }
        Err(outrun(
            "the log that a multi-process session published kept being released while it was read",
        ))
    }

    /// Opens the database file `name` on `fs` as a writing process of its multi-process session,
    /// creating it when there is none, beside any number of other writing and read-only
    /// processes. The first writer of a session recovers the log, and a later one appends where
    /// the last writer stopped.
    pub(crate) fn open_shared(
        fs: Arc<F>,
        name: &str,
        options: EngineOptions,
    ) -> Result<Self, EngineError> {
        let file = match fs.open(name, block_size()?) {
            Ok(file) if !file.is_empty()? => file,
            Ok(_) => {
                let file = open_or_create_whole_or_not_at_all(&*fs, name)?;
                file.unlock()?;
                file
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let file = open_or_create_whole_or_not_at_all(&*fs, name)?;
                file.unlock()?;
                file
            }
            Err(error) => return Err(error.into()),
        };
        let mut elected = match session::join(&*fs, name, &file)? {
            Joined::Session(elected) => elected,
            Joined::Alone { recheck: true } => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "another open holds the database file outside this path's session, as an \
                     exclusive open or an open through another path or link does",
                )
                .into());
            }
            Joined::Alone { recheck: false } | Joined::SideRefused => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "multi-process access needs a local file system that takes byte-range locks \
                     and shared mappings, and a directory that takes the -shm file",
                )
                .into());
            }
        };
        elected.lock_write()?;
        crash_point::reached("write-lock-taken-at-open");
        let tail = if elected.is_first() {
            None
        } else {
            elected.published_tail()
        };
        let engine = if let Some(tail) = tail {
            let header = elected.published_header()?.ok_or_else(|| {
                EngineError::corrupt("a multi-process session published no header")
            })?;
            let session = elected.finish(
                &file,
                identity(&options, &header, &file)?,
                header.generation,
            )?;
            let pages = Arc::new(Pages::new(
                file,
                page_seed(header.database_id),
                options.cache_bytes,
            ));
            session.repair_log_end();
            pages.sync()?;
            let (loaded, layers, replayed) = Self::replay_published(&fs, name, &session, &pages)?;
            if replayed.lsn + 1 != tail.next_lsn || replayed.chain != tail.chain {
                return Err(EngineError::corrupt(format!(
                    "the session's log ends before LSN {} but its published records end at LSN {}",
                    tail.next_lsn, replayed.lsn
                )));
            }
            let log = Log::Replayed {
                layers,
                replayed,
                tail: Some(tail),
            };
            Self::start(fs, name, loaded, options, false, Some(session), log)?
        } else {
            file.sync()?;
            let (header, _) = read_header(&file)?;
            let session = elected.finish(
                &file,
                identity(&options, &header, &file)?,
                header.generation,
            )?;
            session.lock_checkpoint(true)?;
            let loaded = load(file, &options)?;
            let log = if options.admit_after_open {
                Log::Deferred
            } else {
                Log::Own
            };
            let engine = Self::start(fs, name, loaded, options, false, Some(session), log)?;
            if let Some(session) = &engine.shared.session
                && lock(&engine.shared.opening).is_none()
            {
                session.unlock_checkpoint()?;
            }
            engine
        };
        if let Some(session) = &engine.shared.session
            && lock(&engine.shared.opening).is_none()
        {
            session.unlock_write()?;
        }
        Ok(engine)
    }

    /// Opens the database `loaded` read from the locked file named `name`, as [`Engine::open`]
    /// does once it holds the file.
    pub(crate) fn open_loaded(
        fs: Arc<F>,
        name: &str,
        loaded: Loaded<F::File>,
        options: EngineOptions,
    ) -> Result<Self, EngineError> {
        Self::start(fs, name, loaded, options, false, None, Log::Own)
    }

    fn start(
        fs: Arc<F>,
        name: &str,
        loaded: Loaded<F::File>,
        options: EngineOptions,
        read_only: bool,
        session: Option<Session>,
        log: Log,
    ) -> Result<Self, EngineError> {
        let Loaded {
            pages,
            header,
            retained,
            tree,
            extents,
            catalog,
        } = loaded;
        let loaded_generation = header.generation;
        let published = matches!(log, Log::Replayed { .. });
        let deferred = matches!(log, Log::Deferred);
        let mut opening = None;
        let mut joined_tail = None;
        let (layers, mut replayed) = match log {
            Log::Replayed {
                layers,
                replayed,
                tail,
            } => {
                joined_tail = tail;
                (layers, replayed)
            }
            Log::Own | Log::Deferred => (
                Arc::new(Layers {
                    active: Arc::new(Memtable::default()),
                    frozen: None,
                    tree: Arc::clone(&tree),
                }),
                Replayed {
                    lsn: header.checkpoint_lsn,
                    hlc: header.checkpoint_hlc,
                    chain: header.replication.checkpoint_chain,
                },
            ),
        };
        let recovered = !header.clean && !published;
        let (wal, header) = if published {
            let wal = joined_tail
                .map(|tail| {
                    Wal::join(
                        Arc::clone(&fs),
                        name,
                        &header,
                        (tail.segment, tail.end_block, tail.next_lsn),
                        options.segment_target,
                    )
                })
                .transpose()?;
            replayed.hlc = replayed.hlc.max(joined_tail.map_or(0, |tail| tail.hlc));
            (wal, header)
        } else if read_only {
            let wal = if header.clean {
                None
            } else {
                let wal = Wal::replay(
                    Arc::clone(&fs),
                    name,
                    &header,
                    options.segment_target,
                    |record| replay_into(&layers, &mut replayed, record),
                )?;
                make_replayed_log_durable(&*fs, &wal)?;
                Some(wal)
            };
            (wal, header)
        } else if header.clean && deferred {
            opening = Some(Opening::Clean(retained.clone()));
            (None, header)
        } else if header.clean {
            replayed.hlc = hybrid_clock_after(replayed.hlc);
            let (wal, header) = start_log(
                &fs,
                name,
                &pages,
                &header,
                &retained,
                replayed.lsn,
                replayed.hlc,
                options.segment_target,
            )?;
            (Some(wal), header)
        } else if deferred {
            let (wal, torn) = Wal::recover_later(
                Arc::clone(&fs),
                name,
                &header,
                retained.from,
                options.segment_target,
                |record| replay_into(&layers, &mut replayed, record),
            )?;
            opening = Some(Opening::Recovered(torn));
            (Some(wal), header)
        } else {
            let wal = Wal::recover(
                Arc::clone(&fs),
                name,
                &header,
                retained.from,
                options.segment_target,
                |record| replay_into(&layers, &mut replayed, record),
            )?;
            (Some(wal), header)
        };
        let Replayed {
            lsn: last_lsn,
            hlc: last_hlc,
            chain,
        } = replayed;
        pages.note_synced(header.generation);
        let needed = header.wal.first_segment;
        let log_first = wal.as_ref().map_or(needed, Wal::first_sequence);
        let wal_bytes = wal.as_ref().map_or(0, Wal::size);
        let mut wal = wal.filter(|_| !read_only);
        if session.is_some()
            && let Some(wal) = wal.as_mut()
        {
            wal.share();
        }
        let epochs = replica::load_epochs(&layers)?;
        let term = epochs.last().map_or(0, |epoch| epoch.term);
        let role = replica::role_at_open(&header, &epochs);
        let mut extents = extents;
        let (quarantine, freed) = if session.is_some() && !read_only {
            extents.cover_file(pages.file_bytes()? / BLOCK as u64);
            held_free_space(&extents, loaded_generation)
        } else {
            (BTreeMap::new(), BTreeMap::new())
        };
        let shared = Arc::new(Shared {
            options,
            read_only,
            fs: Arc::clone(&fs),
            name: name.to_owned(),
            epochs: Mutex::new(epochs),
            local_role: AtomicU64::new(RoleWord::new(role).bits()),
            local_observed: AtomicU64::new(0),
            pages,
            published: Mutex::new(Published {
                view: View::new(last_lsn, layers),
                chain,
                readers: BTreeMap::new(),
            }),
            wal_bytes: AtomicU64::new(wal_bytes),
            writer: Mutex::new(Writer {
                wal,
                last_lsn,
                last_hlc,
                term,
                chain,
            }),
            trees: Mutex::new(vec![Arc::downgrade(&tree)]),
            identity: Mutex::new(Identity {
                database_id: header.database_id,
                replication: header.replication,
            }),
            durable: Mutex::new(Durable {
                header,
                extents,
                catalog,
                tree,
            }),
            droppable: Mutex::new(None),
            releases_seen: AtomicU64::new(0),
            release_held: AtomicBool::new(false),
            running: Mutex::new(false),
            finished: Condvar::new(),
            failure: Mutex::new(None),
            quarantine: Mutex::new(quarantine),
            freed: Mutex::new(freed),
            poisoned: AtomicBool::new(false),
            keeping_free_space: AtomicBool::new(false),
            compacted_bytes: AtomicU64::new(0),
            needed: AtomicU64::new(needed),
            log_first: AtomicU64::new(log_first),
            retention: Mutex::new(Retention {
                peers: retained.peers.into_iter().collect(),
                ..Retention::default()
            }),
            opening: Mutex::new(opening),
            compaction_due: AtomicBool::new(false),
            #[cfg(test)]
            adoption_wait: Mutex::new(None),
            session,
            left_to_session: AtomicBool::new(false),
            follow: Mutex::new(replica::Cursor::default()),
            follow_gate: std::sync::RwLock::new(()),
            follow_epoch: AtomicU64::new(0),
            follow_failed: AtomicBool::new(false),
            #[cfg(test)]
            clock_ahead: Mutex::new(Duration::ZERO),
            took_checkpoint_lock: AtomicBool::new(false),
            writing_thread: Mutex::new(None),
            #[cfg(test)]
            keeping_retired: AtomicBool::new(false),
            #[cfg(test)]
            checkpoint_gate: Mutex::new(()),
            #[cfg(test)]
            role_steps: Mutex::new(None),
        });
        if recovered && !read_only && !deferred {
            make_recovery_durable(&shared, None)?;
        }
        if let Some(session) = &shared.session {
            if session.role_word().role().is_none() {
                let _ = session.change_role(RoleWord::from_bits(0), RoleWord::new(role));
            }
            if !deferred {
                shared.publish_open(read_only, published)?;
                if !options.admit_after_open {
                    session.ready()?;
                }
            }
        }
        let (jobs, worker) = match options.checkpoint {
            _ if read_only => (None, None),
            #[cfg(any(test, fuzzing))]
            CheckpointMode::Inline => (None, None),
            CheckpointMode::Background => {
                let (sender, receiver) = mpsc::channel::<Task<F>>();
                let worker_shared = Arc::clone(&shared);
                let worker = thread::Builder::new()
                    .name("rhizodb-checkpoint".to_owned())
                    .spawn(move || checkpoint_worker(&worker_shared, &receiver))?;
                (Some(sender), Some(worker))
            }
        };
        let follower = if shared.session.is_some() {
            let (stop, stopped) = mpsc::channel::<()>();
            let follower_shared = Arc::clone(&shared);
            let follower = thread::Builder::new()
                .name("rhizodb-follow".to_owned())
                .spawn(move || {
                    while let Err(mpsc::RecvTimeoutError::Timeout) =
                        stopped.recv_timeout(FOLLOW_POLL)
                    {
                        if follower_shared.needs_follow() {
                            let _ = follower_shared.catch_up();
                        }
                        follower_shared.hold_own_trees();
                    }
                })?;
            Some((stop, follower))
        } else {
            None
        };
        Ok(Self {
            shared,
            jobs,
            worker,
            follower,
        })
    }

    // ast-grep-ignore
    // In a session it waits for the write lock and catches up, so a write begins on the newest commit of every process.
    fn lock_writer(&self) -> Result<Writing<'_, F>, EngineError> {
        let shared = &*self.shared;
        if lock(&shared.opening).is_some() {
            return Err(io::Error::other(
                "the database is still being opened, so it takes no write yet",
            )
            .into());
        }
        let mut writing = Writing {
            writer: lock(&shared.writer),
            session: None,
            thread: Some(&shared.writing_thread),
        };
        *lock(&shared.writing_thread) = Some(thread::current().id());
        if let Some(session) = shared.session.as_ref().filter(|_| !shared.read_only) {
            session.lock_write()?;
            writing.session = Some(session);
            shared.catch_up_writer(&mut writing.writer)?;
        }
        Ok(writing)
    }

    // ast-grep-ignore
    // As lock_writer, but `None` while another process writes, for a demotion that polls until its deadline.
    fn try_lock_session_writer<'a>(
        &'a self,
        writer: MutexGuard<'a, Writer<F>>,
    ) -> Result<Option<Writing<'a, F>>, EngineError> {
        let shared = &*self.shared;
        let mut writing = Writing {
            writer,
            session: None,
            thread: Some(&shared.writing_thread),
        };
        *lock(&shared.writing_thread) = Some(thread::current().id());
        if let Some(session) = shared.session.as_ref().filter(|_| !shared.read_only) {
            if !session.try_lock_write()? {
                return Ok(None);
            }
            writing.session = Some(session);
            shared.catch_up_writer(&mut writing.writer)?;
        }
        Ok(Some(writing))
    }

    /// Whether another process of the session committed after the newest commit this process
    /// reads, or its last catch-up failed, so the next read catches up and reports why.
    pub(crate) fn is_behind(&self) -> bool {
        let shared = &*self.shared;
        match &shared.session {
            Some(session) => {
                shared.follow_failed.load(Ordering::SeqCst)
                    || session.log_end() > lock(&shared.published).view.snapshot
            }
            None => false,
        }
    }

    /// Reads the commits that the session's writers published since this process last
    /// caught up, and adopts the newest checkpoint the writer published once it holds every
    /// commit that checkpoint does, so new readers read its tree and a smaller memtable.
    pub(crate) fn catch_up(&self) -> Result<(), EngineError> {
        self.shared.catch_up()
    }

    /// A count that grows each time a catch-up changes what a new reader reads, whichever thread
    /// ran it.
    pub(crate) fn follow_epoch(&self) -> u64 {
        self.shared.follow_epoch.load(Ordering::SeqCst)
    }

    /// Runs `run` while no catch-up changes what a new reader reads.
    pub(crate) fn with_follow_held<R>(&self, run: impl FnOnce() -> R) -> R {
        let _held = self
            .shared
            .follow_gate
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        run()
    }

    fn register(&self) -> View {
        let mut published = lock(&self.shared.published);
        let view = published.view.clone();
        *published.readers.entry(view.snapshot).or_default() += 1;
        view
    }

    /// Keeps every catch-up of this process waiting, its idle follower's included, until the
    /// guard is dropped.
    #[cfg(test)]
    pub(crate) fn hold_catch_up(&self) -> MutexGuard<'_, replica::Cursor> {
        lock(&self.shared.follow)
    }

    /// Holds the follow gate as a catch-up does while it changes what a new reader reads, until
    /// the guard is dropped, without the cursor, so a read that needs no catch-up waits on the gate
    /// alone.
    #[cfg(test)]
    pub(crate) fn hold_follow_gate(&self) -> std::sync::RwLockWriteGuard<'_, ()> {
        self.shared
            .follow_gate
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Catches up on the calling thread with the cursor that [`Engine::hold_catch_up`] held, so
    /// no other thread of this process, its idle follower included, catches up first.
    #[cfg(test)]
    pub(crate) fn catch_up_held(
        &self,
        cursor: MutexGuard<'_, replica::Cursor>,
    ) -> Result<(), EngineError> {
        self.shared.catch_up_holding(cursor, false)
    }

    /// Whether this engine joined a multi-process session that another process got ready.
    pub(crate) fn joined_session(&self) -> bool {
        self.shared
            .session
            .as_ref()
            .is_some_and(|session| !session.is_getting_ready())
    }

    /// Runs `read` on the newest commits of the session once no process of it imports a dump,
    /// holding the import lock shared so none starts meanwhile, or returns `None` while another
    /// live process imports one.
    pub(crate) fn without_import<R>(
        &self,
        read: impl FnOnce() -> R,
    ) -> Result<Option<R>, EngineError> {
        let Some(session) = &self.shared.session else {
            return Ok(Some(read()));
        };
        if !session.try_hold_no_import()? {
            return Ok(None);
        }
        let caught_up = self.catch_up().map(|()| read());
        session.release_import()?;
        caught_up.map(Some)
    }

    /// Marks this process as importing a dump for the other processes of its session until the
    /// returned guard drops. It takes and gives up the import lock under the process's writer
    /// mutex, so no thread of this process takes the session's write lock between the import
    /// lock and the mark that tells it this process holds that lock. The calling thread must not
    /// hold a write transaction, whose writer mutex it would wait for forever.
    pub(crate) fn importing(&self) -> Result<Importing<'_>, EngineError> {
        let Some(session) = self.shared.session.as_ref() else {
            return Ok(Importing { end: None });
        };
        {
            let _writer = lock(&self.shared.writer);
            session.hold_import()?;
        }
        let writer = &self.shared.writer;
        Ok(Importing {
            end: Some(Box::new(move || {
                let _writer = lock(writer);
                let _ = session.end_import();
            })),
        })
    }

    /// The slot of the multi-process session this engine holds, if it takes part in one.
    /// Lets other processes join this process's session, once its open ended, when the first
    /// process of the session held them out with [`EngineOptions::admit_after_open`]. It does
    /// nothing in a process that joined, in one alone, or once called.
    pub(crate) fn admit_others(&self) -> Result<(), EngineError> {
        match &self.shared.session {
            Some(session) => session.ready(),
            None => Ok(()),
        }
    }

    /// Runs `hook` in place of each pause of a compaction that waits for the other processes of
    /// its session to adopt its newest checkpoint, or pauses again once `hook` is `None`.
    #[cfg(test)]
    pub(crate) fn on_adoption_wait(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *lock(&self.shared.adoption_wait) = hook.map(AdoptionHook);
    }

    #[cfg(test)]
    pub(crate) fn session_slot(&self) -> Option<usize> {
        self.shared.session.as_ref().map(Session::slot)
    }

    /// How many entries scans have copied out of the memtables the published view reads.
    #[cfg(test)]
    pub(crate) fn memtable_copied(&self) -> u64 {
        let layers = Arc::clone(&lock(&self.shared.published).view.layers);
        std::iter::once(&layers.active)
            .chain(&layers.frozen)
            .map(|memtable| memtable.copied.load(Ordering::Relaxed))
            .sum()
    }

    /// How many point lookups have read the tree the published view reads.
    #[cfg(test)]
    pub(crate) fn tree_lookups(&self) -> u64 {
        let layers = Arc::clone(&lock(&self.shared.published).view.layers);
        layers.tree.lookups.load(Ordering::Relaxed)
    }

    fn deregister(&self, snapshot: u64) {
        let mut published = lock(&self.shared.published);
        if let Some(count) = published.readers.get_mut(&snapshot) {
            *count -= 1;
            if *count == 0 {
                published.readers.remove(&snapshot);
            }
        }
    }

    fn commit(&self, writer: &mut Writer<F>, staged: Staged) -> Result<u64, EngineError> {
        let shared = &*self.shared;
        if shared.is_poisoned() {
            return Err(shared.refusal());
        }
        if !shared.accepts_writes() {
            return Err(replica::not_writer());
        }
        if staged.ops.is_empty() {
            return Ok(lock(&shared.published).view.snapshot);
        }
        self.drop_segments_aside(writer);
        let lsn = writer.last_lsn + 1;
        let hlc = hybrid_clock_after(writer.last_hlc);
        let record = term_batch_record(
            lsn,
            writer.term,
            hlc,
            u128::from(lsn),
            writer.chain,
            staged.ops.iter().map(StagedOp::borrowed),
            shared.options.record_limit,
        )?;
        self.append(writer, record, lsn, hlc)?;
        crash_point::reached("commit-durable");
        self.publish(writer, lsn, staged);
        Ok(lsn)
    }

    fn append(
        &self,
        writer: &mut Writer<F>,
        record: Vec<u8>,
        lsn: u64,
        hlc: u64,
    ) -> Result<(), EngineError> {
        let chain = chain_after(writer.chain, &record);
        let wal = writer.wal.as_mut().ok_or(EngineError::Poisoned)?;
        if let Err(error) = wal.append(record, hlc) {
            self.shared.poison_with(&error);
            return Err(error);
        }
        writer.chain = chain;
        writer.last_lsn = lsn;
        writer.last_hlc = writer.last_hlc.max(hlc);
        Ok(())
    }

    // ast-grep-ignore
    // The follow cursor keeps this process's own readers from replaying the record from the log.
    fn publish(&self, writer: &mut Writer<F>, lsn: u64, staged: Staged) {
        let shared = &*self.shared;
        let following = shared.session.as_ref().map(|session| {
            let cursor = lock(&shared.follow);
            if let Some(Ok((segment, end_block, next_lsn))) = writer.wal.as_ref().map(Wal::tail) {
                session.publish_tail(Tail {
                    segment,
                    end_block,
                    next_lsn,
                    chain: writer.chain,
                    hlc: writer.last_hlc,
                });
                crash_point::reached("tail-published");
            }
            cursor
        });
        let (layers, horizon) = {
            let published = lock(&shared.published);
            let snapshot = published.view.snapshot;
            let oldest = published.readers.keys().next().copied().unwrap_or(snapshot);
            (Arc::clone(&published.view.layers), oldest.min(snapshot))
        };
        let graves = if shared.session.is_none() {
            staged.graves(&layers)
        } else {
            Vec::new()
        };
        let changes: Vec<(TableId, Bytes, Slot)> = staged.into_changes().collect();
        layers.active.apply(lsn, changes, horizon);
        layers.active.bury(lsn, graves);
        {
            let mut published = lock(&shared.published);
            published.view.snapshot = lsn;
            published.chain = writer.chain;
        }
        drop(following);
        let (wal_bytes, wal_size) = writer.wal.as_ref().map_or((0, 0), |wal| {
            (
                wal.size(),
                wal.size_from(shared.needed.load(Ordering::Relaxed)),
            )
        });
        shared.wal_bytes.store(wal_bytes, Ordering::Relaxed);
        let memtable = layers.active.bytes();
        drop(layers);
        if memtable > shared.options.memtable_limit || wal_size > shared.options.wal_limit {
            let started = self.start_checkpoint(writer);
            if memtable > shared.options.memtable_limit.saturating_mul(2) {
                if !started && shared.session.is_some() {
                    shared.wait_for_another_checkpoint();
                }
                shared.wait_for_checkpoint();
            }
        }
    }

    fn drop_segments_aside(&self, writer: &mut Writer<F>) {
        let Some(sequence) = self.shared.take_droppable() else {
            return;
        };
        let Some(wal) = writer.wal.as_mut() else {
            return;
        };
        let detached = wal.detach_before(self.shared.releasable_from(wal, sequence));
        self.shared.wal_bytes.store(wal.size(), Ordering::Relaxed);
        self.shared
            .log_first
            .store(wal.first_sequence(), Ordering::Relaxed);
        if detached.is_empty() {
            return;
        }
        let unsent = match &self.jobs {
            Some(jobs) => match jobs.send(Task::Remove(detached)) {
                Ok(()) => None,
                Err(mpsc::SendError(Task::Remove(detached))) => Some(detached),
                Err(mpsc::SendError(Task::Checkpoint(_))) => None,
            },
            None => Some(detached),
        };
        if let Some(detached) = unsent {
            detached.remove();
        }
    }

    fn start_checkpoint(&self, writer: &mut Writer<F>) -> bool {
        let Some(job) = self.shared.freeze(writer, false) else {
            return false;
        };
        match &self.jobs {
            Some(jobs) => {
                if let Err(mpsc::SendError(Task::Checkpoint(job))) =
                    jobs.send(Task::Checkpoint(job))
                {
                    self.shared.run_checkpoint(job, false);
                }
            }
            None => {
                self.shared.run_checkpoint(job, false);
                self.shared.drop_segments(writer);
            }
        }
        true
    }

    /// Writes every commit so far into the database file and keeps the log, which the next
    /// checkpoint releases as any checkpoint does.
    pub(crate) fn checkpoint_keeping_log(&self) -> Result<(), EngineError> {
        self.writable("checkpoint")?;
        let mut writer = self.lock_writer()?;
        if self.shared.is_poisoned() {
            return Err(self.shared.refusal());
        }
        if let Some(job) = self.shared.freeze(&mut writer, true) {
            self.shared.run_checkpoint(job, false);
        }
        self.shared.keep_droppable();
        if self.shared.is_poisoned() {
            return Err(self.shared.refusal());
        }
        Ok(())
    }

    #[cfg(any(test, fuzzing))]
    /// Writes every commit so far into the database file and drops the log segments it no
    /// longer needs.
    pub(crate) fn checkpoint(&self) -> Result<(), EngineError> {
        self.writable("checkpoint")?;
        let mut writer = self.lock_writer()?;
        if self.shared.is_poisoned() {
            return Err(self.shared.refusal());
        }
        if let Some(job) = self.shared.freeze(&mut writer, true) {
            self.shared.run_checkpoint(job, false);
        }
        self.shared.drop_segments(&mut writer);
        if self.shared.is_poisoned() {
            return Err(self.shared.refusal());
        }
        Ok(())
    }

    /// Writes every commit into the database file, removes the log, and closes the database,
    /// failing unless it closed cleanly.
    pub(crate) fn close(mut self) -> Result<(), EngineError> {
        self.stop_checkpoints();
        self.shared.close();
        if self.shared.read_only
            || self.shared.left_to_session.load(Ordering::Acquire)
            || lock(&self.shared.opening).is_some()
        {
            return Ok(());
        }
        if self.shared.is_poisoned() {
            return Err(self.shared.refusal());
        }
        if !lock(&self.shared.durable).header.clean {
            return Err(EngineError::Poisoned);
        }
        Ok(())
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.shared.read_only
    }

    /// Fails with [`EngineError::ReadOnly`], naming `what` was asked, when the database was
    /// opened read-only.
    pub(crate) fn writable(&self, what: &'static str) -> Result<(), EngineError> {
        if self.is_read_only() {
            return Err(EngineError::ReadOnly(what));
        }
        Ok(())
    }

    fn stop_checkpoints(&mut self) {
        if let Some((stop, follower)) = self.follower.take() {
            drop(stop);
            let _ = follower.join();
        }
        drop(self.jobs.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }

    /// Checks every invariant of the database file as the last durable checkpoint left it.
    pub(crate) fn check(&self) -> Result<CheckReport, EngineError> {
        let (header, extents, catalog, tree) = {
            let durable = lock(&self.shared.durable);
            (
                durable.header,
                durable.extents.clone(),
                durable.catalog.clone(),
                Arc::clone(&durable.tree),
            )
        };
        check::check(&header, &extents, &catalog, &tree)
    }

    /// Writes every commit into the database file, copies every table into as few extents as
    /// they need, and cuts the file after them.
    pub(crate) fn compact(&self) -> Result<(), EngineError> {
        self.writable("compact the file")?;
        let mut writer = self.lock_writer()?;
        if self.shared.is_poisoned() {
            return Err(self.shared.refusal());
        }
        self.shared.start_empty_segment(&mut writer)?;
        let job = self.shared.freeze(&mut writer, true);
        if self.shared.is_poisoned() {
            return Err(self.shared.refusal());
        }
        if job.is_none() && !self.shared.begin_checkpoint(true)? {
            return Err(self.shared.refusal());
        }
        let mut finish = EndCheckpointOnDrop {
            shared: &self.shared,
            completed: false,
        };
        let compacted = self.shared.compact(job);
        finish.completed = true;
        drop(finish);
        if let Err(error) = compacted {
            self.shared.poison_with(&error);
            return Err(error);
        }
        self.shared.drop_segments(&mut writer);
        if self.shared.is_poisoned() {
            return Err(self.shared.refusal());
        }
        Ok(())
    }

    /// Keeps the log after `lsn` for `peer`, in place of what it kept for that peer before,
    /// until the retained log passes the cap.
    pub(crate) fn acknowledge(&self, peer: &[u8], lsn: u64) -> Result<(), EngineError> {
        self.writable("keep the log for a peer")?;
        {
            let mut retention = lock(&self.shared.retention);
            self.shared.change_peers(&mut retention, |peers| {
                if !peers.contains_key(peer) && peers.len() >= PEER_LIMIT {
                    return Err(EngineError::Storage(StorageError::of_kind(
                        ErrorKind::TooManyPeers,
                        io::Error::other(format!(
                            "the database keeps the log for at most {PEER_LIMIT} peers"
                        )),
                    )));
                }
                peers.insert(peer.to_vec(), lsn);
                Ok(())
            })??;
        }
        self.shared.reconsider_retention();
        Ok(())
    }

    /// Stops keeping the log for `peer`, and returns whether it kept any.
    pub(crate) fn forget(&self, peer: &[u8]) -> bool {
        let forgotten = {
            let mut retention = lock(&self.shared.retention);
            self.shared
                .change_peers(&mut retention, |peers| peers.remove(peer).is_some())
                .unwrap_or(false)
        };
        self.shared.reconsider_retention();
        forgotten
    }

    /// Pins the last durable checkpoint: no block it reaches is written or cut off, and the log
    /// after it is kept as an acknowledged peer's would be, until the pin is dropped.
    pub(crate) fn pin(&self) -> Result<Pinned<'_, F>, EngineError> {
        let Some(session) = self.shared.session.as_ref() else {
            return self.pin_durable();
        };
        for _ in 0..JOIN_TRIES {
            self.catch_up()?;
            let pinned = self.pin_durable()?;
            crash_point::reached("pin-taken");
            let newest = session.published_header()?.map(|header| header.generation);
            if newest.is_none_or(|newest| newest == pinned.header.generation) {
                return Ok(pinned);
            }
        }
        Err(outrun(
            "the session kept publishing checkpoints while a process pinned one",
        ))
    }

    // ast-grep-ignore
    // A process of a session pins only once caught up with the newest checkpoint, since another process may have released the log after an older one, and the writers must see the pin before they move on.
    fn pin_durable(&self) -> Result<Pinned<'_, F>, EngineError> {
        let shared = &*self.shared;
        if shared.is_poisoned() {
            return Err(shared.refusal());
        }
        let durable = lock(&shared.durable);
        if durable.header.staged_lsn != 0 {
            if shared.read_only {
                return Err(EngineError::ReadOnly(
                    "pin a checkpoint that a crash cut between its stages, so open it once for writing",
                ));
            }
            return Err(EngineError::corrupt(
                "the last durable checkpoint wrote only some of its stages",
            ));
        }
        let header = Header {
            clean: true,
            ..durable.header
        };
        let extents = durable.extents.clone();
        let layers = Arc::new(Layers {
            active: Arc::new(Memtable::default()),
            frozen: None,
            tree: Arc::clone(&durable.tree),
        });
        let epoch = replica::epoch_at(&replica::load_epochs(&layers)?, header.checkpoint_lsn);
        let id = {
            let mut retention = lock(&shared.retention);
            let id = retention.next_pin;
            retention.next_pin += 1;
            retention.pins.insert(
                id,
                Pin {
                    tree: Arc::clone(&durable.tree),
                    lsn: header.checkpoint_lsn,
                    deadline: shared.now().checked_add(shared.options.pin_limit),
                },
            );
            id
        };
        drop(durable);
        shared.publish_pins();
        Ok(Pinned {
            engine: self,
            id,
            epoch,
            header,
            extents,
        })
    }

    #[cfg(test)]
    /// Runs `run` while holding the lock a checkpoint holds across its merge and sync.
    pub(crate) fn while_checkpointing<T>(&self, run: impl FnOnce() -> T) -> T {
        let _durable = lock(&self.shared.durable);
        run()
    }

    #[cfg(test)]
    /// Makes the checkpoint thread keep every memtable it wrote while `keep` holds, so a test
    /// sees whether anything else still owns one.
    pub(crate) fn keep_retired(&self, keep: bool) {
        self.shared.keeping_retired.store(keep, Ordering::Release);
    }

    #[cfg(test)]
    /// Holds every checkpoint of this process back from writing until the guard drops.
    pub(crate) fn hold_checkpoints(&self) -> MutexGuard<'_, ()> {
        lock(&self.shared.checkpoint_gate)
    }

    #[cfg(test)]
    /// Runs `step` at each named step of a promotion's change of the role word, so a test
    /// puts another process's fence or term between them.
    pub(crate) fn on_role_step(&self, step: impl FnMut(&str) + Send + 'static) {
        *lock(&self.shared.role_steps) = Some(RoleStep(Box::new(step)));
    }

    #[cfg(test)]
    /// Fences the role word as the first step of a demotion or a higher term does.
    pub(crate) fn fence_role(&self) {
        self.shared.fence();
    }

    #[cfg(test)]
    /// Raises the observed term as the first step of `observe_term` does, and fences nothing.
    pub(crate) fn raise_observed_term(&self, term: u64) {
        self.shared.raise_observed_term(term);
    }

    #[cfg(test)]
    /// Waits for the checkpoint this process runs, if any.
    pub(crate) fn wait_for_checkpoints(&self) {
        self.shared.wait_for_checkpoint();
    }

    #[cfg(test)]
    /// Moves the clock that snapshot time limits read forward by `by`.
    pub(crate) fn advance_clock(&self, by: Duration) {
        *lock(&self.shared.clock_ahead) += by;
    }

    #[cfg(test)]
    /// The LSN of the oldest record the log still holds.
    pub(crate) fn log_start(&self) -> u64 {
        lock(&self.shared.writer)
            .wal
            .as_ref()
            .map_or(0, Wal::first_lsn)
    }

    #[cfg(test)]
    /// The segment this process's log appends to.
    pub(crate) fn log_segment(&self) -> u64 {
        lock(&self.shared.writer)
            .wal
            .as_ref()
            .and_then(|wal| wal.tail().ok())
            .map_or(0, |(segment, _, _)| segment)
    }

    #[cfg(test)]
    pub(crate) fn extents(&self) -> ExtentTable {
        lock(&self.shared.durable).extents.clone()
    }

    #[cfg(test)]
    /// The header of the last durable checkpoint.
    pub(crate) fn header(&self) -> Header {
        lock(&self.shared.durable).header
    }
}

impl<F: FileSystem + 'static> Shared<F> {
    // ast-grep-ignore
    // Takes the hook out while it runs, so a hook that reaches into this process again finds none.
    fn role_step(&self, _step: &str) {
        #[cfg(test)]
        {
            let taken = lock(&self.role_steps).take();
            if let Some(mut step) = taken {
                (step.0)(_step);
                lock(&self.role_steps).get_or_insert(step);
            }
        }
    }

    /// The replication role and the count of fences, which the session shares and a process
    /// alone keeps in its own memory.
    pub(crate) fn role_word(&self) -> RoleWord {
        match &self.session {
            Some(session) => session.role_word(),
            None => RoleWord::from_bits(self.local_role.load(Ordering::SeqCst)),
        }
    }

    /// Replaces the role word `current` with `new`, or returns the word a fence or another
    /// process left there since it was read.
    pub(crate) fn change_role(&self, current: RoleWord, new: RoleWord) -> Result<(), RoleWord> {
        match &self.session {
            Some(session) => session.change_role(current, new),
            None => self
                .local_role
                .compare_exchange(
                    current.bits(),
                    new.bits(),
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .map(drop)
                .map_err(RoleWord::from_bits),
        }
    }

    /// Sets the role to `role` whatever fences came before, which only a holder of the write
    /// lock that decided from the newest state does.
    pub(crate) fn set_role(&self, role: Role) {
        let mut current = self.role_word();
        while let Err(found) = self.change_role(current, current.with_role(role)) {
            current = found;
        }
    }

    /// Raises the count of fences and turns a writer fenced, without a lock.
    pub(crate) fn fence(&self) -> RoleWord {
        let mut current = self.role_word();
        loop {
            let fenced = current.fenced();
            match self.change_role(current, fenced) {
                Ok(()) => return fenced,
                Err(found) => current = found,
            }
        }
    }

    /// Raises the highest term any process heard of to at least `term`, and returns the one
    /// before.
    pub(crate) fn raise_observed_term(&self, term: u64) -> u64 {
        match &self.session {
            Some(session) => session.observe_term(term),
            None => self.local_observed.fetch_max(term, Ordering::SeqCst),
        }
    }

    /// The highest term any process heard of.
    pub(crate) fn observed_term(&self) -> u64 {
        match &self.session {
            Some(session) => session.observed_term(),
            None => self.local_observed.load(Ordering::SeqCst),
        }
    }

    /// Whether the calling thread holds this process's write transaction or other write.
    pub(crate) fn writes_on_this_thread(&self) -> bool {
        *lock(&self.writing_thread) == Some(thread::current().id())
    }

    /// Whether a commit may append now: this process writes and the role is the writer.
    pub(crate) fn accepts_writes(&self) -> bool {
        !self.read_only && self.role_word().role() == Some(Role::Writer)
    }

    /// Records in this process's slot the oldest LSN its pins need the log after, so every
    /// writer of the session keeps that log.
    pub(crate) fn publish_pins(&self) {
        if let Some(session) = &self.session {
            let mut retention = lock(&self.retention);
            retention.expire(self.now());
            session.hold_pin(retention.oldest_pin());
        }
    }

    fn needs_follow(&self) -> bool {
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        self.follow_failed.load(Ordering::SeqCst)
            || session.log_end() > lock(&self.published).view.snapshot
            || session.published_header().map_or(true, |header| {
                header
                    .is_some_and(|header| header.generation > lock(&self.durable).header.generation)
            })
    }

    fn catch_up(&self) -> Result<(), EngineError> {
        let cursor = lock(&self.follow);
        if !self.needs_follow() {
            return Ok(());
        }
        let outcome = self.catch_up_holding(cursor, false);
        self.follow_failed.store(outcome.is_err(), Ordering::SeqCst);
        outcome
    }

    // ast-grep-ignore
    // Under the write lock nothing moves the tail, so this process holds every commit once caught up.
    fn catch_up_writer(&self, writer: &mut Writer<F>) -> Result<(), EngineError> {
        let Some(session) = self.session.as_ref() else {
            return Ok(());
        };
        session.repair_log_end();
        let cursor = lock(&self.follow);
        if self.needs_follow() {
            let outcome = self.catch_up_holding(cursor, false);
            self.follow_failed.store(outcome.is_err(), Ordering::SeqCst);
            outcome?;
        } else {
            drop(cursor);
        }
        let Some(tail) = session.published_tail() else {
            return Ok(());
        };
        let (snapshot, chain) = {
            let published = lock(&self.published);
            (published.view.snapshot, published.chain)
        };
        if tail.next_lsn != snapshot + 1 || tail.chain != chain {
            return Err(EngineError::corrupt(format!(
                "the session's log ends before LSN {} but this process caught up to LSN {snapshot}",
                tail.next_lsn
            )));
        }
        writer.last_lsn = snapshot;
        writer.chain = chain;
        writer.last_hlc = writer.last_hlc.max(tail.hlc);
        if let Some(newest) = lock(&self.epochs).last()
            && newest.term > writer.term
        {
            writer.term = newest.term;
        }
        if let Some(wal) = writer.wal.as_mut() {
            let moved = wal.tail()? != (tail.segment, tail.end_block, tail.next_lsn);
            if let Err(error) = wal.follow((tail.segment, tail.end_block, tail.next_lsn)) {
                self.poison_with(&error);
                return Err(error);
            }
            let first = lock(&self.durable).header.wal.first_segment;
            wal.forget_removed_before(first)?;
            if moved {
                crash_point::reached("tail-taken-over");
            }
            self.wal_bytes.store(wal.size(), Ordering::Relaxed);
            self.log_first
                .store(wal.first_sequence(), Ordering::Relaxed);
        }
        Ok(())
    }

    fn catch_up_holding(
        &self,
        mut cursor: MutexGuard<'_, replica::Cursor>,
        checkpointing: bool,
    ) -> Result<(), EngineError> {
        let shared = self;
        let Some(session) = shared.session.as_ref() else {
            return Ok(());
        };
        let _changing = shared
            .follow_gate
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let mut changed = false;
        let followed = self.follow_holding(session, &mut cursor, checkpointing, &mut changed);
        if changed || followed.is_err() {
            shared.follow_epoch.fetch_add(1, Ordering::SeqCst);
        }
        followed
    }

    fn follow_holding(
        &self,
        session: &Session,
        cursor: &mut MutexGuard<'_, replica::Cursor>,
        checkpointing: bool,
        changed: &mut bool,
    ) -> Result<(), EngineError> {
        let shared = self;
        let _reading = self.hold_reading();
        let mut applied = false;
        for _ in 0..JOIN_TRIES {
            let until = session.log_end();
            crash_point::reached("bound-read");
            let last_segment = session
                .published_tail()
                .map_or(u64::MAX, |tail| tail.segment);
            let next = lock(&shared.published).view.snapshot + 1;
            let header = lock(&shared.durable).header;
            let complete = replica::follow_published(
                &*shared.fs,
                &shared.name,
                &header,
                cursor,
                next,
                (until, last_segment),
                &mut |record| {
                    applied = true;
                    *changed = true;
                    self.follow_record(record)
                },
            )?;
            let adopted = self.adopt(session, !complete, checkpointing)?;
            *changed |= adopted;
            applied |= adopted;
            if complete {
                if applied {
                    *lock(&shared.epochs) =
                        replica::load_epochs(&lock(&shared.published).view.layers)?;
                }
                shared.hold_own_trees();
                return Ok(());
            }
            if !adopted {
                thread::sleep(Duration::from_millis(1));
            }
        }
        Err(outrun(
            "the log that a multi-process session published kept being released while it was read",
        ))
    }

    // ast-grep-ignore
    // Held in the slot before the catch-up reads the log's bounds or a header, so every checkpoint whose release begins after that keeps the log after this process's snapshot, and only one already under way can make the catch-up adopt a newer header and read again.
    fn hold_reading(&self) -> ReadingHeld<'_, F> {
        let snapshot = lock(&self.published).view.snapshot;
        lock(&self.retention).reading = Some(snapshot);
        self.publish_pins();
        ReadingHeld { shared: self }
    }

    fn follow_record(&self, record: super::wal_format::Record) -> Result<(), EngineError> {
        let shared = self;
        let (layers, horizon, snapshot, chain) = {
            let published = lock(&shared.published);
            let snapshot = published.view.snapshot;
            let oldest = published.readers.keys().next().copied().unwrap_or(snapshot);
            (
                Arc::clone(&published.view.layers),
                oldest.min(snapshot),
                snapshot,
                published.chain,
            )
        };
        if record.prev.is_some_and(|prev| prev != chain) {
            return Err(EngineError::corrupt(format!(
                "the published log record at LSN {} does not follow the record before it",
                record.lsn
            )));
        }
        let chain = chain_after(chain, &encode_record(&record)?);
        let lsn = record.lsn;
        let mut staged = Staged::new(View::new(snapshot, Arc::clone(&layers)));
        stage_record(&mut staged, record.lsn, record.term, record.body)?;
        layers.active.apply(lsn, staged.into_changes(), horizon);
        let mut published = lock(&shared.published);
        published.view.snapshot = lsn;
        published.chain = chain;
        Ok(())
    }

    /// Adopts the newest whole checkpoint the session published, when it is newer than this
    /// process's and this process holds every commit it does or `released` says the log before
    /// it is gone, and returns whether it did. A writer adopts none while a checkpoint of its own
    /// runs, unless `checkpointing` says that checkpoint is the caller, before it freezes.
    pub(crate) fn adopt(
        &self,
        session: &Session,
        released: bool,
        checkpointing: bool,
    ) -> Result<bool, EngineError> {
        let shared = self;
        let Some(header) = session.published_header()? else {
            return Ok(false);
        };
        if header.generation <= lock(&shared.durable).header.generation {
            return Ok(false);
        }
        let snapshot = lock(&shared.published).view.snapshot;
        if !released && snapshot < header.checkpoint_lsn {
            return Ok(false);
        }
        let running = (!shared.read_only && !checkpointing).then(|| lock(&shared.running));
        if running.as_ref().is_some_and(|running| **running) {
            return Ok(false);
        }
        shared.pages.forget_cached();
        let mut loaded = load_pages(Arc::clone(&shared.pages), header, Retained::default())?;
        lock(&shared.trees).push(Arc::downgrade(&loaded.tree));
        if !shared.read_only {
            loaded
                .extents
                .cover_file(shared.pages.file_bytes()? / BLOCK as u64);
            let durable = lock(&shared.durable);
            shared.hold_adopted_free_space(&durable, &loaded.extents, header.generation);
        }
        {
            let mut published = lock(&shared.published);
            let active = Arc::new(published.view.layers.active.after(header.checkpoint_lsn));
            published.view.layers = Arc::new(Layers {
                active,
                frozen: None,
                tree: Arc::clone(&loaded.tree),
            });
            if published.view.snapshot < header.checkpoint_lsn {
                published.view.snapshot = header.checkpoint_lsn;
                published.chain = header.replication.checkpoint_chain;
            }
        }
        *lock(&shared.identity) = Identity {
            database_id: header.database_id,
            replication: header.replication,
        };
        shared
            .needed
            .store(header.wal.first_segment, Ordering::Relaxed);
        shared.pages.note_synced(header.generation);
        *lock(&shared.durable) = Durable {
            header,
            extents: loaded.extents,
            catalog: loaded.catalog,
            tree: loaded.tree,
        };
        drop(running);
        #[cfg(test)]
        let _ = ADOPTED.try_with(|hook| hook.borrow_mut().take().map(|run| run()));
        Ok(true)
    }

    // ast-grep-ignore
    // Rules 118 to 120 of the design: what the adopted generation freed stays held as long as a tree of that generation's parent may reach it.
    fn hold_adopted_free_space(&self, durable: &Durable, adopted: &ExtentTable, generation: u64) {
        if generation != durable.header.generation + 1 {
            let (quarantine, freed) = held_free_space(adopted, generation);
            lock(&self.quarantine).extend(quarantine);
            lock(&self.freed).extend(freed);
            return;
        }
        let before = &durable.extents.entries;
        let mut quarantine = lock(&self.quarantine);
        for (id, entry) in before {
            if !adopted.entries.contains_key(id) {
                quarantine.insert(entry.slot, generation);
            }
        }
        drop(quarantine);
        let freed: Vec<(ExtentId, Blocks)> = before
            .iter()
            .filter_map(|(id, before)| {
                let after = adopted.entries.get(id)?;
                let freed = before.used.without(&after.used);
                (!freed.is_empty()).then_some((*id, freed))
            })
            .collect();
        if !freed.is_empty() {
            lock(&self.freed).insert(generation, freed);
        }
    }

    // ast-grep-ignore
    // What an open tells its session once its writes are made: its header and log tail when it writes, and the replication record and peers when it writes or gets the session ready.
    fn publish_open(&self, read_only: bool, published: bool) -> Result<(), EngineError> {
        let Some(session) = &self.session else {
            return Ok(());
        };
        if read_only && session.is_getting_ready() {
            session.publish_header(&lock(&self.durable).header);
            session.publish_replayed_end(lock(&self.writer).last_lsn);
        } else if !read_only && !published {
            session.publish_header(&lock(&self.durable).header);
            let writer = lock(&self.writer);
            if let Some(wal) = &writer.wal {
                let (segment, end_block, next_lsn) = wal.tail()?;
                session.publish_tail(Tail {
                    segment,
                    end_block,
                    next_lsn,
                    chain: writer.chain,
                    hlc: writer.last_hlc,
                });
            }
        }
        if session.is_getting_ready() || (!read_only && !published) {
            let replication = lock(&self.durable).header.replication;
            session.publish_replication(ReplicationRecord {
                seen_term: replication.seen_term,
                replica: replication.replica,
                incarnation: replication.incarnation,
            });
            let peers: Vec<(Vec<u8>, u64)> = lock(&self.retention)
                .peers
                .iter()
                .map(|(peer, lsn)| (peer.clone(), *lsn))
                .collect();
            let held = session.is_getting_ready() || session.lock_peers().is_ok();
            if held {
                session.publish_peers(&peers);
                if !session.is_getting_ready() {
                    session.unlock_peers()?;
                }
            }
        }
        Ok(())
    }

    /// Publishes `header`, once durable, to the other processes of the session, unless it holds
    /// only some stages of a checkpoint, which no other process adopts.
    pub(crate) fn publish_header(&self, header: &Header) {
        if let Some(session) = &self.session
            && header.staged_lsn == 0
        {
            session.publish_header(header);
        }
    }

    fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    fn poison_with(&self, error: &EngineError) {
        lock(&self.failure).get_or_insert((error.is_corrupt(), error.to_string()));
        self.poison();
    }

    fn refusal(&self) -> EngineError {
        match &*lock(&self.failure) {
            Some((true, cause)) => {
                EngineError::corrupt(format!("an earlier checkpoint failed: {cause}"))
            }
            _ => EngineError::Poisoned,
        }
    }

    fn poison(&self) {
        self.poisoned.store(true, Ordering::Release);
    }

    // ast-grep-ignore
    // A commit far past the memtable limit waits for the checkpoint another process runs, and adopts it, rather than growing its memtable without bound.
    fn wait_for_another_checkpoint(&self) {
        match self.begin_checkpoint(true) {
            Ok(true) => self.end_checkpoint(),
            Ok(false) => {}
            Err(error) => self.poison_with(&error),
        }
    }

    fn wait_for_checkpoint(&self) {
        let mut running = lock(&self.running);
        while *running {
            running = self
                .finished
                .wait(running)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    // ast-grep-ignore
    // Publishes the new tail so the other processes of the session follow the log to the empty segment, as they do after a segment that a commit starts.
    fn start_empty_segment(&self, writer: &mut Writer<F>) -> Result<(), EngineError> {
        let Some(wal) = writer.wal.as_mut() else {
            return Ok(());
        };
        if !wal.start_empty_segment(writer.last_hlc)? {
            return Ok(());
        }
        self.wal_bytes.store(wal.size(), Ordering::Relaxed);
        if let Some(session) = &self.session {
            let _cursor = lock(&self.follow);
            let (segment, end_block, next_lsn) = wal.tail()?;
            session.publish_tail(Tail {
                segment,
                end_block,
                next_lsn,
                chain: writer.chain,
                hlc: writer.last_hlc,
            });
        }
        Ok(())
    }

    fn drop_segments(&self, writer: &mut Writer<F>) {
        let Some(sequence) = self.take_droppable() else {
            return;
        };
        if let Some(wal) = writer.wal.as_mut() {
            wal.drop_before(self.releasable_from(wal, sequence));
            self.wal_bytes.store(wal.size(), Ordering::Relaxed);
            self.log_first
                .store(wal.first_sequence(), Ordering::Relaxed);
        }
    }

    // ast-grep-ignore
    // Never past the log that a peer kept now needs from the position the newest durable header records for it, since recovery keeps each peer at that position and forgets one whose log is gone; the next header records the newer position and lets the log go.
    fn releasable_from(&self, wal: &Wal<F>, needed: u64) -> u64 {
        let from = self.recorded_releasable_from(wal, needed);
        self.release_held.store(from < needed, Ordering::SeqCst);
        from
    }

    fn recorded_releasable_from(&self, wal: &Wal<F>, needed: u64) -> u64 {
        let keep = self.retained_from(wal, needed);
        let Some(recorded) = self.durable_recorded_peers() else {
            return 0;
        };
        let first = wal.first_lsn();
        let retention = lock(&self.retention);
        recorded
            .iter()
            .filter(|(peer, lsn)| *lsn + 1 >= first && retention.peers.contains_key(peer))
            .map(|(_, lsn)| wal.first_needed(*lsn))
            .fold(keep, u64::min)
    }

    // ast-grep-ignore
    // The peers that the newest header slot known to be durable records: no newer than the newest header this process synced or loaded, or the newest the session published, which is published only after its sync, since a slot written past both may not survive a crash. It takes no lock a checkpoint holds, so a commit that releases the log never waits on one. None when the slots cannot be read.
    fn durable_recorded_peers(&self) -> Option<Vec<(Vec<u8>, u64)>> {
        let own = self.pages.synced_generation();
        let published = self
            .session
            .as_ref()
            .and_then(|session| session.published_header().ok().flatten())
            .map_or(0, |header| header.generation);
        let known = own.max(published);
        let mut newest: Option<(u64, Retained)> = None;
        for slot in 0..2 {
            let mut block = vec![0; BLOCK];
            self.pages.file().read(slot, &mut block).ok()?;
            let Ok(header) = header::decode_slot(&block, slot) else {
                continue;
            };
            if header.generation > known
                || newest
                    .as_ref()
                    .is_some_and(|(generation, _)| *generation >= header.generation)
            {
                continue;
            }
            newest = Some((header.generation, header::decode_retained(&block).ok()?));
        }
        newest.map(|(_, retained)| retained.peers)
    }

    fn retained_from(&self, wal: &Wal<F>, needed: u64) -> u64 {
        let mut retention = lock(&self.retention);
        retention.expire(self.now());
        let first = wal.first_lsn();
        let others = self.session.as_ref().and_then(Session::oldest_other_pin);
        let pinned = retention
            .oldest_pin()
            .into_iter()
            .chain(others)
            .min()
            .map_or(needed, |lsn| wal.first_needed(lsn).min(needed));
        let limit = self.options.max_retained_bytes;
        let changed = self.change_peers(&mut retention, |peers| {
            peers.retain(|_, lsn| *lsn + 1 >= first);
            while let Some(oldest) = peers.values().min().copied() {
                let from = wal.first_needed(oldest);
                if from >= needed {
                    break;
                }
                if wal.size_between(from, needed) <= limit {
                    return from.min(pinned);
                }
                peers.retain(|_, lsn| *lsn != oldest);
            }
            pinned
        });
        changed.unwrap_or(pinned)
    }

    // ast-grep-ignore
    // The process's retention mutex, then the session's peers lock, which no holder waits behind another lock with, so the table changes as one in every process.
    fn change_peers<R>(
        &self,
        retention: &mut Retention,
        change: impl FnOnce(&mut BTreeMap<Vec<u8>, u64>) -> R,
    ) -> Result<R, EngineError> {
        let Some(session) = self.session.as_ref().filter(|_| !self.read_only) else {
            return Ok(change(&mut retention.peers));
        };
        session.lock_peers()?;
        if let Some(published) = session.published_peers() {
            retention.peers = published.into_iter().collect();
        }
        let before = retention.peers.clone();
        let result = change(&mut retention.peers);
        if retention.peers != before {
            let peers: Vec<(Vec<u8>, u64)> = retention
                .peers
                .iter()
                .map(|(peer, lsn)| (peer.clone(), *lsn))
                .collect();
            session.publish_peers(&peers);
        }
        session.unlock_peers()?;
        Ok(result)
    }

    // ast-grep-ignore
    // The acknowledged peers of every process, as the session last published them.
    fn refresh_peers(&self, retention: &mut Retention) {
        if let Some(published) = self.session.as_ref().and_then(Session::published_peers) {
            retention.peers = published.into_iter().collect();
        }
    }

    fn held_blocks(&self) -> u64 {
        let oldest = self.oldest_tree();
        let blocks: u64 = lock(&self.freed)
            .iter()
            .filter(|(generation, _)| **generation > oldest)
            .flat_map(|(_, freed)| freed.iter())
            .map(|(_, blocks)| u64::from(blocks.count()))
            .sum();
        let slots = lock(&self.quarantine)
            .values()
            .filter(|dropped| **dropped > oldest)
            .count() as u64;
        blocks + slots * u64::from(EXTENT_BLOCKS)
    }

    #[cfg(not(test))]
    fn now(&self) -> Instant {
        Instant::now()
    }

    #[cfg(test)]
    fn now(&self) -> Instant {
        Instant::now() + *lock(&self.clock_ahead)
    }

    fn retained_area(&self, header: &Header) -> Retained {
        let mut retention = lock(&self.retention);
        self.refresh_peers(&mut retention);
        let peers: Vec<(Vec<u8>, u64)> = retention
            .peers
            .iter()
            .map(|(peer, lsn)| (peer.clone(), *lsn))
            .collect();
        let first = self.log_first.load(Ordering::Relaxed);
        Retained {
            from: if peers.is_empty() && first >= header.wal.first_segment {
                0
            } else {
                first
            },
            peers,
        }
    }

    fn reconsider_retention(&self) {
        let needed = self.needed.load(Ordering::Relaxed);
        lock(&self.droppable).get_or_insert(needed);
        if let Some(session) = &self.session {
            session.note_release();
        }
    }

    // ast-grep-ignore
    // The segment before which this process may release the log, after a checkpoint or a change of what this process holds, or after any process of the session let go of log while the last release here was held back. A pin that another process drops after this reads the count raises it again, so a release that the pin held back is tried at the next commit.
    fn take_droppable(&self) -> Option<u64> {
        let mut droppable = lock(&self.droppable);
        if let Some(session) = &self.session {
            let releases = session.releases();
            if self.releases_seen.swap(releases, Ordering::SeqCst) != releases
                && self.release_held.load(Ordering::SeqCst)
            {
                droppable.get_or_insert(self.needed.load(Ordering::Relaxed));
            }
        }
        droppable.take()
    }

    // ast-grep-ignore
    // Keeps the log that this process may release now, until the next checkpoint or change of what a process of the session holds.
    fn keep_droppable(&self) {
        let mut droppable = lock(&self.droppable);
        if let Some(session) = &self.session {
            self.releases_seen
                .store(session.releases(), Ordering::SeqCst);
        }
        droppable.take();
    }

    // ast-grep-ignore
    // The in-process checkpoint mutex, then the session's checkpoint lock, then every newer header, so a checkpoint builds on the newest tree of the session.
    fn begin_checkpoint(&self, wait: bool) -> Result<bool, EngineError> {
        {
            let mut running = lock(&self.running);
            while wait && *running {
                running = self
                    .finished
                    .wait(running)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if *running || self.is_poisoned() {
                return Ok(false);
            }
            *running = true;
        }
        let Some(session) = self.session.as_ref().filter(|_| !self.read_only) else {
            return Ok(true);
        };
        let ready = (|| {
            if !session.holds_checkpoint() {
                if !session.lock_checkpoint(wait)? {
                    return Ok(false);
                }
                self.took_checkpoint_lock.store(true, Ordering::SeqCst);
            }
            self.adopt_newest(session)
        })();
        if !matches!(ready, Ok(true)) {
            self.end_checkpoint();
        } else {
            crash_point::reached("checkpoint-lock-taken");
        }
        ready
    }

    fn end_checkpoint(&self) {
        if self.took_checkpoint_lock.swap(false, Ordering::SeqCst)
            && let Some(session) = &self.session
            && let Err(error) = session.unlock_checkpoint()
        {
            self.poison_with(&error);
        }
        *lock(&self.running) = false;
        self.finished.notify_all();
    }

    // ast-grep-ignore
    // A whole header in the file that the session never published was written by a process that died before it published it; a staged one is never adopted, and this process's header outranks it at once.
    fn adopt_newest(&self, session: &Session) -> Result<bool, EngineError> {
        self.catch_up_holding(lock(&self.follow), true)?;
        let (found, _) = read_header(self.pages.file())?;
        if found.generation > lock(&self.durable).header.generation && found.staged_lsn == 0 {
            self.pages.sync()?;
            session.publish_header(&found);
            self.catch_up_holding(lock(&self.follow), true)?;
        }
        let published = session
            .published_header()?
            .map_or(0, |header| header.generation);
        let mut durable = lock(&self.durable);
        if durable.header.generation < published {
            return Ok(false);
        }
        if found.generation > durable.header.generation {
            self.outrank(&mut durable, found.generation)?;
        }
        Ok(true)
    }

    // ast-grep-ignore
    // Writes this process's durable header again above `found`, a staged header of a process that died, before this checkpoint trims or reuses the blocks only that header reaches, so an open after every process died loads this tree; a torn write leaves that header, whose blocks are still whole.
    fn outrank(&self, durable: &mut Durable, found: u64) -> Result<(), EngineError> {
        let header = Header {
            generation: found + 1,
            ..durable.header
        };
        self.pages
            .write_header(&header, &self.retained_area(&header))?;
        durable.header = header;
        self.publish_header(&header);
        Ok(())
    }

    fn freeze(&self, writer: &mut Writer<F>, wait: bool) -> Option<Job> {
        match self.begin_checkpoint(wait) {
            Ok(true) => {}
            Ok(false) => return None,
            Err(error) => {
                self.poison_with(&error);
                return None;
            }
        }
        let Some(wal) = writer.wal.as_ref() else {
            self.end_checkpoint();
            return None;
        };
        let mut published = lock(&self.published);
        let layers = &published.view.layers;
        let frozen = Arc::clone(&layers.active);
        let tree = Arc::clone(&layers.tree);
        published.view.layers = Arc::new(Layers {
            active: Arc::new(Memtable::default()),
            frozen: Some(Arc::clone(&frozen)),
            tree,
        });
        Some(Job {
            frozen,
            lsn: writer.last_lsn,
            hlc: writer.last_hlc,
            chain: writer.chain,
            first_segment: wal.first_needed(writer.last_lsn),
        })
    }

    fn run_checkpoint(&self, job: Job, clean: bool) {
        #[cfg(test)]
        drop(lock(&self.checkpoint_gate));
        let mut finish = EndCheckpointOnDrop {
            shared: self,
            completed: false,
        };
        let result = self.write_checkpoint(&job, clean);
        match result {
            Ok(tree) => {
                self.publish_checkpoint(&job, tree);
                let trimmed = self.trim(&mut lock(&self.durable));
                if let Err(error) = trimmed {
                    self.poison_with(&error);
                } else if !self.keeping_free_space.load(Ordering::Acquire)
                    && self.holds_too_much_free_space()
                {
                    self.compact_unless_held();
                }
            }
            Err(error) => self.poison_with(&error),
        }
        finish.completed = true;
    }

    // ast-grep-ignore
    // Readers take the tree that holds the job's commits in place of the frozen memtable, and the log before the segment the job needs may go.
    fn publish_checkpoint(&self, job: &Job, tree: Arc<Tree>) {
        let mut published = lock(&self.published);
        let active = Arc::clone(&published.view.layers.active);
        published.view.layers = Arc::new(Layers {
            active,
            frozen: None,
            tree,
        });
        drop(published);
        self.needed.store(job.first_segment, Ordering::Relaxed);
        *lock(&self.droppable) = Some(job.first_segment);
    }

    fn compact_unless_held(&self) {
        let durable = lock(&self.durable).tree.generation;
        if self.oldest_tree() < durable {
            self.compaction_due.store(true, Ordering::Release);
        } else {
            self.compaction_due.store(false, Ordering::Release);
            if let Err(error) = self.compact(None) {
                self.poison_with(&error);
            }
        }
    }

    fn compact_when_due(&self) {
        if !self.compaction_due.load(Ordering::Acquire) {
            return;
        }
        if self.is_poisoned() {
            self.compaction_due.store(false, Ordering::Release);
            return;
        }
        match self.begin_checkpoint(false) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => return self.poison_with(&error),
        }
        let mut finish = EndCheckpointOnDrop {
            shared: self,
            completed: false,
        };
        if self.holds_too_much_free_space() {
            self.compact_unless_held();
        } else {
            self.compaction_due.store(false, Ordering::Release);
        }
        finish.completed = true;
    }

    fn holds_too_much_free_space(&self) -> bool {
        let Ok(file) = self.pages.file_bytes() else {
            return false;
        };
        let live = lock(&self.durable)
            .extents
            .entries
            .values()
            .map(|entry| u64::from(entry.live()))
            .sum::<u64>()
            * BLOCK as u64;
        let slack = self.options.reclaim_slack;
        let open_extent = u64::from(EXTENT_BLOCKS) * BLOCK as u64;
        let compacted = self.compacted_bytes.load(Ordering::Relaxed);
        file > live
            .saturating_mul(2)
            .saturating_add(slack)
            .saturating_add(open_extent)
            && file > compacted.saturating_add(live.max(slack))
    }

    fn write_checkpoint(&self, job: &Job, clean: bool) -> Result<Arc<Tree>, EngineError> {
        let mut durable = lock(&self.durable);
        self.trim(&mut durable)?;
        crash_point::reached("checkpoint-trimmed");
        let changes = job.frozen.newest();
        if changes.is_empty() && !durable.header.catalog.is_null() && !self.can_move_down(&durable)
        {
            let header = Header {
                generation: durable.header.generation + 1,
                checkpoint_lsn: job.lsn,
                checkpoint_hlc: job.hlc,
                wal: WalIdentity {
                    first_segment: job.first_segment,
                    ..durable.header.wal
                },
                clean,
                staged_lsn: 0,
                replication: Replication {
                    checkpoint_chain: job.chain,
                    ..durable.header.replication
                },
                ..durable.header
            };
            self.pages
                .write_header(&header, &self.retained_area(&header))?;
            crash_point::reached("header-written");
            self.publish_header(&header);
            crash_point::reached("header-published");
            durable.header = header;
            return Ok(Arc::clone(&durable.tree));
        }
        let stage = self.stage_blocks(&durable.extents);
        let mut checkpointer = Checkpointer::new(
            &self.pages,
            self.extents_to_place(&durable.extents),
            job.lsn,
            durable.header.generation + 1,
        );
        let mut roots = durable.tree.roots.clone();
        for (table, changes) in &changes {
            let parts = match roots.get(table) {
                Some(_) => parts(changes, stage),
                None => vec![changes.as_slice()],
            };
            for part in parts {
                match checkpointer.merge_table(*table, roots.get(table).copied(), part)? {
                    Some(root) => roots.insert(*table, root),
                    None => roots.remove(table),
                };
                if checkpointer.freed() >= stage {
                    let finished = checkpointer.finish(roots.clone(), &durable.catalog)?;
                    let tree =
                        self.install(&mut durable, roots.clone(), finished, job, Stage::Partial)?;
                    self.publish_tree(tree);
                    checkpointer = Checkpointer::new(
                        &self.pages,
                        self.extents_to_place(&durable.extents),
                        job.lsn,
                        durable.header.generation + 1,
                    );
                    #[cfg(test)]
                    let _ = STAGE_PLACED.try_with(|hook| hook.borrow_mut().take().map(|run| run()));
                }
            }
        }
        let finished = checkpointer.finish(roots.clone(), &durable.catalog)?;
        self.install(&mut durable, roots, finished, job, Stage::Whole { clean })
    }

    fn stage_blocks(&self, extents: &ExtentTable) -> u64 {
        let live: u64 = extents
            .entries
            .values()
            .map(|entry| u64::from(entry.live()))
            .sum();
        (live / STAGE_SHARE).max(self.options.stage_floor)
    }

    fn publish_tree(&self, tree: Arc<Tree>) {
        let mut published = lock(&self.published);
        let layers = &published.view.layers;
        published.view.layers = Arc::new(Layers {
            active: Arc::clone(&layers.active),
            frozen: layers.frozen.clone(),
            tree,
        });
    }

    fn install(
        &self,
        durable: &mut Durable,
        roots: BTreeMap<TableId, Root>,
        finished: Finished,
        job: &Job,
        stage: Stage,
    ) -> Result<Arc<Tree>, EngineError> {
        self.pages.sync()?;
        let generation = durable.header.generation + 1;
        let first = finished
            .catalog
            .first()
            .ok_or_else(|| EngineError::corrupt("a checkpoint wrote no catalog"))?;
        let previous = durable.header;
        let header = Header {
            generation,
            catalog: first.at,
            catalog_lsn: first.lsn,
            next_extent: finished.extents.next_extent,
            open: finished.extents.open_extents()?,
            minor: FORMAT_MINOR,
            ..match stage {
                Stage::Partial => Header {
                    clean: false,
                    staged_lsn: job.lsn,
                    ..previous
                },
                Stage::Whole { clean } => Header {
                    checkpoint_lsn: job.lsn,
                    checkpoint_hlc: job.hlc,
                    wal: WalIdentity {
                        first_segment: job.first_segment,
                        ..previous.wal
                    },
                    clean,
                    staged_lsn: 0,
                    replication: Replication {
                        checkpoint_chain: job.chain,
                        ..previous.replication
                    },
                    ..previous
                },
            }
        };
        self.pages
            .write_header(&header, &self.retained_area(&header))?;
        crash_point::reached(match stage {
            Stage::Partial => "stage-written",
            Stage::Whole { .. } => "header-written",
        });
        self.publish_header(&header);
        crash_point::reached("header-published");
        let tree = Arc::new(Tree::new(
            generation,
            roots,
            Arc::clone(&durable.tree.source),
        ));
        lock(&self.trees).push(Arc::downgrade(&tree));
        let mut quarantine = lock(&self.quarantine);
        for slot in finished.dropped {
            quarantine.insert(slot, generation);
        }
        drop(quarantine);
        let freed: Vec<(ExtentId, Blocks)> = durable
            .extents
            .entries
            .iter()
            .filter_map(|(id, before)| {
                let after = finished.extents.entries.get(id)?;
                let freed = before.used.without(&after.used);
                (!freed.is_empty()).then_some((*id, freed))
            })
            .collect();
        if !freed.is_empty() {
            lock(&self.freed).insert(generation, freed);
        }
        *durable = Durable {
            header,
            extents: finished.extents,
            catalog: finished.catalog,
            tree: Arc::clone(&tree),
        };
        Ok(tree)
    }

    fn own_oldest_tree(&self) -> u64 {
        let mut trees = lock(&self.trees);
        trees.retain(|tree| tree.strong_count() > 0);
        trees
            .iter()
            .filter_map(|tree| tree.upgrade().map(|tree| tree.generation))
            .min()
            .unwrap_or(u64::MAX)
    }

    // ast-grep-ignore
    // The slot names the oldest tree of this process, so no checkpoint in another process reuses a block it reaches.
    fn hold_own_trees(&self) {
        if let Some(session) = &self.session {
            let adopted = lock(&self.durable).header.generation;
            let oldest = self.own_oldest_tree();
            if oldest != u64::MAX {
                session.hold_generation(oldest);
            }
            session.record_adoption(adopted);
        }
    }

    fn oldest_tree(&self) -> u64 {
        if lock(&self.retention).expire(self.now()) {
            self.reconsider_retention();
        }
        let own = self.own_oldest_tree();
        match &self.session {
            Some(session) if !self.read_only => own.min(session.oldest_other_generation()),
            _ => own,
        }
    }

    fn reusable_slots(&self, extents: &ExtentTable, oldest: u64) -> BTreeSet<u64> {
        let mut quarantine = lock(&self.quarantine);
        quarantine.retain(|_, dropped| *dropped > oldest);
        extents
            .free_slots()
            .into_iter()
            .filter(|slot| !quarantine.contains_key(slot))
            .collect()
    }

    fn reusable_holes(&self, extents: &ExtentTable, oldest: u64) -> Vec<(ExtentId, Blocks)> {
        let mut freed = lock(&self.freed);
        freed.retain(|generation, _| *generation > oldest);
        let mut held: BTreeMap<ExtentId, Blocks> = BTreeMap::new();
        for (id, blocks) in freed.values().flatten() {
            let all = held.entry(*id).or_default();
            *all = all.with(blocks);
        }
        drop(freed);
        let mut holes: Vec<(u64, ExtentId, Blocks)> = extents
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                let free = entry
                    .free()
                    .without(&held.get(id).copied().unwrap_or_default());
                (!free.is_empty()).then_some((entry.slot, *id, free))
            })
            .collect();
        holes.sort_unstable_by_key(|(slot, _, _)| *slot);
        holes.into_iter().map(|(_, id, free)| (id, free)).collect()
    }

    fn can_move_down(&self, durable: &Durable) -> bool {
        let mut extents = self.extents_to_place(&durable.extents);
        let open = extents.open;
        extents.move_down();
        extents.open != open
    }

    fn extents_to_place(&self, extents: &ExtentTable) -> ExtentTable {
        let oldest = self.oldest_tree();
        let mut extents = extents.clone();
        if self.keeping_free_space.load(Ordering::Acquire) {
            extents.reusable = BTreeSet::new();
            extents.holes = Vec::new();
            extents.fresh = Vec::new();
            return extents;
        }
        extents.reusable = self.reusable_slots(&extents, oldest);
        extents.holes = self.reusable_holes(&extents, oldest);
        extents.fresh = Vec::new();
        extents
    }

    fn trim(&self, durable: &mut Durable) -> Result<(), EngineError> {
        if self.keeping_free_space.load(Ordering::Acquire) {
            return Ok(());
        }
        let removable = self.reusable_slots(&durable.extents, self.oldest_tree());
        if let Some((slot, written)) = durable.extents.trim(&removable) {
            self.pages.truncate_after(slot, written)?;
            let top = durable.extents.next_slot;
            lock(&self.quarantine).retain(|slot, _| *slot < top);
        }
        Ok(())
    }

    // ast-grep-ignore
    // The other processes of a session adopt a new checkpoint from a thread of their own within a poll, and until each has, the slots that checkpoint freed stay out of reuse, so a copy waits for them rather than land only in new space. It stops once each has adopted it or waits for the checkpoint lock this process holds, since a process that still holds an older tree then holds it for a read of its own, and one that waits for the lock adopts nothing before it takes it, which waiting does not end either, and a bounded time lets a stalled process hold up no compaction for long.
    fn wait_for_others_to_adopt(&self) {
        let Some(session) = &self.session else {
            return;
        };
        let generation = lock(&self.durable).tree.generation;
        let mut wait = AdoptionWait::start();
        while session.oldest_other_generation() < generation
            && !session.others_adopted(generation)
            && !wait.is_over()
        {
            self.pause_for_adoption();
            wait.paused();
        }
    }

    #[cfg(not(test))]
    fn pause_for_adoption(&self) {
        thread::sleep(Duration::from_millis(1));
    }

    // ast-grep-ignore
    // In a unit test, a hook may stand in for the pause, so a test decides whether the other processes adopt the checkpoint during the wait and need not race their follow threads.
    #[cfg(test)]
    fn pause_for_adoption(&self) {
        let hook = lock(&self.adoption_wait).clone();
        match hook {
            Some(hook) => (hook.0)(),
            None => thread::sleep(Duration::from_millis(1)),
        }
    }

    // ast-grep-ignore
    // A copy of every table while this process or another holds a tree older than the durable one frees no slot until that tree goes, so it only grows the file when the slots it may reuse cannot hold the live data.
    fn copy_would_only_grow(&self) -> bool {
        let (generation, extents) = {
            let durable = lock(&self.durable);
            (durable.tree.generation, durable.extents.clone())
        };
        if self.oldest_tree() >= generation {
            return false;
        }
        let live = live_blocks(&extents);
        let reusable = self.extents_to_place(&extents).reusable.len() as u64;
        reusable * u64::from(crate::engine::layout::EXTENT_BLOCKS) < live
    }

    // ast-grep-ignore
    // The first copy writes the commits of `frozen`, a job that froze the memtable for this compaction, together with the tree, so they are written once rather than merged into the tree first and copied after. It does so only when it lands above every slot in use, starting far enough up that the live data and those commits fit below it for the second copy; otherwise an ordinary checkpoint writes them first.
    fn compact(&self, mut frozen: Option<Job>) -> Result<(), EngineError> {
        let mut copied = 0;
        let mut copy: Option<(Arc<Tree>, BTreeMap<TableId, LongValues>)> = None;
        let mut pass = 0;
        while pass < 2 {
            self.wait_for_others_to_adopt();
            if self.copy_would_only_grow() {
                self.compaction_due.store(true, Ordering::Release);
                break;
            }
            let alone = self.session.as_ref().is_none_or(|session| session.alone());
            let mut durable = lock(&self.durable);
            self.trim(&mut durable)?;
            let above = pass == 0 && alone && self.own_oldest_tree() >= durable.tree.generation;
            if !above && let Some(job) = frozen.take() {
                drop(durable);
                let tree = self.write_checkpoint(&job, false)?;
                self.publish_checkpoint(&job, tree);
                continue;
            }
            copied += 1;
            let generation = durable.header.generation + 1;
            let froze = frozen.is_some();
            let job = frozen.take().unwrap_or_else(|| Job {
                frozen: Arc::new(Memtable::default()),
                lsn: durable.header.checkpoint_lsn,
                hlc: durable.header.checkpoint_hlc,
                chain: durable.header.replication.checkpoint_chain,
                first_segment: durable.header.wal.first_segment,
            });
            let mut extents = self.extents_to_place(&durable.extents);
            if above {
                extents.reusable.clear();
            }
            let mut changes = job.frozen.newest();
            if froze {
                let blocks =
                    live_blocks(&durable.extents) + blocks_of(job.frozen.bytes(), &changes);
                let room = blocks.div_ceil(u64::from(crate::engine::layout::EXTENT_BLOCKS))
                    + crate::engine::header::OPEN_EXTENTS as u64;
                extents.next_slot = extents.next_slot.max(room);
            }
            let mut checkpointer = Checkpointer::new(&self.pages, extents, job.lsn, generation);
            checkpointer.evacuate();
            let old = Arc::clone(&durable.tree);
            let mut known = copy
                .take()
                .filter(|(tree, _)| Arc::ptr_eq(tree, &old))
                .map(|(_, long)| long);
            let mut roots = BTreeMap::new();
            let mut written = BTreeMap::new();
            let tables: BTreeSet<TableId> =
                old.roots.keys().chain(changes.keys()).copied().collect();
            for table in tables {
                let long = known
                    .as_mut()
                    .map(|known| known.remove(&table).unwrap_or_default());
                let table_changes = changes.remove(&table).unwrap_or_default();
                let mut wrote = Vec::new();
                if let Some(root) =
                    checkpointer.rebuild(table, &old, &table_changes, long, &mut wrote)?
                {
                    roots.insert(table, root);
                }
                written.insert(table, wrote);
                crash_point::reached("table-copied");
            }
            let finished = checkpointer.finish(roots.clone(), &[])?;
            let tree = self.install(
                &mut durable,
                roots,
                finished,
                &job,
                Stage::Whole { clean: false },
            )?;
            copy = Some((Arc::clone(&tree), written));
            drop(durable);
            drop(old);
            if froze {
                self.publish_checkpoint(&job, tree);
            } else {
                self.publish_tree(tree);
            }
            crash_point::reached("compacted");
            pass += 1;
        }
        if let Some(job) = frozen {
            let tree = self.write_checkpoint(&job, false)?;
            self.publish_checkpoint(&job, tree);
        }
        if copied > 0 {
            self.wait_for_others_to_adopt();
        }
        let mut durable = lock(&self.durable);
        self.trim(&mut durable)?;
        drop(durable);
        if copied == 2 {
            self.compacted_bytes
                .store(self.pages.file_bytes()?, Ordering::Relaxed);
        }
        Ok(())
    }

    fn close(&self) {
        if lock(&self.opening).is_some() {
            return;
        }
        if let Some(session) = &self.session
            && !self.read_only
            && !session.leave_last().unwrap_or(false)
        {
            self.wait_for_checkpoint();
            self.left_to_session.store(true, Ordering::Release);
            return;
        }
        let writer = match self.writer.try_lock() {
            Ok(writer) => writer,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return self.leave_the_log_to_a_leaked_writer(),
        };
        self.wait_for_checkpoint();
        if self.is_poisoned() {
            return;
        }
        let mut writing = Writing {
            writer,
            session: None,
            thread: None,
        };
        if let Some(session) = &self.session {
            let caught_up = session.lock_write().and_then(|()| {
                writing.session = Some(session);
                self.catch_up_writer(&mut writing)
            });
            if let Err(error) = caught_up {
                return self.poison_with(&error);
            }
        }
        let writer = &mut *writing;
        let keep = writer.wal.as_ref().map_or(u64::MAX, |wal| {
            let keep = self.retained_from(wal, wal.last_sequence() + 1);
            self.log_first.store(keep, Ordering::Relaxed);
            keep
        });
        let Some(job) = self.freeze(writer, true) else {
            return;
        };
        self.run_checkpoint(job, true);
        if self.is_poisoned() {
            return;
        }
        let unfinished = {
            let durable = lock(&self.durable);
            !durable.header.clean || self.can_move_down(&durable)
        };
        if unfinished && let Some(job) = self.freeze(writer, true) {
            self.run_checkpoint(job, true);
            if self.is_poisoned() {
                return;
            }
        }
        if let Some(wal) = writer.wal.take() {
            let _ = wal.close_keeping(keep);
        }
        self.keep_droppable();
    }
}

impl<F: FileSystem + 'static> Shared<F> {
    fn leave_the_log_to_a_leaked_writer(&self) {}
}

// ast-grep-ignore
// At least the blocks that `changes` take once written: the memory a memtable of `bytes` holds, which counts each version beyond what a page keeps of it, and each long value's run whole, rounded up to blocks.
fn blocks_of(bytes: u64, changes: &BTreeMap<TableId, Vec<(Bytes, Slot)>>) -> u64 {
    let runs: u64 = changes
        .values()
        .flatten()
        .filter_map(|(_, slot)| slot.as_ref())
        .filter(|value| value.len() > crate::engine::node::INLINE_VALUE)
        .map(|value| (value.len() as u64).div_ceil(BLOCK as u64))
        .sum();
    bytes.div_ceil(BLOCK as u64) + runs
}

fn live_blocks(extents: &ExtentTable) -> u64 {
    extents
        .entries
        .values()
        .map(|entry| u64::from(entry.live()))
        .sum()
}

struct EndCheckpointOnDrop<'a, F: FileSystem + 'static> {
    shared: &'a Shared<F>,
    completed: bool,
}

impl<F: FileSystem + 'static> Drop for EndCheckpointOnDrop<'_, F> {
    fn drop(&mut self) {
        if !self.completed {
            self.shared.poison();
        }
        self.shared.end_checkpoint();
    }
}

impl<F: FileSystem + 'static> Drop for Engine<F> {
    fn drop(&mut self) {
        self.stop_checkpoints();
        self.shared.close();
    }
}

/// A durable checkpoint that [`Engine::pin`] keeps whole: its header, written as a clean one,
/// and its extent table.
#[derive(Debug)]
pub(crate) struct Pinned<'a, F: FileSystem + 'static> {
    engine: &'a Engine<F>,
    id: u64,
    pub(crate) epoch: EpochId,
    pub(crate) header: Header,
    pub(crate) extents: ExtentTable,
}

impl<F: FileSystem + 'static> Pinned<'_, F> {
    /// Fills `buffer` with the file's blocks from block `first` on, as they are on disk.
    /// Fails once the pin outlived the engine's limit and was released, since its blocks may
    /// then hold newer pages.
    pub(crate) fn read(&self, first: u64, buffer: &mut [u8]) -> Result<(), EngineError> {
        let _held = self.hold()?;
        self.engine.shared.pages.read_blocks(first, buffer)
    }

    /// The pinned tree, which keeps its blocks while it is held, or a failure once the pin was
    /// released.
    pub(crate) fn hold(&self) -> Result<Arc<Tree>, EngineError> {
        let shared = &*self.engine.shared;
        let held = lock(&shared.retention)
            .pins
            .get(&self.id)
            .map(|pin| Arc::clone(&pin.tree));
        held.ok_or_else(|| {
            EngineError::Storage(StorageError::of_kind(
                ErrorKind::SnapshotExpired,
                io::Error::other(format!(
                    "the snapshot outlived its limit of {:?} and was released",
                    shared.options.pin_limit
                )),
            ))
        })
    }
}

// ast-grep-ignore
// The log after a snapshot that a catch-up holds while it reads, until it is dropped.
struct ReadingHeld<'a, F: FileSystem + 'static> {
    shared: &'a Shared<F>,
}

impl<F: FileSystem + 'static> Drop for ReadingHeld<'_, F> {
    fn drop(&mut self) {
        lock(&self.shared.retention).reading = None;
        self.shared.publish_pins();
        self.shared.reconsider_retention();
    }
}

impl<F: FileSystem + 'static> Drop for Pinned<'_, F> {
    fn drop(&mut self) {
        lock(&self.engine.shared.retention).pins.remove(&self.id);
        self.engine.shared.publish_pins();
        self.engine.shared.reconsider_retention();
    }
}

#[derive(Debug)]
pub(crate) struct EngineRead<'a, F: FileSystem + 'static> {
    engine: &'a Engine<F>,
    view: View,
}

impl<F: FileSystem + 'static> EngineRead<'_, F> {
    fn read_position(&self) -> Option<u64> {
        Some(self.view.snapshot)
    }
}

impl<F: FileSystem + 'static> EngineWrite<'_, F> {
    fn read_position(&self) -> Option<u64> {
        None
    }
}

impl<F: FileSystem + 'static> Drop for EngineRead<'_, F> {
    fn drop(&mut self) {
        self.engine.deregister(self.view.snapshot);
    }
}

/// The one write transaction of an [`Engine`], which holds the writer lock while it lives.
#[derive(Debug)]
pub(crate) struct EngineWrite<'a, F: FileSystem + 'static> {
    engine: &'a Engine<F>,
    writer: Writing<'a, F>,
    staged: Staged,
}

impl<F: FileSystem + 'static> Storage for Engine<F> {
    type Read<'a>
        = EngineRead<'a, F>
    where
        Self: 'a;
    type Write<'a>
        = EngineWrite<'a, F>
    where
        Self: 'a;

    fn begin_read(&self) -> Result<EngineRead<'_, F>, StorageError> {
        Ok(EngineRead {
            engine: self,
            view: self.register(),
        })
    }

    fn begin_write(&self) -> Result<EngineWrite<'_, F>, StorageError> {
        self.writable("write")?;
        let writer = self.lock_writer()?;
        if self.shared.is_poisoned() {
            return Err(self.shared.refusal().into());
        }
        let view = lock(&self.shared.published).view.clone();
        Ok(EngineWrite {
            engine: self,
            writer,
            staged: Staged::new(view),
        })
    }

    fn write_copy(
        snapshot: &EngineRead<'_, F>,
        path: &std::path::Path,
    ) -> Result<(), StorageError> {
        super::any_fs::write_copy(snapshot, path)
    }

    fn checkpoint(&self) -> Result<(), StorageError> {
        Ok(Engine::checkpoint_keeping_log(self)?)
    }

    fn is_behind(&self) -> bool {
        Engine::is_behind(self)
    }

    fn shared_role_takes_writes(&self) -> Option<bool> {
        self.shared
            .session
            .as_ref()
            .filter(|_| !self.shared.read_only)
            .map(|_| self.shared.accepts_writes())
    }

    fn catch_up(&self) -> Result<(), StorageError> {
        Ok(Engine::catch_up(self)?)
    }

    fn position(&self) -> Option<u64> {
        Some(lock(&self.shared.published).view.snapshot)
    }

    fn follow_epoch(&self) -> u64 {
        Engine::follow_epoch(self)
    }

    fn with_follow_held<R>(&self, run: impl FnOnce() -> R) -> R {
        Engine::with_follow_held(self, run)
    }
}

impl<F: FileSystem + 'static> Maintenance for Engine<F> {
    fn compact(&self) -> Result<(), StorageError> {
        Ok(Engine::compact(self)?)
    }

    fn stats(&self) -> Result<StorageStats, StorageError> {
        let shared = &*self.shared;
        let file_bytes = shared.pages.file_bytes()?;
        let (live_extents, live_blocks) = {
            let durable = lock(&shared.durable);
            let entries = &durable.extents.entries;
            let live = entries
                .values()
                .map(|entry| u64::from(entry.live()))
                .sum::<u64>();
            (entries.len() as u64, live)
        };
        let slots = (file_bytes / BLOCK as u64)
            .saturating_sub(2)
            .div_ceil(EXTENT_BLOCKS.into());
        let (cache_hits, cache_misses) = shared.pages.cache_hits_and_misses();
        Ok(StorageStats {
            file_bytes,
            live_bytes: live_blocks * BLOCK as u64,
            live_extents,
            free_extents: slots.saturating_sub(live_extents),
            wal_bytes: shared.wal_bytes.load(Ordering::Relaxed),
            cache_hits,
            cache_misses,
            held_bytes: shared.held_blocks() * BLOCK as u64,
        })
    }

    fn check(&self) -> Result<(), StorageError> {
        Engine::check(self)?;
        Ok(())
    }
}

fn prefix_bounds(prefix: &[u8]) -> (Bound<&[u8]>, Option<Vec<u8>>) {
    (Bound::Included(prefix), prefix_end(prefix))
}

fn end_bound(end: &Option<Vec<u8>>) -> Bound<&[u8]> {
    match end {
        Some(end) => Bound::Excluded(end),
        None => Bound::Unbounded,
    }
}

type Bounds<'a> = (Bound<&'a [u8]>, Bound<&'a [u8]>);

trait Reads {
    fn lookup<T>(
        &self,
        table: TableId,
        key: &[u8],
        read: impl FnOnce(&[u8]) -> T,
    ) -> Result<Option<T>, EngineError>;

    fn walk<E: From<StorageError>>(
        &self,
        table: TableId,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        visit: Visit<'_, E>,
    ) -> Result<(), E>;

    fn load(&self, blob: &BlobRef, access: Access) -> Result<Arc<[u8]>, EngineError>;
}

impl<F: FileSystem + 'static> Reads for EngineRead<'_, F> {
    fn lookup<T>(
        &self,
        table: TableId,
        key: &[u8],
        read: impl FnOnce(&[u8]) -> T,
    ) -> Result<Option<T>, EngineError> {
        self.view.get_with(table, key, read)
    }

    fn walk<E: From<StorageError>>(
        &self,
        table: TableId,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        visit: Visit<'_, E>,
    ) -> Result<(), E> {
        self.view.scan(table, start, end, visit)
    }

    fn load(&self, blob: &BlobRef, access: Access) -> Result<Arc<[u8]>, EngineError> {
        self.view.load(blob, access)
    }
}

impl<F: FileSystem + 'static> Reads for EngineWrite<'_, F> {
    fn lookup<T>(
        &self,
        table: TableId,
        key: &[u8],
        read: impl FnOnce(&[u8]) -> T,
    ) -> Result<Option<T>, EngineError> {
        self.staged.get_with(table, key, read)
    }

    fn walk<E: From<StorageError>>(
        &self,
        table: TableId,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        visit: Visit<'_, E>,
    ) -> Result<(), E> {
        self.staged.scan(table, start, end, visit)
    }

    fn load(&self, blob: &BlobRef, access: Access) -> Result<Arc<[u8]>, EngineError> {
        self.staged.view.load(blob, access)
    }
}

fn walk_values<R: Reads, E: From<StorageError>>(
    reads: &R,
    table: Table,
    (start, end): Bounds<'_>,
    mut visit: impl FnMut(&[u8], &[u8]) -> Result<(), E>,
) -> Result<(), E> {
    let mut loaded = 0;
    reads.walk(
        TableId::of(table),
        start,
        end,
        &mut |key, value| match value {
            CellValue::Inline(value) => visit(key, value),
            CellValue::External(blob) => {
                let access = Access::of_scan(&mut loaded, blob.length as usize);
                visit(key, &reads.load(&blob, access).map_err(StorageError::from)?)
            }
        },
    )
}

fn walk_peeks<R: Reads, E: From<StorageError>>(
    reads: &R,
    table: Table,
    (start, end): Bounds<'_>,
    mut visit: impl FnMut(&[u8], Peek<'_>) -> Result<(), E>,
) -> Result<(), E> {
    reads.walk(
        TableId::of(table),
        start,
        end,
        &mut |key, value| match value {
            CellValue::Inline(value) => visit(key, Peek::Bytes(value)),
            CellValue::External(blob) => match usize::try_from(blob.length) {
                Ok(length) => visit(key, Peek::Apart(length)),
                Err(_) => Err(StorageError::from(EngineError::TooLarge).into()),
            },
        },
    )
}

fn collect<R: Reads>(
    reads: &R,
    table: Table,
    bounds: Bounds<'_>,
) -> Result<Vec<Entry>, StorageError> {
    let mut entries = Vec::new();
    walk_values(reads, table, bounds, |key, value| {
        entries.push((key.to_vec(), value.to_vec()));
        Ok::<(), StorageError>(())
    })?;
    Ok(entries)
}

fn get<R: Reads>(reads: &R, table: Table, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
    Ok(reads.lookup(TableId::of(table), key, <[u8]>::to_vec)?)
}

fn get_with<R: Reads, T, E: From<StorageError>>(
    reads: &R,
    table: Table,
    key: &[u8],
    read: impl FnOnce(&[u8]) -> Result<T, E>,
) -> Result<Option<T>, E> {
    reads
        .lookup(TableId::of(table), key, read)
        .map_err(StorageError::from)?
        .transpose()
}

macro_rules! read_transaction {
    ($type:ident, $sees_only_committed:literal) => {
        impl<F: FileSystem + 'static> ReadTransaction for $type<'_, F> {
            const SEES_ONLY_COMMITTED: bool = $sees_only_committed;

            fn get(&self, table: Table, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
                get(self, table, key)
            }

            fn position(&self) -> Option<u64> {
                self.read_position()
            }

            fn scan_prefix(&self, table: Table, prefix: &[u8]) -> Result<Vec<Entry>, StorageError> {
                let (start, end) = prefix_bounds(prefix);
                collect(self, table, (start, end_bound(&end)))
            }

            #[cfg(test)]
            fn scan_range(
                &self,
                table: Table,
                start: &[u8],
                end: &[u8],
            ) -> Result<Vec<Entry>, StorageError> {
                if start >= end {
                    return Ok(Vec::new());
                }
                collect(self, table, (Bound::Included(start), Bound::Excluded(end)))
            }

            fn get_with<R, E: From<StorageError>>(
                &self,
                table: Table,
                key: &[u8],
                read: impl FnOnce(&[u8]) -> Result<R, E>,
            ) -> Result<Option<R>, E> {
                get_with(self, table, key, read)
            }

            fn visit_prefix<E: From<StorageError>>(
                &self,
                table: Table,
                prefix: &[u8],
                visit: impl FnMut(&[u8], &[u8]) -> Result<(), E>,
            ) -> Result<(), E> {
                let (start, end) = prefix_bounds(prefix);
                walk_values(self, table, (start, end_bound(&end)), visit)
            }

            fn visit_range<E: From<StorageError>>(
                &self,
                table: Table,
                start: &[u8],
                end: &[u8],
                visit: impl FnMut(&[u8], &[u8]) -> Result<(), E>,
            ) -> Result<(), E> {
                if start >= end {
                    return Ok(());
                }
                let bounds = (Bound::Included(start), Bound::Excluded(end));
                walk_values(self, table, bounds, visit)
            }

            fn visit_prefix_peek<E: From<StorageError>>(
                &self,
                table: Table,
                prefix: &[u8],
                visit: impl FnMut(&[u8], Peek<'_>) -> Result<(), E>,
            ) -> Result<(), E> {
                let (start, end) = prefix_bounds(prefix);
                walk_peeks(self, table, (start, end_bound(&end)), visit)
            }

            fn visit_range_peek<E: From<StorageError>>(
                &self,
                table: Table,
                start: &[u8],
                end: &[u8],
                visit: impl FnMut(&[u8], Peek<'_>) -> Result<(), E>,
            ) -> Result<(), E> {
                if start >= end {
                    return Ok(());
                }
                let bounds = (Bound::Included(start), Bound::Excluded(end));
                walk_peeks(self, table, bounds, visit)
            }
        }
    };
}

read_transaction!(EngineRead, true);
read_transaction!(EngineWrite, false);

impl<F: FileSystem + 'static> WriteTransaction for EngineWrite<'_, F> {
    fn put(&mut self, table: Table, key: &[u8], value: &[u8]) -> Result<(), StorageError> {
        self.staged.put(TableId::of(table), key, value);
        Ok(())
    }

    fn delete(&mut self, table: Table, key: &[u8]) -> Result<(), StorageError> {
        self.staged.delete(TableId::of(table), key);
        Ok(())
    }

    fn delete_range(&mut self, table: Table, start: &[u8], end: &[u8]) -> Result<(), StorageError> {
        Ok(self.staged.delete_range(TableId::of(table), start, end)?)
    }

    fn commit(self) -> Result<(), StorageError> {
        self.commit_at().map(|_| ())
    }

    fn commit_at(self) -> Result<Option<u64>, StorageError> {
        let Self {
            engine,
            mut writer,
            staged,
        } = self;
        Ok(Some(engine.commit(&mut writer, staged)?))
    }

    fn rollback(self) -> Result<(), StorageError> {
        Ok(())
    }
}

fn stage_record(staged: &mut Staged, lsn: u64, term: u64, body: Body) -> Result<(), EngineError> {
    match body {
        Body::Batch(ops) => {
            for op in ops {
                staged.replay(op)?;
            }
        }
        Body::Config {
            writer_id,
            incarnation,
            step,
        } => {
            let table = TableId::of(Table::ReplicationHistory);
            let key = term.to_be_bytes();
            let epoch = match step {
                Step::Begin => Epoch {
                    term,
                    writer_id,
                    start_lsn: lsn,
                    incarnation,
                    ended_lsn: 0,
                },
                Step::StepDown => {
                    let held = staged
                        .get_with(table, &key, |value| replica::decode_epoch(&key, value))?
                        .transpose()?;
                    match held {
                        Some(epoch)
                            if epoch.writer_id == writer_id
                                && (epoch.ended_lsn == 0 || epoch.ended_lsn == lsn) =>
                        {
                            Epoch {
                                ended_lsn: lsn,
                                ..epoch
                            }
                        }
                        _ => {
                            return Err(EngineError::corrupt(
                                "a writer stepped down from a term it does not hold",
                            ));
                        }
                    }
                }
            };
            let (key, value) = replica::history_entry(&epoch);
            staged.put(table, &key, &value);
        }
        Body::Checkpoint { .. } => {}
    }
    Ok(())
}

#[path = "replica.rs"]
pub(crate) mod replica;

pub(crate) use replica::Epoch;
pub(crate) use replica::Role;
pub(crate) use replica::different;
pub(crate) use replica::epoch_at;
pub(crate) use replica::fork_lsn;

#[cfg(test)]
#[path = "store.test.rs"]
mod tests;

/// Holds [`SideLock::Import`](super::session::SideLock::Import) for the import that
/// [`Engine::importing`] began, and releases it when dropped.
pub(crate) struct Importing<'e> {
    end: Option<Box<dyn FnOnce() + 'e>>,
}

impl Drop for Importing<'_> {
    fn drop(&mut self) {
        if let Some(end) = self.end.take() {
            end();
        }
    }
}
