use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use super::block_file::BlockFile;
use super::block_file::BlockSize;
use super::block_file::FileSystem;
use super::block_file::SECTOR_SIZE;
use super::error::EngineError;
use super::layout::WAL_BLOCK;
use super::os_fs::Claim;
use super::os_fs::Look;
use super::os_fs::OsFile;
use super::os_fs::OsFs;
use super::store::Engine;
use super::store::EngineOptions;
use super::store::read_header;
use super::wal::segment_files;
use super::wal::segment_name;
use super::wal::segment_sequence;
use super::wal_format::SegmentHeader;

/// Where a database file, or a symlink to it, lies: a directory and a file name in it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Place {
    pub(crate) directory: PathBuf,
    pub(crate) name: String,
}

impl Place {
    /// The place `path` names, with every symlink and `..` in its directory resolved.
    pub(crate) fn of(path: &Path) -> io::Result<Self> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "the database path {} names no file in UTF-8",
                        path.display()
                    ),
                )
            })?;
        let directory = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        Ok(Self {
            directory: std::fs::canonicalize(directory)?,
            name: name.to_owned(),
        })
    }

    /// The place of the file `path` names, which is no symlink, under the name the file system
    /// stores, whatever letter case, short name, or trailing dots `path` spells it with. A file
    /// that does not exist yet keeps the name `path` gives, as the operating system normalizes
    /// it, which is the name its creation stores.
    pub(crate) fn of_file(path: &Path) -> io::Result<Self> {
        match Self::of_stored_file(path)? {
            Some(stored) => Ok(stored),
            None => Self::of_missing_file(path),
        }
    }

    /// The place of the file `path` names where there is no file yet, under the name `path`
    /// gives, as the operating system normalizes it, which is the name its creation stores.
    pub(crate) fn of_missing_file(path: &Path) -> io::Result<Self> {
        Self::of(&std::path::absolute(path)?)
    }

    /// The place of the file `path` names, which is no symlink, under the name the file system
    /// stores, or `None` when there is no file there.
    pub(crate) fn of_stored_file(path: &Path) -> io::Result<Option<Self>> {
        match std::fs::canonicalize(path) {
            Ok(canonical) => Self::of(&canonical).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.directory.join(&self.name)
    }

    pub(crate) fn segments(&self) -> io::Result<Vec<u64>> {
        segment_files(&OsFs::new(&self.directory), &self.name)
    }

    fn segment(&self, sequence: u64) -> PathBuf {
        self.directory.join(segment_name(&self.name, sequence))
    }
}

/// What the segments named after a stray hold, judged against the database file's header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// The file's log: the segment the header starts the log at is among them, with this
    /// database and the log the header names.
    Log,
    /// Segments of this database that only a replay can place, as one kept for a peer carries the
    /// salt of the older log that wrote it.
    Unsure,
    /// No segment of this database, whose id it carries, but one that cannot be opened or that
    /// holds bytes that are no segment header, as a torn header write leaves, which the file needs
    /// only when its own log is missing, so only an open of the file without them can tell.
    Damaged(u128),
    /// Every segment that holds anything names another database, a segment a crash left before
    /// its header was written holding nothing.
    Stale,
}

/// What the segments named after `stray` hold, as [`Verdict`] tells, for the file at `real`.
pub(crate) fn holds_the_log(real: &Place, stray: &Place) -> Result<Verdict, EngineError> {
    let _look = Look::at(&real.path())?;
    let sector = BlockSize::new(SECTOR_SIZE).ok_or(EngineError::TooLarge)?;
    let database = OsFs::new(&real.directory).open(&real.name, sector)?;
    holds_the_log_read_through(&database, stray)
}

// ast-grep-ignore
// What `holds_the_log` answers, with the database header read through `database`, which lets the lock holder re-check through its own handle, since a Windows lock refuses a read through any other handle, even one of the same process.
fn holds_the_log_read_through(database: &OsFile, stray: &Place) -> Result<Verdict, EngineError> {
    let (header, _) = read_header(database)?;
    let mut ours = false;
    let mut damaged = false;
    for sequence in stray.segments()? {
        let segment = match segment_header(stray, sequence)? {
            Header::Empty => continue,
            Header::Unreadable => {
                damaged = true;
                continue;
            }
            Header::Read(segment) => segment,
        };
        if segment.database_id != header.database_id {
            continue;
        }
        if sequence == header.wal.first_segment && segment.salt == header.wal.salt {
            return Ok(Verdict::Log);
        }
        ours = true;
    }
    Ok(if ours {
        Verdict::Unsure
    } else if damaged {
        Verdict::Damaged(header.database_id)
    } else {
        Verdict::Stale
    })
}

// ast-grep-ignore
// What the first block of a segment holds: nothing yet, as a crash between the segment's creation and its header's write leaves it, a header, or bytes that read as neither.
enum Header {
    Empty,
    Read(SegmentHeader),
    Unreadable,
}

fn segment_header(stray: &Place, sequence: u64) -> Result<Header, EngineError> {
    let unit = BlockSize::new(WAL_BLOCK).ok_or(EngineError::TooLarge)?;
    let Ok(file) = OsFs::new(&stray.directory).open(&segment_name(&stray.name, sequence), unit)
    else {
        return Ok(Header::Unreadable);
    };
    if file.block_count()? == 0 {
        return Ok(Header::Empty);
    }
    let mut block = vec![0; WAL_BLOCK];
    if file.read(0, &mut block).is_err() {
        return Ok(Header::Unreadable);
    }
    if block.iter().all(|&byte| byte == 0) {
        return Ok(Header::Empty);
    }
    Ok(SegmentHeader::decode(&block).map_or(Header::Unreadable, Header::Read))
}

/// Removes the segments named after `stray`, another name of the file at `real`, while it holds
/// the file's lock and every one of them names another database than the file's header, so the
/// file's own new log never meets a segment of the same number on a volume that ignores letter
/// case.
pub(crate) fn remove_stale(real: &Place, stray: &Place) -> Result<(), EngineError> {
    let _claim = Claim::take(real.path())?;
    let directory = OsFs::new(&real.directory);
    let sector = BlockSize::new(SECTOR_SIZE).ok_or(EngineError::TooLarge)?;
    let database = directory.open(&real.name, sector)?;
    database
        .lock_or_refuse_where_unsupported()
        .map_err(|error| match error.kind() {
            io::ErrorKind::Unsupported => refusal(
                real,
                stray,
                "the file system has no file locks, so another process could be using the log",
            ),
            _ => error.into(),
        })?;
    if holds_the_log_read_through(&database, stray)? != Verdict::Stale {
        return Ok(());
    }
    remove_segments(stray)
}

/// Removes the segments named after `stray`, another name of the file whose verdict was
/// [`Verdict::Damaged`] with `database`, once an open of the file holds its lock and found its
/// own log whole without them, so the file's new log never meets a segment of the same number on
/// a volume that ignores letter case. Judges the set again first and leaves it whole when a
/// segment of it now names `database`. Each removal is a best effort, since the open stands
/// without it and a later one tries again: a segment a scanner holds open stays.
pub(crate) fn remove_damaged(stray: &Place, database: u128) {
    let Ok(sequences) = stray.segments() else {
        return;
    };
    for &sequence in &sequences {
        if let Ok(Header::Read(segment)) = segment_header(stray, sequence)
            && segment.database_id == database
        {
            return;
        }
    }
    for sequence in sequences {
        let _ = std::fs::remove_file(stray.segment(sequence));
    }
    let _ = OsFs::new(&stray.directory).sync_names();
}

fn remove_segments(stray: &Place) -> Result<(), EngineError> {
    for sequence in stray.segments()? {
        match std::fs::remove_file(stray.segment(sequence)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "cannot remove the log segment {} that names another database ({error}), \
                         so remove it by hand before opening the database again",
                        stray.segment(sequence).display()
                    ),
                )
                .into());
            }
            _ => {}
        }
    }
    OsFs::new(&stray.directory).sync_names()?;
    Ok(())
}

/// Moves the log segments beside `stray`, under its name, to `real`, the database file `stray`
/// is a symlink to, as a release that named the log after the path it was given left them.
/// Holds the file's lock throughout, and moves nothing unless the segments, after any beside
/// `real`, replay as the file's log. Moves the newest first and syncs both directories after
/// each, so whatever a crash leaves beside `real` lacks the start of the log, which an open
/// through `real` refuses, and the next call finishes the move.
pub(crate) fn adopt(
    real: &Place,
    stray: &Place,
    options: EngineOptions,
) -> Result<(), EngineError> {
    let _claim = Claim::take(real.path())?;
    let directory = OsFs::new(&real.directory);
    let sector = BlockSize::new(SECTOR_SIZE).ok_or(EngineError::TooLarge)?;
    let database = directory.open(&real.name, sector)?;
    database
        .lock_or_refuse_where_unsupported()
        .map_err(|error| match error.kind() {
            io::ErrorKind::Unsupported => refusal(
                real,
                stray,
                "the file system has no file locks, so another process could be using the log",
            ),
            _ => error.into(),
        })?;
    let moving = stray.segments()?;
    let Some(&last_moving) = moving.last() else {
        return Ok(());
    };
    let own = real.segments()?;
    let continues = own
        .iter()
        .zip(last_moving + 1..)
        .all(|(sequence, expected)| *sequence == expected);
    if !continues {
        return Err(refusal(
            real,
            stray,
            "the segments beside the file do not continue the ones beside the symlink, so they \
             may be two logs; remove the set that is stale",
        ));
    }
    let view = View {
        real: directory,
        stray: OsFs::new(&stray.directory),
        real_name: real.name.clone(),
        stray_name: stray.name.clone(),
        moving: moving.clone(),
        database,
    };
    drop(
        Engine::open_read_only(Arc::new(view), &real.name, options).map_err(|error| {
            refusal(
                real,
                stray,
                &format!("they do not replay as the file's log: {error}"),
            )
        })?,
    );
    let stray_directory = OsFs::new(&stray.directory);
    for &sequence in moving.iter().rev() {
        let (from, to) = (stray.segment(sequence), real.segment(sequence));
        std::fs::rename(&from, &to).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "cannot move the log segment {} to {} ({error}), so move it there by hand, \
                     copying it and then removing the original if a rename cannot reach it, \
                     before opening the database again",
                    from.display(),
                    to.display()
                ),
            )
        })?;
        OsFs::new(&real.directory).sync_names()?;
        stray_directory.sync_names()?;
    }
    Ok(())
}

fn refusal(real: &Place, stray: &Place, why: &str) -> EngineError {
    let files = stray.segments().unwrap_or_default();
    let files: Vec<String> = files
        .iter()
        .map(|&sequence| stray.segment(sequence).display().to_string())
        .collect();
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "log segments that an older release named after the symlink {} lie beside it ({}), \
             and none was moved to {} because {why}",
            stray.path().display(),
            files.join(", "),
            real.path().display()
        ),
    )
    .into()
}

#[derive(Debug)]
struct View {
    real: OsFs,
    stray: OsFs,
    real_name: String,
    stray_name: String,
    moving: Vec<u64>,
    database: OsFile,
}

impl View {
    fn moving(&self, name: &str) -> Option<u64> {
        segment_sequence(&self.real_name, name).filter(|sequence| self.moving.contains(sequence))
    }
}

fn unchanged() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "checking a log before moving it changes no file",
    )
}

impl FileSystem for View {
    type File = ViewFile;

    fn create(&self, _name: &str, _size: BlockSize) -> io::Result<ViewFile> {
        Err(unchanged())
    }

    fn open(&self, name: &str, size: BlockSize) -> io::Result<ViewFile> {
        if name == self.real_name {
            return Ok(ViewFile {
                file: self.database.share(size)?,
                locked: true,
            });
        }
        let file = match self.moving(name) {
            Some(sequence) => self
                .stray
                .open(&segment_name(&self.stray_name, sequence), size)?,
            None => self.real.open(name, size)?,
        };
        Ok(ViewFile {
            file,
            locked: false,
        })
    }

    fn rename(&self, _from: &str, _to: &str) -> io::Result<()> {
        Err(unchanged())
    }

    fn remove(&self, _name: &str) -> io::Result<()> {
        Err(unchanged())
    }

    fn names(&self) -> io::Result<Vec<String>> {
        let mut names = self.real.names()?;
        names.extend(
            self.moving
                .iter()
                .map(|&sequence| segment_name(&self.real_name, sequence)),
        );
        names.sort();
        Ok(names)
    }

    fn sync_names(&self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
struct ViewFile {
    file: OsFile,
    locked: bool,
}

impl BlockFile for ViewFile {
    fn read(&self, first: u64, buffer: &mut [u8]) -> io::Result<()> {
        self.file.read(first, buffer)
    }

    fn write(&self, _first: u64, _buffer: &[u8]) -> io::Result<()> {
        Err(unchanged())
    }

    fn block_count(&self) -> io::Result<u64> {
        self.file.block_count()
    }

    fn is_empty(&self) -> io::Result<bool> {
        self.file.is_empty()
    }

    fn lock(&self) -> io::Result<()> {
        if self.locked {
            Ok(())
        } else {
            self.file.lock()
        }
    }

    fn lock_shared(&self) -> io::Result<()> {
        if self.locked {
            Ok(())
        } else {
            self.file.lock_shared()
        }
    }

    fn held_elsewhere(&self) -> io::Result<bool> {
        if self.locked {
            Ok(false)
        } else {
            self.file.held_elsewhere()
        }
    }

    fn identity(&self) -> io::Result<(u64, u128)> {
        self.file.identity()
    }

    fn set_block_count(&self, _count: u64) -> io::Result<()> {
        Err(unchanged())
    }

    fn sync(&self) -> io::Result<()> {
        self.file.sync()
    }
}
