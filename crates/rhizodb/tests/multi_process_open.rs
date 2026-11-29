//! Opens one database file from several child processes at once, each with
//! `OpenOptions::multi_process` or read-only, and requires that every one of them joins the
//! session.

use std::io::BufRead;
use std::io::BufReader;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use rhizodb::OpenOptions;

const DATABASE_ENV: &str = "RHIZODB_MULTI_PROCESS_OPEN_DATABASE";
const START_ENV: &str = "RHIZODB_MULTI_PROCESS_OPEN_START";

#[test]
#[ignore = "child process of the multi-process open tests"]
fn multi_process_open_child() {
    let Ok(path) = std::env::var(DATABASE_ENV) else {
        return;
    };
    let start = std::env::var(START_ENV).unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while !Path::new(&start).exists() {
        assert!(Instant::now() < until, "never started");
        std::hint::spin_loop();
    }
    match OpenOptions::new().multi_process(true).open(&path) {
        Ok(db) => {
            println!("result ok");
            std::thread::sleep(Duration::from_millis(500));
            drop(db);
        }
        Err(error) => println!("result err {:?} {error}", error.kind()),
    }
}

#[test]
fn processes_that_open_a_new_database_at_once_with_multi_process_all_join() {
    race(false);
}

#[test]
fn processes_that_open_an_existing_database_at_once_with_multi_process_all_join() {
    race(true);
}

fn race(existing: bool) {
    let mut failures = Vec::new();
    for round in 0..10 {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("graph.rhizodb");
        let start = directory.path().join("start");
        if existing {
            drop(OpenOptions::new().open(&path).unwrap());
        }
        let children: Vec<_> = (0..6)
            .map(|_| {
                Command::new(std::env::current_exe().unwrap())
                    .args([
                        "multi_process_open_child",
                        "--exact",
                        "--ignored",
                        "--nocapture",
                    ])
                    .env(DATABASE_ENV, &path)
                    .env(START_ENV, &start)
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        std::thread::sleep(Duration::from_millis(500));
        std::fs::write(&start, b"").unwrap();
        for mut child in children {
            let line = result_of(&mut child);
            if line != "result ok" {
                failures.push(format!("round {round}: {line}"));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

// ast-grep-ignore
// The child's `result` line, read with the rest of its output to the end, so the child never writes into a closed pipe.
fn result_of(child: &mut std::process::Child) -> String {
    let lines: Vec<String> = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .collect();
    child.wait().unwrap();
    lines
        .into_iter()
        .find(|line| line.starts_with("result "))
        .unwrap_or_else(|| "result none".to_owned())
}

#[test]
#[ignore = "child process of the multi-process open tests"]
fn multi_process_upgrade_child() {
    let Ok(path) = std::env::var(DATABASE_ENV) else {
        return;
    };
    let start = std::env::var(START_ENV).unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while !Path::new(&start).exists() {
        assert!(Instant::now() < until, "never started");
        std::hint::spin_loop();
    }
    match OpenOptions::new().read_only(true).open(&path) {
        Ok(_) => println!("result ok"),
        Err(error) => println!("result err {:?} {error}", error.kind()),
    }
}

// ast-grep-ignore
// Whether a first process has reset the side file at `side`, which it does only while it holds the session's gate: a side file that merely exists may still be one whose creator has not taken the gate, and a reader that took it first would be the session's first process instead. It reads through one handle that `held` keeps open, since closing any descriptor of the side file drops the classic fcntl locks that a writer of this process holds on it off Linux.
fn first_process_holds(side: &Path, held: &mut Option<std::fs::File>) -> bool {
    use std::io::Read as _;
    use std::io::Seek as _;
    if held.is_none() {
        *held = std::fs::File::open(side).ok();
    }
    let Some(file) = held.as_mut() else {
        return false;
    };
    let mut magic = [0; 8];
    file.seek(std::io::SeekFrom::Start(0)).is_ok()
        && file.read_exact(&mut magic).is_ok()
        && magic != [0; 8]
}

// ast-grep-ignore
// The first process of a session keeps others out until the graph upgrade it runs at open ends, so a read-only open that arrives meanwhile waits and opens the upgraded file instead of failing with ReadOnly.
#[test]
fn a_read_only_open_during_the_first_writers_upgrade_at_open_waits_and_opens() {
    let mut failures = Vec::new();
    for round in 0..3 {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("graph.rhizodb");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/format-13.db"),
            &path,
        )
        .unwrap();
        let start = directory.path().join("start");
        let children: Vec<_> = (0..4)
            .map(|_| {
                Command::new(std::env::current_exe().unwrap())
                    .args([
                        "multi_process_upgrade_child",
                        "--exact",
                        "--ignored",
                        "--nocapture",
                    ])
                    .env(DATABASE_ENV, &path)
                    .env(START_ENV, &start)
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        std::thread::sleep(Duration::from_millis(500));
        let side = std::path::PathBuf::from(format!("{}-shm", path.display()));
        let writer = {
            let path = path.clone();
            std::thread::spawn(move || OpenOptions::new().multi_process(true).open(&path))
        };
        let until = Instant::now() + Duration::from_secs(20);
        let mut held = None;
        while !first_process_holds(&side, &mut held) && !writer.is_finished() {
            assert!(
                Instant::now() < until,
                "the writer never became the first process of its session"
            );
            std::hint::spin_loop();
        }
        std::fs::write(&start, b"").unwrap();
        let results: Vec<String> = children
            .into_iter()
            .map(|mut child| result_of(&mut child))
            .collect();
        drop(writer.join().unwrap().unwrap());
        drop(held);
        for line in results {
            if line != "result ok" {
                failures.push(format!("round {round}: {line}"));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

const MODE_ENV: &str = "RHIZODB_MULTI_PROCESS_OPEN_MODE";

#[test]
#[ignore = "child process of the multi-process open tests"]
fn multi_process_close_child() {
    let Ok(path) = std::env::var(DATABASE_ENV) else {
        return;
    };
    match std::env::var(MODE_ENV).as_deref() {
        Ok("writer") => {
            let db = OpenOptions::new().multi_process(true).open(&path).unwrap();
            for round in 0..3000 {
                db.execute(
                    &format!(
                        "INSERT (:Round {{n: {round}, pad: '{}'}})",
                        "x".repeat(2000)
                    ),
                    &rhizodb::Parameters::new(),
                )
                .unwrap();
            }
            println!("ready");
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            drop(db);
            println!("closed");
        }
        _ => {
            let until = Instant::now() + Duration::from_secs(3);
            let mut opened = 0;
            while Instant::now() < until {
                if OpenOptions::new().read_only(true).open(&path).is_ok() {
                    opened += 1;
                }
            }
            println!("opened {opened}");
        }
    }
}

fn spawn_close_child(path: &Path, mode: &str) -> std::process::Child {
    Command::new(std::env::current_exe().unwrap())
        .args([
            "multi_process_close_child",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(DATABASE_ENV, path)
        .env(MODE_ENV, mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

fn lines_of(child: &mut std::process::Child) -> std::sync::mpsc::Receiver<String> {
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            let _ = send.send(line);
        }
    });
    receive
}

fn wait_for(lines: &std::sync::mpsc::Receiver<String>, prefix: &str, within: Duration) -> bool {
    let until = Instant::now() + within;
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        match lines.recv_timeout(left) {
            Ok(line) if line.starts_with(prefix) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn the_last_writer_closes_while_read_only_opens_keep_arriving() {
    use std::io::Write as _;
    let mut hung = Vec::new();
    let readers_per_round: usize =
        std::env::var("RHIZODB_CLOSE_READERS").map_or(3, |count| count.parse().unwrap());
    let rounds: usize =
        std::env::var("RHIZODB_CLOSE_ROUNDS").map_or(8, |count| count.parse().unwrap());
    for round in 0..rounds {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("graph.rhizodb");
        let mut writer = spawn_close_child(&path, "writer");
        let writer_lines = lines_of(&mut writer);
        assert!(wait_for(&writer_lines, "ready", Duration::from_secs(60)));
        writeln!(writer.stdin.as_mut().unwrap()).unwrap();
        let mut readers: Vec<_> = (0..readers_per_round)
            .map(|_| spawn_close_child(&path, "reader"))
            .collect();
        if !wait_for(&writer_lines, "closed", Duration::from_secs(20)) {
            hung.push(format!("round {round}: the last writer never closed"));
        }
        for reader in &mut readers {
            let lines = lines_of(reader);
            if !wait_for(&lines, "opened", Duration::from_secs(20)) {
                hung.push(format!("round {round}: a read-only opener hung"));
            }
        }
        let _ = writer.kill();
        let _ = writer.wait();
        for mut reader in readers {
            let _ = reader.kill();
            let _ = reader.wait();
        }
    }
    assert!(hung.is_empty(), "{hung:#?}");
}
