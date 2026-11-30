//! Opens one database file from several child processes at once, one writing with
//! `OpenOptions::multi_process`, beside a second writer in the parent, and the rest read-only, kills them at random points, and checks
//! that every reader reads a whole prefix of the reported commits and catches up with later
//! ones, that a killed writer loses no reported commit, and that the file reopened alone passes
//! `check`.

mod support;

use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::process::Child;
use std::process::ChildStdout;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::Value;
use support::*;

const DATABASE_ENV: &str = "RHIZODB_MULTI_PROCESS_DATABASE";
const MODE_ENV: &str = "RHIZODB_MULTI_PROCESS_MODE";

/// How long the child that stands in for a read-only open of 0.2.0 keeps opening the file.
const OLDER_READER_FOR: Duration = Duration::from_secs(10);

fn writer_options() -> OpenOptions {
    OpenOptions::new().multi_process(true)
}

fn reader_options() -> OpenOptions {
    OpenOptions::new().read_only(true)
}

/// The rounds a database holds, which must be every round from zero to the last.
fn rounds(db: &Database) -> i64 {
    let rows = run(
        db,
        "MATCH (r:Round) RETURN count(r), count(r) - 1 - coalesce(max(r.n), -1)",
    );
    let [Value::Integer(found), Value::Integer(gap)] = rows[0][..] else {
        panic!("expected two integers, got {rows:?}");
    };
    assert_eq!(gap, 0, "the rounds are not a whole prefix");
    found
}

#[test]
#[ignore = "child process of the multi-process tests, selected by RHIZODB_MULTI_PROCESS_DATABASE"]
fn multi_process_child() {
    let Ok(path) = std::env::var(DATABASE_ENV) else {
        return;
    };
    let mut stdout = std::io::stdout();
    match std::env::var(MODE_ENV).as_deref() {
        Ok("write") => {
            let db = writer_options().open(&path).unwrap();
            let start = rounds(&db);
            writeln!(stdout, "ready {start}").unwrap();
            stdout.flush().unwrap();
            for round in start..i64::MAX {
                run(
                    &db,
                    &format!(
                        "INSERT (:Round {{n: {round}, pad: '{}'}})",
                        "x".repeat(2000)
                    ),
                );
                if round % 30 == 29 {
                    db.compact().unwrap();
                }
                writeln!(stdout, "committed {round}").unwrap();
                stdout.flush().unwrap();
            }
        }
        Ok("idle") => {
            let db = writer_options().open(&path).unwrap();
            writeln!(stdout, "ready 0").unwrap();
            stdout.flush().unwrap();
            for line in std::io::stdin().lines() {
                let line = line.unwrap();
                let Some(round) = line.strip_prefix("caught up ") else {
                    continue;
                };
                let until = Instant::now() + CATCH_UP_WITHIN;
                while !rewritten(&db, round) {
                    assert!(
                        Instant::now() < until,
                        "the idle process never read the rewrite of round {round}"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                writeln!(stdout, "caught up {round}").unwrap();
                stdout.flush().unwrap();
            }
            drop(db);
            writeln!(stdout, "still 0").unwrap();
            stdout.flush().unwrap();
        }
        Ok("older-reader") => {
            writeln!(stdout, "ready 0").unwrap();
            stdout.flush().unwrap();
            let side = format!("{path}-shm");
            let until = Instant::now() + OLDER_READER_FOR;
            let mut held = 0;
            while Instant::now() < until {
                let file = std::fs::File::open(&path).unwrap();
                if file.try_lock_shared().is_ok() {
                    held += 1;
                    assert!(
                        std::path::Path::new(&side).exists(),
                        "a session holds the file"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                    file.unlock().unwrap();
                }
                std::thread::sleep(Duration::from_micros(100));
            }
            writeln!(stdout, "held {held}").unwrap();
            stdout.flush().unwrap();
        }
        _ => {
            let db = reader_options().open(&path).unwrap();
            let seen = rounds(&db);
            writeln!(stdout, "ready {seen}").unwrap();
            stdout.flush().unwrap();
            let mut rest = Vec::new();
            std::io::stdin().read_to_end(&mut rest).unwrap();
            writeln!(stdout, "still {}", rounds(&db)).unwrap();
            stdout.flush().unwrap();
        }
    }
}

struct Peer {
    child: Child,
    stdout: BufReader<ChildStdout>,
    committed: Vec<i64>,
}

impl Peer {
    fn spawn(path: &Path, mode: &str) -> (Self, i64) {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["multi_process_child", "--exact", "--ignored", "--nocapture"])
            .env(DATABASE_ENV, path)
            .env(MODE_ENV, mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut peer = Self {
            child,
            stdout,
            committed: Vec::new(),
        };
        let ready = peer.line_starting("ready ").parse().unwrap();
        (peer, ready)
    }

    fn line_starting(&mut self, prefix: &str) -> String {
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "the child exited before printing {prefix:?}"
            );
            let line = line.trim_end();
            if let Some(round) = line.strip_prefix("committed ") {
                self.committed.push(round.parse().unwrap());
            }
            if let Some(rest) = line.strip_prefix(prefix) {
                return rest.to_owned();
            }
        }
    }

    /// Waits until an idle process reads the values that `rewrite_values` wrote in `round`.
    fn wait_caught_up(&mut self, round: u64) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "caught up {round}").unwrap();
        stdin.flush().unwrap();
        assert_eq!(self.line_starting("caught up "), round.to_string());
    }

    fn wait_for_commits(&mut self, at_least: usize) {
        while self.committed.len() < at_least {
            self.line_starting("committed ");
        }
    }

    /// Lets a reader read once more and close, and returns what it read the second time.
    fn close_reader(mut self) -> i64 {
        drop(self.child.stdin.take());
        let still = self.line_starting("still ").parse().unwrap();
        assert!(self.child.wait().unwrap().success());
        still
    }

    /// Kills the child and returns every round it reported as committed.
    fn kill(mut self) -> Vec<i64> {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        let mut rest = String::new();
        self.stdout.read_to_string(&mut rest).ok();
        for line in rest.lines() {
            if let Some(round) = line.strip_prefix("committed ") {
                self.committed.push(round.parse().unwrap());
            }
        }
        std::mem::take(&mut self.committed)
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

fn next(seed: &mut u64) -> u64 {
    *seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *seed;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[test]
fn readers_beside_a_writer_killed_at_random_points_read_whole_prefixes_and_lose_no_commit() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let mut seed = seed();
    let mut reported = 0;
    for life in 0..4 {
        let (mut writer, start) = Peer::spawn(&path, "write");
        assert!(
            start >= reported,
            "life {life}: the writer lost reported commits"
        );
        let mut readers = Vec::new();
        for _ in 0..3 {
            writer.wait_for_commits(1 + (next(&mut seed) % 20) as usize);
            let before = writer.committed.last().copied().unwrap_or(start - 1);
            let (reader, seen) = Peer::spawn(&path, "read");
            assert!(
                seen > before,
                "life {life}: a reader missed a reported commit"
            );
            readers.push((reader, seen));
            let in_parent = rounds(&reader_options().open(&path).unwrap());
            assert!(in_parent >= seen, "life {life}: a later reader read less");
        }
        let joined = writer_options().open(&path).unwrap();
        assert!(rounds(&joined) >= writer.committed.len() as i64);
        drop(joined);
        std::thread::sleep(Duration::from_millis(next(&mut seed) % 30));
        let committed = writer.kill();
        reported = committed.last().map_or(reported, |last| last + 1);
        let victim = (next(&mut seed) % readers.len() as u64) as usize;
        readers.swap_remove(victim).0.kill();
        for (reader, seen) in readers {
            let caught_up = reader.close_reader();
            assert!(
                caught_up >= seen.max(reported),
                "life {life}: a reader missed commits"
            );
        }
    }
    let alone = Database::open(&path).unwrap();
    assert!(rounds(&alone) >= reported);
    alone.check().unwrap();
}

#[test]
fn a_writer_keeps_writing_and_reusing_space_while_readers_come_and_die() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let writer = writer_options().open(&path).unwrap();
    let mut seed = seed();
    let mut readers = Vec::new();
    for round in 0..300 {
        run(
            &writer,
            &format!(
                "INSERT (:Round {{n: {round}, pad: '{}'}})",
                "x".repeat(2000)
            ),
        );
        if round % 20 == 19 {
            writer.compact().unwrap();
        }
        if round % 25 == 0 {
            let (reader, seen) = Peer::spawn(&path, "read");
            assert_eq!(seen, round + 1);
            readers.push((reader, seen));
        }
        if round % 40 == 39 && !readers.is_empty() {
            let victim = (next(&mut seed) % readers.len() as u64) as usize;
            readers.swap_remove(victim).0.kill();
        }
    }
    for (reader, _) in readers {
        assert_eq!(reader.close_reader(), 300, "a reader did not catch up");
    }
    assert_eq!(rounds(&writer), 300);
    writer.check().unwrap();
    drop(writer);
    let alone = Database::open(&path).unwrap();
    assert_eq!(rounds(&alone), 300);
    alone.check().unwrap();
}

#[test]
fn opens_by_a_new_name_are_refused_while_a_writer_s_session_holds_the_file_by_its_old_one() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let renamed = directory.path().join("renamed.rhizodb");
    drop(writer_options().open(&path).unwrap());
    let (mut writer, _) = Peer::spawn(&path, "write");
    writer.wait_for_commits(3);
    std::fs::rename(&path, &renamed).unwrap();
    for (what, options) in [
        ("a writer", writer_options()),
        ("a reader", reader_options()),
    ] {
        let error = options.open(&renamed).unwrap_err();
        assert_eq!(
            error.kind(),
            ErrorKind::DatabaseAlreadyOpen,
            "{what}: {error}"
        );
    }
    let committed = writer.kill();
    std::fs::rename(&renamed, &path).unwrap();
    let db = writer_options().open(&path).unwrap();
    assert!(rounds(&db) >= committed.len() as i64);
}

// ast-grep-ignore
// A copy of the database renamed over the file a live session holds keeps that session's side file beside it, which belongs to the replaced file and not to another build, and the refusal says so.
#[cfg(unix)]
#[test]
fn an_open_of_a_copy_renamed_over_a_file_a_session_holds_is_refused_as_another_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let copy = directory.path().join("copy.rhizodb");
    Database::open(&path).unwrap().backup_to(&copy).unwrap();
    let (mut writer, _) = Peer::spawn(&path, "write");
    writer.wait_for_commits(3);
    std::fs::rename(&copy, &path).unwrap();
    for (what, options) in [
        ("a writer", writer_options()),
        ("a reader", reader_options()),
    ] {
        let error = options.open(&path).unwrap_err();
        assert_eq!(
            error.kind(),
            ErrorKind::DatabaseAlreadyOpen,
            "{what}: {error}"
        );
        assert!(
            error.to_string().contains("session of another file"),
            "{what}: {error}"
        );
    }
    writer.kill();
}

#[test]
fn reader_threads_of_one_process_keep_reading_beside_a_committing_writer() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    drop(writer_options().open(&path).unwrap());
    let (mut writer, _) = Peer::spawn(&path, "write");
    writer.wait_for_commits(5);
    let db = std::sync::Arc::new(reader_options().open(&path).unwrap());
    let (done, finished) = std::sync::mpsc::channel();
    for _ in 0..3 {
        let db = std::sync::Arc::clone(&db);
        let done = done.clone();
        std::thread::spawn(move || {
            let mut last = 0;
            for _ in 0..1500 {
                let seen = rounds(&db);
                assert!(seen >= last, "a reader went back from {last} to {seen}");
                last = seen;
            }
            let _ = done.send(last);
        });
    }
    for _ in 0..3 {
        finished
            .recv_timeout(Duration::from_secs(60))
            .expect("the reader threads stalled, as a deadlock leaves them");
    }
    writer.kill();
    drop(db);
}

// ast-grep-ignore
// A read-only open of 0.2.0 takes a whole-file shared lock before it checks for the side file, which on Windows refuses the writer's writes to the database file while it lasts.
#[test]
fn a_writer_checkpoints_while_a_reader_of_an_older_build_keeps_opening_the_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let db = writer_options().open(&path).unwrap();
    let (mut older, _) = Peer::spawn(&path, "older-reader");
    let until = Instant::now() + OLDER_READER_FOR - Duration::from_secs(2);
    let mut round = 0;
    while Instant::now() < until {
        run(
            &db,
            &format!(
                "INSERT (:Round {{n: {round}, pad: '{}'}})",
                "x".repeat(2000)
            ),
        );
        if round % 10 == 9 {
            db.compact().unwrap();
        }
        round += 1;
    }
    let held: u64 = older.line_starting("held ").parse().unwrap();
    assert!(held > 0, "the older reader never took its lock");
    #[cfg(all(windows, feature = "test-hooks"))]
    assert!(
        rhizodb::write_retries_for_testing() > 0,
        "no write of the writer met the older reader's lock"
    );
    assert!(
        round >= 10,
        "the writer finished no checkpoint beside the older reader"
    );
    assert_eq!(rounds(&db), round);
    db.check().unwrap();
}

const CATCH_UP_WITHIN: Duration = Duration::from_secs(60);

/// Whether `db` reads the values that `rewrite_values` wrote in `round`.
fn rewritten(db: &Database, round: &str) -> bool {
    let read = db
        .execute(
            "MATCH (v:Value {i: 1}) RETURN v.v STARTS WITH $prefix AS current",
            &Parameters::from([("prefix", Value::String(format!("1{round}x")))]),
        )
        .unwrap();
    read.rows()
        .first()
        .is_some_and(|row| row[0] == Value::Boolean(true))
}

/// Replaces the long values of the file with new ones, so a compaction has old space to give
/// back.
fn rewrite_values(db: &Database, round: u64) {
    run(db, "MATCH (v:Value) DELETE v");
    run(
        db,
        &format!(
            "UNWIND range(1, 48) AS i INSERT (:Value {{i: i, v: toString(i) + '{round}' + '{}'}})",
            "x".repeat(128 << 10)
        ),
    );
}

// ast-grep-ignore
// An idle process adopts each checkpoint from a follow thread that polls in a build that is not a test, so a compaction beside it must wait long enough for a poll that falls late, or its trim cannot cut off what its last copy emptied and the file keeps an extent more than a compaction alone leaves. Unit tests run the wait with their own constants, so this test alone covers the one a host runs. A wait that no longer covers a poll leaves the file above that after every compaction, while a process slowed by a loaded machine or a debug build may miss a few, which the next compaction makes up, so the test fails only when most of them do. A compaction waits for the idle process to adopt its checkpoints, not to replay the long commit made before it, so the test lets the idle process read that commit before each compaction.
#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn compactions_beside_an_idle_process_shrink_the_file_as_far_as_one_alone() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("idle.rhizodb");
    let db = writer_options().open(&path).unwrap();
    let mut alone = 0;
    for round in 0..3 {
        rewrite_values(&db, round);
        db.compact().unwrap();
        alone = alone.max(db.stats().unwrap().file_bytes);
    }
    let (mut peer, _) = Peer::spawn(&path, "idle");
    let mut seed = seed();
    let mut seen = Vec::new();
    for round in 3..11 {
        rewrite_values(&db, round);
        peer.wait_caught_up(round);
        std::thread::sleep(Duration::from_millis(next(&mut seed) % 100));
        db.compact().unwrap();
        seen.push(db.stats().unwrap().file_bytes);
    }
    peer.close_reader();
    let above = seen
        .iter()
        .filter(|bytes| **bytes > alone + (1 << 20))
        .count();
    assert!(
        above * 2 <= seen.len(),
        "{above} of {} compactions beside an idle process left the file above the {alone} \
         bytes they leave alone: {seen:?}",
        seen.len()
    );
}
