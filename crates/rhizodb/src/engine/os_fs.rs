use std::collections::BTreeMap;
use std::fs;
use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
#[cfg(not(rhizodb_loom))]
use std::sync::atomic::AtomicU64;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use rhizodb_shm::DataSync;

use super::block_file::BlockFile;
use super::block_file::BlockSize;
use super::block_file::FileSystem;
#[cfg(any(target_os = "linux", target_os = "android"))]
use super::block_file::RangeLockHeldError;
#[cfg(any(target_os = "linux", target_os = "android"))]
use super::session::SLOTS;
use super::session::SideFile;
use super::session::SideLock;
use super::session::SideWords;
use super::session::WORDS;
use rhizodb_shm::FileId;
use rhizodb_shm::Lock;
use rhizodb_shm::Mapping;

/// The files of one directory of the operating system's file system.
#[derive(Debug)]
pub(crate) struct OsFs {
    directory: PathBuf,
    claim: Option<Claimed>,
    read_only: bool,
}

// ast-grep-ignore
// The database file name an OsFs opens for the one open of it that this process may hold, and the claim on the file that name holds now, which a rename of another file over that name moves to the renamed file.
#[derive(Debug)]
struct Claimed {
    name: String,
    file: Mutex<Option<Claim>>,
}

impl Claimed {
    fn new(name: &str, claim: Option<Claim>) -> Option<Self> {
        Some(Self {
            name: name.to_owned(),
            file: Mutex::new(claim),
        })
    }
}

static USED_FILES: Mutex<BTreeMap<FileId, Use>> = Mutex::new(BTreeMap::new());

static LOOK_ENDED: Condvar = Condvar::new();

#[derive(Debug)]
enum Use {
    Claimed,
    Looked(NonZeroUsize),
}

fn used_files() -> MutexGuard<'static, BTreeMap<FileId, Use>> {
    USED_FILES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn already_open() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "the database file is already open in this process",
    )
}

/// Keeps this process to one open of a file by identity, since locks of one process need not
/// conflict, and keeps every [`Look`] at the file away while an open of it holds classic `fcntl`
/// locks, which closing any descriptor drops.
#[derive(Debug)]
pub(crate) struct Claim(FileId);

impl Claim {
    /// Claims the file `path` names, once no look of this process reads it any more, or fails
    /// with [`io::ErrorKind::WouldBlock`] while this process already claims it.
    pub(crate) fn take(path: PathBuf) -> io::Result<Self> {
        let id = path_id(&path)?;
        let mut used = LOOK_ENDED
            .wait_while(used_files(), |used| {
                matches!(used.get(&id), Some(Use::Looked(_)))
            })
            .unwrap_or_else(PoisonError::into_inner);
        if used.contains_key(&id) {
            return Err(already_open());
        }
        used.insert(id, Use::Claimed);
        Ok(Self(id))
    }
}

/// Lets a check open, read, and close a descriptor of a file that no open of this process
/// holds. Any number of looks at one file run at once, as none holds a lock another could drop,
/// and an open that claims the file waits for them, so a look is never mistaken for an open. A
/// look must not outlast the check, and its thread must not claim the file meanwhile.
#[derive(Debug)]
pub(crate) struct Look(FileId);

impl Look {
    /// Starts a look at the file `path` names, or fails with [`io::ErrorKind::WouldBlock`] while
    /// this process claims it.
    pub(crate) fn at(path: &Path) -> io::Result<Self> {
        let id = path_id(path)?;
        let mut used = used_files();
        let looks = match used.get(&id) {
            Some(Use::Claimed) => return Err(already_open()),
            Some(Use::Looked(looks)) => looks.saturating_add(1),
            None => NonZeroUsize::MIN,
        };
        used.insert(id, Use::Looked(looks));
        Ok(Self(id))
    }
}

impl Drop for Look {
    fn drop(&mut self) {
        let mut used = used_files();
        let others = match used.get(&self.0) {
            Some(Use::Looked(looks)) => NonZeroUsize::new(looks.get() - 1),
            Some(Use::Claimed) | None => None,
        };
        match others {
            Some(looks) => {
                used.insert(self.0, Use::Looked(looks));
            }
            None => {
                used.remove(&self.0);
                LOOK_ENDED.notify_all();
            }
        }
    }
}

// ast-grep-ignore
// The identity of the file `path` names, read without opening it on Unix, since closing any descriptor of a file drops every classic `fcntl` lock the process holds on it.
#[cfg(unix)]
fn path_id(path: &Path) -> io::Result<FileId> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::metadata(path)?;
    Ok(FileId {
        volume: metadata.dev(),
        file: u128::from(metadata.ino()),
    })
}

// ast-grep-ignore
// On Windows a lock belongs to the handle that took it, so opening the file to read its identity drops no lock.
#[cfg(windows)]
fn path_id(path: &Path) -> io::Result<FileId> {
    rhizodb_shm::file_id(&File::open(path)?)
}

#[cfg(test)]
/// Whether an open of this process claims the file of identity `id`.
pub(crate) fn is_claimed(id: &FileId) -> bool {
    matches!(used_files().get(id), Some(Use::Claimed))
}

impl Drop for Claim {
    fn drop(&mut self) {
        used_files().remove(&self.0);
    }
}

impl OsFs {
    pub(crate) fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            claim: None,
            read_only: false,
        }
    }

    /// The files of `directory`, opened without write access, so the operating system refuses
    /// every write, and with no create, rename, or remove, for the one open of the database file
    /// `name` that this process may hold at a time.
    pub(crate) fn read_only(directory: impl Into<PathBuf>, name: &str) -> io::Result<Self> {
        let directory = directory.into();
        let claim = Claim::take(directory.join(name))?;
        Ok(Self {
            directory,
            claim: Claimed::new(name, Some(claim)),
            read_only: true,
        })
    }

    /// The files of `directory`, for the one open of the database file `name` that this process
    /// may hold at a time, which holds the file alone, so an open refused because another open of
    /// this process holds the file never opens, and so never closes, a descriptor of it. A file
    /// that is not there yet is claimed once a rename gives it the name.
    pub(crate) fn exclusive(directory: impl Into<PathBuf>, name: &str) -> io::Result<Self> {
        let directory = directory.into();
        let claim = match Claim::take(directory.join(name)) {
            Ok(claim) => Some(claim),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(Self {
            directory,
            claim: Claimed::new(name, claim),
            read_only: false,
        })
    }

    /// The files of `directory`, for the one open of the database file `name` that this
    /// process may hold at a time, which takes part in a multi-process session.
    pub(crate) fn shared(directory: impl Into<PathBuf>, name: &str) -> io::Result<Self> {
        let directory = directory.into();
        let claim = Claim::take(directory.join(name))?;
        Ok(Self {
            directory,
            claim: Claimed::new(name, Some(claim)),
            read_only: false,
        })
    }

    fn writable(&self) -> io::Result<()> {
        if self.read_only {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the database is open read-only",
            ))
        } else {
            Ok(())
        }
    }
}

#[derive(Debug)]
pub(crate) struct OsFile {
    file: File,
    size: BlockSize,
    read_only: bool,
    sync: DataSync,
}

const LOCK_PATIENCE: Duration = Duration::from_millis(500);

const LONGEST_LOCK_PAUSE: Duration = Duration::from_millis(10);

// ast-grep-ignore
// An SMB mount reports a lock its server refuses as EACCES, which a local flock never returns.
fn refused_by_server(error: &io::Error) -> bool {
    cfg!(unix) && error.kind() == io::ErrorKind::PermissionDenied
}

fn lock_patiently(try_lock: impl Fn() -> Result<(), TryLockError>) -> io::Result<()> {
    let start = Instant::now();
    let mut pause = Duration::from_micros(100);
    loop {
        match try_lock().map_err(|error| match error {
            TryLockError::Error(error) if refused_by_server(&error) => TryLockError::WouldBlock,
            error => error,
        }) {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) if start.elapsed() < LOCK_PATIENCE => {
                thread::sleep(pause);
                pause = pause.saturating_mul(2).min(LONGEST_LOCK_PAUSE);
            }
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "the database file is already open",
                ));
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

fn lock_or_skip_where_unsupported(
    try_lock: impl Fn() -> Result<(), TryLockError>,
) -> io::Result<()> {
    match lock_patiently(try_lock) {
        Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(()),
        locked => locked,
    }
}

// ast-grep-ignore
// Past any block, so it never refuses a write on Windows; on Unix an fcntl lock converts atomically.
const SESSION_BYTE: u64 = 1 << 62;

// ast-grep-ignore
// Off Linux a phase 1 reader locks this byte, since a whole-file lock would hide sessions from its test.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const READER_BYTE: u64 = SESSION_BYTE + 1;

// ast-grep-ignore
// Linux never makes flock and range locks conflict, so a writer marks itself with a range lock that a reader's flock forwarded by a mount as a range lock keeps out.
#[cfg(any(target_os = "linux", target_os = "android"))]
const WRITER_BYTE: u64 = SESSION_BYTE + 2;

#[cfg(any(target_os = "linux", target_os = "android"))]
fn slot_byte(slot: usize) -> u64 {
    WRITER_BYTE + 1 + slot as u64
}

// ast-grep-ignore
// No process locks this byte by itself, so only a range lock over every byte covers it, which is a whole-file lock that a mount forwarded.
#[cfg(any(target_os = "linux", target_os = "android"))]
const UNLOCKED_BYTE: u64 = WRITER_BYTE + 1 + SLOTS as u64;

fn try_range(file: &File, at: u64, kind: Lock) -> Result<(), TryLockError> {
    match rhizodb_shm::try_lock(file, at, 1, kind) {
        Ok(true) => Ok(()),
        Ok(false) => Err(TryLockError::WouldBlock),
        Err(error) => Err(TryLockError::Error(error)),
    }
}

fn held_by_others(file: &File, at: u64, len: u64, kind: Lock) -> io::Result<bool> {
    match rhizodb_shm::held_elsewhere(file, at, len, kind) {
        Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(false),
        outcome => outcome,
    }
}

// ast-grep-ignore
// Not WouldBlock, which an open with multi-process access takes for a creator of the file and waits out.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn forwarded_reader() -> io::Error {
    io::Error::new(io::ErrorKind::ResourceBusy, RangeLockHeldError)
}

#[cfg(unix)]
fn another_session() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "a session through another path to the database file holds it",
    )
}

// ast-grep-ignore
// Opened once per process, since closing any descriptor of it drops every classic fcntl lock.
#[derive(Debug)]
struct OsSide {
    file: File,
    path: PathBuf,
}

#[derive(Debug)]
struct OsWords(
    #[cfg_attr(
        rhizodb_loom,
        allow(dead_code, reason = "a loom build maps no side file")
    )]
    Mapping,
);

#[cfg(not(rhizodb_loom))]
impl SideWords for OsWords {
    fn word(&self, index: usize) -> &AtomicU64 {
        &self.0.words()[index]
    }
}

// ast-grep-ignore
// A loom build models the side file's words in memory only, and never maps one.
#[cfg(rhizodb_loom)]
impl SideWords for OsWords {
    fn word(&self, _index: usize) -> &super::session::Word {
        unreachable!("a build made with --cfg rhizodb_loom maps no side file")
    }
}

impl OsSide {
    fn boxed(file: File, path: PathBuf) -> io::Result<Box<dyn SideFile>> {
        local(&file)?;
        Ok(Box::new(Self { file, path }))
    }
}

fn local(file: &File) -> io::Result<()> {
    if !rhizodb_shm::is_local(file)? {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "processes on other machines share no memory, so a session needs a local file system",
        ));
    }
    Ok(())
}

impl SideFile for OsSide {
    fn lock(&self, at: SideLock, kind: Lock) -> io::Result<()> {
        rhizodb_shm::lock(&self.file, at.offset(), 1, kind)
    }

    fn try_lock(&self, at: SideLock, kind: Lock) -> io::Result<bool> {
        rhizodb_shm::try_lock(&self.file, at.offset(), 1, kind)
    }

    fn unlock(&self, at: SideLock) -> io::Result<()> {
        rhizodb_shm::unlock(&self.file, at.offset(), 1)
    }

    fn downgrade(&self, at: SideLock) -> io::Result<()> {
        rhizodb_shm::downgrade(&self.file, at.offset(), 1)
    }

    #[cfg(not(windows))]
    fn try_upgrade(&self, at: SideLock) -> io::Result<bool> {
        self.try_lock(at, Lock::Exclusive)
    }

    #[cfg(windows)]
    fn try_upgrade(&self, at: SideLock) -> io::Result<bool> {
        self.unlock(at)?;
        if self.try_lock(at, Lock::Exclusive)? {
            return Ok(true);
        }
        self.lock(at, Lock::Shared)?;
        Ok(false)
    }

    fn is_named(&self) -> io::Result<bool> {
        let named = match path_id(&self.path) {
            Ok(named) => named,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) if cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        Ok(named == rhizodb_shm::file_id(&self.file)?)
    }

    fn unlink(&self) -> io::Result<()> {
        fs::remove_file(&self.path)
    }

    fn map(&self, grow: bool) -> io::Result<Box<dyn SideWords>> {
        if grow {
            rhizodb_shm::reserve(&self.file, (WORDS * 8) as u64)?;
        }
        Ok(Box::new(OsWords(Mapping::new(&self.file, WORDS)?)))
    }
}

impl FileSystem for OsFs {
    type File = OsFile;

    fn holds_bytes(&self, name: &str) -> io::Result<bool> {
        Ok(fs::metadata(self.directory.join(name))?.len() > 0)
    }

    fn hold_alone(&self, name: &str) -> io::Result<Box<dyn Send>> {
        Ok(Box::new(Claim::take(self.directory.join(name))?))
    }

    fn open_side(&self, name: &str) -> io::Result<Box<dyn SideFile>> {
        let path = self.directory.join(name);
        let file = fs::OpenOptions::new().read(true).write(true).open(&path)?;
        OsSide::boxed(file, path)
    }

    fn create_side(&self, name: &str) -> io::Result<Box<dyn SideFile>> {
        let path = self.directory.join(name);
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        #[cfg(unix)]
        if let Some(database) = name.strip_suffix("-shm")
            && let Ok(metadata) = fs::metadata(self.directory.join(database))
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = metadata.permissions().mode() & 0o666;
            let _ = file.set_permissions(fs::Permissions::from_mode(mode | ((mode & 0o444) >> 1)));
        }
        let side = OsSide { file, path };
        match local(&side.file) {
            Err(error) if error.kind() != io::ErrorKind::Unsupported => {
                if matches!(side.is_named(), Ok(true)) {
                    let _ = side.unlink();
                }
                Err(error)
            }
            checked => checked.map(|()| Box::new(side) as Box<dyn SideFile>),
        }
    }

    fn create(&self, name: &str, size: BlockSize) -> io::Result<OsFile> {
        self.writable()?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(self.directory.join(name))?;
        Ok(OsFile {
            sync: DataSync::of(&file),
            file,
            size,
            read_only: false,
        })
    }

    fn open(&self, name: &str, size: BlockSize) -> io::Result<OsFile> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(!self.read_only)
            .open(self.directory.join(name))?;
        Ok(OsFile {
            sync: DataSync::of(&file),
            file,
            size,
            read_only: self.read_only,
        })
    }

    // ast-grep-ignore
    // A file renamed over the database name becomes the file this open holds, so the claim moves to it, taken before the rename so that it never names a file another open of this process holds, while the replaced file, whose identity the file system may give the next file it creates, is no longer claimed.
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.writable()?;
        let Some(claimed) = self.claim.as_ref().filter(|claimed| claimed.name == to) else {
            return fs::rename(self.directory.join(from), self.directory.join(to));
        };
        let claim = Claim::take(self.directory.join(from))?;
        fs::rename(self.directory.join(from), self.directory.join(to))?;
        *claimed.file.lock().unwrap_or_else(PoisonError::into_inner) = Some(claim);
        Ok(())
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        self.writable()?;
        fs::remove_file(self.directory.join(name))
    }

    fn remove_side(&self, name: &str) -> io::Result<()> {
        fs::remove_file(self.directory.join(name))
    }

    fn names(&self) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && let Ok(name) = entry.file_name().into_string()
            {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    fn sync_names(&self) -> io::Result<()> {
        rhizodb_shm::sync_directory(&self.directory)
    }

    fn directory(&self) -> Option<&Path> {
        Some(&self.directory)
    }
}

impl OsFile {
    /// Locks the file for this handle alone, failing where the file system has no locks.
    pub(crate) fn lock_or_refuse_where_unsupported(&self) -> io::Result<()> {
        lock_patiently(|| self.file.try_lock())?;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Err(error) = self.mark_writer(WRITER_BYTE) {
            let _ = self.file.unlock();
            return Err(error);
        }
        Ok(())
    }

    // ast-grep-ignore
    // A local file system never forwards a flock as a range lock, and on a mount that does, a writer's own forwarded lock already keeps out every range lock, while a range lock over it would refuse its own.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn mark_writer(&self, at: u64) -> io::Result<()> {
        if self.read_only
            || (!rhizodb_shm::is_local(&self.file)?
                && held_by_others(&self.file, UNLOCKED_BYTE, 1, Lock::Exclusive)?)
        {
            return Ok(());
        }
        lock_or_skip_where_unsupported(|| try_range(&self.file, at, Lock::Exclusive)).map_err(
            |error| {
                if error.kind() == io::ErrorKind::WouldBlock {
                    forwarded_reader()
                } else {
                    error
                }
            },
        )
    }

    /// Another handle to the file, as blocks of `size`, that shares this one's lock, so reads
    /// through it never wait on that lock.
    pub(crate) fn share(&self, size: BlockSize) -> io::Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
            size,
            read_only: self.read_only,
            sync: self.sync,
        })
    }
}

impl BlockFile for OsFile {
    fn read(&self, first: u64, buffer: &mut [u8]) -> io::Result<()> {
        self.size.require_whole_blocks(buffer.len())?;
        read_exact_at(&self.file, buffer, self.size.offset(first)?)
    }

    fn write(&self, first: u64, buffer: &[u8]) -> io::Result<()> {
        self.size.require_whole_blocks(buffer.len())?;
        let offset = self.size.offset(first)?;
        offset
            .checked_add(buffer.len() as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset out of range"))?;
        write_all_at(&self.file, buffer, offset)
    }

    fn block_count(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len() / self.size.bytes() as u64)
    }

    fn is_empty(&self) -> io::Result<bool> {
        Ok(self.file.metadata()?.len() == 0)
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn lock(&self) -> io::Result<()> {
        lock_or_skip_where_unsupported(|| self.file.try_lock())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn lock(&self) -> io::Result<()> {
        lock_or_skip_where_unsupported(|| self.file.try_lock())?;
        if let Err(error) = self.mark_writer(WRITER_BYTE) {
            let _ = self.file.unlock();
            return Err(error);
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn held_elsewhere(&self) -> io::Result<bool> {
        held_by_others(&self.file, SESSION_BYTE, 1, Lock::Exclusive)
    }

    // ast-grep-ignore
    // Shared range locks over every byte are readers' whole-file locks that mounts forwarded, this handle's own among them, which hide the session byte from the test and keep out every writer's marking lock.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn held_elsewhere(&self) -> io::Result<bool> {
        let forwarded_readers_only = held_by_others(&self.file, UNLOCKED_BYTE, 1, Lock::Exclusive)?
            && !held_by_others(&self.file, UNLOCKED_BYTE, 1, Lock::Shared)?;
        Ok(
            !forwarded_readers_only
                && held_by_others(&self.file, SESSION_BYTE, 1, Lock::Exclusive)?,
        )
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn lock_writer_slot(&self, slot: usize) -> io::Result<()> {
        self.mark_writer(slot_byte(slot))?;
        let _ = rhizodb_shm::unlock(&self.file, WRITER_BYTE, 1);
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn lock_shared(&self) -> io::Result<()> {
        lock_or_skip_where_unsupported(|| self.file.try_lock_shared())
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn lock_shared(&self) -> io::Result<()> {
        lock_or_skip_where_unsupported(|| try_range(&self.file, READER_BYTE, Lock::Shared))
    }

    // ast-grep-ignore
    // Linux keeps flock and range locks apart, and its flock unlocks before it turns shared.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn lock_session(&self, first: bool) -> io::Result<()> {
        if first && self.held_elsewhere()? {
            return Err(another_session());
        }
        lock_or_skip_where_unsupported(|| try_range(&self.file, SESSION_BYTE, Lock::Shared))?;
        self.lock_shared()
    }

    // ast-grep-ignore
    // BSD kernels keep flock and fcntl locks in one list, so a test runs only while no flock is held.
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    fn lock_session(&self, first: bool) -> io::Result<()> {
        self.file.unlock()?;
        lock_or_skip_where_unsupported(|| try_range(&self.file, SESSION_BYTE, Lock::Shared))?;
        if first && held_by_others(&self.file, SESSION_BYTE, 2, Lock::Exclusive)? {
            let _ = rhizodb_shm::unlock(&self.file, SESSION_BYTE, 1);
            return Err(another_session());
        }
        lock_or_skip_where_unsupported(|| self.file.try_lock_shared())
    }

    // ast-grep-ignore
    // A shared lock on Windows denies writes to what it covers, so this one lies past any block.
    #[cfg(windows)]
    fn lock_session(&self, _first: bool) -> io::Result<()> {
        lock_or_skip_where_unsupported(|| try_range(&self.file, SESSION_BYTE, Lock::Shared))?;
        let _ = self.file.unlock();
        Ok(())
    }

    fn unlock(&self) -> io::Result<()> {
        self.file.unlock()?;
        #[cfg(not(windows))]
        let _ = rhizodb_shm::unlock(&self.file, SESSION_BYTE, 1);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let _ = rhizodb_shm::unlock(&self.file, WRITER_BYTE, 1);
        Ok(())
    }

    fn identity(&self) -> io::Result<(u64, u128)> {
        let id = rhizodb_shm::file_id(&self.file)?;
        Ok((id.volume, id.file))
    }

    fn set_block_count(&self, count: u64) -> io::Result<()> {
        self.file.set_len(self.size.offset(count)?)
    }

    fn sync(&self) -> io::Result<()> {
        if cfg!(windows) && self.read_only {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Windows flushes a file only through a handle with write access",
            ));
        }
        self.sync.sync(&self.file)
    }
}

#[cfg(unix)]
fn read_exact_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buffer, offset)
}

#[cfg(unix)]
fn write_all_at(file: &File, buffer: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buffer, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buffer.is_empty() {
        match std::os::windows::fs::FileExt::seek_read(file, buffer, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "read past the end of the file",
                ));
            }
            Ok(read) => {
                buffer = &mut buffer[read..];
                offset += read as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(locked_elsewhere(error)),
        }
    }
    Ok(())
}

#[cfg(windows)]
const ERROR_LOCK_VIOLATION: i32 = 33;

#[cfg(windows)]
fn locked_elsewhere(error: io::Error) -> io::Error {
    if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION) {
        io::Error::new(
            io::ErrorKind::WouldBlock,
            "the database file is already open",
        )
    } else {
        error
    }
}

// ast-grep-ignore
// A phase 1 reader's whole-file shared lock refuses writes for the moment it checks for -shm.
#[cfg(windows)]
fn write_all_at(file: &File, buffer: &[u8], offset: u64) -> io::Result<()> {
    let start = Instant::now();
    let mut pause = Duration::from_micros(100);
    loop {
        match write_all_at_once(file, buffer, offset) {
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    && start.elapsed() < WRITE_PATIENCE =>
            {
                WRITE_RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                thread::sleep(pause);
                pause = pause.saturating_mul(2).min(LONGEST_LOCK_PAUSE);
            }
            outcome => return outcome,
        }
    }
}

#[cfg(windows)]
static WRITE_RETRIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many times a write of this process to a database file has waited behind another process's
/// lock on the file.
#[cfg(all(windows, feature = "test-hooks"))]
pub(crate) fn write_retries() -> u64 {
    WRITE_RETRIES.load(std::sync::atomic::Ordering::Relaxed)
}

/// How many times a write of this process to a database file has waited behind another process's
/// lock on the file, which only Windows makes a write do.
#[cfg(all(not(windows), feature = "test-hooks"))]
pub(crate) fn write_retries() -> u64 {
    0
}

#[cfg(windows)]
const WRITE_PATIENCE: Duration = Duration::from_secs(2);

#[cfg(windows)]
fn write_all_at_once(file: &File, mut buffer: &[u8], mut offset: u64) -> io::Result<()> {
    while !buffer.is_empty() {
        match std::os::windows::fs::FileExt::seek_write(file, buffer, offset) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(written) => {
                buffer = &buffer[written..];
                offset += written as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(locked_elsewhere(error)),
        }
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
#[path = "os_fs.test.rs"]
mod tests;

#[cfg(all(test, windows))]
#[path = "os_fs_windows.test.rs"]
mod windows_tests;
