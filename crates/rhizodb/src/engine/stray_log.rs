use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use super::block_file::BlockFile;
use super::block_file::BlockSize;
use super::block_file::FileSystem;
use super::block_file::SECTOR_SIZE;
use super::error::EngineError;
use super::os_fs::OsFile;
use super::os_fs::OsFs;
use super::store::Engine;
use super::store::EngineOptions;
use super::wal::segment_files;
use super::wal::segment_name;
use super::wal::segment_sequence;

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
        Self::of_file_resolved_by(path, |path| std::fs::canonicalize(path), inode_of, listing)
    }

    // ast-grep-ignore
    // The place of_file returns, with `resolve` standing for realpath, `inode` for reading a path's inode number, and `list` for listing a directory.
    fn of_file_resolved_by(
        path: &Path,
        resolve: impl Fn(&Path) -> io::Result<PathBuf>,
        inode: impl Fn(&Path) -> io::Result<Option<u64>>,
        list: impl FnMut(&Path) -> io::Result<Vec<(String, u64)>>,
    ) -> io::Result<Self> {
        let resolved = resolve(path);
        eprintln!(
            "DIAG canonicalize pid={} {} -> {:?}",
            std::process::id(),
            path.display(),
            resolved.as_ref().map(|p| p.display().to_string())
        );
        match resolved {
            Ok(canonical) => Self::of_resolved(&canonical, inode, list),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Self::of(&std::path::absolute(path)?)
            }
            Err(error) => Err(error),
        }
    }

    // ast-grep-ignore
    // The place of `resolved`, a path realpath returned for an existing file, under the name its directory lists for that file, which every lookup of the files beside it by listing matches exactly: realpath on macOS can keep the letter case it was given instead of the stored one. `inode` reads a path's inode number, None for a file that is gone, and `list` lists a directory, again while a listing settles nothing.
    fn of_resolved(
        resolved: &Path,
        inode: impl Fn(&Path) -> io::Result<Option<u64>>,
        mut list: impl FnMut(&Path) -> io::Result<Vec<(String, u64)>>,
    ) -> io::Result<Self> {
        let place = Self::of(resolved)?;
        let Some(inode) = inode(&place.path())? else {
            return Ok(place);
        };
        for _ in 0..LISTING_TRIES {
            let entries = list(&place.directory)?;
            match listed_name(&place.name, inode, entries.clone()) {
                Listed::AsIs => {
                    eprintln!(
                        "DIAG resolved pid={} as-is {} inode {inode}: {entries:?}",
                        std::process::id(),
                        place.name
                    );
                    return Ok(place);
                }
                Listed::As(name) => {
                    eprintln!(
                        "DIAG resolved pid={} {} as {name} inode {inode}: {entries:?}",
                        std::process::id(),
                        place.name
                    );
                    return Ok(Self { name, ..place });
                }
                Listed::Unsettled => {
                    eprintln!(
                        "DIAG unsettled listing for {} inode {inode}: {entries:?}",
                        place.name
                    );
                    std::thread::sleep(std::time::Duration::from_millis(1))
                }
            }
        }
        Err(io::Error::other(format!(
            "the directory {} kept listing the database file {} under no single name, as while \
             other processes rename files into it",
            place.directory.display(),
            place.name
        )))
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

// ast-grep-ignore
// The inode number of the file at `path`, None for a file that is gone. Windows resolves a path to the name the file system stores, so it reads none and keeps the name it resolved.
#[cfg(unix)]
fn inode_of(path: &Path) -> io::Result<Option<u64>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(Some(metadata.ino())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn inode_of(_: &Path) -> io::Result<Option<u64>> {
    Ok(None)
}

// ast-grep-ignore
// The names `directory` lists that are UTF-8, each with its inode number, which is 0 where the platform reports none.
fn listing(directory: &Path) -> io::Result<Vec<(String, u64)>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if let Ok(name) = entry.file_name().into_string() {
            entries.push((name, entry_inode(&entry)));
        }
    }
    Ok(entries)
}

#[cfg(unix)]
fn entry_inode(entry: &std::fs::DirEntry) -> u64 {
    use std::os::unix::fs::DirEntryExt;
    entry.ino()
}

#[cfg(not(unix))]
fn entry_inode(_: &std::fs::DirEntry) -> u64 {
    0
}

// ast-grep-ignore
// How many times an open lists the directory for the name of the file it resolved before it gives up: another process that renames its new database or a staging file into the directory can leave a listing that holds the file under two names or none for a moment.
const LISTING_TRIES: usize = 1000;

// ast-grep-ignore
// What a directory listing says of the name of a file it should list.
#[derive(Debug, PartialEq)]
enum Listed {
    AsIs,
    As(String),
    Unsettled,
}

// ast-grep-ignore
// What `entries`, a directory's names with their inode numbers, say of the file `name` spells with inode `inode`: it is listed as it is, as a volume that keeps letter case and Unicode forms apart always lists it, or under the one other listed name of that inode, however that differs in case or Unicode form, since an open refuses a file with a second hard link before it gets here. A staging name of a new database counts for nothing, since a listing taken while another process renames its new database into place can still hold it beside the new name. A listing with no name or two names of that inode settles nothing.
fn listed_name(name: &str, inode: u64, entries: impl IntoIterator<Item = (String, u64)>) -> Listed {
    let mut listed = Vec::new();
    for (entry, entry_inode) in entries {
        if entry == name {
            return Listed::AsIs;
        }
        if entry_inode == inode && !is_staging_name(&entry) {
            listed.push(entry);
        }
    }
    match <[String; 1]>::try_from(listed) {
        Ok([only]) => Listed::As(only),
        Err(_) => Listed::Unsettled,
    }
}

// ast-grep-ignore
// Whether `entry` is the name a new database is written under before it is renamed into place.
fn is_staging_name(entry: &str) -> bool {
    entry
        .strip_prefix('.')
        .and_then(|rest| rest.strip_suffix(".creating"))
        .is_some_and(|name| super::store::staging_name(name) == entry)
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

#[cfg(test)]
#[path = "stray_log.test.rs"]
mod tests;
