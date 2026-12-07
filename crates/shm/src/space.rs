use std::fs::File;
use std::io;
use std::path::Path;

/// Which file a handle refers to, the same for every path and hard link that reaches it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId {
    /// The device on Unix, or the volume serial number on Windows.
    pub volume: u64,
    /// The inode on Unix, or the 128-bit file id of `FILE_ID_INFO` on Windows.
    pub file: u128,
}

/// Grows `file` to at least `len` bytes with every block up to `len` reserved, so a later store
/// into a mapping of that range never finds the disk full. It never shrinks the file, and it
/// fails with [`io::ErrorKind::Unsupported`] where the file system cannot reserve blocks. The
/// bytes it adds read as zeros on Unix and as a non-zero pattern on Windows, so a caller writes
/// every byte it reads.
pub fn reserve(file: &File, len: u64) -> io::Result<()> {
    if file.metadata()?.len() >= len {
        return Ok(());
    }
    sys::reserve(file, len)
}

/// Whether `file` lies on a file system of this machine, whose shared mappings and byte-range
/// locks every process that opens the file shares. Only file systems known to be local count:
/// a network file system, any FUSE mount, an unknown type, and a failed query do not.
pub fn is_local(file: &File) -> io::Result<bool> {
    sys::is_local(file)
}

/// The identity of the file `file` refers to.
pub fn file_id(file: &File) -> io::Result<FileId> {
    sys::file_id(file)
}

/// How many hard links the file `file` refers to has: one for a file with a single name.
pub fn link_count(file: &File) -> io::Result<u64> {
    sys::link_count(file)
}

/// How a file's writes are made durable, chosen once for the file: its data together with the
/// metadata needed to read it back, such as its length, but not its times, as `fdatasync` does,
/// where the file system offers that, and everything where it does not. Either way the sync
/// flushes the device's write cache as [`File::sync_all`] does. On Windows only a local NTFS
/// volume offers it, and a driver that reports itself as one but refuses the data-only flush gets
/// a full sync instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataSync {
    data_alone: bool,
}

impl DataSync {
    /// The sync that suits `file`.
    pub fn of(file: &File) -> Self {
        #[cfg(windows)]
        let data_alone = sys::syncs_data_alone(file);
        #[cfg(unix)]
        let data_alone = {
            let _ = file;
            true
        };
        #[cfg(not(any(unix, windows)))]
        let data_alone = {
            let _ = file;
            false
        };
        Self { data_alone }
    }

    /// Makes what was written to `file`, which must be the file this sync was chosen for or
    /// another handle to it, durable.
    pub fn sync(self, file: &File) -> io::Result<()> {
        if !self.data_alone {
            return file.sync_all();
        }
        #[cfg(windows)]
        return sys::sync_data(file);
        #[cfg(not(windows))]
        return file.sync_data();
    }
}

/// Makes every create, rename, and remove of a name in `directory` so far durable. Windows opens
/// a directory only with backup semantics and flushes one only through a handle that may add a
/// file to it, so this opens it that way there, and it returns without a flush where the file
/// system flushes no directory, as FAT does, leaving the names to the file system.
pub fn sync_directory(directory: &Path) -> io::Result<()> {
    #[cfg(windows)]
    return sys::sync_directory(directory);
    #[cfg(not(windows))]
    return File::open(directory)?.sync_all();
}

#[cfg(unix)]
fn unix_link_count(file: &File) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata()?.nlink())
}

#[cfg(unix)]
fn unix_file_id(file: &File) -> io::Result<FileId> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok(FileId {
        volume: metadata.dev(),
        file: u128::from(metadata.ino()),
    })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod sys {
    use std::fs::File;
    use std::io;

    use rustix::fs::FallocateFlags;

    pub(super) use super::unix_file_id as file_id;
    pub(super) use super::unix_link_count as link_count;

    const EXT: u32 = 0xEF53;
    const XFS: u32 = 0x5846_5342;
    const BTRFS: u32 = 0x9123_683E;
    const TMPFS: u32 = 0x0102_1994;
    const RAMFS: u32 = 0x8584_58F6;
    const ZFS: u32 = 0x2FC1_2FC1;
    const F2FS: u32 = 0xF2F5_2010;
    const BCACHEFS: u32 = 0xCA45_1A4E;
    const JFS: u32 = 0x3153_464A;
    const REISERFS: u32 = 0x5265_4973;
    const NILFS: u32 = 0x0000_3434;
    const OVERLAYFS: u32 = 0x794C_7630;
    const LOCAL: [u32; 12] = [
        EXT, XFS, BTRFS, TMPFS, RAMFS, ZFS, F2FS, BCACHEFS, JFS, REISERFS, NILFS, OVERLAYFS,
    ];

    pub(super) fn reserve(file: &File, len: u64) -> io::Result<()> {
        match rustix::fs::fallocate(file, FallocateFlags::empty(), 0, len) {
            Err(rustix::io::Errno::OPNOTSUPP) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the file system cannot reserve blocks for a file",
            )),
            outcome => Ok(outcome?),
        }
    }

    pub(super) fn is_local(file: &File) -> io::Result<bool> {
        let kind = rustix::fs::fstatfs(file)?.f_type as u32;
        Ok(LOCAL.contains(&kind))
    }
}

#[cfg(target_vendor = "apple")]
mod sys {
    use std::fs::File;
    use std::io;

    use rustix::fs::FallocateFlags;

    pub(super) use super::unix_file_id as file_id;
    pub(super) use super::unix_link_count as link_count;

    pub(super) fn reserve(file: &File, len: u64) -> io::Result<()> {
        match rustix::fs::fallocate(file, FallocateFlags::empty(), 0, len) {
            Err(rustix::io::Errno::NOTSUP | rustix::io::Errno::INVAL) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the file system cannot reserve blocks for a file",
            )),
            outcome => Ok(outcome?),
        }
    }

    pub(super) fn is_local(file: &File) -> io::Result<bool> {
        let stat = rustix::fs::fstatfs(file)?;
        let kind: Vec<u8> = stat
            .f_fstypename
            .iter()
            .take_while(|byte| **byte != 0)
            .map(|byte| *byte as u8)
            .collect();
        let fuse = [&b"macfuse"[..], b"osxfuse", b"fuse"]
            .iter()
            .any(|name| kind.starts_with(name));
        Ok(stat.f_flags & libc::MNT_LOCAL as u32 != 0 && !fuse)
    }
}

#[cfg(all(
    unix,
    not(any(target_os = "linux", target_os = "android", target_vendor = "apple"))
))]
mod sys {
    use std::fs::File;
    use std::io;

    pub(super) use super::unix_file_id as file_id;
    pub(super) use super::unix_link_count as link_count;

    pub(super) fn reserve(_: &File, _: u64) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "reserving blocks is not implemented on this platform",
        ))
    }

    pub(super) fn is_local(_: &File) -> io::Result<bool> {
        Ok(false)
    }
}

#[cfg(windows)]
mod sys {
    use std::fs::File;
    use std::fs::OpenOptions;
    use std::io;
    use std::os::windows::fs::FileExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows_sys::Wdk::Storage::FileSystem::NtFlushBuffersFileEx;
    use windows_sys::Win32::Foundation::ERROR_INVALID_FUNCTION;
    use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
    use windows_sys::Win32::Foundation::ERROR_NOT_SUPPORTED;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
    use windows_sys::Win32::Storage::FileSystem::FILE_ADD_FILE;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
    use windows_sys::Win32::Storage::FileSystem::FILE_ID_INFO;
    use windows_sys::Win32::Storage::FileSystem::FILE_REMOTE_PROTOCOL_INFO;
    use windows_sys::Win32::Storage::FileSystem::FILE_STANDARD_INFO;
    use windows_sys::Win32::Storage::FileSystem::FileIdInfo;
    use windows_sys::Win32::Storage::FileSystem::FileRemoteProtocolInfo;
    use windows_sys::Win32::Storage::FileSystem::FileStandardInfo;
    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandleEx;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
    use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    use windows_sys::Win32::System::SystemServices::FLUSH_FLAGS_FILE_DATA_SYNC_ONLY;

    use super::FileId;

    const PATTERN: [u8; 4096] = [0xA5; 4096];

    pub(super) fn reserve(file: &File, len: u64) -> io::Result<()> {
        // ast-grep-ignore
        // A length set on Windows reserves no clusters, and zeros reserve none when compressed.
        let mut at = file.metadata()?.len();
        while at < len {
            let chunk = PATTERN
                .len()
                .min(usize::try_from(len - at).unwrap_or(usize::MAX));
            let written = file.seek_write(&PATTERN[..chunk], at)?;
            at += written as u64;
        }
        file.sync_data()
    }

    // ast-grep-ignore
    // Callers promise that `T` is the plain C struct `class` fills, valid as all zero bytes.
    unsafe fn information<T>(file: &File, class: i32) -> Result<T, io::Error> {
        // SAFETY: the caller promises that all zero bytes are a valid `T`.
        let mut value: T = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open for as long as `file` is borrowed, and the buffer is a
        // `T` of the size passed, which the caller promises is what `class` writes.
        let filled = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle() as HANDLE,
                class,
                (&raw mut value).cast(),
                size_of::<T>() as u32,
            )
        };
        if filled == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(value)
        }
    }

    pub(super) fn is_local(file: &File) -> io::Result<bool> {
        // SAFETY: `FILE_REMOTE_PROTOCOL_INFO` is the plain C struct that this class fills.
        let remote =
            unsafe { information::<FILE_REMOTE_PROTOCOL_INFO>(file, FileRemoteProtocolInfo) };
        match remote {
            Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => {}
            _ => return Ok(false),
        }
        Ok(file_system(file)
            .is_some_and(|kind| ["NTFS", "REFS", "FAT", "FAT32", "EXFAT"].contains(&kind.as_str())))
    }

    fn file_system(file: &File) -> Option<String> {
        let mut name = [0u16; 64];
        // SAFETY: the handle is open for as long as `file` is borrowed, `name` is a writable
        // buffer of the length passed, and the other out pointers are null, which the call
        // permits for information the caller does not want.
        let named = unsafe {
            GetVolumeInformationByHandleW(
                file.as_raw_handle() as HANDLE,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                name.as_mut_ptr(),
                name.len() as u32,
            )
        };
        if named == 0 {
            return None;
        }
        let end = name
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(name.len());
        Some(String::from_utf16_lossy(&name[..end]).to_ascii_uppercase())
    }

    pub(super) fn sync_directory(directory: &Path) -> io::Result<()> {
        let flushed = OpenOptions::new()
            .access_mode(FILE_ADD_FILE | SYNCHRONIZE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(directory)?
            .sync_all();
        match flushed {
            Err(error)
                if [ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED]
                    .map(|code| Some(code as i32))
                    .contains(&error.raw_os_error()) =>
            {
                Ok(())
            }
            flushed => flushed,
        }
    }

    fn refuses_data_alone(error: &io::Error) -> bool {
        [
            ERROR_INVALID_FUNCTION,
            ERROR_INVALID_PARAMETER,
            ERROR_NOT_SUPPORTED,
        ]
        .map(|code| Some(code as i32))
        .contains(&error.raw_os_error())
    }

    pub(super) fn syncs_data_alone(file: &File) -> bool {
        matches!(is_local(file), Ok(true)) && file_system(file).as_deref() == Some("NTFS")
    }

    pub(super) fn sync_data(file: &File) -> io::Result<()> {
        // SAFETY: all zero bytes are a valid `IO_STATUS_BLOCK`, a plain C struct.
        let mut status: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open for as long as `file` is borrowed, this flag takes no
        // parameters, which a null pointer of size zero passes, and `status` is a writable
        // `IO_STATUS_BLOCK`.
        let flushed = unsafe {
            NtFlushBuffersFileEx(
                file.as_raw_handle() as HANDLE,
                FLUSH_FLAGS_FILE_DATA_SYNC_ONLY,
                std::ptr::null(),
                0,
                &raw mut status,
            )
        };
        if flushed >= 0 {
            return Ok(());
        }
        // SAFETY: the call only maps a status code to an error code.
        let code = unsafe { RtlNtStatusToDosError(flushed) };
        match io::Error::from_raw_os_error(code as i32) {
            error if refuses_data_alone(&error) => file.sync_all(),
            error => Err(error),
        }
    }

    pub(super) fn file_id(file: &File) -> io::Result<FileId> {
        // SAFETY: `FILE_ID_INFO` is the plain C struct that this class fills.
        let info = unsafe { information::<FILE_ID_INFO>(file, FileIdInfo) }?;
        Ok(FileId {
            volume: info.VolumeSerialNumber,
            file: u128::from_le_bytes(info.FileId.Identifier),
        })
    }

    pub(super) fn link_count(file: &File) -> io::Result<u64> {
        // SAFETY: `FILE_STANDARD_INFO` is the plain C struct that this class fills.
        let info = unsafe { information::<FILE_STANDARD_INFO>(file, FileStandardInfo) }?;
        Ok(u64::from(info.NumberOfLinks))
    }
}
