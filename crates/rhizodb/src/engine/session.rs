use std::fmt;
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
#[cfg(not(rhizodb_loom))]
use std::sync::atomic::fence;
use std::thread;
use std::time::Duration;

#[cfg(rhizodb_loom)]
use loom::sync::atomic::fence;
use rhizodb_shm::Lock;

use super::block_file::BlockFile;
use super::block_file::FileSystem;
use super::error::EngineError;
use super::header::FORMAT_MINOR;
use super::header::Header;
use super::header::PEER_LIMIT;
use super::layout::BLOCK;
use super::store::replica::Role;
use crate::error::ErrorKind;
use crate::storage::StorageError;

/// The words of a side file that every process of a session maps.
pub(crate) const WORDS: usize = 4096;

/// How many processes a session holds at once.
pub(crate) const SLOTS: usize = 128;

const SLOT_WORDS: usize = 4;
const SLOT_BASE: usize = WORDS - SLOTS * SLOT_WORDS;
const MAGIC: u64 = u64::from_le_bytes(*b"rhizoshm");
const LAYOUT: u64 = 5;

const TAIL_WORDS: usize = 8;

const HEADER: Record = Record {
    version: Field::HeaderVersion,
    base: 16,
    len: BLOCK / 8,
};

const TAIL: Record = Record {
    version: Field::TailVersion,
    base: HEADER.end(),
    len: TAIL_WORDS,
};

const REPLICATION_WORDS: usize = 4;

const REPLICATION: Record = Record {
    version: Field::ReplicationVersion,
    base: TAIL.end(),
    len: REPLICATION_WORDS,
};

const PEER_ID_WORDS: usize = 8;
const PEER_WORDS: usize = PEER_ID_WORDS + 2;

const PEERS: Record = Record {
    version: Field::PeersVersion,
    base: REPLICATION.end(),
    len: 1 + PEER_LIMIT * PEER_WORDS,
};

// ast-grep-ignore
// A count that every process raises when the log it held for others may go, read by each writer before it releases the log.
const RELEASES: usize = PEERS.end();

const _: () = assert!(RELEASES < SLOT_BASE);
const _: () = assert!((Field::PeersVersion as usize) < HEADER.base);

// ast-grep-ignore
// Far past any growth of the mapped words, since Windows refuses writes to bytes a lock covers.
const LOCKS_FROM: u64 = 1 << 40;

#[derive(Clone, Copy, Debug)]
enum Field {
    Magic,
    Layout,
    Minor,
    Build,
    DatabaseLow,
    DatabaseHigh,
    FileVolume,
    FileLow,
    FileHigh,
    HeaderVersion,
    LogEnd,
    TailVersion,
    Role,
    ObservedTerm,
    ReplicationVersion,
    PeersVersion,
}

impl Field {
    const IDENTITY: [Field; 8] = [
        Field::Layout,
        Field::Minor,
        Field::Build,
        Field::DatabaseLow,
        Field::DatabaseHigh,
        Field::FileVolume,
        Field::FileLow,
        Field::FileHigh,
    ];

    fn index(self) -> usize {
        self as usize
    }
}

/// A lock of a session, each on a byte of the side file past its mapped words.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SideLock {
    /// Held by an open while it elects the session's first process, and by the first process
    /// until it is ready, so that no two opens both take themselves for the first.
    Gate,
    /// Held shared by every process of the session, and exclusively by its first process while
    /// it gets ready.
    Session,
    /// Held exclusively by the process that writes the session's log and checkpoints.
    Write,
    /// Held exclusively by a process while it writes a checkpoint or any other header.
    Checkpoint,
    /// Held exclusively by a process while it writes the acknowledged peers, and never while it
    /// waits for another lock.
    Peers,
    /// Held exclusively by a process while it imports a dump, so an open that finds an unfinished
    /// import's mark tells a live import from one whose process died.
    Import,
    /// Held exclusively by a process while its slot is in use.
    Slot(usize),
}

impl SideLock {
    /// The byte of the side file that the lock covers.
    pub(crate) fn offset(self) -> u64 {
        LOCKS_FROM
            + match self {
                SideLock::Gate => 0,
                SideLock::Session => 1,
                SideLock::Write => 2,
                SideLock::Checkpoint => 3,
                SideLock::Peers => 4,
                SideLock::Import => 5,
                SideLock::Slot(slot) => 64 + slot as u64,
            }
    }
}

/// The side file of a session as one process holds it: its locks, and the mapping of its words
/// once [`SideFile::map`] made one.
pub(crate) trait SideFile: Send + Sync + fmt::Debug {
    /// Takes `kind` of `at`, waiting while another process keeps it out.
    fn lock(&self, at: SideLock, kind: Lock) -> io::Result<()>;
    /// Takes `kind` of `at` without waiting, and returns whether it got it.
    fn try_lock(&self, at: SideLock, kind: Lock) -> io::Result<bool>;
    fn unlock(&self, at: SideLock) -> io::Result<()>;
    /// Turns the exclusive lock this process holds of `at` into a shared one with no moment
    /// at which it holds neither.
    fn downgrade(&self, at: SideLock) -> io::Result<()>;
    /// Turns the shared lock this process holds of `at` into an exclusive one when no other
    /// process holds it, and otherwise keeps the shared lock. Where the operating system has no
    /// atomic upgrade, the caller must hold [`SideLock::Gate`], so no other open takes `at` in
    /// between.
    fn try_upgrade(&self, at: SideLock) -> io::Result<bool>;
    /// Maps the side file's words, growing the file to hold them first when `grow` is true, and
    /// fails without mapping when the file is too short for them.
    fn map(&self, grow: bool) -> io::Result<Box<dyn SideWords>>;
    /// Whether the path this side file was opened by still names it, which it does not once the
    /// last process of a session removed it.
    fn is_named(&self) -> io::Result<bool>;
    /// Removes the side file's name, while this process holds the gate and the session lock
    /// exclusively.
    fn unlink(&self) -> io::Result<()>;
}

/// A word of the side file, which a build made with `--cfg rhizodb_loom` models with loom's atomics
/// so its models explore the orders the session's stores and fences may take.
#[cfg(not(rhizodb_loom))]
pub(crate) type Word = AtomicU64;

/// A word of the side file, which a build made with `--cfg rhizodb_loom` models with loom's atomics
/// so its models explore the orders the session's stores and fences may take.
#[cfg(rhizodb_loom)]
pub(crate) type Word = loom::sync::atomic::AtomicU64;

/// The mapped words of a side file.
pub(crate) trait SideWords: Send + Sync + fmt::Debug {
    /// The word at `index`, below [`WORDS`].
    fn word(&self, index: usize) -> &Word;
}

/// What a session's processes must agree on: the side file's layout, this build's engine and
/// graph formats, and the database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    /// The graph format and tokenizer of this build, hashed into one word.
    pub(crate) build: u64,
    pub(crate) database_id: u128,
    /// The database file's volume and file id, so two side files of one file reached through
    /// two paths never hold two sessions.
    pub(crate) file: (u64, u128),
}

impl Identity {
    fn words(self) -> [u64; 8] {
        [
            LAYOUT,
            u64::from(FORMAT_MINOR),
            self.build,
            self.database_id as u64,
            (self.database_id >> 64) as u64,
            self.file.0,
            self.file.1 as u64,
            (self.file.1 >> 64) as u64,
        ]
    }
}

/// The side file's name beside the database file `name`.
pub(crate) fn side_name(name: &str) -> String {
    format!("{name}-shm")
}

/// An open that elected itself or joined, before it read the database file, which gives up
/// its locks when dropped before [`Elected::finish`], and as the first process also removes the
/// side file, since no process of the session can be using it.
#[derive(Debug)]
pub(crate) struct Elected(Option<Held>);

#[derive(Debug)]
struct Held {
    side: Box<dyn SideFile>,
    words: Box<dyn SideWords>,
    first: bool,
    writing: bool,
}

/// How an open that may take part in a session goes on.
#[derive(Debug)]
pub(crate) enum Joined {
    /// It is a process of a session, as its first process or not.
    Session(Elected),
    /// No session can hold the file here, so it opens alone as a phase 1 read-only open, and
    /// fails when `recheck` and a side file appeared once it holds its shared lock.
    Alone { recheck: bool },
    /// The directory refuses this user a new side file, so no session starts from here: a
    /// read-only open opens alone as with `Alone { recheck: true }`, since a user the directory
    /// takes it from may start one meanwhile, and an open that writes cannot share the file.
    SideRefused,
}

fn already_open(message: &'static str) -> EngineError {
    io::Error::new(io::ErrorKind::WouldBlock, message).into()
}

fn being_removed(error: &io::Error) -> bool {
    cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied
}

const OPEN_TRIES: usize = 200;

#[cfg(test)]
thread_local! {
    static MISSING_SIDE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
/// Runs `step` once, on this thread, right after an open of this thread finds no side file,
/// so a test puts another process's first open between that look and the create that follows.
pub(crate) fn on_missing_side(step: impl FnOnce() + 'static) {
    MISSING_SIDE.with(|hook| *hook.borrow_mut() = Some(Box::new(step)));
}

fn missing_side() {
    #[cfg(test)]
    if let Some(step) = MISSING_SIDE.with(|hook| hook.borrow_mut().take()) {
        step();
    }
}

#[cfg(test)]
thread_local! {
    static CREATING_SIDE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
/// Runs `step` once, on this thread, right before an open of this thread creates the side
/// file, so a test puts another process's open between the moment an open decided to create
/// the side file and the moment it does.
pub(crate) fn on_creating_side(step: impl FnOnce() + 'static) {
    CREATING_SIDE.with(|hook| *hook.borrow_mut() = Some(Box::new(step)));
}

fn creating_side() {
    #[cfg(test)]
    if let Some(step) = CREATING_SIDE.with(|hook| hook.borrow_mut().take()) {
        step();
    }
}

// ast-grep-ignore
// A read-only mount or a file system without sessions may still show a file a writer elsewhere changes.
fn alone_unless_held(
    file: &impl BlockFile,
) -> Result<Result<Box<dyn SideFile>, Joined>, EngineError> {
    alone(file).map(Err)
}

fn alone(file: &impl BlockFile) -> Result<Joined, EngineError> {
    if file.held_elsewhere()? {
        return Err(already_open(
            "another process writes the database file or shares it in a session, which this \
             open cannot join from here",
        ));
    }
    Ok(Joined::Alone { recheck: false })
}

// ast-grep-ignore
// No open holds the database file while it creates the side file, so an open that finds no side file never meets a lock that a creator holds before its side file exists, and the only opens that hold the file with no side file beside it are those outside any session, which the first process's lock in join tells apart. On Windows a refused create may be a side file still being removed, which keeps its name until its last handle closes, so a refusal counts as the directory's only once a create without that name was refused twice, since a removal may end between the create and the look.
fn open_or_create<F: FileSystem>(
    fs: &F,
    name: &str,
    file: &F::File,
) -> Result<Result<Box<dyn SideFile>, Joined>, EngineError> {
    let mut create_refused = false;
    for _ in 0..OPEN_TRIES {
        match fs.open_side(name) {
            Ok(side) => return Ok(Ok(side)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => missing_side(),
            Err(error) if error.kind() == io::ErrorKind::ReadOnlyFilesystem => {
                return alone_unless_held(file);
            }
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                if fs.names()?.iter().any(|existing| existing == name) {
                    return Err(already_open(
                        "a -shm file lies beside the database file on a file system where this \
                         process cannot share it, so a session elsewhere may hold the file",
                    ));
                }
                return alone_unless_held(file);
            }
            Err(error) if being_removed(&error) => {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return Err(already_open(
                    "a multi-process session may hold the database file, and its -shm file \
                     cannot be opened for writing, since its permissions refuse this user",
                ));
            }
            Err(error) => return Err(error.into()),
        }
        creating_side();
        match fs.create_side(name) {
            Ok(side) => return Ok(Ok(side)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                match fs.remove_side(name) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => {
                        return Err(error.into());
                    }
                    _ => {}
                }
                return alone_unless_held(file);
            }
            Err(error)
                if being_removed(&error) && fs.names()?.iter().any(|existing| existing == name) =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) if being_removed(&error) && !create_refused => create_refused = true,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                return Ok(Err(Joined::SideRefused));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(already_open(
        "the -shm file of the database file kept being created and removed",
    ))
}

/// Opens the side file of the database file `name`, creating it when there is none, and elects
/// this open the session's first process or joins the session.
///
/// The first process holds `file` exclusively and the session's gate until
/// [`Elected::finish`], so no other open reads the file or joins while it gets ready. A first
/// process that finds `file` held removes the side file and opens alone as with
/// `Alone { recheck: true }`, since every process of a session holds the gate or a side file
/// the path names while it holds `file`, so the holder is an open outside any session.
pub(crate) fn join<F: FileSystem>(
    fs: &F,
    name: &str,
    file: &F::File,
) -> Result<Joined, EngineError> {
    for _ in 0..OPEN_TRIES {
        let side = match open_or_create(fs, &side_name(name), file)? {
            Ok(side) => side,
            Err(alone) => return Ok(alone),
        };
        side.lock(SideLock::Gate, Lock::Exclusive)?;
        if !side.is_named()? {
            side.unlock(SideLock::Gate)?;
            continue;
        }
        side.lock(SideLock::Session, Lock::Shared)?;
        let first = side.try_upgrade(SideLock::Session)?;
        if first {
            if let Err(error) = file.lock() {
                let removed = side.unlink();
                side.unlock(SideLock::Session)?;
                side.unlock(SideLock::Gate)?;
                removed?;
                if error.kind() == io::ErrorKind::WouldBlock {
                    return Ok(Joined::Alone { recheck: true });
                }
                return Err(error.into());
            }
        } else {
            side.unlock(SideLock::Gate)?;
        }
        let words = match side.map(first) {
            Ok(words) => words,
            Err(error) => {
                let removed = if first { side.unlink() } else { Ok(()) };
                if first {
                    side.unlock(SideLock::Gate)?;
                }
                side.unlock(SideLock::Session)?;
                if first {
                    file.unlock()?;
                }
                removed?;
                if first && error.kind() == io::ErrorKind::Unsupported {
                    return alone(file);
                }
                if !first && error.kind() == io::ErrorKind::InvalidInput {
                    return Err(already_open(
                        "the -shm file of the database file is shorter than this build maps, as \
                         a session of another build leaves it",
                    ));
                }
                return Err(error.into());
            }
        };
        if first {
            words.word(Field::Magic.index()).store(0, Ordering::SeqCst);
        }
        return Ok(Joined::Session(Elected(Some(Held {
            side,
            words,
            first,
            writing: false,
        }))));
    }
    Err(already_open(
        "the -shm file of the database file kept being removed while it was opened",
    ))
}

/// Removes the side file of the database file `name` that a crashed session left, for an open
/// that holds `name` exclusively and so takes part in no session.
///
/// It removes the side file only while it holds the side file's gate and session lock
/// exclusively, as the last process of a session does, since every process of a session holds
/// the session lock from its join to its close and a first process holds the gate until it is
/// ready, so a side file whose locks another process holds stays. It leaves the side file on a
/// file system that refuses sessions, where a session of another machine may hold it, and on any
/// failure, since an open that holds the file alone needs no side file.
pub(crate) fn remove_left_side<F: FileSystem>(fs: &F, name: &str) {
    let Ok(side) = fs.open_side(&side_name(name)) else {
        return;
    };
    super::crash_point::reached("left-side-opened");
    if !matches!(side.try_lock(SideLock::Gate, Lock::Exclusive), Ok(true)) {
        return;
    }
    if matches!(side.try_lock(SideLock::Session, Lock::Exclusive), Ok(true)) {
        if matches!(side.is_named(), Ok(true)) {
            let _ = side.unlink();
        }
        let _ = side.unlock(SideLock::Session);
    }
    let _ = side.unlock(SideLock::Gate);
}

impl Elected {
    /// Takes the session's write lock, waiting while another process writes, so the open reads
    /// the log's tail that no other process moves until it gives the lock up.
    pub(crate) fn lock_write(&mut self) -> Result<(), EngineError> {
        let held = self.0.as_mut().ok_or_else(ended)?;
        held.side.lock(SideLock::Write, Lock::Exclusive)?;
        held.writing = true;
        Ok(())
    }

    /// The end of the session's log that its last writer published, or `None` when no writer
    /// of the session has appended to it, so the log still needs a recovery.
    pub(crate) fn published_tail(&self) -> Option<Tail> {
        self.0.as_ref().and_then(|held| read_tail(&*held.words))
    }

    /// Whether this open is the session's first process.
    pub(crate) fn is_first(&self) -> bool {
        self.0.as_ref().is_some_and(|held| held.first)
    }

    /// The newest durable header that the session published, or `None` before any.
    pub(crate) fn published_header(&self) -> Result<Option<Header>, EngineError> {
        published_header(&*self.0.as_ref().ok_or_else(ended)?.words)
    }

    /// Ends the election once the open read the database file: the first process resets the
    /// side file for `identity` and lets others join, a later one checks that it agrees with
    /// the session, and either takes `file`'s session lock and a slot for a process whose tree
    /// is of `generation`, and marks `file` as a writer of that slot when it is open for writing.
    pub(crate) fn finish(
        mut self,
        file: &impl BlockFile,
        identity: Identity,
        generation: u64,
    ) -> Result<Session, EngineError> {
        let held = self.0.as_ref().ok_or_else(ended)?;
        let words = &*held.words;
        if held.first {
            reset(words, identity);
        } else {
            let magic = words.word(Field::Magic.index()).load(Ordering::SeqCst);
            let theirs =
                Field::IDENTITY.map(|field| words.word(field.index()).load(Ordering::SeqCst));
            let ours = identity.words();
            if magic != MAGIC || theirs != ours {
                return Err(already_open(
                    if magic != MAGIC || theirs[..3] != ours[..3] {
                        "a multi-process session of another build or layout holds the database file"
                    } else if theirs[..5] != ours[..5] {
                        "a multi-process session of another database holds the database file, such as one whose file a copy of another database overwrote"
                    } else {
                        "the -shm file of the database file belongs to a session of another file, such as one this path named before the file was replaced"
                    },
                ));
            }
        }
        file.lock_session(held.first)?;
        let slot = claim_slot(&*held.side, words, generation)?;
        let Held {
            side,
            words,
            first,
            writing,
        } = self.0.take().ok_or_else(ended)?;
        let session = Session {
            side,
            words,
            slot,
            getting_ready: AtomicBool::new(first),
            published: AtomicU64::new(u64::MAX),
            writing: AtomicBool::new(writing),
            checkpointing: AtomicBool::new(false),
            peering: AtomicBool::new(false),
            leaving: AtomicBool::new(false),
            importing: AtomicBool::new(false),
        };
        file.lock_writer_slot(slot)?;
        Ok(session)
    }
}

fn ended() -> EngineError {
    EngineError::corrupt("the open's election of the multi-process session already ended")
}

// ast-grep-ignore
// The first process holds the gate and the session lock exclusively from its election on, so no process of the session can be using the side file it removes.
impl Drop for Elected {
    fn drop(&mut self) {
        let Some(held) = self.0.take() else {
            return;
        };
        if held.writing {
            let _ = held.side.unlock(SideLock::Write);
        }
        if held.first {
            let _ = held.side.unlink();
        }
        let _ = held.side.unlock(SideLock::Session);
        if held.first {
            let _ = held.side.unlock(SideLock::Gate);
        }
    }
}

fn read_tail(words: &dyn SideWords) -> Option<Tail> {
    let mut read = [0; TAIL_WORDS];
    TAIL.read(words, &mut read).then_some(Tail {
        segment: read[0],
        end_block: read[1],
        next_lsn: read[2],
        chain: read[3],
        hlc: read[4],
    })
}

fn published_header(words: &dyn SideWords) -> Result<Option<Header>, EngineError> {
    let mut record = [0; BLOCK / 8];
    if !HEADER.read(words, &mut record) {
        return Ok(None);
    }
    let mut block = vec![0; BLOCK];
    for (bytes, word) in block.as_chunks_mut::<8>().0.iter_mut().zip(record) {
        *bytes = word.to_le_bytes();
    }
    Header::decode(&block).map(Some)
}

/// The end of the session's log, as the process that appended its last record left it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tail {
    /// The segment that holds the last record.
    pub(crate) segment: u64,
    /// The block of that segment after the last record.
    pub(crate) end_block: u64,
    /// The LSN the next record takes.
    pub(crate) next_lsn: u64,
    /// The chain hash after the last record.
    pub(crate) chain: u64,
    /// The hybrid logical clock of the last record.
    pub(crate) hlc: u64,
}

impl Tail {
    fn words(self) -> [u64; TAIL_WORDS] {
        [
            self.segment,
            self.end_block,
            self.next_lsn,
            self.chain,
            self.hlc,
            0,
            0,
            0,
        ]
    }
}

/// The replication state that a durable header records, as the session's writers last made
/// it durable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReplicationRecord {
    /// The highest term the session made durable.
    pub(crate) seen_term: u64,
    /// Whether the file follows another writer.
    pub(crate) replica: bool,
    /// The incarnation of the file.
    pub(crate) incarnation: u128,
}

impl ReplicationRecord {
    fn words(self) -> [u64; REPLICATION_WORDS] {
        [
            self.seen_term,
            u64::from(self.replica),
            self.incarnation as u64,
            (self.incarnation >> 64) as u64,
        ]
    }

    fn from_words(words: &[u64; REPLICATION_WORDS]) -> Self {
        Self {
            seen_term: words[0],
            replica: words[1] != 0,
            incarnation: u128::from(words[2]) | (u128::from(words[3]) << 64),
        }
    }
}

/// The replication role of a session, kept in one word beside a counter of the fences since
/// the session began, so a change made after a read of the word shows in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RoleWord(u64);

impl RoleWord {
    const WRITER: u64 = 1;
    const REPLICA: u64 = 2;
    const FENCED: u64 = 3;

    /// The word as it is stored.
    pub(crate) fn bits(self) -> u64 {
        self.0
    }

    /// The word stored as `bits`.
    pub(crate) fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// The word for `role` with no fence yet.
    pub(crate) fn new(role: Role) -> Self {
        Self(match role {
            Role::Writer => Self::WRITER,
            Role::Replica => Self::REPLICA,
            Role::Fenced => Self::FENCED,
        })
    }

    /// The role the word holds, or `None` before the session's first process set one.
    pub(crate) fn role(self) -> Option<Role> {
        match self.0 & 3 {
            Self::WRITER => Some(Role::Writer),
            Self::REPLICA => Some(Role::Replica),
            Self::FENCED => Some(Role::Fenced),
            _ => None,
        }
    }

    /// How many fences the word saw.
    #[cfg(test)]
    pub(crate) fn fences(self) -> u64 {
        self.0 >> 2
    }

    /// The word with `role` and the same count of fences. Only a fence invalidates a word read
    /// before it: a role change keeps the count, so a promote and a demote that bring a word
    /// back to the role it held compare equal to it, which is harmless since every role change
    /// but a fence decides under the session's write lock, and a demote fences first.
    pub(crate) fn with_role(self, role: Role) -> Self {
        Self((self.0 & !3) | Self::new(role).0)
    }

    /// The word after one more fence, which turns a writer fenced and keeps any other role.
    pub(crate) fn fenced(self) -> Self {
        let role = match self.role() {
            Some(Role::Writer) => Self::FENCED,
            _ => self.0 & 3,
        };
        Self((((self.0 >> 2) + 1) << 2) | role)
    }
}

// ast-grep-ignore
// Two copies, each behind its own sequence word, so a writer that dies mid-write leaves the other whole.
#[derive(Clone, Copy, Debug)]
struct Record {
    version: Field,
    base: usize,
    len: usize,
}

impl Record {
    const fn end(self) -> usize {
        self.base + 2 * (self.len + 1)
    }

    fn copy(self, version: u64) -> usize {
        self.base + (version % 2) as usize * (self.len + 1)
    }

    fn write(self, words: &dyn SideWords, data: &[u64]) {
        let version = words.word(self.version.index());
        let next = version.load(Ordering::Acquire) + 1;
        let at = self.copy(next);
        let sequence = words.word(at);
        let was = sequence.load(Ordering::Relaxed);
        let open = if was.is_multiple_of(2) {
            was + 1
        } else {
            was + 2
        };
        sequence.store(open, Ordering::Relaxed);
        fence(Ordering::Release);
        for (index, value) in data.iter().take(self.len).enumerate() {
            words.word(at + 1 + index).store(*value, Ordering::Relaxed);
        }
        sequence.store(open + 1, Ordering::Release);
        version.store(next, Ordering::Release);
    }

    fn read(self, words: &dyn SideWords, out: &mut [u64]) -> bool {
        loop {
            let version = words.word(self.version.index()).load(Ordering::Acquire);
            if version == 0 {
                return false;
            }
            let at = self.copy(version);
            let sequence = words.word(at);
            let before = sequence.load(Ordering::Acquire);
            if before % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }
            for (index, value) in out.iter_mut().take(self.len).enumerate() {
                *value = words.word(at + 1 + index).load(Ordering::Relaxed);
            }
            fence(Ordering::Acquire);
            if sequence.load(Ordering::Relaxed) == before
                && words.word(self.version.index()).load(Ordering::Relaxed) == version
            {
                return true;
            }
        }
    }
}

fn reset(words: &dyn SideWords, identity: Identity) {
    for index in 1..WORDS {
        words.word(index).store(0, Ordering::Relaxed);
    }
    for (field, value) in Field::IDENTITY.iter().zip(identity.words()) {
        words.word(field.index()).store(value, Ordering::Relaxed);
    }
    words
        .word(Field::Magic.index())
        .store(MAGIC, Ordering::SeqCst);
}

fn claim_slot(
    side: &dyn SideFile,
    words: &dyn SideWords,
    generation: u64,
) -> Result<usize, EngineError> {
    for slot in 0..SLOTS {
        if side.try_lock(SideLock::Slot(slot), Lock::Exclusive)? {
            words
                .word(SLOT_BASE + slot * SLOT_WORDS + 1)
                .store(0, Ordering::SeqCst);
            words
                .word(SLOT_BASE + slot * SLOT_WORDS + 2)
                .store(generation, Ordering::SeqCst);
            words
                .word(SLOT_BASE + slot * SLOT_WORDS + 3)
                .store(0, Ordering::SeqCst);
            words
                .word(SLOT_BASE + slot * SLOT_WORDS)
                .store(generation, Ordering::SeqCst);
            return Ok(slot);
        }
    }
    Err(EngineError::Storage(StorageError::of_kind(
        ErrorKind::TooManyProcesses,
        io::Error::other("every slot of the multi-process session is in use"),
    )))
}

/// This process's part in a session: the side file, its words, and the slot it holds, which it
/// gives up when dropped.
#[derive(Debug)]
pub(crate) struct Session {
    side: Box<dyn SideFile>,
    words: Box<dyn SideWords>,
    slot: usize,
    getting_ready: AtomicBool,
    published: AtomicU64,
    writing: AtomicBool,
    checkpointing: AtomicBool,
    peering: AtomicBool,
    leaving: AtomicBool,
    importing: AtomicBool,
}

impl Session {
    /// Lets other opens join, once the first process published what they read. It does
    /// nothing in a process that joined.
    pub(crate) fn ready(&self) -> Result<(), EngineError> {
        if self.getting_ready.swap(false, Ordering::SeqCst) {
            self.side.downgrade(SideLock::Session)?;
            self.side.unlock(SideLock::Gate)?;
        }
        Ok(())
    }

    /// Whether this process is the last of its session, in which case it holds the session lock
    /// exclusively and the gate from here on, until it drops, so that it closes as a process
    /// alone does. A process that is not the last holds its shared lock as before.
    ///
    /// The last process keeps the gate rather than taking it again once it closed, since an
    /// open waits for the session lock while it holds the gate, so a closer that held the session
    /// lock exclusively and then waited for the gate would wait for that open forever.
    pub(crate) fn leave_last(&self) -> Result<bool, EngineError> {
        if self.getting_ready.load(Ordering::SeqCst) {
            return Ok(true);
        }
        self.side.lock(SideLock::Gate, Lock::Exclusive)?;
        match self.side.try_upgrade(SideLock::Session) {
            Ok(true) => {
                self.leaving.store(true, Ordering::SeqCst);
                Ok(true)
            }
            last => {
                self.side.unlock(SideLock::Gate)?;
                Ok(last?)
            }
        }
    }

    /// Takes the session's write lock, waiting while another process holds it or imports a dump,
    /// since an import gives the lock up between its batches. The caller holds its process's
    /// writer mutex, so no other thread of the process holds the lock.
    pub(crate) fn lock_write(&self) -> Result<(), EngineError> {
        loop {
            self.side.lock(SideLock::Write, Lock::Exclusive)?;
            if !self.imported_by_another()? {
                break;
            }
            self.side.unlock(SideLock::Write)?;
            self.side.lock(SideLock::Import, Lock::Shared)?;
            self.side.unlock(SideLock::Import)?;
        }
        self.writing.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Takes the session's write lock without waiting, and returns whether it got it, which it
    /// does not while another process imports a dump.
    pub(crate) fn try_lock_write(&self) -> Result<bool, EngineError> {
        if !self.side.try_lock(SideLock::Write, Lock::Exclusive)? {
            return Ok(false);
        }
        if self.imported_by_another()? {
            self.side.unlock(SideLock::Write)?;
            return Ok(false);
        }
        self.writing.store(true, Ordering::SeqCst);
        Ok(true)
    }

    // ast-grep-ignore
    // The importing process never asks the side file, since a lock it takes on the import byte would replace its own exclusive one where locks belong to the process.
    fn imported_by_another(&self) -> Result<bool, EngineError> {
        if self.importing.load(Ordering::SeqCst) {
            return Ok(false);
        }
        if !self.side.try_lock(SideLock::Import, Lock::Shared)? {
            return Ok(true);
        }
        self.side.unlock(SideLock::Import)?;
        Ok(false)
    }

    /// Gives up the session's write lock that [`Session::lock_write`] took.
    pub(crate) fn unlock_write(&self) -> Result<(), EngineError> {
        self.writing.store(false, Ordering::SeqCst);
        Ok(self.side.unlock(SideLock::Write)?)
    }

    /// Takes the session's checkpoint lock, waiting while another process holds it when
    /// `wait`, and returns whether it got it. The caller holds its process's checkpoint mutex.
    /// The slot records the wait, since the holder may wait for this process to adopt its
    /// checkpoint, which it cannot do before it takes the lock.
    pub(crate) fn lock_checkpoint(&self, wait: bool) -> Result<bool, EngineError> {
        if wait {
            let waiting = self.words.word(SLOT_BASE + self.slot * SLOT_WORDS + 3);
            waiting.store(1, Ordering::SeqCst);
            let locked = self.side.lock(SideLock::Checkpoint, Lock::Exclusive);
            waiting.store(0, Ordering::SeqCst);
            locked?;
        } else if !self.side.try_lock(SideLock::Checkpoint, Lock::Exclusive)? {
            return Ok(false);
        }
        self.checkpointing.store(true, Ordering::SeqCst);
        Ok(true)
    }

    /// Whether this process holds the session's checkpoint lock.
    pub(crate) fn holds_checkpoint(&self) -> bool {
        self.checkpointing.load(Ordering::SeqCst)
    }

    /// Gives up the session's checkpoint lock that [`Session::lock_checkpoint`] took.
    pub(crate) fn unlock_checkpoint(&self) -> Result<(), EngineError> {
        self.checkpointing.store(false, Ordering::SeqCst);
        Ok(self.side.unlock(SideLock::Checkpoint)?)
    }

    /// Publishes `header`, which is durable, as the newest header of the session, and orders
    /// that store before every later load of a slot. Only a holder of the checkpoint lock, or
    /// a first process that lets no other join yet, writes the header's record.
    pub(crate) fn publish_header(&self, header: &Header) {
        assert!(
            self.checkpointing.load(Ordering::SeqCst) || self.is_getting_ready(),
            "a header is published only under the session's checkpoint lock"
        );
        let block = header.encode();
        let record: Vec<u64> = block
            .as_chunks::<8>()
            .0
            .iter()
            .map(|bytes| u64::from_le_bytes(*bytes))
            .collect();
        HEADER.write(&*self.words, &record);
        self.published.store(header.generation, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// The newest durable header that the session published, or `None` before any.
    pub(crate) fn published_header(&self) -> Result<Option<Header>, EngineError> {
        published_header(&*self.words)
    }

    /// Holds [`SideLock::Import`] while this process imports, waiting for another process's
    /// import to end, until [`Session::end_import`].
    pub(crate) fn hold_import(&self) -> Result<(), EngineError> {
        self.side.lock(SideLock::Import, Lock::Exclusive)?;
        super::crash_point::reached("import-locked");
        self.importing.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Gives up the [`SideLock::Import`] that [`Session::hold_import`] took.
    pub(crate) fn end_import(&self) -> Result<(), EngineError> {
        self.importing.store(false, Ordering::SeqCst);
        self.release_import()
    }

    pub(crate) fn release_import(&self) -> Result<(), EngineError> {
        Ok(self.side.unlock(SideLock::Import)?)
    }

    /// Takes [`SideLock::Import`] shared unless another live process of the session holds it
    /// to import a dump, and returns whether it took it.
    pub(crate) fn try_hold_no_import(&self) -> Result<bool, EngineError> {
        Ok(self.side.try_lock(SideLock::Import, Lock::Shared)?)
    }

    /// Whether this process got the session ready and has not let others join yet.
    pub(crate) fn is_getting_ready(&self) -> bool {
        self.getting_ready.load(Ordering::SeqCst)
    }

    /// Publishes `tail` as the end of the session's log, which is durable up to it, and then its
    /// last LSN as the session's last commit. Only a holder of the write lock, or a first
    /// process that lets no other join yet, writes the tail's record.
    pub(crate) fn publish_tail(&self, tail: Tail) {
        assert!(
            self.writing.load(Ordering::SeqCst) || self.is_getting_ready(),
            "the log's tail is published only under the session's write lock"
        );
        TAIL.write(&*self.words, &tail.words());
        super::crash_point::reached("tail-words-written");
        self.words
            .word(Field::LogEnd.index())
            .store(tail.next_lsn - 1, Ordering::Release);
    }

    /// Raises the session's last commit to the published tail's when a writer died between
    /// publishing the tail and its last LSN, since the tail names only records that are
    /// durable. Only a holder of the write lock repairs it, as only one publishes it.
    pub(crate) fn repair_log_end(&self) {
        assert!(
            self.writing.load(Ordering::SeqCst),
            "the log's end is repaired only under the session's write lock"
        );
        if let Some(tail) = self.published_tail() {
            let end = tail.next_lsn - 1;
            if self.log_end() < end {
                self.words
                    .word(Field::LogEnd.index())
                    .store(end, Ordering::Release);
            }
        }
    }

    /// Publishes `lsn` as the last commit of a log that no writer of the session appends to,
    /// as a first process that opened read-only replayed it.
    pub(crate) fn publish_replayed_end(&self, lsn: u64) {
        assert!(
            self.is_getting_ready(),
            "a replayed log's end is published only before others join"
        );
        self.words
            .word(Field::LogEnd.index())
            .store(lsn, Ordering::Release);
    }

    /// The session's replication role and the count of fences since it began.
    pub(crate) fn role_word(&self) -> RoleWord {
        RoleWord(self.words.word(Field::Role.index()).load(Ordering::SeqCst))
    }

    /// Replaces the role word `current` with `new`, or returns the word another process left
    /// there since it was read.
    pub(crate) fn change_role(&self, current: RoleWord, new: RoleWord) -> Result<(), RoleWord> {
        self.words
            .word(Field::Role.index())
            .compare_exchange(current.0, new.0, Ordering::SeqCst, Ordering::SeqCst)
            .map(drop)
            .map_err(RoleWord)
    }

    /// Fences the session: raises its count of fences and turns a writer fenced, without a
    /// lock, since a fence only takes write rights away. Returns the word it left.
    #[cfg(test)]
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

    /// Raises the highest term any process of the session heard of to at least `term`, and
    /// returns the one before.
    pub(crate) fn observe_term(&self, term: u64) -> u64 {
        self.words
            .word(Field::ObservedTerm.index())
            .fetch_max(term, Ordering::SeqCst)
    }

    /// The highest term any process of the session heard of.
    pub(crate) fn observed_term(&self) -> u64 {
        self.words
            .word(Field::ObservedTerm.index())
            .load(Ordering::SeqCst)
    }

    /// Publishes the replication state the newest durable header records. Only a holder of
    /// the write lock, or a first process that lets no other join yet, writes the record.
    pub(crate) fn publish_replication(&self, record: ReplicationRecord) {
        assert!(
            self.writing.load(Ordering::SeqCst) || self.is_getting_ready(),
            "the replication record is published only under the session's write lock"
        );
        REPLICATION.write(&*self.words, &record.words());
    }

    /// The replication state the session last published, or `None` before any.
    pub(crate) fn published_replication(&self) -> Option<ReplicationRecord> {
        let mut words = [0; REPLICATION_WORDS];
        REPLICATION
            .read(&*self.words, &mut words)
            .then(|| ReplicationRecord::from_words(&words))
    }

    /// Takes the session's peers lock, waiting while another process holds it. No holder of
    /// the peers lock waits for another lock of the session, so a caller may already hold its
    /// process's retention mutex and the session's write or checkpoint lock. A change of the
    /// peer table takes it, and so does the open that first publishes its process's peers.
    pub(crate) fn lock_peers(&self) -> Result<(), EngineError> {
        self.side.lock(SideLock::Peers, Lock::Exclusive)?;
        self.peering.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Gives up the session's peers lock that [`Session::lock_peers`] took.
    pub(crate) fn unlock_peers(&self) -> Result<(), EngineError> {
        self.peering.store(false, Ordering::SeqCst);
        Ok(self.side.unlock(SideLock::Peers)?)
    }

    /// Publishes the session's acknowledged peers and the LSN each acknowledged, at most
    /// [`PEER_LIMIT`] of them, each id at most 64 bytes. Only a holder of the peers lock, or a
    /// first process that lets no other join yet, writes the record.
    pub(crate) fn publish_peers(&self, peers: &[(Vec<u8>, u64)]) {
        assert!(
            self.peering.load(Ordering::SeqCst) || self.is_getting_ready(),
            "the acknowledged peers are published only under the session's peers lock"
        );
        assert!(
            peers.len() <= PEER_LIMIT,
            "more peers than a header records"
        );
        let mut words = vec![0; PEERS.len];
        words[0] = peers.len() as u64;
        for (index, (peer, lsn)) in peers.iter().enumerate() {
            assert!(
                peer.len() <= PEER_ID_WORDS * 8,
                "a peer id longer than 64 bytes"
            );
            let at = 1 + index * PEER_WORDS;
            words[at] = peer.len() as u64;
            let mut id = [0; PEER_ID_WORDS * 8];
            id[..peer.len()].copy_from_slice(peer);
            for (word, bytes) in words[at + 1..at + 1 + PEER_ID_WORDS]
                .iter_mut()
                .zip(id.as_chunks::<8>().0)
            {
                *word = u64::from_le_bytes(*bytes);
            }
            words[at + 1 + PEER_ID_WORDS] = *lsn;
        }
        PEERS.write(&*self.words, &words);
    }

    /// The acknowledged peers the session last published, or `None` before any.
    pub(crate) fn published_peers(&self) -> Option<Vec<(Vec<u8>, u64)>> {
        let mut words = vec![0; PEERS.len];
        if !PEERS.read(&*self.words, &mut words) {
            return None;
        }
        let count = usize::try_from(words[0])
            .unwrap_or(usize::MAX)
            .min(PEER_LIMIT);
        Some(
            (0..count)
                .map(|index| {
                    let at = 1 + index * PEER_WORDS;
                    let length = usize::try_from(words[at])
                        .unwrap_or(usize::MAX)
                        .min(PEER_ID_WORDS * 8);
                    let id: Vec<u8> = words[at + 1..at + 1 + PEER_ID_WORDS]
                        .iter()
                        .flat_map(|word| word.to_le_bytes())
                        .take(length)
                        .collect();
                    (id, words[at + 1 + PEER_ID_WORDS])
                })
                .collect(),
        )
    }

    /// The end of the session's log that its last writer published, or `None` before any.
    pub(crate) fn published_tail(&self) -> Option<Tail> {
        read_tail(&*self.words)
    }

    /// The last durable commit of the session's log.
    pub(crate) fn log_end(&self) -> u64 {
        self.words
            .word(Field::LogEnd.index())
            .load(Ordering::Acquire)
    }

    /// The generation this process's slot holds, which every tree it reaches is of or after.
    pub(crate) fn held_generation(&self) -> u64 {
        self.words
            .word(SLOT_BASE + self.slot * SLOT_WORDS)
            .load(Ordering::SeqCst)
    }

    /// Records that every tree this process reaches is of `generation` or later, and orders
    /// that store before every later load of the published header.
    pub(crate) fn hold_generation(&self, generation: u64) {
        self.words
            .word(SLOT_BASE + self.slot * SLOT_WORDS)
            .store(generation, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// Records that this process adopted the header of `generation`, after it recorded the
    /// oldest tree it still holds, so a checkpoint that waits for it to adopt that header stops
    /// once waiting frees nothing more.
    pub(crate) fn record_adoption(&self, generation: u64) {
        self.words
            .word(SLOT_BASE + self.slot * SLOT_WORDS + 2)
            .store(generation, Ordering::SeqCst);
    }

    /// Whether every other live process adopted the header of `generation` or a later one, or
    /// waits for the checkpoint lock, which this process holds, and so adopts nothing until it
    /// takes the lock.
    pub(crate) fn others_adopted(&self, generation: u64) -> bool {
        (0..SLOTS).filter(|slot| *slot != self.slot).all(|slot| {
            let base = SLOT_BASE + slot * SLOT_WORDS;
            self.words.word(base).load(Ordering::SeqCst) == 0
                || self.words.word(base + 2).load(Ordering::SeqCst) >= generation
                || self.words.word(base + 3).load(Ordering::SeqCst) != 0
                || self.clear_if_dead(slot)
        })
    }

    /// Records that this process pins a checkpoint whose log after `lsn` its snapshots need, or
    /// none, so the writer keeps that log as it keeps the log for a pin of its own.
    pub(crate) fn hold_pin(&self, lsn: Option<u64>) {
        self.words
            .word(SLOT_BASE + self.slot * SLOT_WORDS + 1)
            .store(lsn.map_or(0, |lsn| lsn + 1), Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// Tells every writer of the session that the log this process held for a pin, a catch-up,
    /// or a peer may go, so the next commit of whichever process writes reconsiders its release.
    pub(crate) fn note_release(&self) {
        self.words.word(RELEASES).fetch_add(1, Ordering::SeqCst);
    }

    /// How many times the processes of the session noted that held log may go.
    pub(crate) fn releases(&self) -> u64 {
        self.words.word(RELEASES).load(Ordering::SeqCst)
    }

    /// The oldest LSN after which a snapshot pin of another live process needs the log.
    pub(crate) fn oldest_other_pin(&self) -> Option<u64> {
        (0..SLOTS)
            .filter(|slot| *slot != self.slot)
            .filter_map(|slot| {
                let pin = self
                    .words
                    .word(SLOT_BASE + slot * SLOT_WORDS + 1)
                    .load(Ordering::SeqCst);
                (pin != 0 && !self.slot_is_dead(slot).unwrap_or(false)).then(|| pin - 1)
            })
            .min()
    }

    // ast-grep-ignore
    // Cleared under the slot's own lock, so a process that claims it meanwhile keeps its words.
    fn clear_if_dead(&self, slot: usize) -> bool {
        if slot == self.slot
            || !self
                .side
                .try_lock(SideLock::Slot(slot), Lock::Exclusive)
                .unwrap_or(false)
        {
            return false;
        }
        for offset in 0..SLOT_WORDS {
            self.words
                .word(SLOT_BASE + slot * SLOT_WORDS + offset)
                .store(0, Ordering::SeqCst);
        }
        let _ = self.side.unlock(SideLock::Slot(slot));
        true
    }

    /// The oldest generation that a tree of another live process reaches, or that an open
    /// joining now may load from the header this process published last, clearing the slot of
    /// each process that is gone.
    pub(crate) fn oldest_other_generation(&self) -> u64 {
        fence(Ordering::SeqCst);
        let mut oldest = self.published.load(Ordering::SeqCst);
        for slot in (0..SLOTS).filter(|slot| *slot != self.slot) {
            let word = self.words.word(SLOT_BASE + slot * SLOT_WORDS);
            let generation = word.load(Ordering::SeqCst);
            if generation == 0 {
                continue;
            }
            if self.clear_if_dead(slot) {
                continue;
            }
            oldest = oldest.min(generation);
        }
        oldest
    }

    /// Whether no other live process holds a slot of the session.
    pub(crate) fn alone(&self) -> bool {
        (0..SLOTS).filter(|slot| *slot != self.slot).all(|slot| {
            self.words
                .word(SLOT_BASE + slot * SLOT_WORDS)
                .load(Ordering::SeqCst)
                == 0
                || self.clear_if_dead(slot)
        })
    }

    /// The slot this process holds.
    #[cfg(test)]
    pub(crate) fn slot(&self) -> usize {
        self.slot
    }

    /// The oldest checkpoint generation that a tree of the process in `slot` reaches, or zero
    /// for a free slot.
    #[cfg(test)]
    pub(crate) fn slot_generation(&self, slot: usize) -> u64 {
        self.words
            .word(SLOT_BASE + slot * SLOT_WORDS)
            .load(Ordering::SeqCst)
    }

    /// Whether the process that held `slot` is gone, which frees the slot for the caller to
    /// clear. A slot this process holds is never gone.
    pub(crate) fn slot_is_dead(&self, slot: usize) -> io::Result<bool> {
        if slot == self.slot {
            return Ok(false);
        }
        let free = self.side.try_lock(SideLock::Slot(slot), Lock::Exclusive)?;
        if free {
            self.side.unlock(SideLock::Slot(slot))?;
        }
        Ok(free)
    }
}

// ast-grep-ignore
// Closing the side file would release these locks too, but a lock that a forked child without exec still shares outlives that close on Linux, and Windows asks for explicit unlocks.
impl Drop for Session {
    fn drop(&mut self) {
        if self.writing.swap(false, Ordering::SeqCst) {
            let _ = self.side.unlock(SideLock::Write);
        }
        if self.checkpointing.swap(false, Ordering::SeqCst) {
            let _ = self.side.unlock(SideLock::Checkpoint);
        }
        if self.peering.swap(false, Ordering::SeqCst) {
            let _ = self.side.unlock(SideLock::Peers);
        }
        self.hold_pin(None);
        self.words
            .word(SLOT_BASE + self.slot * SLOT_WORDS)
            .store(0, Ordering::SeqCst);
        let _ = self.side.unlock(SideLock::Slot(self.slot));
        if self.getting_ready.load(Ordering::SeqCst) || self.leaving.load(Ordering::SeqCst) {
            let _ = self.side.unlink();
            let _ = self.side.unlock(SideLock::Session);
            let _ = self.side.unlock(SideLock::Gate);
            return;
        }
        if self.side.lock(SideLock::Gate, Lock::Exclusive).is_ok() {
            if self.side.try_upgrade(SideLock::Session).unwrap_or(false) {
                let _ = self.side.unlink();
            }
            let _ = self.side.unlock(SideLock::Session);
            let _ = self.side.unlock(SideLock::Gate);
        }
    }
}

#[cfg(test)]
#[cfg(rhizodb_loom)]
#[path = "session_loom.test.rs"]
mod loom_models;

#[cfg(test)]
#[path = "session.test.rs"]
mod tests;

#[cfg(test)]
#[path = "session_open.test.rs"]
mod open_tests;
