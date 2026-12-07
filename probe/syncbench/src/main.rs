use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::time::Instant;

const BLOCK: usize = 4096;
const COMMITS: u64 = 2000;

#[cfg(windows)]
mod nt {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct IoStatusBlock {
        status: usize,
        information: usize,
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtFlushBuffersFileEx(
            handle: *mut core::ffi::c_void,
            flags: u32,
            parameters: *const core::ffi::c_void,
            size: u32,
            iosb: *mut IoStatusBlock,
        ) -> i32;
    }
    pub fn data_sync(file: &std::fs::File) -> std::io::Result<()> {
        let mut iosb = IoStatusBlock { status: 0, information: 0 };
        let status = unsafe {
            NtFlushBuffersFileEx(file.as_raw_handle(), 0x4, core::ptr::null(), 0, &mut iosb)
        };
        if status < 0 {
            return Err(std::io::Error::other(format!("NTSTATUS {status:#x}")));
        }
        Ok(())
    }
}

fn write_at(file: &File, data: &[u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::write_all_at(file, data, offset)
    }
    #[cfg(windows)]
    {
        let mut done = 0;
        while done < data.len() {
            done += std::os::windows::fs::FileExt::seek_write(file, &data[done..], offset + done as u64)?;
        }
        Ok(())
    }
}

fn open(path: &Path, write_through: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(true);
    #[cfg(windows)]
    if write_through {
        std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x8000_0000);
    }
    #[cfg(unix)]
    let _ = write_through;
    let file = options.open(path)?;
    write_at(&file, &vec![0; (COMMITS as usize + 1) * BLOCK], 0)?;
    file.sync_all()?;
    Ok(file)
}

fn run(dir: &Path, label: &str, write_through: bool, sync: &dyn Fn(&File) -> io::Result<()>) -> io::Result<()> {
    let path = dir.join(format!("bench-{label}"));
    let file = open(&path, write_through)?;
    let record = vec![7u8; BLOCK];
    let start = Instant::now();
    for commit in 0..COMMITS {
        write_at(&file, &record, commit * BLOCK as u64)?;
        sync(&file)?;
    }
    let per = start.elapsed().as_secs_f64() * 1e6 / COMMITS as f64;
    println!("{label:<40} {per:>9.1} us per commit");
    drop(file);
    std::fs::remove_file(path)
}

fn main() -> io::Result<()> {
    let dir = std::env::args().nth(1).map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
    run(&dir, "write + sync_all", false, &|f| f.sync_all())?;
    run(&dir, "write + sync_data", false, &|f| f.sync_data())?;
    #[cfg(windows)]
    {
        run(&dir, "write + NtFlushBuffersFileEx data only", false, &nt::data_sync)?;
        run(&dir, "write-through + no flush", true, &|_| Ok(()))?;
        run(&dir, "write-through + sync_all", true, &|f| f.sync_all())?;
        run(&dir, "write-through + data only flush", true, &nt::data_sync)?;
    }
    run(&dir, "write only, no sync", false, &|_| Ok(()))?;
    Ok(())
}
