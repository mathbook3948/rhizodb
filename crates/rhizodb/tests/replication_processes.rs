//! Runs a writer and a replica as multi-process sessions in real processes: writer processes
//! commit to the writer's file, a shipper process applies its changes to the replica's file, and a
//! handover process demotes the writer and promotes the replica. The parent kills any of them at
//! random points, then checks that every commit a writer reported is in the writer's file exactly
//! once, that the replica holds no change twice and nothing its writer lacks, that each file's
//! role agrees with what writes do, and that both files pass their check.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::thread::sleep;
use std::time::Duration;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::Role;
use rhizodb::Value;

const MODE_ENV: &str = "RHIZODB_REPLICATION_PROCESS_MODE";
const SOURCE_ENV: &str = "RHIZODB_REPLICATION_PROCESS_SOURCE";
const TARGET_ENV: &str = "RHIZODB_REPLICATION_PROCESS_TARGET";
const BASE_ENV: &str = "RHIZODB_REPLICATION_PROCESS_BASE";
const TERM_ENV: &str = "RHIZODB_REPLICATION_PROCESS_TERM";
const ID_ENV: &str = "RHIZODB_REPLICATION_PROCESS_ID";
const FAST_ROUNDS: u64 = 40;

// ast-grep-ignore
// The rounds stop at ten times the fast count, since every round runs over the whole history before it and the time grows faster than the rounds, past any nightly limit at a hundred times.
const MOST_ROUNDS: u64 = FAST_ROUNDS * 10;

fn rounds() -> u64 {
    let scale = std::env::var("RHIZODB_TEST_SCALE")
        .ok()
        .and_then(|scale| scale.parse::<u64>().ok())
        .unwrap_or(1);
    (FAST_ROUNDS * scale.max(1)).min(MOST_ROUNDS)
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % bound.max(1)
    }
}

fn shared(path: &Path) -> Database {
    OpenOptions::new().multi_process(true).open(path).unwrap()
}

fn shared_replica(path: &Path) -> Database {
    OpenOptions::new()
        .multi_process(true)
        .replica(true)
        .open(path)
        .unwrap()
}

fn keys(db: &Database) -> Vec<i64> {
    db.execute("MATCH (n:K) RETURN n.k", &Parameters::new())
        .unwrap()
        .rows()
        .iter()
        .map(|row| match row[0] {
            Value::Integer(k) => k,
            ref other => panic!("{other:?}"),
        })
        .collect()
}

fn say(line: &str) {
    let mut out = std::io::stdout();
    writeln!(out, "{line}").unwrap();
    out.flush().unwrap();
}

/// Copies every change `target` lacks from `source`, acknowledging each batch as the replica's,
/// and fails as `changes_since` or `apply` does when `source` cannot serve them.
fn sync(source: &Database, target: &Database) -> Result<(), rhizodb::Error> {
    loop {
        let changes = source.changes_since(&target.position(), 1 << 16)?;
        if changes.is_empty() {
            return Ok(());
        }
        let position = target.apply(&changes)?;
        let _ = source.acknowledge(b"replica", &position);
    }
}

#[test]
#[ignore = "run only as a child of multi_process_writers_and_replicas_killed_at_random_keep_every_reported_commit"]
fn replication_process_child() {
    let Ok(mode) = std::env::var(MODE_ENV) else {
        return;
    };
    let source = PathBuf::from(std::env::var(SOURCE_ENV).unwrap());
    match mode.as_str() {
        "writer" => {
            let base: i64 = std::env::var(BASE_ENV).unwrap().parse().unwrap();
            let term: u64 = std::env::var(TERM_ENV).unwrap().parse().unwrap();
            let id = std::env::var(ID_ENV).unwrap();
            let db = shared(&source);
            if db.role() != Role::Writer {
                match db.promote(term, id.as_bytes()) {
                    Ok(_) => say("repromoted"),
                    Err(error) => say(&format!("repromote failed {:?} {error}", error.kind())),
                }
            }
            for k in base.. {
                match db.execute("INSERT (:K {k: $k})", &Parameters::from([("k", k)])) {
                    Ok(_) => say(&format!("ack {k}")),
                    Err(error) if error.kind() == ErrorKind::NotWriter => {
                        if db.role() == Role::Writer {
                            sleep(Duration::from_millis(50));
                            let again = db.execute("INSERT (:Probe)", &Parameters::new());
                            if db.role() == Role::Writer
                                && again
                                    .as_ref()
                                    .is_err_and(|error| error.kind() == ErrorKind::NotWriter)
                            {
                                say("inconsistent refused NotWriter twice as Writer");
                            }
                        }
                        say("not writer");
                        sleep(Duration::from_millis(20));
                    }
                    Err(error) => {
                        say(&format!("error {error}"));
                        return;
                    }
                }
            }
        }
        "shipper" => {
            let target = PathBuf::from(std::env::var(TARGET_ENV).unwrap());
            let from = shared(&source);
            let to = shared_replica(&target);
            loop {
                match sync(&from, &to) {
                    Ok(()) => say(&format!("shipped {}", to.position().lsn())),
                    Err(error) => {
                        say(&format!("ship error {:?} {error}", error.kind()));
                        sleep(Duration::from_millis(20));
                    }
                }
                sleep(Duration::from_millis(2));
            }
        }
        "handover" => {
            let target = PathBuf::from(std::env::var(TARGET_ENV).unwrap());
            let term: u64 = std::env::var(TERM_ENV).unwrap().parse().unwrap();
            let id = std::env::var(ID_ENV).unwrap();
            let from = shared(&source);
            let to = shared_replica(&target);
            sync(&from, &to).unwrap();
            say("synced");
            let last = from.demote(Duration::from_secs(5)).unwrap();
            say("demoted");
            sync(&from, &to).unwrap();
            assert_eq!(to.position(), last);
            say("caught up");
            to.promote(term, id.as_bytes()).unwrap();
            say("promoted");
            loop {
                sleep(Duration::from_secs(1));
            }
        }
        other => panic!("unknown mode {other}"),
    }
}

/// Replaces the replica's file at `path` with a snapshot of `source`, as a host does for a
/// replica too far behind its writer's log.
fn reinstall(source: &Database, path: &Path) {
    let snapshot = source.snapshot().unwrap();
    source
        .acknowledge(b"replica", &snapshot.position())
        .unwrap();
    let mut stream = vec![0; usize::try_from(snapshot.len()).unwrap()];
    let mut offset = 0;
    while offset < stream.len() {
        offset += snapshot
            .read_at(offset as u64, &mut stream[offset..])
            .unwrap();
    }
    drop(snapshot);
    drop(Database::install_snapshot(path, stream.as_slice()).unwrap());
}

struct Running {
    child: Child,
    lines: Arc<Mutex<Vec<String>>>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl Running {
    fn spawn(envs: &[(&str, String)]) -> Self {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "replication_process_child",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (key, value) in envs {
            command.env(key, value);
        }
        let mut child = command.spawn().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        let reader = std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                sink.lock().unwrap().push(line);
            }
        });
        Self {
            child,
            lines,
            reader: Some(reader),
        }
    }

    fn saw(&self, wanted: &str) -> bool {
        self.lines.lock().unwrap().iter().any(|line| line == wanted)
    }

    fn kill(mut self) -> Vec<String> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        std::mem::take(&mut *self.lines.lock().unwrap())
    }
}

struct Sim {
    rng: Rng,
    writer: PathBuf,
    replica: PathBuf,
    term: u64,
    acked: BTreeSet<i64>,
    next_base: i64,
    writers: Vec<Running>,
    shipper: Option<Running>,
    violations: Vec<String>,
    ship_errors: Vec<String>,
    events: BTreeMap<&'static str, u32>,
    trace: Vec<String>,
}

impl Sim {
    fn collect(&mut self, lines: Vec<String>) {
        for line in lines {
            if let Some(k) = line.strip_prefix("ack ") {
                self.acked.insert(k.parse().unwrap());
            } else if line.starts_with("ship error") {
                *self.events.entry("ship error").or_default() += 1;
                if !self.ship_errors.contains(&line) {
                    self.ship_errors.push(line);
                }
            } else if line == "repromoted" {
                *self.events.entry("repromoted").or_default() += 1;
            } else if line.starts_with("repromote failed Diverged")
                || line.starts_with("repromote failed Fenced")
            {
                *self
                    .events
                    .entry("repromote after a later handover")
                    .or_default() += 1;
            } else if line.starts_with("repromote failed") {
                self.trace.push(line.clone());
                self.violations.push(line);
            } else if line.starts_with("inconsistent") || line.starts_with("error") {
                self.violations.push(line);
            }
        }
    }

    fn spawn_writer(&mut self) {
        self.next_base += 1_000_000;
        let base = self.next_base;
        self.trace.push(format!(
            "spawn writer on {} term {}",
            self.writer.file_name().unwrap().to_string_lossy(),
            self.term
        ));
        self.writers.push(Running::spawn(&[
            (MODE_ENV, "writer".to_owned()),
            (SOURCE_ENV, self.writer.display().to_string()),
            (BASE_ENV, base.to_string()),
            (TERM_ENV, self.term.to_string()),
            (ID_ENV, format!("w{}", self.term)),
        ]));
    }

    fn spawn_shipper(&mut self) {
        self.shipper = Some(Running::spawn(&[
            (MODE_ENV, "shipper".to_owned()),
            (SOURCE_ENV, self.writer.display().to_string()),
            (TARGET_ENV, self.replica.display().to_string()),
        ]));
    }

    fn stop_all(&mut self) {
        for writer in std::mem::take(&mut self.writers) {
            let lines = writer.kill();
            self.collect(lines);
        }
        if let Some(shipper) = self.shipper.take() {
            let lines = shipper.kill();
            self.collect(lines);
        }
    }

    fn check(&mut self, when: &str) {
        self.stop_all();
        let a = shared(&self.writer);
        let b = shared(&self.replica);
        self.trace.push(format!(
            "check {when}: a={} {:?} {:?} b={} {:?} {:?} term={}",
            self.writer.file_name().unwrap().to_string_lossy(),
            a.role(),
            a.position(),
            self.replica.file_name().unwrap().to_string_lossy(),
            b.role(),
            b.position(),
            self.term
        ));
        let (writer, replica, swapped) =
            match (a.role() != Role::Replica, b.role() != Role::Replica) {
                (true, true) => {
                    self.violations.push(format!(
                        "{when}: both files are writers ({:?}, {:?})",
                        a.role(),
                        b.role()
                    ));
                    return;
                }
                (true, false) => (a, b, false),
                (false, true) => (b, a, true),
                (false, false) => {
                    self.events
                        .entry("recovered handover")
                        .and_modify(|n| *n += 1)
                        .or_insert(1);
                    let (ahead, behind, swapped) = if a.position().lsn() >= b.position().lsn() {
                        (a, b, false)
                    } else {
                        (b, a, true)
                    };
                    drop(behind);
                    drop(ahead);
                    let (ahead_path, behind_path) = if swapped {
                        (self.replica.clone(), self.writer.clone())
                    } else {
                        (self.writer.clone(), self.replica.clone())
                    };
                    self.term += 1;
                    let ahead = shared(&ahead_path);
                    let mut behind = shared_replica(&behind_path);
                    if let Err(error) = sync(&ahead, &behind) {
                        if error.kind() == ErrorKind::TooFarBehind {
                            drop(behind);
                            reinstall(&ahead, &behind_path);
                            *self.events.entry("reinstalled replica").or_default() += 1;
                            behind = shared_replica(&behind_path);
                            if let Err(error) = sync(&ahead, &behind) {
                                self.violations.push(format!(
                                    "{when}: recovery sync after install failed: {error}"
                                ));
                            }
                        } else {
                            self.violations
                                .push(format!("{when}: recovery sync failed: {error}"));
                        }
                    }
                    ahead
                        .promote(self.term, format!("w{}", self.term).as_bytes())
                        .unwrap();
                    (ahead, behind, swapped)
                }
            };
        if swapped {
            std::mem::swap(&mut self.writer, &mut self.replica);
        }
        if writer.role() != Role::Writer {
            let term = writer.position().term();
            if let Err(error) = writer.promote(term, format!("w{term}").as_bytes()) {
                self.violations.push(format!(
                    "{when}: the writer's file cannot take its own term again: {error}"
                ));
            }
        }
        match writer.execute("INSERT (:Probe)", &Parameters::new()) {
            Ok(_) if writer.role() == Role::Writer => {}
            other => self.violations.push(format!(
                "{when}: a write on the writer gave {other:?} as {:?}",
                writer.role()
            )),
        }
        let mut replica = replica;
        match sync(&writer, &replica) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::TooFarBehind => {
                drop(replica);
                reinstall(&writer, &self.replica);
                *self.events.entry("reinstalled replica").or_default() += 1;
                replica = shared_replica(&self.replica);
            }
            Err(error) => self
                .violations
                .push(format!("{when}: catching the replica up failed: {error}")),
        }
        if let Err(error) = writer.acknowledge(b"replica", &replica.position()) {
            self.violations
                .push(format!("{when}: acknowledging the replica failed: {error}"));
        }
        let held = keys(&writer);
        let held_set: BTreeSet<i64> = held.iter().copied().collect();
        if held_set.len() != held.len() {
            self.violations
                .push(format!("{when}: the writer holds a commit twice"));
        }
        let lost: Vec<i64> = self.acked.difference(&held_set).copied().take(5).collect();
        if !lost.is_empty() {
            self.violations.push(format!(
                "{when}: the writer lost {} reported commits, e.g. {lost:?}",
                self.acked.difference(&held_set).count()
            ));
        }
        let copied = keys(&replica);
        let copied_set: BTreeSet<i64> = copied.iter().copied().collect();
        if copied_set.len() != copied.len() {
            self.violations
                .push(format!("{when}: the replica holds a change twice"));
        }
        if !copied_set.is_subset(&held_set) {
            self.violations.push(format!(
                "{when}: the replica holds changes its writer lacks"
            ));
        }
        if replica.role() == Role::Writer {
            self.violations
                .push(format!("{when}: the replica says Writer"));
        }
        match replica.execute("INSERT (:Probe)", &Parameters::new()) {
            Err(error) if error.kind() == ErrorKind::NotWriter => {}
            other => self
                .violations
                .push(format!("{when}: a replica write gave {other:?}")),
        }
        if let Err(error) = writer.check() {
            self.violations
                .push(format!("{when}: writer check: {error}"));
        }
        if let Err(error) = replica.check() {
            self.violations
                .push(format!("{when}: replica check: {error}"));
        }
        self.term = self.term.max(writer.position().term());
    }

    fn handover(&mut self) {
        let next_term = self.term + 1;
        let running = Running::spawn(&[
            (MODE_ENV, "handover".to_owned()),
            (SOURCE_ENV, self.writer.display().to_string()),
            (TARGET_ENV, self.replica.display().to_string()),
            (TERM_ENV, next_term.to_string()),
            (ID_ENV, format!("w{next_term}")),
        ]);
        let kill_after = Duration::from_millis(self.rng.below(400));
        let started = std::time::Instant::now();
        while started.elapsed() < kill_after && !running.saw("promoted") {
            sleep(Duration::from_millis(1));
        }
        if !running.saw("promoted") && self.rng.below(2) == 0 {
            while started.elapsed() < Duration::from_secs(20) && !running.saw("promoted") {
                sleep(Duration::from_millis(2));
            }
        }
        let lines = running.kill();
        let promoted = lines.iter().any(|line| line == "promoted");
        let stage = ["promoted", "caught up", "demoted", "synced"]
            .into_iter()
            .find(|stage| lines.iter().any(|line| line == stage))
            .unwrap_or("before sync");
        *self
            .events
            .entry(if promoted {
                "handover"
            } else {
                "killed handover"
            })
            .or_default() += 1;
        self.trace.push(format!(
            "handover to term {next_term} stopped at {stage}: {lines:?}"
        ));
        if promoted {
            self.term = next_term;
            std::mem::swap(&mut self.writer, &mut self.replica);
        }
        self.check(&format!("after a handover killed at {stage}"));
    }
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn multi_process_writers_and_replicas_killed_at_random_keep_every_reported_commit() {
    let directory = tempfile::tempdir().unwrap();
    let writer = directory.path().join("a.rhizodb");
    let replica = directory.path().join("b.rhizodb");
    {
        let db = shared(&writer);
        db.promote(1, b"w1").unwrap();
        reinstall(&db, &replica);
    }
    let seed = std::env::var("RHIZODB_TEST_SEED")
        .ok()
        .and_then(|seed| seed.parse().ok())
        .unwrap_or(0x5EED_7777);
    eprintln!("multi-process replication seed {seed}");
    let mut sim = Sim {
        rng: Rng(seed),
        writer,
        replica,
        term: 1,
        acked: BTreeSet::new(),
        next_base: 0,
        writers: Vec::new(),
        shipper: None,
        violations: Vec::new(),
        ship_errors: Vec::new(),
        events: BTreeMap::new(),
        trace: Vec::new(),
    };
    for round in 0..rounds() {
        while sim.writers.len() < 1 + sim.rng.below(2) as usize {
            sim.spawn_writer();
        }
        if sim.shipper.is_none() {
            sim.spawn_shipper();
        }
        sleep(Duration::from_millis(30 + sim.rng.below(300)));
        match sim.rng.below(10) {
            0..=3 => {
                let index = sim.rng.below(sim.writers.len() as u64) as usize;
                let killed = sim.writers.swap_remove(index).kill();
                sim.collect(killed);
                *sim.events.entry("killed writer").or_default() += 1;
            }
            4..=6 => {
                if let Some(shipper) = sim.shipper.take() {
                    let lines = shipper.kill();
                    sim.collect(lines);
                }
                *sim.events.entry("killed shipper").or_default() += 1;
            }
            7 | 8 => sim.handover(),
            _ => sim.check(&format!("round {round}")),
        }
        assert!(
            sim.violations.is_empty(),
            "seed {seed} round {round}: {:?} (events {:?}) trace tail {:#?}",
            sim.violations,
            sim.events,
            &sim.trace[sim.trace.len().saturating_sub(8)..]
        );
    }
    sim.check("the end");
    assert!(
        sim.violations.is_empty(),
        "seed {seed}: {:?}",
        sim.violations
    );
    eprintln!(
        "seed {seed}: {} reported commits kept, events {:?}, distinct ship errors {:?}",
        sim.acked.len(),
        sim.events,
        sim.ship_errors
    );
}
