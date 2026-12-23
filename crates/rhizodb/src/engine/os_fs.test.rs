use super::*;
use crate::engine::session::SideFile;

// ast-grep-ignore
// Off Linux and Android the side file's byte-range locks are classic fcntl locks, which a process loses when it closes any descriptor of the file, so is_named must never open and close one while the process holds its locks. A classic whole-file lock on the side file's own descriptor stands in for those locks here, and it must survive is_named.
#[test]
fn checking_the_side_files_name_keeps_the_processs_classic_locks_on_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizo-shm");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    file.set_len(4096).unwrap();
    let side = OsSide {
        file,
        path: path.clone(),
    };
    rustix::fs::fcntl_lock(
        &side.file,
        rustix::fs::FlockOperation::NonBlockingLockShared,
    )
    .unwrap();
    let other = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let held = || rhizodb_shm::held_elsewhere(&other, 0, 1, rhizodb_shm::Lock::Exclusive).unwrap();
    assert!(
        held(),
        "the classic lock is visible from another description"
    );
    assert!(side.is_named().unwrap());
    assert!(
        held(),
        "is_named closed a descriptor of the side file, which drops every classic lock of the \
         process on it"
    );
}

// ast-grep-ignore
// The process-wide registry reads a database file's identity before an open takes any lock, and a refused second open of the same file in the process must not drop the first open's classic fcntl locks on it either, so a classic whole-file lock on the first open's descriptor stands in for them.
#[test]
fn claiming_a_file_keeps_the_processs_classic_locks_on_it_even_when_the_claim_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizo");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    file.set_len(4096).unwrap();
    rustix::fs::fcntl_lock(&file, rustix::fs::FlockOperation::NonBlockingLockShared).unwrap();
    let other = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let held = || rhizodb_shm::held_elsewhere(&other, 0, 1, rhizodb_shm::Lock::Exclusive).unwrap();
    assert!(
        held(),
        "the classic lock is visible from another description"
    );
    let claim = Claim::take(path.clone()).unwrap();
    assert!(held(), "a claim closed a descriptor of the file it claimed");
    let refused = Claim::take(path.clone()).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
    assert!(
        held(),
        "a refused claim closed a descriptor of the file it claimed"
    );
    drop(claim);
}

// ast-grep-ignore
// The creation step of an open looks at whatever database already lies at its name, which another thread of this process may hold a session on, whose byte-range locks are classic fcntl locks off Linux that the process loses when it closes any descriptor of the file, so the look must never open and close one. A classic whole-file lock on another descriptor stands in for those locks here, and it must survive the look. The stand-in waits for its lock, since a child that another test spawns keeps a copy of every descriptor of this process, a closed writer's among them, until it runs its program.
#[test]
fn creating_a_database_that_lies_at_the_name_keeps_the_processs_classic_locks_on_it() {
    let directory = tempfile::tempdir().unwrap();
    let files = OsFs::new(directory.path());
    crate::engine::store::create_database_if_missing(&files, "graph.rhizodb").unwrap();
    let path = directory.path().join("graph.rhizodb");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    rustix::fs::fcntl_lock(&file, rustix::fs::FlockOperation::LockShared).unwrap();
    let other = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let held = || rhizodb_shm::held_elsewhere(&other, 0, 1, rhizodb_shm::Lock::Exclusive).unwrap();
    assert!(
        held(),
        "the classic lock is visible from another description"
    );
    crate::engine::store::create_database_if_missing(&files, "graph.rhizodb").unwrap();
    assert!(
        held(),
        "creation closed a descriptor of the database file it found"
    );
}

// ast-grep-ignore
// A look closes a descriptor of the file, which would drop the classic fcntl locks of an open off Linux, so a claim waits until the last look ended instead of failing as if the file were open, and a look at a claimed file is refused.
#[test]
fn a_claim_waits_for_every_look_at_the_file_and_then_refuses_the_next_look() {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizo");
    fs::write(&path, [0; 512]).unwrap();
    let first = Look::at(&path).unwrap();
    let second = Look::at(&path).unwrap();
    let ended = AtomicBool::new(false);
    let claim = thread::scope(|scope| {
        let claiming = scope.spawn(|| {
            let claim = Claim::take(path.clone()).unwrap();
            assert!(ended.load(Ordering::SeqCst), "a look still ran");
            claim
        });
        drop(first);
        thread::sleep(Duration::from_millis(20));
        ended.store(true, Ordering::SeqCst);
        drop(second);
        claiming.join().unwrap()
    });
    assert_eq!(
        Look::at(&path).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(claim);
    drop(Look::at(&path).unwrap());
    drop(Claim::take(path).unwrap());
}
