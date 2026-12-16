//! How an open that finds no side file creates one, in `open_or_create` and `join` in
//! `crates/rhizodb/src/engine/session.rs`: an open that finds the database file locked while no
//! side file lies beside it takes the holder for an open outside any session, so no open of a
//! session may hold the database file before the side file exists, while a reader outside any
//! session must still never read beside a session.

use shuttle::sync::Arc;
use shuttle::sync::Mutex;
use shuttle::sync::atomic::AtomicBool;
use shuttle::sync::atomic::AtomicUsize;
use shuttle::sync::atomic::Ordering;
use shuttle::thread;

/// How both asserts that catch an open of the session being turned away begin, which the
/// `should_panic` of the test that expects it names.
const TURNED_AWAY: &str = "an open of the session was turned away";

#[derive(Clone, Copy)]
enum Create {
    /// An open locks the database file, creates the side file, and unlocks, so an open that
    /// meets that lock may look for the side file before it exists.
    UnderTheDatabaseLock,
    /// What `open_or_create` does: it creates the side file holding nothing, and only the
    /// session's first process locks the database file, while it holds the gate.
    BeforeAnyLock,
}

/// The database file's lock, the side file's name, the side file's gate and count of
/// processes, whether a first process has started a session, and whether a reader outside any
/// session reads the file.
struct Files {
    database: AtomicBool,
    side: AtomicBool,
    gate: Mutex<()>,
    members: AtomicUsize,
    started: AtomicBool,
    reading: AtomicBool,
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
                    "{TURNED_AWAY}: it took a process creating the side file for an open outside any session"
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

/// Whether the open joined the session, rather than finding the database file held by an open
/// outside any session, removing the side file, and opening alone.
fn open(files: &Files, create: Create) -> bool {
    loop {
        find_or_create(files, create);
        let gate = files.gate.lock().unwrap();
        if !files.side.load(Ordering::SeqCst) {
            drop(gate);
            continue;
        }
        if files.members.fetch_add(1, Ordering::SeqCst) == 0 {
            if !try_lock(&files.database) {
                files.members.store(0, Ordering::SeqCst);
                files.side.store(false, Ordering::SeqCst);
                return false;
            }
            files.started.store(true, Ordering::SeqCst);
            assert!(
                !files.reading.load(Ordering::SeqCst),
                "a session started beside a reader outside any session"
            );
            thread::yield_now();
            files.database.store(false, Ordering::SeqCst);
        }
        drop(gate);
        return true;
    }
}

/// A read-only open outside any session: it takes its lock on the database file, reads only if
/// no side file lies beside it then, and leaves the lock when it is done.
fn read_alone(files: &Files) {
    if !try_lock(&files.database) {
        return;
    }
    if !files.side.load(Ordering::SeqCst) {
        files.reading.store(true, Ordering::SeqCst);
        assert!(
            !files.started.load(Ordering::SeqCst),
            "a reader outside any session read beside a session"
        );
        thread::yield_now();
        files.reading.store(false, Ordering::SeqCst);
    }
    files.database.store(false, Ordering::SeqCst);
}

fn files() -> Arc<Files> {
    Arc::new(Files {
        database: AtomicBool::new(false),
        side: AtomicBool::new(false),
        gate: Mutex::new(()),
        members: AtomicUsize::new(0),
        started: AtomicBool::new(false),
        reading: AtomicBool::new(false),
    })
}

/// Three processes open the database file at once, and every one must join the session. With
/// `Create::UnderTheDatabaseLock`, an open is turned away either while it looks for the side
/// file or, once another open has created it, while a third still holds the database file to
/// create it again, so both asserts name the same failure.
fn opens(create: Create) {
    let files = files();
    let processes: Vec<_> = (0..3)
        .map(|_| {
            let files = Arc::clone(&files);
            thread::spawn(move || open(&files, create))
        })
        .collect();
    for process in processes {
        assert!(
            process.join().unwrap(),
            "{TURNED_AWAY}: it found the database file held, with the side file beside it, and took the holder for an open outside any session"
        );
    }
    assert_eq!(files.members.load(Ordering::SeqCst), 3);
}

/// Two processes open the database file while a reader outside any session reads it, and the
/// asserts in `open` and `read_alone` require that no session runs beside that reader.
fn opens_beside_a_reader() {
    let files = files();
    let reader = {
        let files = Arc::clone(&files);
        thread::spawn(move || read_alone(&files))
    };
    let processes: Vec<_> = (0..2)
        .map(|_| {
            let files = Arc::clone(&files);
            thread::spawn(move || open(&files, Create::BeforeAnyLock))
        })
        .collect();
    reader.join().unwrap();
    for process in processes {
        process.join().unwrap();
    }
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

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn creating_the_side_file_before_any_lock_never_starts_a_session_beside_a_reader() {
    shuttle::check_random(opens_beside_a_reader, schedules());
    shuttle::check_pct(opens_beside_a_reader, schedules(), 3);
}

/// 10000 schedules, times the scale that `RHIZODB_TEST_SCALE` sets for nightly runs.
fn schedules() -> usize {
    let scale = std::env::var("RHIZODB_TEST_SCALE")
        .ok()
        .and_then(|scale| scale.parse::<usize>().ok())
        .unwrap_or(1);
    10_000 * scale.max(1)
}
