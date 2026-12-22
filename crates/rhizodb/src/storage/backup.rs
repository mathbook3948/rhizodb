use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use super::Storage;
use super::StorageError;
use crate::error::ErrorKind;

static STAGED: AtomicU64 = AtomicU64::new(0);

/// Copies the committed state of `storage`, as one read snapshot sees it, into a new database
/// file at `path`. The copy is written under a staging name in the same directory, synced, and
/// moved into place by a rename that never replaces a file, or linked there and its staging name
/// removed where the file system has no such rename, so `path` holds either nothing or the whole
/// copy, and an existing file at `path` is never replaced.
pub(crate) fn write<S: Storage>(storage: &S, path: &Path) -> Result<(), StorageError> {
    write_with(storage, path, sync_directory)
}

// ast-grep-ignore
// What `write` does, with the sync of the target's directory given, so a test can make it fail.
fn write_with<S: Storage>(
    storage: &S,
    path: &Path,
    sync: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<(), StorageError> {
    let checked = exists(path).map_err(|error| {
        StorageError::io(
            ErrorKind::Storage,
            format!("cannot check whether {} exists", path.display()),
            error,
        )
    });
    if checked? {
        return Err(target_exists(path));
    }
    let collides = storage.names_collide_with(path).map_err(|error| {
        StorageError::io(
            ErrorKind::Storage,
            format!("cannot back up to {}", path.display()),
            error,
        )
    });
    if collides? {
        return Err(StorageError::io(
            ErrorKind::Storage,
            format!("cannot back up to {}", path.display()),
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the database being backed up and a database at that path would each take the \
                 other's file for one of the files it keeps beside its own",
            ),
        ));
    }
    let staging = staging_path(path).map_err(|error| {
        StorageError::io(
            ErrorKind::Storage,
            format!("cannot back up to {}", path.display()),
            error,
        )
    })?;
    let copied = storage
        .begin_read()
        .and_then(|snapshot| S::write_copy(&snapshot, &staging))
        .map_err(|error| {
            error.in_context(|| format!("cannot write the backup to {}", path.display()))
        });
    let published = copied.and_then(|()| {
        publish(
            &staging,
            path,
            rename_without_replacing,
            |from, to| fs::hard_link(from, to),
            |staging| fs::remove_file(staging),
        )?;
        settle(path, identity(path).ok(), sync)
    });
    if published.is_err() {
        let _ = fs::remove_file(&staging);
    }
    published
}

fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn target_exists(path: &Path) -> StorageError {
    StorageError::of_kind(
        ErrorKind::BackupTargetExists,
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("the backup target {} already exists", path.display()),
        ),
    )
}

fn staging_path(path: &Path) -> io::Result<PathBuf> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the backup path does not name a file",
        )
    })?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let mut staged = OsString::from(".");
    staged.push(name);
    staged.push(format!(
        ".backup-{}-{nanos}-{}",
        std::process::id(),
        STAGED.fetch_add(1, Ordering::Relaxed)
    ));
    Ok(path.with_file_name(staged))
}

// ast-grep-ignore
// How often a staging name that a link left is removed again, with a pause that doubles from 10 ms, since a scanner or an indexer that holds the file open on Windows lets go within moments.
const REMOVALS: u32 = 6;

// ast-grep-ignore
// Once the link exists the backup is whole at `path`, so a staging name that cannot be removed is left for the hard-link refusal of an open to name, instead of failing a backup that a retry would then refuse as existing.
fn publish(
    staging: &Path,
    path: &Path,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
    link: impl FnOnce(&Path, &Path) -> io::Result<()>,
    mut remove: impl FnMut(&Path) -> io::Result<()>,
) -> Result<(), StorageError> {
    let failed = |what: &str, error| {
        StorageError::io(
            ErrorKind::Storage,
            format!("cannot {what} {}", path.display()),
            error,
        )
    };
    fs::OpenOptions::new()
        .write(true)
        .open(staging)
        .and_then(|file| rhizodb_shm::DataSync::of(&file).sync(&file))
        .map_err(|error| failed("sync the backup for", error))?;
    match rename(staging, path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Err(target_exists(path));
        }
        Err(rename_error) => match link(staging, path) {
            Ok(()) => {
                let mut pause = std::time::Duration::from_millis(10);
                for removal in 1..=REMOVALS {
                    match remove(staging) {
                        Err(error) if error.kind() != io::ErrorKind::NotFound => {
                            if removal < REMOVALS {
                                std::thread::sleep(pause);
                                pause *= 2;
                            }
                        }
                        _ => break,
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Err(target_exists(path));
            }
            Err(error) => {
                return Err(StorageError::io(
                    ErrorKind::Storage,
                    format!(
                        "cannot move the backup to {} without replacing a file ({rename_error}), \
                         and hard-linking it there failed, so the file system may support \
                         neither",
                        path.display()
                    ),
                    error,
                ));
            }
        },
    }
    Ok(())
}

// ast-grep-ignore
// Makes the name of the backup at `path` durable, and when that fails removes the backup again if `path` still names the copy, the file whose identity, read just after it took the name, is `copy`, so a later backup to it is not refused as one that exists; a file that is not the copy stays. The check and the removal are two calls, so on Unix a file that replaces the copy between them is removed, a window no portable call closes; on Windows the directory needs no sync, so a backup never removes its target there.
fn settle(
    path: &Path,
    copy: Option<Identity>,
    sync: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<(), StorageError> {
    let Err(error) = sync(path) else {
        return Ok(());
    };
    let ours = copy.is_some() && identity(path).ok() == copy;
    let removed = ours && fs::remove_file(path).is_ok();
    let what = if removed {
        format!(
            "cannot sync the directory of {}, so the backup there is not durable and was removed \
             again, and a later backup to it can be made",
            path.display()
        )
    } else {
        format!(
            "cannot sync the directory of {}, so the backup there may not be durable: remove it \
             before backing up to it again",
            path.display()
        )
    };
    Err(StorageError::io(ErrorKind::Storage, what, error))
}

// ast-grep-ignore
// What tells one file apart from another that later takes its name: its volume and file number, which a file system may give a new file once the old one is gone, the time its metadata last changed, and its length.
#[derive(Debug, PartialEq, Eq)]
struct Identity {
    volume: u64,
    file: u128,
    changed: i128,
    length: u64,
}

// ast-grep-ignore
// The identity of the file `path` names, read without opening it on Unix.
#[cfg(unix)]
fn identity(path: &Path) -> io::Result<Identity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::symlink_metadata(path)?;
    Ok(Identity {
        volume: metadata.dev(),
        file: u128::from(metadata.ino()),
        changed: i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec()),
        length: metadata.len(),
    })
}

// ast-grep-ignore
// The identity of the file `path` names.
#[cfg(windows)]
fn identity(path: &Path) -> io::Result<Identity> {
    let file = fs::File::open(path)?;
    let id = rhizodb_shm::file_id(&file)?;
    Ok(Identity {
        volume: id.volume,
        file: id.file,
        changed: 0,
        length: file.metadata()?.len(),
    })
}

// ast-grep-ignore
// No identity where none can be read, so a backup that fails to settle is never removed.
#[cfg(not(any(unix, windows)))]
fn identity(_path: &Path) -> io::Result<Identity> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "this platform cannot read a file's identity",
    ))
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn rename_without_replacing(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::CWD;
    use rustix::fs::RenameFlags;
    Ok(rustix::fs::renameat_with(
        CWD,
        from,
        CWD,
        to,
        RenameFlags::NOREPLACE,
    )?)
}

#[cfg(windows)]
fn rename_without_replacing(from: &Path, to: &Path) -> io::Result<()> {
    rhizodb_shm::rename_without_replacing(from, to)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    windows
)))]
fn rename_without_replacing(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "this platform cannot rename a file without replacing one",
    ))
}

fn sync_directory(path: &Path) -> io::Result<()> {
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    rhizodb_shm::sync_directory(directory)
}

#[cfg(test)]
#[path = "backup.test.rs"]
mod tests;
