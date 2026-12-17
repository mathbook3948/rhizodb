use std::collections::BTreeMap;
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
use super::changes::EpochId;
use super::check;
use super::check::CheckReport;
use super::crash_point;
use super::error::EngineError;
use super::extent::Blocks;
use super::extent::ExtentTable;
use super::header;
use super::header::Header;
use super::header::PEER_LIMIT;
use super::header::Replication;
use super::header::Retained;
use super::layout::BLOCK;
use super::layout::EXTENT_BLOCKS;
use super::layout::ExtentId;
use super::layout::TableId;
use super::memtable::Bytes;
use super::memtable::Memtable;
use super::memtable::Slot;
use super::node::CellValue;
use super::pages::Pages;
use super::session::ReplicationRecord;
use super::session::RoleWord;
use super::session::Session;
use super::session::Tail;
use super::staged::Staged;
use super::staged::StagedOp;
use super::tree::Tree;
use super::view::Layers;
use super::view::View;
use super::view::Visit;
use super::view::prefix_end;
use super::wal::Detached;
use super::wal::TornTail;
use super::wal::Wal;
use super::wal_format::Body;
use super::wal_format::RECORD_LIMIT;
use super::wal_format::Step;
use super::wal_format::chain_after;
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

mod checkpointing;
mod follow;
mod open;

use checkpointing::EndCheckpointOnDrop;
pub(crate) use open::create_database_if_missing;
pub(crate) use open::load;
pub(crate) use open::open_or_create_staging;
use open::outrun;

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

/// A random id for a new database file or a newly installed copy, which tells the writer that
/// began a term from a copy of it.
pub(crate) fn new_incarnation() -> u128 {
    (u128::from(random_u64()) << 64) | u128::from(random_u64())
}

pub(crate) fn staging_name(name: &str) -> String {
    format!(".{name}.creating")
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

const RETIRED_POLL: Duration = Duration::from_millis(50);

impl<F: FileSystem + 'static> Engine<F> {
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

    #[cfg(not(test))]
    fn now(&self) -> Instant {
        Instant::now()
    }

    #[cfg(test)]
    fn now(&self) -> Instant {
        Instant::now() + *lock(&self.clock_ahead)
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
