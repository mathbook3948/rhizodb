//! How an open elects the first process of a session and how the last process removes the side
//! file, in `join` and `Session::close` in `crates/rhizodb/src/engine/session.rs`: an open takes
//! the gate, checks that its side file is still named, joins, and resets the side file when it is
//! the first; the last process removes the side file while it holds the gate.

use shuttle::sync::Arc;
use shuttle::sync::Mutex;
use shuttle::sync::atomic::AtomicBool;
use shuttle::sync::atomic::AtomicU64;
use shuttle::sync::atomic::AtomicUsize;
use shuttle::sync::atomic::Ordering;
use shuttle::thread;

#[derive(Clone, Copy)]
enum Close {
    /// A close that leaves the session and removes the side file without the gate.
    WithoutTheGate,
    /// What `Session::close` does: it leaves and removes the side file under the gate.
    UnderTheGate,
}

const MAGIC: u64 = 0x5248_495a;

/// One side file: its gate, the count of processes in its session, its layout's magic word, and
/// whether the last process removed its name.
struct Side {
    gate: Mutex<()>,
    members: AtomicUsize,
    magic: AtomicU64,
    removed: AtomicBool,
}

impl Side {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            gate: Mutex::new(()),
            members: AtomicUsize::new(0),
            magic: AtomicU64::new(0),
            removed: AtomicBool::new(false),
        })
    }
}

/// The directory: the side file that the database file's name reaches now.
struct Directory {
    named: Mutex<Arc<Side>>,
}

fn open(directory: &Directory) -> Arc<Side> {
    loop {
        let side = Arc::clone(&directory.named.lock().unwrap());
        let gate = side.gate.lock().unwrap();
        if side.removed.load(Ordering::SeqCst) {
            drop(gate);
            thread::yield_now();
            continue;
        }
        if side.members.fetch_add(1, Ordering::SeqCst) == 0 {
            side.magic.store(0, Ordering::SeqCst);
            thread::yield_now();
            side.magic.store(MAGIC, Ordering::SeqCst);
        } else {
            assert_eq!(
                side.magic.load(Ordering::SeqCst),
                MAGIC,
                "a process joined a side file that its first process had not reset"
            );
        }
        drop(gate);
        return side;
    }
}

fn close(directory: &Directory, side: &Side, close: Close) {
    let gate = match close {
        Close::WithoutTheGate => None,
        Close::UnderTheGate => Some(side.gate.lock().unwrap()),
    };
    if side.members.fetch_sub(1, Ordering::SeqCst) == 1 {
        thread::yield_now();
        side.removed.store(true, Ordering::SeqCst);
        *directory.named.lock().unwrap() = Side::new();
    }
    drop(gate);
}

/// One process opens and closes while two others open, and every process still open must be
/// in a session whose side file the name still reaches.
fn sessions(close_as: Close) {
    let directory = Arc::new(Directory {
        named: Mutex::new(Side::new()),
    });
    let leaving = {
        let directory = Arc::clone(&directory);
        thread::spawn(move || {
            let side = open(&directory);
            close(&directory, &side, close_as);
        })
    };
    let staying: Vec<_> = (0..2)
        .map(|_| {
            let directory = Arc::clone(&directory);
            thread::spawn(move || open(&directory))
        })
        .collect();
    leaving.join().unwrap();
    for process in staying {
        let side = process.join().unwrap();
        assert!(
            !side.removed.load(Ordering::SeqCst),
            "a process stayed in a side file the last process removed"
        );
        assert!(
            Arc::ptr_eq(&side, &directory.named.lock().unwrap()),
            "two sessions hold the database file at once"
        );
    }
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
#[should_panic(expected = "a process stayed in a side file the last process removed")]
fn removing_the_side_file_without_the_gate_strands_a_process_that_joined() {
    shuttle::check_random(|| sessions(Close::WithoutTheGate), schedules());
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn an_election_and_a_removal_under_the_gate_keep_one_session_for_every_open() {
    shuttle::check_random(|| sessions(Close::UnderTheGate), schedules());
    shuttle::check_pct(|| sessions(Close::UnderTheGate), schedules(), 3);
}

/// 10000 schedules, times the scale that `RHIZODB_TEST_SCALE` sets for nightly runs.
fn schedules() -> usize {
    let scale = std::env::var("RHIZODB_TEST_SCALE")
        .ok()
        .and_then(|scale| scale.parse::<usize>().ok())
        .unwrap_or(1);
    10_000 * scale.max(1)
}
