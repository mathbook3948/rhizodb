use std::io;
use std::path::Path;
use std::sync::Arc;

use crate::error::ErrorKind;
use crate::storage::ReadTransaction;
use crate::storage::StorageError;
use crate::storage::copy_tables;

use super::block_file::BlockFile;
use super::block_file::BlockSize;
use super::block_file::FileSystem;
use super::error::EngineError;
use super::mem_fs::MemFile;
use super::mem_fs::MemFs;
use super::os_fs::OsFile;
use super::os_fs::OsFs;
use super::session::SideFile;
use super::snapshot::install;
use super::store::Engine;
use super::store::EngineOptions;
use super::store::staging_name;
use super::stray_log;
use super::stray_log::Place;
use super::stray_log::Verdict;
use super::stray_log::adopt;
use super::wal::segment_files;
use super::wal::segment_name;

/// The file system a database lives on: a directory of the operating system's, or memory.
#[derive(Debug)]
pub(crate) enum AnyFs {
    Os(OsFs),
    Memory(MemFs),
    #[cfg(test)]
    Sim(super::sim_fs::SimFs),
}

#[derive(Debug)]
pub(crate) enum AnyFile {
    Os(OsFile),
    Memory(MemFile),
    #[cfg(test)]
    Sim(super::sim_fs::SimFile),
}

impl FileSystem for AnyFs {
    type File = AnyFile;

    fn create(&self, name: &str, size: BlockSize) -> io::Result<AnyFile> {
        match self {
            AnyFs::Os(fs) => fs.create(name, size).map(AnyFile::Os),
            AnyFs::Memory(fs) => fs.create(name, size).map(AnyFile::Memory),
            #[cfg(test)]
            AnyFs::Sim(fs) => fs.create(name, size).map(AnyFile::Sim),
        }
    }

    fn open(&self, name: &str, size: BlockSize) -> io::Result<AnyFile> {
        match self {
            AnyFs::Os(fs) => fs.open(name, size).map(AnyFile::Os),
            AnyFs::Memory(fs) => fs.open(name, size).map(AnyFile::Memory),
            #[cfg(test)]
            AnyFs::Sim(fs) => fs.open(name, size).map(AnyFile::Sim),
        }
    }

    fn holds_bytes(&self, name: &str) -> io::Result<bool> {
        match self {
            AnyFs::Os(fs) => fs.holds_bytes(name),
            AnyFs::Memory(fs) => fs.holds_bytes(name),
            #[cfg(test)]
            AnyFs::Sim(fs) => fs.holds_bytes(name),
        }
    }

    fn hold_alone(&self, name: &str) -> io::Result<Box<dyn Send>> {
        match self {
            AnyFs::Os(fs) => fs.hold_alone(name),
            AnyFs::Memory(fs) => fs.hold_alone(name),
            #[cfg(test)]
            AnyFs::Sim(fs) => fs.hold_alone(name),
        }
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        match self {
            AnyFs::Os(fs) => fs.rename(from, to),
            AnyFs::Memory(fs) => fs.rename(from, to),
            #[cfg(test)]
            AnyFs::Sim(fs) => fs.rename(from, to),
        }
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        match self {
            AnyFs::Os(fs) => fs.remove(name),
            AnyFs::Memory(fs) => fs.remove(name),
            #[cfg(test)]
            AnyFs::Sim(fs) => fs.remove(name),
        }
    }

    fn names(&self) -> io::Result<Vec<String>> {
        match self {
            AnyFs::Os(fs) => fs.names(),
            AnyFs::Memory(fs) => fs.names(),
            #[cfg(test)]
            AnyFs::Sim(fs) => fs.names(),
        }
    }

    fn sync_names(&self) -> io::Result<()> {
        match self {
            AnyFs::Os(fs) => fs.sync_names(),
            AnyFs::Memory(fs) => fs.sync_names(),
            #[cfg(test)]
            AnyFs::Sim(fs) => fs.sync_names(),
        }
    }

    fn open_side(&self, name: &str) -> io::Result<Box<dyn SideFile>> {
        match self {
            AnyFs::Os(fs) => fs.open_side(name),
            AnyFs::Memory(fs) => fs.open_side(name),
            #[cfg(test)]
            AnyFs::Sim(fs) => fs.open_side(name),
        }
    }

    fn remove_side(&self, name: &str) -> io::Result<()> {
        match self {
            AnyFs::Os(fs) => fs.remove_side(name),
            AnyFs::Memory(fs) => fs.remove_side(name),
            #[cfg(test)]
            AnyFs::Sim(fs) => fs.remove_side(name),
        }
    }

    fn create_side(&self, name: &str) -> io::Result<Box<dyn SideFile>> {
        match self {
            AnyFs::Os(fs) => fs.create_side(name),
            AnyFs::Memory(fs) => fs.create_side(name),
            #[cfg(test)]
            AnyFs::Sim(fs) => fs.create_side(name),
        }
    }
}

impl BlockFile for AnyFile {
    fn read(&self, first: u64, buffer: &mut [u8]) -> io::Result<()> {
        match self {
            AnyFile::Os(file) => file.read(first, buffer),
            AnyFile::Memory(file) => file.read(first, buffer),
            #[cfg(test)]
            AnyFile::Sim(file) => file.read(first, buffer),
        }
    }

    fn write(&self, first: u64, buffer: &[u8]) -> io::Result<()> {
        match self {
            AnyFile::Os(file) => file.write(first, buffer),
            AnyFile::Memory(file) => file.write(first, buffer),
            #[cfg(test)]
            AnyFile::Sim(file) => file.write(first, buffer),
        }
    }

    fn block_count(&self) -> io::Result<u64> {
        match self {
            AnyFile::Os(file) => file.block_count(),
            AnyFile::Memory(file) => file.block_count(),
            #[cfg(test)]
            AnyFile::Sim(file) => file.block_count(),
        }
    }

    fn is_empty(&self) -> io::Result<bool> {
        match self {
            AnyFile::Os(file) => file.is_empty(),
            AnyFile::Memory(file) => file.is_empty(),
            #[cfg(test)]
            AnyFile::Sim(file) => file.is_empty(),
        }
    }

    fn lock(&self) -> io::Result<()> {
        match self {
            AnyFile::Os(file) => file.lock(),
            AnyFile::Memory(file) => file.lock(),
            #[cfg(test)]
            AnyFile::Sim(file) => file.lock(),
        }
    }

    fn lock_shared(&self) -> io::Result<()> {
        match self {
            AnyFile::Os(file) => file.lock_shared(),
            AnyFile::Memory(file) => file.lock_shared(),
            #[cfg(test)]
            AnyFile::Sim(file) => file.lock_shared(),
        }
    }

    fn lock_session(&self, first: bool) -> io::Result<()> {
        match self {
            AnyFile::Os(file) => file.lock_session(first),
            AnyFile::Memory(file) => file.lock_session(first),
            #[cfg(test)]
            AnyFile::Sim(file) => file.lock_session(first),
        }
    }

    fn lock_writer_slot(&self, slot: usize) -> io::Result<()> {
        match self {
            AnyFile::Os(file) => file.lock_writer_slot(slot),
            AnyFile::Memory(file) => file.lock_writer_slot(slot),
            #[cfg(test)]
            AnyFile::Sim(file) => file.lock_writer_slot(slot),
        }
    }

    fn unlock(&self) -> io::Result<()> {
        match self {
            AnyFile::Os(file) => file.unlock(),
            AnyFile::Memory(file) => file.unlock(),
            #[cfg(test)]
            AnyFile::Sim(file) => file.unlock(),
        }
    }

    fn held_elsewhere(&self) -> io::Result<bool> {
        match self {
            AnyFile::Os(file) => file.held_elsewhere(),
            AnyFile::Memory(file) => file.held_elsewhere(),
            #[cfg(test)]
            AnyFile::Sim(file) => file.held_elsewhere(),
        }
    }

    fn identity(&self) -> io::Result<(u64, u128)> {
        match self {
            AnyFile::Os(file) => file.identity(),
            AnyFile::Memory(file) => file.identity(),
            #[cfg(test)]
            AnyFile::Sim(file) => file.identity(),
        }
    }

    fn set_block_count(&self, count: u64) -> io::Result<()> {
        match self {
            AnyFile::Os(file) => file.set_block_count(count),
            AnyFile::Memory(file) => file.set_block_count(count),
            #[cfg(test)]
            AnyFile::Sim(file) => file.set_block_count(count),
        }
    }

    fn sync(&self) -> io::Result<()> {
        match self {
            AnyFile::Os(file) => file.sync(),
            AnyFile::Memory(file) => file.sync(),
            #[cfg(test)]
            AnyFile::Sim(file) => file.sync(),
        }
    }
}

const MEMORY_NAME: &str = "memory";

const MOST_SYMLINKS: usize = 40;

// ast-grep-ignore
// One look at the path: `stored` says whether the file was there, so `real` is its stored name rather than the spelling the path gave, and every answer about the file's other names comes from that look, never from a later one that another process's creation can make disagree with it.
#[derive(Debug)]
struct Resolved {
    real: Place,
    given: Place,
    stored: bool,
}

impl Resolved {
    fn of(path: &Path) -> io::Result<Self> {
        let mut at = path.to_path_buf();
        for _ in 0..MOST_SYMLINKS {
            match std::fs::symlink_metadata(&at) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    let target = std::fs::read_link(&at)?;
                    at = at.parent().unwrap_or(Path::new("")).join(target);
                }
                Ok(_) => {
                    refuse_hard_links(&at)?;
                    return Self::reaching(path, &at);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Self::reaching(path, &at);
                }
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "the database path {} passes through more than {MOST_SYMLINKS} symlinks",
                path.display()
            ),
        ))
    }

    // ast-grep-ignore
    // Only a symlink had a log of its own, so a path that is no symlink counts as the file it names, under the file's stored name.
    fn reaching(path: &Path, file: &Path) -> io::Result<Self> {
        let (real, stored) = match Place::of_stored_file(file)? {
            Some(real) => (real, true),
            None => (Place::of_missing_file(file)?, false),
        };
        let given = if file == path {
            real.clone()
        } else {
            Place::of(path)?
        };
        Ok(Self {
            real,
            given,
            stored,
        })
    }

    fn fs(&self) -> Arc<AnyFs> {
        Arc::new(AnyFs::Os(OsFs::new(&self.real.directory)))
    }

    // ast-grep-ignore
    // The files of the file's directory for an open that holds the file alone, claimed in the process first, since closing any descriptor of the file drops every classic `fcntl` lock that a session or read-only open of it in this process holds.
    fn exclusive_fs(&self) -> io::Result<Arc<AnyFs>> {
        Ok(Arc::new(AnyFs::Os(OsFs::exclusive(
            &self.real.directory,
            &self.real.name,
        )?)))
    }

    // ast-grep-ignore
    // Every place whose name a log beside the file carries other than the file's stored name: the symlink the path gave, and every other name beside the file or that symlink that reaches the very file, as another letter case or short name does on a volume that ignores letter case. Another spelling reaches only the file it names, so a case-sensitive volume's other file of that spelling never counts.
    fn strays(&self) -> io::Result<Vec<Place>> {
        let mut strays = Vec::new();
        if self.given != self.real && !self.given.segments()?.is_empty() {
            strays.push(self.given.clone());
        }
        if !self.stored {
            return Ok(strays);
        }
        let file = self.real.path();
        let mut directories = vec![&self.real.directory];
        if self.given.directory != self.real.directory {
            directories.push(&self.given.directory);
        }
        for directory in directories {
            let own = (directory == &self.real.directory).then_some(self.real.name.as_str());
            for name in other_names_with_a_log(directory, own, &file)? {
                let place = Place {
                    directory: directory.clone(),
                    name,
                };
                if !strays.contains(&place) {
                    strays.push(place);
                }
            }
        }
        Ok(strays)
    }

    // ast-grep-ignore
    // The strays whose verdict is `verdict`.
    fn strays_judged(&self, verdict: impl Fn(Verdict) -> bool) -> Result<Vec<Place>, EngineError> {
        let mut judged = Vec::new();
        for stray in self.strays()? {
            if verdict(stray_log::holds_the_log(&self.real, &stray)?) {
                judged.push(stray);
            }
        }
        Ok(judged)
    }

    // ast-grep-ignore
    // The strays whose segments may hold the file's log, which every open that writes moves under the file's name and a read-only open refuses for; a set that names another database or log is stale, and a damaged one counts only once the file's own log is missing.
    fn logs_elsewhere(&self) -> Result<Vec<Place>, EngineError> {
        self.strays_judged(|verdict| matches!(verdict, Verdict::Log | Verdict::Unsure))
    }

    // ast-grep-ignore
    // The strays whose segments name no database and include one that cannot be opened or read, which an open that writes removes only once it found the file's own log whole without them, where they lie under another name of the file itself.
    fn damaged(&self) -> Result<Vec<Place>, EngineError> {
        self.strays_judged(|verdict| matches!(verdict, Verdict::Damaged(_)))
    }

    // ast-grep-ignore
    // Removes, as a best effort, every damaged stray set under another name of the file itself, once an open holds the file's lock and found its own log whole, or an install replaced the file.
    fn remove_damaged(&self, damaged: &[(Place, u128)]) {
        for (stray, database) in damaged {
            if self.is_another_name_of_the_file(stray) {
                stray_log::remove_damaged(stray, *database);
            }
        }
    }

    // ast-grep-ignore
    // Whether a stray set lies beside the file under another name of the file itself rather than of a symlink, the one kind whose numbers the file's own new log can take on a volume that ignores letter case.
    fn is_another_name_of_the_file(&self, stray: &Place) -> bool {
        stray.directory == self.real.directory
            && !std::fs::symlink_metadata(stray.path()).is_ok_and(|m| m.file_type().is_symlink())
    }

    // ast-grep-ignore
    // Whether an open that writes has strays to move or remove before it opens the file.
    fn needs_reconciling(&self) -> Result<bool, EngineError> {
        for stray in self.strays()? {
            if stray_log::holds_the_log(&self.real, &stray)? != Verdict::Stale
                || self.is_another_name_of_the_file(&stray)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

// ast-grep-ignore
// Moves every stray set that may hold the file's log under the file's name, as `adopt` checks and does, and removes a stale set that lies under another name of the file itself, whose numbers the file's own new log could otherwise take; a stale set beside a symlink stays, as it never collides, and a damaged set waits for the open, which alone can tell whether the file needs it. Returns the damaged sets.
fn reconcile(
    resolved: &Resolved,
    options: EngineOptions,
) -> Result<Vec<(Place, u128)>, EngineError> {
    let mut damaged = Vec::new();
    for stray in resolved.strays()? {
        match stray_log::holds_the_log(&resolved.real, &stray)? {
            Verdict::Stale if resolved.is_another_name_of_the_file(&stray) => {
                stray_log::remove_stale(&resolved.real, &stray)?;
            }
            Verdict::Stale => {}
            Verdict::Damaged(database) => damaged.push((stray, database)),
            Verdict::Log | Verdict::Unsure => adopt(&resolved.real, &stray, options)?,
        }
    }
    Ok(damaged)
}

// ast-grep-ignore
// Every name in `directory` other than `own` that reaches `file`, a canonical path, and has log segments named after it.
fn other_names_with_a_log(
    directory: &Path,
    own: Option<&str>,
    file: &Path,
) -> io::Result<Vec<String>> {
    let mut checked: Vec<String> = Vec::new();
    let mut found = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let Ok(name) = entry?.file_name().into_string() else {
            continue;
        };
        let Some((base, _)) = name.rsplit_once("-wal-") else {
            continue;
        };
        if Some(base) == own
            || checked.iter().any(|known| known == base)
            || super::wal::segment_sequence(base, &name).is_none()
        {
            continue;
        }
        checked.push(base.to_owned());
        if std::fs::canonicalize(directory.join(base)).ok().as_deref() == Some(file) {
            found.push(base.to_owned());
        }
    }
    found.sort();
    Ok(found)
}

fn refuse_hard_links(real: &Path) -> io::Result<()> {
    let links = link_count(real)?;
    if links > 1 {
        let others = other_names(real);
        let hint = if others.is_empty() {
            String::new()
        } else {
            let noun = if others.len() == 1 { "name" } else { "names" };
            format!(
                ", or remove its other {noun} {} beside it, as a backup that could not remove its \
                 staging name leaves",
                others.join(", ")
            )
        };
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "the database file {} has {links} hard links, and the log segments beside it \
                 are named after one of them, so copy the file instead of linking it{hint}",
                real.display()
            ),
        ));
    }
    Ok(())
}

// ast-grep-ignore
// The other names of the file at `real` in its own directory, found by the file's identity rather than by a name pattern, so a staging name of a live backup, a leftover copy, or a name in another letter case never passes for the second link. The file's own entry is skipped both by the typed name and by the name the canonical path spells, since the typed name can differ from the stored one as a short name, another Unicode normalization or another letter case, and a canonical path of a file with several links may spell another of them.
fn other_names(real: &Path) -> Vec<String> {
    let Some(directory) = real.parent() else {
        return Vec::new();
    };
    let Ok(canonical) = std::fs::canonicalize(real) else {
        return Vec::new();
    };
    let (Some(own), Some(typed)) = (canonical.file_name(), real.file_name()) else {
        return Vec::new();
    };
    let directory = if directory.as_os_str().is_empty() {
        Path::new(".")
    } else {
        directory
    };
    let (Ok(size), Ok(found)) = (std::fs::metadata(real).map(|m| m.len()), identity(real)) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name() != own && entry.file_name() != typed)
        .filter(|entry| {
            entry
                .metadata()
                .is_ok_and(|metadata| metadata.is_file() && metadata.len() == size)
        })
        .filter(|entry| identity(&entry.path()).is_ok_and(|other| other == found))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

// ast-grep-ignore
// Read without opening the file on Unix, for the same reason as link_count below.
#[cfg(unix)]
fn identity(path: &Path) -> io::Result<(u64, u128)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path)?;
    Ok((metadata.dev(), u128::from(metadata.ino())))
}

#[cfg(windows)]
fn identity(path: &Path) -> io::Result<(u64, u128)> {
    let id = rhizodb_shm::file_id(&std::fs::File::open(path)?)?;
    Ok((id.volume, id.file))
}

// ast-grep-ignore
// Read without opening the file on Unix, since closing any descriptor of a file drops every classic `fcntl` lock the process holds on it.
#[cfg(unix)]
fn link_count(path: &Path) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(std::fs::metadata(path)?.nlink())
}

// ast-grep-ignore
// On Windows a lock belongs to the handle that took it, so opening the file to count its links drops no lock.
#[cfg(windows)]
fn link_count(path: &Path) -> io::Result<u64> {
    rhizodb_shm::link_count(&std::fs::File::open(path)?)
}

/// Opens the database file at `path` with the engine, creating it when there is none. Log
/// segments that an older release named after a symlink to the file move beside the file once
/// the open finds the log missing, or finds that an earlier move stopped part way.
pub(crate) fn open_path(path: &Path, options: EngineOptions) -> Result<Engine<AnyFs>, EngineError> {
    let engine = open_path_deferred(path, options)?;
    engine.finish_open()?;
    Ok(engine)
}

/// Opens the database file at `path` as [`open_path`] does, but leaves every write the open
/// makes to an existing file for [`Engine::finish_open`], as [`Engine::open_deferred`] does.
pub(crate) fn open_path_deferred(
    path: &Path,
    options: EngineOptions,
) -> Result<Engine<AnyFs>, EngineError> {
    let mut resolved = Resolved::of(path)?;
    super::crash_point::reached("exclusive-open-named");
    if !resolved.stored && resolved.strays()?.is_empty() {
        super::store::create_database_if_missing(
            &OsFs::new(&resolved.real.directory),
            &resolved.real.name,
        )?;
        resolved = Resolved::of(path)?;
    }
    let damaged = reconcile(&resolved, options)?;
    let open = || Engine::open_deferred(resolved.exclusive_fs()?, &resolved.real.name, options);
    let engine = match open() {
        Err(EngineError::WalMissing) => {
            for stray in resolved.strays()? {
                adopt(&resolved.real, &stray, options)?;
            }
            open()
        }
        opened => opened,
    }?;
    resolved.remove_damaged(&damaged);
    Ok(engine)
}

/// Opens the database file at `path` as the process of its multi-process session that writes,
/// as [`Engine::open_shared`] does.
pub(crate) fn open_path_shared(
    path: &Path,
    options: EngineOptions,
) -> Result<Engine<AnyFs>, EngineError> {
    let resolved = Resolved::of(path)?;
    super::crash_point::reached("shared-open-named");
    let real = &resolved.real;
    let creating = !resolved.stored;
    super::crash_point::reached("shared-open-resolved");
    if resolved.needs_reconciling()? {
        match open_path(path, options) {
            Ok(engine) => engine.close()?,
            Err(error)
                if is_held(&error) && (creating || resolved.logs_elsewhere()?.is_empty()) => {}
            Err(error) => return Err(error),
        }
    } else if creating {
        super::store::create_database_if_missing(&OsFs::new(&real.directory), &real.name)?;
    }
    let started = std::time::Instant::now();
    let mut pause = std::time::Duration::from_millis(1);
    loop {
        let racing = creating && started.elapsed() < CREATION_RACE;
        let created = match Place::of_file(&real.path()) {
            Ok(created) => created,
            Err(_) if racing => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(std::time::Duration::from_millis(50));
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let fs = OsFs::shared(&created.directory, &created.name)?;
        match Engine::open_shared(Arc::new(AnyFs::Os(fs)), &created.name, options) {
            Err(error)
                if is_held(&error)
                    && started.elapsed() < CREATION_RACE
                    && (creating || created.segments()?.is_empty()) =>
            {
                std::thread::sleep(pause);
                pause = (pause * 2).min(std::time::Duration::from_millis(50));
            }
            outcome => return outcome,
        }
    }
}

// ast-grep-ignore
// How long an open waits for another process that creates the file at once, which holds it exclusively only while it writes the new database, before any log lies beside it, so the two join one session instead of one refusing; an open that found no file waits so, and so does one that finds the file held and still without a log, since every open that holds a database exclusively starts its log before it returns, once the graph above has read the file. A loaded machine or a slow disk stretches that creation, so the bound is generous, and an open that a real exclusive holder keeps out still fails once it passes.
const CREATION_RACE: std::time::Duration = std::time::Duration::from_secs(10);

fn is_held(error: &EngineError) -> bool {
    matches!(error, EngineError::Io(io) if io.kind() == io::ErrorKind::WouldBlock)
}

/// Opens the existing database file at `path` with the engine read-only, as
/// [`Engine::open_read_only`] does. Fails where [`open_path`] would move log segments.
pub(crate) fn open_path_read_only(
    path: &Path,
    options: EngineOptions,
) -> Result<Engine<AnyFs>, EngineError> {
    let resolved = Resolved::of(path)?;
    const STRAY: EngineError = EngineError::ReadOnly(
        "move the log that an older release or a crash left under another name of the file, \
         beside it or beside the symlink the path gave, under the file's name, which one open \
         that writes does",
    );
    let stray = !resolved.logs_elsewhere()?.is_empty();
    if stray && !resolved.real.segments()?.is_empty() {
        return Err(STRAY);
    }
    let damaged = !resolved.damaged()?.is_empty();
    let fs = OsFs::read_only(&resolved.real.directory, &resolved.real.name)?;
    match Engine::open_read_only(Arc::new(AnyFs::Os(fs)), &resolved.real.name, options) {
        Err(EngineError::WalMissing) if stray || damaged => Err(STRAY),
        opened => opened,
    }
}

/// Installs the snapshot `input` streams as the database file at `path`, as
/// [`super::snapshot::install`] does, and opens it.
pub(crate) fn install_path(
    path: &Path,
    input: impl io::Read,
    options: EngineOptions,
    force: bool,
) -> Result<Engine<AnyFs>, EngineError> {
    let resolved = Resolved::of(path)?;
    let damaged = reconcile(&resolved, options)?;
    let engine = install(
        resolved.exclusive_fs()?,
        &resolved.real.name,
        input,
        options,
        force,
    )?;
    resolved.remove_damaged(&damaged);
    Ok(engine)
}

/// A database of the engine that lives in memory and is gone when dropped.
pub(crate) fn in_memory(options: EngineOptions) -> Result<Engine<AnyFs>, EngineError> {
    Engine::open(
        Arc::new(AnyFs::Memory(MemFs::default())),
        MEMORY_NAME,
        options,
    )
}

/// A database of the engine on `fs`, under the name [`in_memory`] gives its file, so that it
/// opens the files a database in memory left on `fs` when it closed.
#[cfg(any(test, fuzzing))]
pub(crate) fn in_memory_on(
    fs: Arc<AnyFs>,
    options: EngineOptions,
) -> Result<Engine<AnyFs>, EngineError> {
    Engine::open(fs, MEMORY_NAME, options)
}

/// Writes the tables `snapshot` sees into a new engine database at `path`, and closes it, which
/// checkpoints its whole log into the file and removes the log's segments. Fails when a segment
/// is left, since the file alone would then miss commits.
pub(crate) fn write_copy(snapshot: &impl ReadTransaction, path: &Path) -> Result<(), StorageError> {
    let resolved = Resolved::of(path).map_err(|error| {
        StorageError::io(
            ErrorKind::Storage,
            format!("cannot back up to {}", path.display()),
            error,
        )
    })?;
    write_copy_on(snapshot, resolved.fs(), &resolved.real.name)
}

/// [`write_copy`] into the database file `name` on `fs`, removing the copy's log segments and
/// staging file when it fails.
pub(crate) fn write_copy_on<F: FileSystem + 'static>(
    snapshot: &impl ReadTransaction,
    fs: Arc<F>,
    name: &str,
) -> Result<(), StorageError> {
    let copied = Engine::open(Arc::clone(&fs), name, EngineOptions::default())
        .map_err(StorageError::from)
        .and_then(|copy| {
            copy_tables(snapshot, &copy)?;
            copy.close().map_err(StorageError::from)
        });
    let left = match segment_files(&*fs, name) {
        Ok(left) => left,
        Err(error) => {
            copied?;
            return Err(StorageError::io(
                ErrorKind::Storage,
                "cannot list the log segments of the backup",
                error,
            ));
        }
    };
    if copied.is_ok() && left.is_empty() {
        return Ok(());
    }
    for sequence in left {
        let _ = fs.remove(&segment_name(name, sequence));
    }
    let _ = fs.remove(&staging_name(name));
    copied?;
    Err(StorageError::new(io::Error::other(
        "closing the copy left a log segment beside it",
    )))
}

#[cfg(test)]
#[path = "any_fs.test.rs"]
mod tests;
