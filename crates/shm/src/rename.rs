use std::io;
use std::path::Path;

/// Moves the file at `from` to `to` in one step that never replaces a file: when something
/// already exists at `to`, it fails with [`io::ErrorKind::AlreadyExists`] and leaves both paths
/// as they were. The move is durable once this returns. It fails with
/// [`io::ErrorKind::Unsupported`] where this platform has no such move.
pub fn rename_without_replacing(from: &Path, to: &Path) -> io::Result<()> {
    sys::rename_without_replacing(from, to)
}

#[cfg(windows)]
mod sys {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a path holds a NUL character",
            ));
        }
        wide.push(0);
        Ok(wide)
    }

    pub(super) fn rename_without_replacing(from: &Path, to: &Path) -> io::Result<()> {
        let from = wide(from)?;
        let to = wide(to)?;
        // ast-grep-ignore
        // Without MOVEFILE_REPLACE_EXISTING the move fails with ERROR_ALREADY_EXISTS or ERROR_FILE_EXISTS, which std reads as AlreadyExists, and MOVEFILE_WRITE_THROUGH returns only once the move is on disk.
        // SAFETY: both arguments are NUL-terminated UTF-16 strings that live across the call,
        // which reads them only during the call.
        let moved = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) };
        if moved == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod sys {
    use std::io;
    use std::path::Path;

    pub(super) fn rename_without_replacing(_: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this crate renames without replacing only on Windows",
        ))
    }
}

#[cfg(all(test, windows))]
#[path = "rename.test.rs"]
mod tests;
