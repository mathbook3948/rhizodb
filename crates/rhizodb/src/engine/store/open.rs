use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use crate::engine::blob::RunRef;
use crate::engine::block_file::BlockFile;
use crate::engine::block_file::FileSystem;
use crate::engine::check;
use crate::engine::check::CheckReport;
use crate::engine::checkpoint::load_catalog;
use crate::engine::crash_point;
use crate::engine::error::EngineError;
use crate::engine::extent::ExtentTable;
use crate::engine::header::FORMAT_MINOR;
use crate::engine::header::Header;
use crate::engine::header::Replication;
use crate::engine::header::Retained;
use crate::engine::header::WalIdentity;
use crate::engine::layout::BLOCK;
use crate::engine::layout::ExtentId;
use crate::engine::memtable::Memtable;
use crate::engine::page::page_seed;
use crate::engine::pages::PageSource;
use crate::engine::pages::Pages;
use crate::engine::session;
use crate::engine::session::Identity as SessionIdentity;
use crate::engine::session::Joined;
use crate::engine::session::RoleWord;
use crate::engine::session::Session;
use crate::engine::session::Tail;
use crate::engine::session::side_name;
use crate::engine::staged::Staged;
use crate::engine::tree::Tree;
use crate::engine::view::Layers;
use crate::engine::view::View;
use crate::engine::wal::LogIdentity;
use crate::engine::wal::Segment;
use crate::engine::wal::TornTail;
use crate::engine::wal::Wal;
use crate::engine::wal::retained_segments;
use crate::engine::wal::segment_files;
use crate::engine::wal::segment_name;
use crate::engine::wal_format::chain_after;
use crate::engine::wal_format::encode_record;

use super::CheckpointMode;
use super::Durable;
use super::Engine;
use super::EngineOptions;
use super::FOLLOW_POLL;
use super::Identity;
use super::JOIN_TRIES;
use super::Opening;
use super::Published;
use super::Retention;
use super::Shared;
use super::Task;
use super::Writer;
use super::block_size;
use super::checkpointing::checkpoint_worker;
use super::held_free_space;
use super::held_header;
use super::hybrid_clock_after;
use super::lock;
use super::new_incarnation;
use super::random_u64;
use super::read_header;
use super::replica;
use super::stage_record;
use super::staging_name;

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
    retry_creation(name, |staging| try_open_or_create(fs, name, staging))
}

fn retry_creation<T>(
    name: &str,
    mut attempt: impl FnMut(&str) -> Result<Option<T>, EngineError>,
) -> Result<T, EngineError> {
    let staging = staging_name(name);
    let deadline = Instant::now() + CREATION_WAIT;
    loop {
        match attempt(&staging) {
            Ok(Some(done)) => return Ok(done),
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
    retry_creation(name, |staging| {
        Ok(try_create(fs, name, staging)?.then_some(()))
    })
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
pub(super) enum Log {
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
// A loop that kept losing to the session's checkpoints ran out of tries: nothing is damaged, and the same call made again may succeed, so a host sees Storage rather than CorruptData.
pub(super) fn outrun(message: &'static str) -> EngineError {
    io::Error::new(io::ErrorKind::TimedOut, message).into()
}

type PublishedReplay<B> = (Loaded<B>, Arc<Layers>, Replayed);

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

#[derive(Clone, Copy, Debug)]
pub(super) struct Replayed {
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
    pub(super) tree: Arc<Tree>,
    pub(super) extents: ExtentTable,
    pub(super) catalog: Vec<RunRef>,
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

pub(super) fn load_pages<B: BlockFile + 'static>(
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
    record: crate::engine::wal_format::Record,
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
            aside: Mutex::new(Vec::new()),
            removing_aside: Mutex::new(()),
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
                let (sender, receiver) = mpsc::channel::<Task>();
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
}
