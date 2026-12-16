//! How an open that finds no side file creates one, in `open_or_create` and `join` in
//! `crates/rhizodb/src/engine/session.rs`: an open that finds the database file locked while no
//! side file lies beside it takes the holder for an open outside any session, so no open of a
//! session may hold the database file before the side file exists.

use shuttle::sync::Arc;
use shuttle::sync::Mutex;
use shuttle::sync::atomic::AtomicBool;
use shuttle::sync::atomic::AtomicUsize;
use shuttle::sync::atomic::Ordering;
use shuttle::thread;

#[derive(Clone, Copy)]
enum Create {
    /// An open locks the database file, creates the side file, and unlocks, so an open that
    /// meets that lock may look for the side file before it exists.
    UnderTheDatabaseLock,
    /// What `open_or_create` does: it creates the side file holding nothing, and only the
    /// session's first process locks the database file, while it holds the gate.
    BeforeAnyLock,
}

/// The database file's exclusive lock, the side file's name, and the side file's gate and
/// count of processes, for processes that all open with multi-process access.
struct Files {
    database: AtomicBool,
    side: AtomicBool,
    gate: Mutex<()>,
    members: AtomicUsize,
}

fn try_lock(lock: &AtomicBool) -> bool {
    lock.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

fn find_or_create(files: &Files, create: Create) {
    let mut refused = false;
    loop {
        if files.side.load(Ordering::SeqCst) {
            return;
        }
        match create {
            Create::BeforeAnyLock => {
                files.side.store(true, Ordering::SeqCst);
            }
            Create::UnderTheDatabaseLock => {
                assert!(
                    !refused,
                    "an open of the session was turned away: it took a process creating the side file for an open outside any session"
                );
                if try_lock(&files.database) {
                    thread::yield_now();
                    files.side.store(true, Ordering::SeqCst);
                    files.database.store(false, Ordering::SeqCst);
                } else {
                    refused = true;
                }
            }
        }
    }
}

fn open(files: &Files, create: Create) {
    find_or_create(files, create);
    let gate = files.gate.lock().unwrap();
    if files.members.fetch_add(1, Ordering::SeqCst) == 0 {
        assert!(
            try_lock(&files.database),
            "an open of the session was turned away: a first process found the database file held by an open of its own session"
        );
        thread::yield_now();
        files.database.store(false, Ordering::SeqCst);
    }
    drop(gate);
}

/// Three processes open the database file at once, and every one must join the session.
fn opens(create: Create) {
    let files = Arc::new(Files {
        database: AtomicBool::new(false),
        side: AtomicBool::new(false),
        gate: Mutex::new(()),
        members: AtomicUsize::new(0),
    });
    let processes: Vec<_> = (0..3)
        .map(|_| {
            let files = Arc::clone(&files);
            thread::spawn(move || open(&files, create))
        })
        .collect();
    for process in processes {
        process.join().unwrap();
    }
    assert_eq!(files.members.load(Ordering::SeqCst), 3);
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
#[should_panic(expected = "an open of the session was turned away")]
fn creating_the_side_file_under_the_database_lock_turns_away_an_open_of_the_session() {
    shuttle::check_random(|| opens(Create::UnderTheDatabaseLock), schedules());
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn creating_the_side_file_before_any_lock_lets_every_open_join() {
    shuttle::check_random(|| opens(Create::BeforeAnyLock), schedules());
    shuttle::check_pct(|| opens(Create::BeforeAnyLock), schedules(), 3);
}

/// 10000 schedules, times the scale that `RHIZODB_TEST_SCALE` sets for nightly runs.
fn schedules() -> usize {
    let scale = std::env::var("RHIZODB_TEST_SCALE")
        .ok()
        .and_then(|scale| scale.parse::<usize>().ok())
        .unwrap_or(1);
    10_000 * scale.max(1)
}
