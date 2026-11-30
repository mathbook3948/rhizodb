use std::fs::File;
use std::io;

use crate::check_range;

/// How a byte-range lock is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lock {
    /// Any number of holders at once, and no exclusive holder.
    Shared,
    /// One holder alone.
    Exclusive,
}

/// Takes `kind` over `len` bytes of `file` from `offset`, waiting while another holder keeps
/// it out. On Unix, taking a lock over a range the caller holds converts it in one step.
pub fn lock(file: &File, offset: u64, len: u64, kind: Lock) -> io::Result<()> {
    check_range(offset, len)?;
    sys::lock(file, offset, len, kind, true).map(|_| ())
}

/// Takes `kind` over `len` bytes of `file` from `offset` without waiting, and returns whether
/// it got the lock. A failed try leaves every lock the caller held as it was.
pub fn try_lock(file: &File, offset: u64, len: u64, kind: Lock) -> io::Result<bool> {
    check_range(offset, len)?;
    sys::lock(file, offset, len, kind, false)
}

/// Releases the lock over `len` bytes of `file` from `offset`, which must be exactly the range
/// of one lock the caller took, since Windows releases no other range.
pub fn unlock(file: &File, offset: u64, len: u64) -> io::Result<()> {
    check_range(offset, len)?;
    sys::unlock(file, offset, len)
}

/// Whether another holder keeps `kind` over `len` bytes of `file` from `offset` out, without
/// taking it. On Unix this is a lock test, which needs no write access even for an exclusive
/// kind, and it never sees a lock of the caller's own; on Windows it tries the lock and releases
/// it at once.
pub fn held_elsewhere(file: &File, offset: u64, len: u64, kind: Lock) -> io::Result<bool> {
    check_range(offset, len)?;
    sys::held_elsewhere(file, offset, len, kind)
}

/// Turns the exclusive lock the caller holds over `len` bytes of `file` from `offset` into a
/// shared one, with no moment at which the caller holds neither, so no other process finds the
/// range free in between.
pub fn downgrade(file: &File, offset: u64, len: u64) -> io::Result<()> {
    check_range(offset, len)?;
    sys::downgrade(file, offset, len)
}

#[cfg(unix)]
mod sys {
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::thread;
    use std::time::Duration;

    use super::Lock;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    const SET: libc::c_int = libc::F_OFD_SETLK;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const SET_WAIT: libc::c_int = libc::F_OFD_SETLKW;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const SET: libc::c_int = libc::F_SETLK;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const SET_WAIT: libc::c_int = libc::F_SETLKW;

    const CLASSIC: bool = SET == libc::F_SETLK;

    fn fcntl(
        file: &File,
        command: libc::c_int,
        offset: u64,
        len: u64,
        kind: libc::c_short,
    ) -> io::Result<libc::flock> {
        // SAFETY: `flock` is a plain C struct, for which all zero bytes are a valid value, and
        // open-file-description locks require `l_pid` to be zero.
        let mut range: libc::flock = unsafe { std::mem::zeroed() };
        range.l_type = kind;
        range.l_whence = libc::SEEK_SET as libc::c_short;
        let out_of_range =
            |_| io::Error::new(io::ErrorKind::InvalidInput, "the range passes off_t");
        range.l_start = libc::off_t::try_from(offset).map_err(out_of_range)?;
        range.l_len = libc::off_t::try_from(len).map_err(out_of_range)?;
        // SAFETY: the descriptor is open for as long as `file` is borrowed, and `range` is a
        // valid, initialized `flock` that outlives the call, which these commands read and, for
        // a test, overwrite with the conflicting lock or with `F_UNLCK`.
        let outcome = unsafe { libc::fcntl(file.as_raw_fd(), command, &raw mut range) };
        if outcome == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(range)
        }
    }

    fn flag(kind: Lock) -> libc::c_short {
        (match kind {
            Lock::Shared => libc::F_RDLCK,
            Lock::Exclusive => libc::F_WRLCK,
        }) as libc::c_short
    }

    pub(super) fn lock(
        file: &File,
        offset: u64,
        len: u64,
        kind: Lock,
        wait: bool,
    ) -> io::Result<bool> {
        let mut backoff = Duration::from_micros(50);
        loop {
            let command = if wait { SET_WAIT } else { SET };
            match fcntl(file, command, offset, len, flag(kind)) {
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error)
                    if !wait
                        && matches!(error.raw_os_error(), Some(libc::EAGAIN | libc::EACCES)) =>
                {
                    return Ok(false);
                }
                // ast-grep-ignore
                // Classic locks detect deadlocks per process, so they report false ones between its threads.
                Err(error) if wait && CLASSIC && error.raw_os_error() == Some(libc::EDEADLK) => {
                    thread::sleep(backoff);
                    backoff = (backoff * 2).min(Duration::from_millis(20));
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub(super) fn unlock(file: &File, offset: u64, len: u64) -> io::Result<()> {
        loop {
            match fcntl(file, SET, offset, len, libc::F_UNLCK as libc::c_short) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                outcome => return outcome.map(|_| ()),
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    const GET: libc::c_int = libc::F_OFD_GETLK;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const GET: libc::c_int = libc::F_GETLK;

    pub(super) fn held_elsewhere(
        file: &File,
        offset: u64,
        len: u64,
        kind: Lock,
    ) -> io::Result<bool> {
        let found = fcntl(file, GET, offset, len, flag(kind))?;
        Ok(found.l_type != libc::F_UNLCK as libc::c_short)
    }

    pub(super) fn downgrade(file: &File, offset: u64, len: u64) -> io::Result<()> {
        lock(file, offset, len, Lock::Shared, false).and_then(|got| {
            if got {
                Ok(())
            } else {
                Err(io::Error::other("a downgrade had to wait"))
            }
        })
    }
}

#[cfg(windows)]
mod sys {
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::ERROR_IO_PENDING;
    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::LOCKFILE_EXCLUSIVE_LOCK;
    use windows_sys::Win32::Storage::FileSystem::LOCKFILE_FAIL_IMMEDIATELY;
    use windows_sys::Win32::Storage::FileSystem::LockFileEx;
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
    use windows_sys::Win32::System::IO::GetOverlappedResult;
    use windows_sys::Win32::System::IO::OVERLAPPED;

    use super::Lock;

    fn overlapped(offset: u64) -> OVERLAPPED {
        let mut overlapped = OVERLAPPED::default();
        overlapped.Anonymous.Anonymous.Offset = offset as u32;
        overlapped.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        overlapped
    }

    // ast-grep-ignore
    // A handle opened for overlapped I/O may leave the call pending with the system still writing `overlapped`, so the call waits for its outcome before `overlapped` goes out of scope.
    fn settle(file: &File, done: i32, overlapped: &mut OVERLAPPED) -> io::Result<()> {
        if done != 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error().map(|code| code as u32) != Some(ERROR_IO_PENDING) {
            return Err(error);
        }
        let mut moved = 0;
        // SAFETY: the handle is open for as long as `file` is borrowed, and `overlapped` is the
        // structure of the call still pending on it, which lives until this call has waited for
        // that operation to end, so the system writes it no more once it returns.
        let finished = unsafe {
            GetOverlappedResult(
                file.as_raw_handle() as HANDLE,
                overlapped,
                &raw mut moved,
                1,
            )
        };
        if finished == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub(super) fn lock(
        file: &File,
        offset: u64,
        len: u64,
        kind: Lock,
        wait: bool,
    ) -> io::Result<bool> {
        let mut flags = 0;
        if kind == Lock::Exclusive {
            flags |= LOCKFILE_EXCLUSIVE_LOCK;
        }
        if !wait {
            flags |= LOCKFILE_FAIL_IMMEDIATELY;
        }
        let mut overlapped = overlapped(offset);
        // SAFETY: the handle is open for as long as `file` is borrowed, and `overlapped` lives
        // until `settle` has waited for any part of the call still pending on a handle opened
        // for overlapped I/O, so it outlives every use the system makes of it.
        let locked = unsafe {
            LockFileEx(
                file.as_raw_handle() as HANDLE,
                flags,
                0,
                len as u32,
                (len >> 32) as u32,
                &raw mut overlapped,
            )
        };
        match settle(file, locked, &mut overlapped) {
            Ok(()) => Ok(true),
            Err(error)
                if !wait
                    && error.raw_os_error().map(|code| code as u32)
                        == Some(ERROR_LOCK_VIOLATION) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn unlock(file: &File, offset: u64, len: u64) -> io::Result<()> {
        let mut overlapped = overlapped(offset);
        // SAFETY: as in `lock`, the handle is open and `settle` waits for any part of the call
        // still pending before `overlapped` goes out of scope.
        let unlocked = unsafe {
            UnlockFileEx(
                file.as_raw_handle() as HANDLE,
                0,
                len as u32,
                (len >> 32) as u32,
                &raw mut overlapped,
            )
        };
        settle(file, unlocked, &mut overlapped)
    }

    pub(super) fn held_elsewhere(
        file: &File,
        offset: u64,
        len: u64,
        kind: Lock,
    ) -> io::Result<bool> {
        if !lock(file, offset, len, kind, false)? {
            return Ok(true);
        }
        unlock(file, offset, len)?;
        Ok(false)
    }

    pub(super) fn downgrade(file: &File, offset: u64, len: u64) -> io::Result<()> {
        // ast-grep-ignore
        // The first unlock of a range that a handle holds both ways releases the exclusive lock.
        if !lock(file, offset, len, Lock::Shared, false)? {
            return Err(io::Error::other("a downgrade had to wait"));
        }
        unlock(file, offset, len)
    }
}
