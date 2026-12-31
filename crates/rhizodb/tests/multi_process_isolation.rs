//! Runs the isolation history of `isolation.rs` across several writing processes of one
//! multi-process session at once, each with threads of its own, and checks the whole history
//! for isolation anomalies. The log limit is small, so commits start checkpoints beside reads all
//! along. Processes take the session's write lock in turn and read each
//! other's commits, so the history must still be strictly serializable, with real-time order
//! taken from the clock every process of the machine shares, which the test checks never went
//! back and kept pace with a monotonic clock while the children ran. Every wait on a child is bounded.

mod support;

use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use rhizodb::Database;
use rhizodb::OpenOptions;
use support::history::*;
use support::*;

const DATABASE_ENV: &str = "RHIZODB_ISOLATION_DATABASE";
const FIRST_ENV: &str = "RHIZODB_ISOLATION_FIRST_THREAD";
const SEED_ENV: &str = "RHIZODB_ISOLATION_SEED";
const PER_THREAD_ENV: &str = "RHIZODB_ISOLATION_PER_THREAD";

const PROCESSES: u64 = 3;
const THREADS_PER_PROCESS: u64 = 2;
const FAST_TRANSACTIONS_PER_THREAD: u64 = 80;
const PATIENCE: Duration = Duration::from_secs(120);
const LOG_BYTES: u64 = 1 << 20;
const CLOCK_DRIFT: Duration = Duration::from_millis(250);
const PROGRESS_EVERY: Duration = Duration::from_secs(1);

static CLOCK_READS: AtomicU64 = AtomicU64::new(0);

// Every transaction reads the clock as it starts and as it ends, so the count of reads moves exactly while a transaction of the child moves.
fn counted_wall() -> Moment {
    CLOCK_READS.fetch_add(1, Ordering::Relaxed);
    wall()
}

fn writer_options() -> OpenOptions {
    OpenOptions::new()
        .multi_process(true)
        .checkpoint_log_bytes(LOG_BYTES)
}

fn encode(txn: &Txn) -> String {
    let ops: Vec<String> = txn
        .ops
        .iter()
        .map(|op| match op {
            Op::Read { key, list } => format!(
                "r{key}={}",
                list.iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            Op::Append { key, value } => format!("a{key}={value}"),
        })
        .collect();
    format!(
        "txn {} {} {} {} {} {}",
        txn.thread,
        txn.style,
        txn.start,
        txn.end,
        if txn.outcome == Outcome::Committed {
            "c"
        } else {
            "a"
        },
        ops.join(";")
    )
}

fn decode(id: usize, line: &str) -> Txn {
    let parts: Vec<&str> = line.splitn(7, ' ').collect();
    assert_eq!(parts[0], "txn", "not a transaction: {line}");
    let style = match parts[2] {
        "read" => "read",
        "autocommit" => "autocommit",
        "write" => "write",
        other => panic!("an unknown style {other}"),
    };
    let ops = parts
        .get(6)
        .copied()
        .unwrap_or_default()
        .split(';')
        .filter(|op| !op.is_empty())
        .map(|op| {
            let (head, rest) = op.split_once('=').unwrap();
            let key: i64 = head[1..].parse().unwrap();
            if head.starts_with('r') {
                Op::Read {
                    key,
                    list: rest
                        .split(',')
                        .filter(|value| !value.is_empty())
                        .map(|value| value.parse().unwrap())
                        .collect(),
                }
            } else {
                Op::Append {
                    key,
                    value: rest.parse().unwrap(),
                }
            }
        })
        .collect();
    Txn {
        id,
        thread: parts[1].parse().unwrap(),
        style,
        start: parts[3].parse().unwrap(),
        end: parts[4].parse().unwrap(),
        ops,
        outcome: if parts[5] == "c" {
            Outcome::Committed
        } else {
            Outcome::Aborted
        },
    }
}

#[test]
#[ignore = "child process of the multi-process isolation tests, selected by RHIZODB_ISOLATION_DATABASE"]
fn multi_process_isolation_child() {
    let Ok(path) = std::env::var(DATABASE_ENV) else {
        return;
    };
    let number = |name: &str| -> u64 { std::env::var(name).unwrap().parse().unwrap() };
    let db = Arc::new(writer_options().open(&path).unwrap());
    println!("ready");
    let mut go = String::new();
    std::io::stdin().read_line(&mut go).unwrap();
    let finished = Arc::new(AtomicBool::new(false));
    let progress = {
        let finished = Arc::clone(&finished);
        std::thread::spawn(move || {
            let mut last = CLOCK_READS.load(Ordering::Relaxed);
            while !finished.load(Ordering::Relaxed) {
                std::thread::sleep(PROGRESS_EVERY);
                let reads = CLOCK_READS.load(Ordering::Relaxed);
                if reads != last {
                    println!("progress");
                    last = reads;
                }
            }
        })
    };
    let history = run_threads(
        &db,
        number(SEED_ENV),
        number(PER_THREAD_ENV),
        THREADS_PER_PROCESS,
        number(FIRST_ENV),
        counted_wall,
    );
    finished.store(true, Ordering::Relaxed);
    progress.join().unwrap();
    let mut out = String::new();
    for txn in &history {
        out.push_str(&encode(txn));
        out.push('\n');
    }
    out.push_str("done\n");
    print!("{out}");
}

struct Running {
    child: Child,
    lines: mpsc::Receiver<String>,
}

fn spawn(path: &Path, first: u64, seed: u64, per_thread: u64) -> Running {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "multi_process_isolation_child",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(DATABASE_ENV, path)
        .env(FIRST_ENV, first.to_string())
        .env(SEED_ENV, seed.to_string())
        .env(PER_THREAD_ENV, per_thread.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let (sender, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in stdout.lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    Running { child, lines }
}

impl Running {
    /// Waits, within the bound, for the child to open the database.
    fn ready(&self, process: u64) {
        loop {
            match self.lines.recv_timeout(PATIENCE) {
                Ok(line) if line == "ready" => return,
                Ok(_) => {}
                Err(error) => panic!("process {process} never opened the database: {error}"),
            }
        }
    }

    /// Lets every child begin at once.
    fn go(&mut self) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "go").unwrap();
        stdin.flush().unwrap();
    }

    /// Every transaction the child reported, once it printed that it is done, as long as no
    /// bound passes without a transaction of the child moving.
    fn history(mut self, process: u64) -> Vec<String> {
        let mut found = Vec::new();
        loop {
            match self.lines.recv_timeout(PATIENCE) {
                Ok(line) if line == "done" => break,
                Ok(line) if line.starts_with("txn ") => found.push(line),
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => panic!(
                    "process {process} moved no transaction within {PATIENCE:?}, as a lock that \
                     another process kept would leave it"
                ),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("process {process} exited before it finished its history")
                }
            }
        }
        assert!(
            self.child.wait().unwrap().success(),
            "process {process} failed"
        );
        found
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

fn check_across_processes(seed: u64, per_thread: u64) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("isolation.rhizodb");
    {
        let db = writer_options().open(&path).unwrap();
        for key in 0..KEYS {
            db.execute("INSERT (:K {k: $k, l: []})", &key_parameters(key))
                .unwrap();
        }
    }
    let mut running: Vec<Running> = (0..PROCESSES)
        .map(|process| {
            spawn(
                &path,
                process * THREADS_PER_PROCESS,
                seed.wrapping_add(process),
                per_thread,
            )
        })
        .collect();
    for (process, child) in running.iter().enumerate() {
        child.ready(process as u64);
    }
    let (began, began_wall) = (Instant::now(), wall());
    for child in &mut running {
        child.go();
    }
    let lines: Vec<String> = running
        .into_iter()
        .enumerate()
        .flat_map(|(process, running)| running.history(process as u64))
        .collect();
    let (elapsed, ended_wall) = (began.elapsed(), wall());
    let history: Vec<Txn> = lines
        .iter()
        .enumerate()
        .map(|(id, line)| decode(id, line))
        .collect();
    let drift = (ended_wall - began_wall).abs_diff(elapsed.as_nanos());
    assert!(
        drift <= CLOCK_DRIFT.as_nanos(),
        "the wall clock moved {drift} ns apart from this process's monotonic clock while the \
         children ran, so real-time order across processes is unknown"
    );
    for txn in &history {
        assert!(
            began_wall <= txn.start && txn.start <= txn.end && txn.end <= ended_wall,
            "transaction {} of thread {} ran outside the run by the wall clock",
            txn.id,
            txn.thread
        );
    }
    let finals = final_lists(&Database::open(&path).unwrap());
    let found = anomalies(&history, &finals);
    assert!(
        found.is_empty(),
        "seed {seed} (replay with RHIZODB_TEST_SEED={seed}):\n{}",
        found.join("\n")
    );
    let writers: std::collections::BTreeSet<u64> = history
        .iter()
        .filter(|txn| txn.outcome == Outcome::Committed && txn.appends().next().is_some())
        .map(|txn| txn.thread / THREADS_PER_PROCESS)
        .collect();
    assert_eq!(
        writers.len() as u64,
        PROCESSES,
        "seed {seed}: not every process committed a write"
    );
}

#[test]
fn transactions_of_several_writing_processes_are_strictly_serializable() {
    let replays =
        regression_seeds("transactions_of_several_writing_processes_are_strictly_serializable");
    let fresh = seed();
    for seed in replays.into_iter().chain([fresh, fresh.wrapping_add(1)]) {
        check_across_processes(seed, cases(FAST_TRANSACTIONS_PER_THREAD));
    }
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn long_histories_of_several_writing_processes_are_strictly_serializable() {
    for round in 0..10 {
        check_across_processes(seed().wrapping_add(round), 200);
    }
}

#[test]
fn a_history_round_trips_through_the_lines_a_child_prints() {
    let txn = Txn {
        id: 4,
        thread: 3,
        style: "write",
        start: 10,
        end: 20,
        ops: vec![
            Op::Read {
                key: 1,
                list: vec![5, 6],
            },
            Op::Read {
                key: 2,
                list: vec![],
            },
            Op::Append { key: 2, value: 7 },
        ],
        outcome: Outcome::Aborted,
    };
    let back = decode(4, &encode(&txn));
    assert_eq!(format!("{back:?}"), format!("{txn:?}"));
}
