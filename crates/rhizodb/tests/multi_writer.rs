//! Opens one database file from several writing child processes and read-only ones at once,
//! kills writers at random points and, in a build made with `--cfg crash_points`, at every
//! named step of a commit, a hand-over of the log's tail, and a checkpoint, and checks that no
//! commit a writer reported is lost, that every process reads each writer's commits as a whole
//! prefix, and that the file reopened alone passes `check`. In a build made with `--cfg
//! crash_points` it also kills an open, exclusive or the first of a session, at every step of
//! the recovery it makes for a killed writer. Every wait on a child is bounded, so
//! a hang fails and names what it waited for.

mod support;

use std::collections::BTreeMap;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::OpenOptions;
use rhizodb::Value;
use support::*;

const DATABASE_ENV: &str = "RHIZODB_MULTI_WRITER_DATABASE";
const MODE_ENV: &str = "RHIZODB_MULTI_WRITER_MODE";
const TAG_ENV: &str = "RHIZODB_MULTI_WRITER_TAG";
const COMPACT_ENV: &str = "RHIZODB_MULTI_WRITER_COMPACT";
const PAD_ENV: &str = "RHIZODB_MULTI_WRITER_PAD";
const CHURN_ENV: &str = "RHIZODB_MULTI_WRITER_CHURN";
const STATEMENT_ENV: &str = "RHIZODB_MULTI_WRITER_STATEMENT";
const SHARED_ENV: &str = "RHIZODB_MULTI_WRITER_SHARED";

const PATIENCE: Duration = Duration::from_secs(60);

/// The exit code of a writing child whose database stopped being the writer, after it printed
/// the kind of the error it got.
const REFUSED_EXIT: i32 = 3;

/// Runs a write of a writing child, which ends the child quietly with [`REFUSED_EXIT`] once
/// its database is no longer the writer, so the parent can tell that refusal from a crash.
fn write(db: &Database, query: &str) {
    match db.execute(query, &rhizodb::Parameters::new()) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotWriter => refuse(error.kind()),
        Err(error) => panic!("{query}: {error} ({:?})", error.kind()),
    }
}

fn refuse(kind: ErrorKind) -> ! {
    let mut stdout = std::io::stdout();
    writeln!(stdout, "refused {kind:?}").unwrap();
    stdout.flush().unwrap();
    std::process::exit(REFUSED_EXIT);
}

fn writer_options() -> OpenOptions {
    OpenOptions::new().multi_process(true)
}

fn reader_options() -> OpenOptions {
    OpenOptions::new().read_only(true)
}

/// How many commits each writer has in `db`, checking that each writer's are a whole prefix.
fn commits(db: &Database) -> BTreeMap<i64, i64> {
    let rows = run(
        db,
        "MATCH (c:Commit) RETURN c.w, count(c), max(c.n) ORDER BY c.w",
    );
    rows.iter()
        .map(|row| {
            let [
                Value::Integer(writer),
                Value::Integer(found),
                Value::Integer(last),
            ] = row[..]
            else {
                panic!("expected three integers, got {row:?}");
            };
            assert_eq!(
                found,
                last + 1,
                "the commits of writer {writer} are not a whole prefix"
            );
            (writer, found)
        })
        .collect()
}

#[test]
#[ignore = "child process of the multi-writer tests, selected by RHIZODB_MULTI_WRITER_DATABASE"]
fn multi_writer_child() {
    let Ok(path) = std::env::var(DATABASE_ENV) else {
        return;
    };
    let mut stdout = std::io::stdout();
    match std::env::var(MODE_ENV).as_deref() {
        Ok("write") => {
            let tag: i64 = std::env::var(TAG_ENV).unwrap().parse().unwrap();
            let compact: i64 = std::env::var(COMPACT_ENV).unwrap().parse().unwrap();
            let pad: usize = std::env::var(PAD_ENV).unwrap().parse().unwrap();
            let churn: usize = std::env::var(CHURN_ENV).map_or(0, |churn| churn.parse().unwrap());
            let db = writer_options().open(&path).unwrap();
            let start = commits(&db).get(&tag).copied().unwrap_or(0);
            if churn > 0 {
                write(&db, &format!("MERGE (:Churn {{w: {tag}}})"));
            }
            writeln!(stdout, "ready {start}").unwrap();
            stdout.flush().unwrap();
            for n in start..i64::MAX {
                write(
                    &db,
                    &format!(
                        "INSERT (:Commit {{w: {tag}, n: {n}, pad: '{}'}})",
                        "x".repeat(pad)
                    ),
                );
                writeln!(stdout, "committed {n}").unwrap();
                stdout.flush().unwrap();
                if churn > 0 {
                    let letter = char::from(b'a' + (n % 26) as u8);
                    write(
                        &db,
                        &format!(
                            "MATCH (c:Churn {{w: {tag}}}) SET c.pad = '{}'",
                            letter.to_string().repeat(churn)
                        ),
                    );
                }
                if n % compact == compact - 1 {
                    match db.compact() {
                        Ok(()) => {}
                        Err(error) if error.kind() == ErrorKind::NotWriter => refuse(error.kind()),
                        Err(error) => panic!("compact: {error} ({:?})", error.kind()),
                    }
                }
            }
        }
        Ok("open") => {
            let shared = std::env::var(SHARED_ENV).is_ok();
            let options = if shared {
                writer_options()
            } else {
                OpenOptions::new()
            };
            let db = options.open(&path).unwrap();
            let seen: i64 = commits(&db).values().sum();
            writeln!(stdout, "ready {seen}").unwrap();
            stdout.flush().unwrap();
            run(&db, "INSERT (:Commit {w: 1, n: 0, pad: ''})");
            writeln!(stdout, "committed 0").unwrap();
            stdout.flush().unwrap();
        }
        Ok("set") => {
            let db = writer_options().open(&path).unwrap();
            let statement = std::env::var(STATEMENT_ENV).unwrap_or_else(|_| {
                let k: i64 = std::env::var(TAG_ENV).unwrap().parse().unwrap();
                format!("MATCH (n:N {{i: {k}}}) SET n.x = {k}")
            });
            run(&db, &statement);
            writeln!(stdout, "ready 0").unwrap();
            stdout.flush().unwrap();
        }
        _ => {
            let db = reader_options().open(&path).unwrap();
            let seen: i64 = commits(&db).values().sum();
            writeln!(stdout, "ready {seen}").unwrap();
            stdout.flush().unwrap();
            let mut rest = Vec::new();
            std::io::stdin().read_to_end(&mut rest).unwrap();
            let still: i64 = commits(&db).values().sum();
            writeln!(stdout, "still {still}").unwrap();
            stdout.flush().unwrap();
        }
    }
}

struct Peer {
    child: Child,
    lines: mpsc::Receiver<String>,
    what: String,
    committed: Vec<i64>,
    refused: Option<String>,
}

impl Peer {
    fn start(path: &Path, mode: &str, envs: &[(&str, String)]) -> Self {
        let what = format!("{mode} child {envs:?}");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["multi_writer_child", "--exact", "--ignored", "--nocapture"])
            .env(DATABASE_ENV, path)
            .env(MODE_ENV, mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        for (name, value) in envs {
            command.env(name, value);
        }
        let mut child = command.spawn().unwrap();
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
        Self {
            child,
            lines,
            what,
            committed: Vec::new(),
            refused: None,
        }
    }

    fn spawn(path: &Path, mode: &str, envs: &[(&str, String)]) -> (Self, i64) {
        let mut peer = Self::start(path, mode, envs);
        let ready = peer
            .line_starting("ready ")
            .unwrap_or_else(|| panic!("the {} exited before it was ready", peer.what))
            .parse()
            .unwrap();
        (peer, ready)
    }

    fn take(&mut self, line: &str) {
        if let Some(n) = line.strip_prefix("committed ") {
            self.committed.push(n.parse().unwrap());
        }
        if let Some(kind) = line.strip_prefix("refused ") {
            self.refused = Some(kind.to_owned());
        }
    }

    /// The rest of the first line starting with `prefix`, or `None` once the child exits
    /// without printing one.
    fn line_starting(&mut self, prefix: &str) -> Option<String> {
        loop {
            match self.lines.recv_timeout(PATIENCE) {
                Ok(line) => {
                    self.take(&line);
                    if let Some(rest) = line.strip_prefix(prefix) {
                        return Some(rest.to_owned());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!(
                    "the {} printed nothing for {PATIENCE:?} while it was awaited for {prefix:?}, \
                     as a lock that a dead process kept would leave it",
                    self.what
                ),
            }
        }
    }

    fn wait_for_commits(&mut self, more: usize) {
        let until = self.committed.len() + more;
        while self.committed.len() < until {
            if self.line_starting("committed ").is_none() {
                panic!(
                    "the {} exited after {} commits",
                    self.what,
                    self.committed.len()
                );
            }
        }
    }

    /// Waits, within the bound, for a child that aborts itself, and returns every commit it
    /// reported, or panics naming `point` when it is still running.
    #[cfg(crash_points)]
    fn wait_for_abort(mut self, point: &str) -> Vec<i64> {
        self.wait_for_failure(point);
        std::mem::take(&mut self.committed)
    }

    /// Waits, within the bound, for a writing child whose database stops being the writer, and
    /// returns every commit it reported, or panics unless it exited because a write was refused
    /// with [`ErrorKind::NotWriter`].
    fn wait_for_refusal(mut self, point: &str) -> Vec<i64> {
        let status = self.wait_for_failure(point);
        assert_eq!(
            (status.code(), self.refused.as_deref()),
            (Some(REFUSED_EXIT), Some("NotWriter")),
            "the {} did not stop because a write was refused as it is no longer the writer",
            self.what
        );
        std::mem::take(&mut self.committed)
    }

    /// Waits, within the bound, for the child to exit with a failure, taking every line it
    /// printed, and returns its status.
    fn wait_for_failure(&mut self, point: &str) -> ExitStatus {
        let deadline = Instant::now() + PATIENCE;
        let committed_at_start = self.committed.len();
        let mut last_count = committed_at_start;
        let mut progress_at = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(!status.success(), "the {} exited cleanly", self.what);
                while let Ok(line) = self.lines.recv_timeout(Duration::from_secs(5)) {
                    self.take(&line);
                }
                return status;
            }
            while let Ok(line) = self.lines.try_recv() {
                self.take(&line);
            }
            assert!(
                Instant::now() < deadline,
                "the {} never reached crash point {point} within {PATIENCE:?}; it reported {} \
                 commits, the last {:?}, so it {}",
                self.what,
                self.committed.len(),
                self.committed.last(),
                if self.committed.len() > committed_at_start {
                    "kept committing past the point it waited for"
                } else {
                    "hung, committing nothing"
                }
            );
            if Instant::now() > progress_at + Duration::from_secs(30)
                && self.committed.len() == last_count
            {
                panic!(
                    "the {} committed nothing for 30 s while it ran toward crash point {point}, \
                     after {} commits, the last {:?}",
                    self.what,
                    self.committed.len(),
                    self.committed.last()
                );
            }
            if self.committed.len() != last_count {
                last_count = self.committed.len();
                progress_at = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits, within the bound, for a child that ends by itself, and returns whether it exited
    /// cleanly, whether it printed that it was ready, and every commit it reported.
    #[cfg(crash_points)]
    fn finish(mut self) -> (bool, bool, Vec<i64>) {
        let ready = self.line_starting("ready ").is_some();
        while self.line_starting("committed ").is_some() {}
        let clean = self.child.wait().unwrap().success();
        (clean, ready, std::mem::take(&mut self.committed))
    }

    fn close_reader(mut self) -> i64 {
        drop(self.child.stdin.take());
        let still = self
            .line_starting("still ")
            .unwrap_or_else(|| panic!("the {} exited before it read again", self.what))
            .parse()
            .unwrap();
        assert!(self.child.wait().unwrap().success());
        still
    }

    fn kill(mut self) -> Vec<i64> {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        while let Ok(line) = self.lines.recv_timeout(Duration::from_secs(5)) {
            self.take(&line);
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

fn spawn_writer(path: &Path, tag: i64, extra: &[(&str, String)]) -> (Peer, i64) {
    let mut envs = vec![
        (TAG_ENV, tag.to_string()),
        (COMPACT_ENV, "7".to_owned()),
        (PAD_ENV, "1500".to_owned()),
    ];
    envs.extend(extra.iter().cloned());
    Peer::spawn(path, "write", &envs)
}

/// Checks that the file, reopened alone, holds every commit each writer reported. When the
/// open or the check fails, it keeps a copy of the files and names it and `what` in the panic,
/// so a failure on CI shows the step it came from and leaves the files behind.
fn holds_every_reported_commit(path: &Path, reported: &BTreeMap<i64, i64>, what: &str) {
    let kept = || keep_failed_files(path, what);
    let alone = Database::open(path).unwrap_or_else(|error| {
        panic!(
            "{what}: the file reopened alone fails with {error:?}; its files are kept in {}",
            kept()
        )
    });
    let held = commits(&alone);
    for (writer, count) in reported {
        let found = held.get(writer).copied().unwrap_or(0);
        assert!(
            found >= *count,
            "{what}: writer {writer} reported {count} commits but the file holds {found}"
        );
    }
    if let Err(error) = alone.check() {
        panic!(
            "{what}: the file fails its check with {error:?}; its files are kept in {}",
            kept()
        );
    }
}

// Copies every file beside `path` to a directory of its own under the temporary directory that outlives the test, and returns that directory's path.
fn keep_failed_files(path: &Path, what: &str) -> String {
    let name: String = what
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let kept = std::env::temp_dir().join(format!("rhizodb-failed-{}-{name}", std::process::id()));
    let copied = std::fs::create_dir_all(&kept).and_then(|()| {
        for entry in std::fs::read_dir(path.parent().unwrap())? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                std::fs::copy(entry.path(), kept.join(entry.file_name()))?;
            }
        }
        Ok(())
    });
    match copied {
        Ok(()) => kept.display().to_string(),
        Err(error) => format!("nowhere, since copying them failed with {error}"),
    }
}

// The main evidence of phase 4: writers die at random points of commits, tail hand-overs, and checkpoints, and no reported commit is lost.
#[test]
fn writers_killed_at_random_points_lose_no_reported_commit_and_readers_read_whole_prefixes() {
    kill_writers_at_random(12);
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn writers_killed_at_random_points_over_many_lives_lose_no_reported_commit() {
    kill_writers_at_random(150);
}

fn kill_writers_at_random(lives: u64) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    drop(writer_options().open(&path).unwrap());
    let mut seed = seed();
    let mut reported: BTreeMap<i64, i64> = BTreeMap::new();
    let mut writers: Vec<(i64, Peer)> = (0..3)
        .map(|tag| (tag, spawn_writer(&path, tag, &[]).0))
        .collect();
    let mut readers = Vec::new();
    for life in 0..lives {
        for (_, writer) in &mut writers {
            writer.wait_for_commits(1 + (next(&mut seed) % 6) as usize);
        }
        std::thread::sleep(Duration::from_millis(next(&mut seed) % 40));
        let victim = (next(&mut seed) % writers.len() as u64) as usize;
        let (tag, writer) = writers.swap_remove(victim);
        let committed = writer.kill();
        if let Some(last) = committed.last() {
            reported.insert(tag, last + 1);
        }
        let (respawned, start) = spawn_writer(&path, tag, &[]);
        let known = reported.get(&tag).copied().unwrap_or(0);
        assert!(
            start >= known,
            "life {life}: writer {tag} reported {known} commits, but its next life starts at {start}"
        );
        writers.push((tag, respawned));
        let (reader, seen) = Peer::spawn(&path, "read", &[]);
        let sum: i64 = reported.values().sum();
        assert!(seen >= sum, "life {life}: a reader read {seen} of {sum}");
        readers.push((reader, seen));
        if readers.len() > 2 {
            let victim = (next(&mut seed) % readers.len() as u64) as usize;
            readers.swap_remove(victim).0.kill();
        }
    }
    for (tag, writer) in writers {
        if let Some(last) = writer.kill().last() {
            reported.insert(tag, last + 1);
        }
    }
    let sum: i64 = reported.values().sum();
    for (reader, seen) in readers {
        let still = reader.close_reader();
        assert!(still >= seen.max(sum), "a reader read {still} of {sum}");
    }
    holds_every_reported_commit(&path, &reported, "after every life");
}

// Each named step of a commit, a tail hand-over, and a checkpoint, at its first and a later hit, in a writer beside another writer and a reader.
#[cfg(crash_points)]
#[test]
fn a_writer_killed_at_each_step_of_a_commit_a_tail_hand_over_or_a_checkpoint_loses_no_reported_commit()
 {
    const POINTS: [(&str, &[u64]); 11] = [
        ("write-lock-taken-at-open", &[1]),
        ("commit-durable", &[1, 5]),
        ("tail-published", &[1, 5]),
        ("tail-taken-over", &[1, 5]),
        ("segment-started", &[1, 3]),
        ("checkpoint-lock-taken", &[1, 3]),
        ("stage-written", &[1, 3]),
        ("header-written", &[1, 3]),
        ("header-published", &[1, 3]),
        ("segments-removed", &[1, 3]),
        ("compacted", &[1, 3]),
    ];
    let tuning = ("RHIZODB_CRASH_TUNING", "1".to_owned());
    let dying_writer = |point: &str, hit: u64| {
        vec![
            (TAG_ENV, "0".to_owned()),
            (COMPACT_ENV, "3".to_owned()),
            (PAD_ENV, "6000".to_owned()),
            (CHURN_ENV, "60000".to_owned()),
            tuning.clone(),
            ("RHIZODB_CRASH_POINT", format!("{point}:{hit}")),
        ]
    };
    for (point, hits) in POINTS {
        for hit in hits {
            let what = format!("{point} at hit {hit}");
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("graph.rhizodb");
            drop(writer_options().open(&path).unwrap());
            let quiet = [tuning.clone(), (COMPACT_ENV, i64::MAX.to_string())];
            let (mut steady, _) = spawn_writer(&path, 1, &quiet);
            steady.wait_for_commits(3);
            let dying =
                Peer::start(&path, "write", &dying_writer(point, *hit)).wait_for_abort(point);
            let mut reported = BTreeMap::new();
            if let Some(last) = dying.last() {
                reported.insert(0, last + 1);
            }
            steady.wait_for_commits(5);
            let (reader, seen) = Peer::spawn(&path, "read", &[]);
            let (mut after, start) = spawn_writer(&path, 0, std::slice::from_ref(&tuning));
            assert!(
                start >= reported.get(&0).copied().unwrap_or(0),
                "{what}: the next writer starts at {start} after {dying:?}"
            );
            after.wait_for_commits(4);
            steady.wait_for_commits(2);
            if let Some(last) = after.kill().last() {
                reported.insert(0, last + 1);
            }
            if let Some(last) = steady.kill().last() {
                reported.insert(1, last + 1);
            }
            let sum: i64 = reported.values().sum();
            let still = reader.close_reader();
            assert!(
                still >= seen.max(sum),
                "{what}: a reader read {still} of {sum}"
            );
            holds_every_reported_commit(&path, &reported, &what);
        }
    }
}

// A writer dies after a stage of its checkpoint wrote a header that no other process adopts, and a writer that joins later dies as its first checkpoint begins, beside a reader that keeps the session alive throughout.
#[cfg(crash_points)]
#[test]
fn a_checkpoint_after_a_writer_died_between_its_stages_keeps_the_file_opening_alone() {
    let tuning = ("RHIZODB_CRASH_TUNING", "1".to_owned());
    for hit in [1, 2, 3] {
        let what = format!("a checkpoint after a death at stage-written hit {hit}");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("graph.rhizodb");
        drop(writer_options().open(&path).unwrap());
        let (reader, _) = Peer::spawn(&path, "read", &[]);
        let dying = Peer::start(
            &path,
            "write",
            &[
                (TAG_ENV, "0".to_owned()),
                (COMPACT_ENV, "3".to_owned()),
                (PAD_ENV, "6000".to_owned()),
                (CHURN_ENV, "60000".to_owned()),
                tuning.clone(),
                ("RHIZODB_CRASH_POINT", format!("stage-written:{hit}")),
            ],
        )
        .wait_for_abort("stage-written");
        let mut reported = BTreeMap::new();
        if let Some(last) = dying.last() {
            reported.insert(0, last + 1);
        }
        let joined = Peer::start(
            &path,
            "write",
            &[
                (TAG_ENV, "1".to_owned()),
                (COMPACT_ENV, "3".to_owned()),
                (PAD_ENV, "6000".to_owned()),
                tuning.clone(),
                ("RHIZODB_CRASH_POINT", "checkpoint-trimmed:1".to_owned()),
            ],
        )
        .wait_for_abort("checkpoint-trimmed");
        if let Some(last) = joined.last() {
            reported.insert(1, last + 1);
        }
        reader.close_reader();
        holds_every_reported_commit(&path, &reported, &what);
    }
}

// An open of a file a killed writer left dies at each step of the recovery it makes, before it returns, exclusive and as the first process of a session, and the file reopened alone still holds every reported commit, the one the next open makes included.
#[cfg(crash_points)]
#[test]
fn an_open_killed_at_each_step_of_its_recovery_loses_no_reported_commit() {
    const ALIKE: [&str; 3] = ["checkpoint-trimmed", "header-written", "header-published"];
    const SHARED: [&str; 3] = [
        "checkpoint-lock-taken",
        "write-lock-taken-at-open",
        "tail-words-written",
    ];
    let tuning = ("RHIZODB_CRASH_TUNING", "1".to_owned());
    let cases = ALIKE
        .iter()
        .map(|point| (false, *point))
        .chain(ALIKE.iter().chain(&SHARED).map(|point| (true, *point)));
    for (shared, point) in cases {
        let what = format!("an open (shared {shared}) killed at {point}");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("graph.rhizodb");
        let (mut killed, _) = spawn_writer(&path, 0, std::slice::from_ref(&tuning));
        killed.wait_for_commits(40);
        let mut reported = BTreeMap::new();
        if let Some(last) = killed.kill().last() {
            reported.insert(0, last + 1);
        }
        let mut envs = vec![
            tuning.clone(),
            ("RHIZODB_CRASH_POINT", format!("{point}:1")),
        ];
        if shared {
            envs.push((SHARED_ENV, "1".to_owned()));
        }
        let (clean, ready, committed) = Peer::start(&path, "open", &envs).finish();
        assert!(
            !clean && !ready,
            "{what}: the open never reached the point, exiting cleanly {clean}, ready {ready}"
        );
        assert!(committed.is_empty(), "{what}: committed {committed:?}");
        holds_every_reported_commit(&path, &reported, &what);
        let (clean, _, committed) =
            Peer::start(&path, "open", std::slice::from_ref(&tuning)).finish();
        assert!(clean, "{what}: the next open failed");
        reported.insert(1, committed.len() as i64);
        holds_every_reported_commit(&path, &reported, &format!("{what}, then reopened"));
    }
}

// On Windows a removed segment keeps its name while any process holds it open, so a writer that joins after a recovery still finds a segment of the log before it.
#[test]
fn a_writer_joins_after_a_recovery_while_a_segment_of_the_older_log_is_held_open() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    drop(writer_options().open(&path).unwrap());
    let (mut dying, _) = spawn_writer(&path, 0, &[]);
    dying.wait_for_commits(20);
    let mut reported = BTreeMap::new();
    reported.insert(0, dying.kill().last().map_or(0, |last| last + 1));
    let segments: Vec<std::fs::File> = std::fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|name| name.to_string_lossy().contains("-wal-"))
        .map(|name| std::fs::File::open(name).unwrap())
        .collect();
    assert!(!segments.is_empty(), "the killed writer left no log");
    let (mut recovering, start) = spawn_writer(&path, 1, &[]);
    assert_eq!(start, 0);
    recovering.wait_for_commits(5);
    let joined = writer_options().open(&path).unwrap();
    run(&joined, "INSERT (:Commit {w: 2, n: 0, pad: 'joined'})");
    assert!(commits(&joined).get(&0).copied().unwrap_or(0) >= reported[&0]);
    drop(joined);
    reported.insert(1, recovering.kill().last().map_or(0, |last| last + 1));
    reported.insert(2, 1);
    drop(segments);
    holds_every_reported_commit(&path, &reported, "after a join beside an older log");
}

// The role lives in the side file, so a demote in one process stops a writer in another at its next commit, and a promote takes writes again from any process.
#[test]
fn a_demote_in_one_process_stops_the_writes_of_another_and_a_promote_takes_them_again() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    drop(writer_options().open(&path).unwrap());
    let (mut child, _) = spawn_writer(&path, 0, &[]);
    child.wait_for_commits(3);
    let db = writer_options().open(&path).unwrap();
    assert_eq!(db.role(), rhizodb::Role::Writer);
    db.demote(Duration::from_secs(10)).unwrap();
    assert_eq!(db.role(), rhizodb::Role::Replica);
    let reported = child.wait_for_refusal("a commit after another process's demotion");
    db.promote(1, b"parent").unwrap();
    run(&db, "INSERT (:Commit {w: 1, n: 0, pad: 'after'})");
    assert_eq!(db.role(), rhizodb::Role::Writer);
    let mut expected = BTreeMap::new();
    expected.insert(0, reported.last().map_or(0, |last| last + 1));
    expected.insert(1, 1);
    let (reader, seen) = Peer::spawn(&path, "read", &[]);
    let sum: i64 = expected.values().sum();
    assert!(seen >= sum, "a reader read {seen} of {sum}");
    drop(reader);
    drop(db);
    holds_every_reported_commit(
        &path,
        &expected,
        "after a demote and a promote across processes",
    );
    let alone = Database::open(&path).unwrap();
    assert_eq!(alone.role(), rhizodb::Role::Fenced);
}

#[test]
fn a_backup_holds_every_commit_another_process_reported_before_it_began() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let db = writer_options().open(&path).unwrap();
    assert!(commits(&db).is_empty());
    let (mut child, _) = spawn_writer(&path, 0, &[]);
    child.wait_for_commits(3);
    let reported = child.committed.len() as i64;
    let backup = directory.path().join("backup.rhizodb");
    db.backup_to(&backup).unwrap();
    db.check().unwrap();
    drop(child.kill());
    let copy = Database::open(&backup).unwrap();
    let held = commits(&copy).get(&0).copied().unwrap_or(0);
    assert!(
        held >= reported,
        "the backup holds {held} commits of another process, which reported {reported} before it began"
    );
    copy.check().unwrap();
}

#[test]
fn the_position_and_the_changes_of_an_idle_process_hold_every_commit_another_process_reported() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let db = writer_options().open(&path).unwrap();
    let before = db.position();
    let (mut child, _) = spawn_writer(&path, 0, &[]);
    child.wait_for_commits(3);
    let reported = child.committed.len() as u64;
    let after = db.position();
    assert!(
        after.lsn() >= before.lsn() + reported,
        "the position moved from {} to {} while another process reported {reported} commits",
        before.lsn(),
        after.lsn()
    );
    let changes = db.changes_since(&before, usize::MAX).unwrap();
    assert!(
        changes.last().lsn() >= after.lsn(),
        "the changes after {} stop before the position {}",
        before.lsn(),
        after.lsn()
    );
    drop(child.kill());
}

#[test]
fn a_delta_another_process_added_survives_this_process_write() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let db = writer_options().open(&path).unwrap();
    run(&db, "UNWIND range(0, 199) AS i INSERT (:N {i: i})");
    run(&db, "MATCH (n:N) SET n.a = 1");
    for k in 0..5i64 {
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["multi_writer_child", "--exact", "--ignored", "--nocapture"])
            .env(DATABASE_ENV, &path)
            .env(MODE_ENV, "set")
            .env(TAG_ENV, k.to_string())
            .status()
            .unwrap();
        assert!(status.success());
        run(&db, &format!("MATCH (n:N {{i: {k}}}) SET n.y = {}", k + 10));
    }
    assert_eq!(
        run(
            &db,
            "MATCH (n:N) WHERE n.i < 5 RETURN n.i, n.x, n.y ORDER BY n.i"
        ),
        (0..5)
            .map(|k| vec![int(k), int(k), int(k + 10)])
            .collect::<Vec<_>>()
    );
}

/// The value of `p` on the node with ID `id`, read by ID, which reads the node's property
/// columns and the deltas beside them.
fn value_of(db: &Database, id: i64) -> Value {
    let rows = run(db, &format!("MATCH (n) WHERE id(n) = {id} RETURN n.p"));
    rows[0][0].clone()
}

#[test]
fn a_change_another_process_commits_to_a_group_this_one_counted_is_read_after_catching_up() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let db = writer_options().open(&path).unwrap();
    run(&db, "UNWIND range(0, 299) AS i CREATE (:N {p: i})");
    for id in [0, 7, 150, 299] {
        value_of(&db, id);
    }
    let before = db.begin_read().unwrap();
    let (child, _) = Peer::spawn(
        &path,
        "set",
        &[(
            STATEMENT_ENV,
            "MATCH (n) WHERE id(n) = 7 SET n.p = -7".to_owned(),
        )],
    );
    drop(child);
    assert_eq!(value_of(&db, 7), Value::Integer(-7));
    assert_eq!(value_of(&db, 8), Value::Integer(8));
    let old = before
        .execute(
            "MATCH (n) WHERE id(n) = 7 RETURN n.p",
            &rhizodb::Parameters::new(),
        )
        .unwrap();
    assert_eq!(old.rows(), [vec![Value::Integer(7)]]);
    drop(before);
    for id in [0, 7, 150, 299] {
        value_of(&db, id);
    }
    let (child, _) = Peer::spawn(
        &path,
        "set",
        &[(
            STATEMENT_ENV,
            "MATCH (n) WHERE id(n) = 150 SET n.p = -150".to_owned(),
        )],
    );
    drop(child);
    assert_eq!(value_of(&db, 150), Value::Integer(-150));
    assert_eq!(value_of(&db, 7), Value::Integer(-7));
    db.check().unwrap();
}
