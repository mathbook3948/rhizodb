use std::io;
use std::path::Path;

/// Moves the file at `from` to `to` in one atomic step that never replaces a file: when
/// something already exists at `to`, it fails with [`io::ErrorKind::AlreadyExists`] and leaves
/// both paths as they were. Paths longer than `MAX_PATH` work as they do in `std::fs`. It fails
/// with [`io::ErrorKind::Unsupported`] where this platform has no such move.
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

    const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const DEVICE: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16];
    const UNC: [u16; 2] = [b'\\' as u16, b'\\' as u16];

    // ast-grep-ignore
    // The absolute path in the verbatim form std::fs gives a long path, so a path past MAX_PATH moves without a long-path-aware manifest: `\\?\` before a drive path, and `\\?\UNC\` in place of the leading `\\` of a share.
    pub(super) fn verbatim(path: &Path) -> io::Result<Vec<u16>> {
        let absolute: Vec<u16> = std::path::absolute(path)?
            .as_os_str()
            .encode_wide()
            .collect();
        if absolute.starts_with(&VERBATIM) || absolute.starts_with(&DEVICE) {
            return Ok(absolute);
        }
        let mut wide: Vec<u16> = VERBATIM.to_vec();
        match absolute.strip_prefix(&UNC[..]) {
            Some(share) => {
                wide.extend("UNC\\".encode_utf16());
                wide.extend_from_slice(share);
            }
            None => wide.extend_from_slice(&absolute),
        }
        Ok(wide)
    }

    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let mut wide = verbatim(path)?;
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
        // Without MOVEFILE_REPLACE_EXISTING the move fails with ERROR_ALREADY_EXISTS or ERROR_FILE_EXISTS, which std reads as AlreadyExists, and MOVEFILE_WRITE_THROUGH flushes a move that a volume change turns into a copy and a delete before it returns.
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
