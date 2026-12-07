use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use rhizodb_shm::Lock;
use rhizodb_shm::Mapping;

// Shared rather than duplicated, since closing a duplicate drops every classic `fcntl` lock.
fn open(path: &Path) -> Arc<File> {
    Arc::new(
        File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .unwrap(),
    )
}

const PATIENCE: Duration = Duration::from_secs(60);

fn try_lock(file: &Arc<File>, offset: u64, len: u64, kind: Lock) -> std::io::Result<bool> {
    let (sender, tried) = mpsc::channel();
    let file = Arc::clone(file);
    thread::spawn(move || {
        let _ = sender.send(rhizodb_shm::try_lock(&file, offset, len, kind));
    });
    tried
        .recv_timeout(PATIENCE)
        .expect("a try of a lock returned at once")
}

#[test]
fn a_mapping_reaches_only_its_words_and_refuses_a_short_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = open(&dir.path().join("words"));
    assert!(Mapping::new(&file, 8).is_err(), "an empty file");
    rhizodb_shm::reserve(&file, 64).unwrap();
    assert!(Mapping::new(&file, 9).is_err(), "a file one word short");
    assert!(Mapping::new(&file, 0).is_err(), "no words");
    let mapping = Mapping::new(&file, 8).unwrap();
    assert_eq!(mapping.words().len(), 8);
}

#[test]
fn two_mappings_of_one_file_share_their_words() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("words");
    let first = open(&path);
    rhizodb_shm::reserve(&first, 4096).unwrap();
    let a = Mapping::new(&first, 512).unwrap();
    let b = Mapping::new(&open(&path), 512).unwrap();
    a.words()[5].store(0, Ordering::Release);
    a.words()[511].store(7, Ordering::Release);
    assert_eq!(b.words()[511].load(Ordering::Acquire), 7);
    assert_eq!(
        b.words()[5].compare_exchange(0, 3, Ordering::AcqRel, Ordering::Acquire),
        Ok(0)
    );
    assert_eq!(a.words()[5].fetch_max(9, Ordering::SeqCst), 3);
    assert_eq!(b.words()[5].load(Ordering::Acquire), 9);
}

#[test]
fn reserve_grows_a_file_and_never_shrinks_it() {
    let dir = tempfile::tempdir().unwrap();
    let file = open(&dir.path().join("grown"));
    rhizodb_shm::reserve(&file, 10_000).unwrap();
    assert_eq!(file.metadata().unwrap().len(), 10_000);
    rhizodb_shm::reserve(&file, 100).unwrap();
    assert_eq!(file.metadata().unwrap().len(), 10_000);
}

#[test]
fn a_file_has_one_identity_through_every_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("one");
    let first = open(&path);
    let link = dir.path().join("link");
    std::fs::hard_link(&path, &link).unwrap();
    let id = rhizodb_shm::file_id(&first).unwrap();
    assert_eq!(rhizodb_shm::file_id(&open(&link)).unwrap(), id);
    assert_eq!(rhizodb_shm::file_id(&open(&path)).unwrap(), id);
    assert_ne!(
        rhizodb_shm::file_id(&open(&dir.path().join("other"))).unwrap(),
        id
    );
}

#[test]
fn a_file_counts_its_hard_links_through_every_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("one");
    let first = open(&path);
    assert_eq!(rhizodb_shm::link_count(&first).unwrap(), 1);
    let link = dir.path().join("link");
    std::fs::hard_link(&path, &link).unwrap();
    assert_eq!(rhizodb_shm::link_count(&first).unwrap(), 2);
    assert_eq!(rhizodb_shm::link_count(&open(&link)).unwrap(), 2);
}

#[test]
fn a_data_sync_keeps_what_was_written_and_the_length_it_grew_to() {
    use std::io::Seek as _;
    use std::io::Write as _;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("synced");
    let file = open(&path);
    let mut handle = &*file;
    handle.seek(std::io::SeekFrom::Start(8_192)).unwrap();
    handle.write_all(b"written").unwrap();
    rhizodb_shm::DataSync::of(&file).sync(&file).unwrap();
    let read = std::fs::read(&path).unwrap();
    assert_eq!(read.len(), 8_199);
    assert_eq!(&read[8_192..], b"written");
}

#[test]
fn a_directory_syncs_after_a_create_and_a_rename_and_stays_removable() {
    let dir = tempfile::tempdir().unwrap();
    drop(open(&dir.path().join("created")));
    std::fs::rename(dir.path().join("created"), dir.path().join("renamed")).unwrap();
    rhizodb_shm::sync_directory(dir.path()).unwrap();
    assert!(dir.path().join("renamed").exists());
    dir.close().unwrap();
}

#[test]
fn a_temporary_directory_is_local() {
    let dir = tempfile::tempdir().unwrap();
    assert!(rhizodb_shm::is_local(&open(&dir.path().join("here"))).unwrap());
}

#[test]
fn a_range_must_hold_a_byte_and_end_before_two_to_the_sixty_three() {
    let dir = tempfile::tempdir().unwrap();
    let file = open(&dir.path().join("locks"));
    assert!(try_lock(&file, 0, 0, Lock::Shared).is_err());
    assert!(try_lock(&file, i64::MAX as u64, 1, Lock::Shared).is_err());
    assert!(try_lock(&file, i64::MAX as u64 - 1, 1, Lock::Shared).unwrap());
}

#[test]
fn locks_on_disjoint_ranges_do_not_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("locks");
    let a = open(&path);
    assert!(try_lock(&a, 100, 1, Lock::Exclusive).unwrap());
    assert!(try_lock(&a, 101, 1, Lock::Exclusive).unwrap());
    rhizodb_shm::unlock(&a, 100, 1).unwrap();
    rhizodb_shm::unlock(&a, 101, 1).unwrap();
}

// Open-file-description locks belong to the handle, so two handles of one process conflict,
// which lets threads of one process take turns and lets the tests run in one process.
#[cfg(any(target_os = "linux", target_os = "android", windows))]
#[test]
fn locks_of_two_handles_in_one_process_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("locks");
    let (a, b) = (open(&path), open(&path));
    assert!(try_lock(&a, 100, 1, Lock::Exclusive).unwrap());
    assert!(!try_lock(&b, 100, 1, Lock::Shared).unwrap());
    rhizodb_shm::unlock(&a, 100, 1).unwrap();
    assert!(try_lock(&b, 100, 1, Lock::Exclusive).unwrap());
}

// Open-file-description locks belong to the handle, so a test through another handle of the
// same process sees them.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_test_through_another_handle_of_one_process_sees_its_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("locks");
    let (a, b) = (open(&path), File::open(&path).unwrap());
    assert!(!rhizodb_shm::held_elsewhere(&b, 100, 1, Lock::Exclusive).unwrap());
    assert!(try_lock(&a, 100, 1, Lock::Shared).unwrap());
    assert!(rhizodb_shm::held_elsewhere(&b, 100, 1, Lock::Exclusive).unwrap());
    assert!(!rhizodb_shm::held_elsewhere(&a, 100, 1, Lock::Exclusive).unwrap());
    rhizodb_shm::unlock(&a, 100, 1).unwrap();
    assert!(!rhizodb_shm::held_elsewhere(&b, 100, 1, Lock::Exclusive).unwrap());
}

// Classic `fcntl` locks belong to the process, so they never conflict within it.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
#[test]
fn classic_locks_of_one_process_never_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("locks");
    let (a, b) = (open(&path), open(&path));
    assert!(try_lock(&a, 100, 1, Lock::Exclusive).unwrap());
    assert!(try_lock(&b, 100, 1, Lock::Exclusive).unwrap());
    rhizodb_shm::unlock(&a, 100, 1).unwrap();
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn proc_is_not_local_and_dev_shm_is() {
    let status = File::open("/proc/self/status").unwrap();
    assert!(
        !rhizodb_shm::is_local(&status).unwrap(),
        "procfs counted as local"
    );
    if Path::new("/dev/shm").is_dir() {
        let dir = tempfile::tempdir_in("/dev/shm").unwrap();
        assert!(rhizodb_shm::is_local(&open(&dir.path().join("here"))).unwrap());
    }
}

// A handle opened for overlapped I/O may leave a lock call pending, which must still take, refuse, and release the lock as a synchronous handle does, without returning while the system still writes the call's structure.
#[cfg(windows)]
#[test]
fn locks_through_handles_opened_for_overlapped_io_take_refuse_and_release_ranges() {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("overlapped");
    let open_overlapped = || {
        Arc::new(
            File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .custom_flags(FILE_FLAG_OVERLAPPED)
                .open(&path)
                .unwrap(),
        )
    };
    let first = open_overlapped();
    let second = open_overlapped();
    for _ in 0..64 {
        rhizodb_shm::lock(&first, 4, 2, Lock::Exclusive).unwrap();
        assert!(!try_lock(&second, 5, 1, Lock::Shared).unwrap());
        assert!(rhizodb_shm::held_elsewhere(&second, 4, 1, Lock::Shared).unwrap());
        rhizodb_shm::downgrade(&first, 4, 2).unwrap();
        assert!(try_lock(&second, 4, 2, Lock::Shared).unwrap());
        rhizodb_shm::unlock(&second, 4, 2).unwrap();
        rhizodb_shm::unlock(&first, 4, 2).unwrap();
        assert!(try_lock(&second, 4, 2, Lock::Exclusive).unwrap());
        rhizodb_shm::unlock(&second, 4, 2).unwrap();
    }
}
