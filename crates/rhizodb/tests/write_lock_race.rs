//! Measures how long writers in several processes of one multi-process session wait for the
//! session's write lock when they all race for it at once, since neither `fcntl` nor `LockFileEx`
//! promises to serve waiters in order. Each child begins write transactions back to back and
//! reports how long each begin waited as it goes. The parent writes the waits to standard error
//! past the test harness's capture, as a notice and into the job summary on GitHub Actions, and
//! fails only when a writer starves past a bound, on every CI platform. Every wait on a child is
//! bounded.

use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::Value;

const DATABASE_ENV: &str = "RHIZODB_LOCK_RACE_DATABASE";
const COMMITS_ENV: &str = "RHIZODB_LOCK_RACE_COMMITS";
const PROCESSES: usize = 4;
const COMMITS: usize = 100;
const PATIENCE: Duration = Duration::from_secs(120);
const STARVED: Duration = Duration::from_secs(10);

#[test]
#[ignore = "child process of the write lock race, selected by RHIZODB_LOCK_RACE_DATABASE"]
fn write_lock_race_child() {
    let Ok(path) = std::env::var(DATABASE_ENV) else {
        return;
    };
    let commits: usize = std::env::var(COMMITS_ENV).unwrap().parse().unwrap();
    let db = OpenOptions::new().multi_process(true).open(&path).unwrap();
    println!("ready");
    let mut go = String::new();
    std::io::stdin().read_line(&mut go).unwrap();
    let mut out = std::io::stdout().lock();
    for index in 0..commits {
        let started = Instant::now();
        let mut write = db.begin_write().unwrap();
        let waited = started.elapsed();
        let parameters = Parameters::from([("i".to_owned(), Value::Integer(index as i64))]);
        write
            .execute("INSERT (:Tick {i: $i})", &parameters)
            .unwrap();
        write.commit().unwrap();
        writeln!(out, "wait {}", waited.as_micros()).unwrap();
        out.flush().unwrap();
    }
    writeln!(out, "done").unwrap();
}

struct Racer {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl Racer {
    fn spawn(path: &std::path::Path) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "write_lock_race_child",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env(DATABASE_ENV, path)
            .env(COMMITS_ENV, COMMITS.to_string())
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
        Self { child, lines }
    }

    fn ready(&self, process: usize) {
        loop {
            match self.lines.recv_timeout(PATIENCE) {
                Ok(line) if line == "ready" => return,
                Ok(_) => {}
                Err(error) => panic!("process {process} never opened the database: {error}"),
            }
        }
    }

    fn go(&mut self) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "go").unwrap();
        stdin.flush().unwrap();
    }

    fn waits(mut self, process: usize) -> Vec<Duration> {
        let mut waits = Vec::new();
        loop {
            match self.lines.recv_timeout(PATIENCE) {
                Ok(line) if line == "done" => break,
                Ok(line) => {
                    if let Some(micros) = line.strip_prefix("wait ") {
                        waits.push(Duration::from_micros(micros.parse().unwrap()));
                    }
                }
                Err(error) => panic!(
                    "process {process} reported no commit for {PATIENCE:?}, as a writer starved \
                     of the lock would: {error}"
                ),
            }
        }
        assert!(
            self.child.wait().unwrap().success(),
            "process {process} failed"
        );
        waits
    }
}

impl Drop for Racer {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

fn percentile(sorted: &[Duration], share: f64) -> Duration {
    let at = ((sorted.len() as f64 - 1.0) * share).round() as usize;
    sorted.get(at).copied().unwrap_or_default()
}

#[test]
fn writers_in_several_processes_racing_for_the_write_lock_report_their_longest_waits() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("race.rhizodb");
    drop(OpenOptions::new().multi_process(true).open(&path).unwrap());
    let mut racers: Vec<Racer> = (0..PROCESSES).map(|_| Racer::spawn(&path)).collect();
    for (process, racer) in racers.iter().enumerate() {
        racer.ready(process);
    }
    let started = Instant::now();
    for racer in &mut racers {
        racer.go();
    }
    let per_process: Vec<Vec<Duration>> = racers
        .into_iter()
        .enumerate()
        .map(|(process, racer)| racer.waits(process))
        .collect();
    let elapsed = started.elapsed();
    let mut all: Vec<Duration> = per_process.iter().flatten().copied().collect();
    all.sort();
    let summary = format!(
        "{PROCESSES} processes x {COMMITS} write transactions on {} in {elapsed:?}: wait p50 \
         {:?}, p99 {:?}, longest {:?}",
        std::env::consts::OS,
        percentile(&all, 0.5),
        percentile(&all, 0.99),
        all.last().copied().unwrap_or_default()
    );
    let mut stderr = std::io::stderr();
    if std::env::var_os("GITHUB_ACTIONS").is_some() {
        writeln!(stderr, "\n::notice title=write lock race::{summary}").unwrap();
    } else {
        writeln!(stderr, "{summary}").unwrap();
    }
    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .unwrap();
        writeln!(file, "- write lock race: {summary}").unwrap();
    }
    for (process, waits) in per_process.iter().enumerate() {
        let longest = waits.iter().max().copied().unwrap_or_default();
        let total: Duration = waits.iter().sum();
        eprintln!("process {process}: longest wait {longest:?}, total wait {total:?}");
        assert!(
            longest < STARVED,
            "process {process} waited {longest:?} for the write lock, which starves it"
        );
    }
}
