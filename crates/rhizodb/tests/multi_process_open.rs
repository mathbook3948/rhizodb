//! Opens one database file that does not exist yet from several child processes at once, each
//! with `OpenOptions::multi_process`, and requires that every one of them joins the session.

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
            let stdout = BufReader::new(child.stdout.take().unwrap());
            let line = stdout
                .lines()
                .map_while(Result::ok)
                .find(|line| line.starts_with("result "))
                .unwrap_or_else(|| "result none".to_owned());
            child.wait().unwrap();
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
