//! Opens one database file through names that a file system which ignores letter case resolves
//! to the same file but that spell it differently (another letter case, a second hard link), and
//! checks that every spelling finds the log a crash left and that a second hard link is refused,
//! as `docs/architecture/storage-engine.md` decides for every path to one file. It runs on
//! Windows and on macOS, whose default volumes ignore letter case.
#![cfg(any(windows, target_os = "macos"))]

mod support;

use std::path::Path;
use std::process::Command;
use std::process::Stdio;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::OpenOptions;
use support::*;

const DATABASE_ENV: &str = "RHIZODB_PATH_SPELLING_DATABASE";

fn count(db: &Database) -> i64 {
    ints(&run(db, "MATCH (n:Item) RETURN count(n)"))[0]
}

fn causes(error: &rhizodb::Error) -> String {
    let mut causes = String::new();
    let mut cause: Option<&dyn std::error::Error> = Some(error);
    while let Some(next) = cause {
        causes.push_str(&next.to_string());
        cause = next.source();
    }
    causes
}

#[test]
#[ignore = "child process of the path spelling tests, selected by RHIZODB_PATH_SPELLING_DATABASE"]
fn path_spelling_child() {
    let Ok(path) = std::env::var(DATABASE_ENV) else {
        return;
    };
    let db = Database::open(&path).unwrap();
    run(&db, "UNWIND range(101, 150) AS i INSERT (:Item {i: i})");
    std::process::exit(0);
}

/// Commits 100 items through `real`, then 50 more through `alias` in a child process that exits
/// without closing, so the last commits live only in log segments.
fn crash_through(real: &Path, alias: &Path) {
    let db = Database::open(real).unwrap();
    run(&db, "UNWIND range(1, 100) AS i INSERT (:Item {i: i})");
    drop(db);
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["path_spelling_child", "--exact", "--ignored", "--nocapture"])
        .env(DATABASE_ENV, alias)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
}

// ast-grep-ignore
// Recovery itself runs through a third letter case, and every case then reads what it recovered, read-only and writable alike.
#[test]
fn commits_through_another_letter_case_survive_a_crash_for_every_case() {
    let directory = tempfile::tempdir().unwrap();
    let created = directory.path().join("Graph.rhizodb");
    let shouted = directory.path().join("GRAPH.RHIZODB");
    let quiet = directory.path().join("graph.rhizodb");
    crash_through(&created, &shouted);
    let recovered = Database::open(&quiet).unwrap();
    assert_eq!(
        count(&recovered),
        150,
        "recovered through {}",
        quiet.display()
    );
    drop(recovered);
    for path in [&quiet, &shouted, &created] {
        let db = OpenOptions::new().read_only(true).open(path).unwrap();
        assert_eq!(count(&db), 150, "read-only through {}", path.display());
    }
    for path in [&quiet, &shouted, &created] {
        let db = Database::open(path).unwrap();
        assert_eq!(count(&db), 150, "through {}", path.display());
        db.check().unwrap();
    }
}

// ast-grep-ignore
// A release before 0.3.0 named the log after the path as given, so a crash through another letter case left segments whose names differ from the stored file name only in case; a read-only open refuses as read-only and changes no file until an open that writes has moved them, and every open then recovers every commit.
#[test]
fn a_log_named_in_another_letter_case_is_found_by_every_open() {
    let directory = tempfile::tempdir().unwrap();
    let stored = directory.path().join("graph.rhizodb");
    let shouted = directory.path().join("GRAPH.RHIZODB");
    crash_through(&stored, &stored);
    let mut renamed = 0;
    for entry in std::fs::read_dir(directory.path()).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        if let Some(sequence) = name.strip_prefix("graph.rhizodb-wal-") {
            std::fs::rename(
                directory.path().join(&name),
                directory
                    .path()
                    .join(format!("GRAPH.RHIZODB-wal-{sequence}")),
            )
            .unwrap();
            renamed += 1;
        }
    }
    assert!(renamed > 0, "the crash left no log segment");
    let files = || -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name().into_string().unwrap(),
                    std::fs::read(entry.path()).unwrap_or_default(),
                )
            })
            .collect();
        files.sort();
        files
    };
    let before = files();
    for path in [&stored, &shouted] {
        let error = OpenOptions::new()
            .read_only(true)
            .open(path)
            .map(drop)
            .unwrap_err();
        assert_eq!(
            error.kind(),
            ErrorKind::ReadOnly,
            "read-only through {}: {error}",
            path.display()
        );
    }
    assert_eq!(files(), before);
    let recovered = Database::open(&stored).unwrap();
    assert_eq!(
        count(&recovered),
        150,
        "recovered through {}",
        stored.display()
    );
    recovered.check().unwrap();
    drop(recovered);
    for path in [&stored, &shouted] {
        let db = OpenOptions::new().read_only(true).open(path).unwrap();
        assert_eq!(count(&db), 150, "read-only through {}", path.display());
    }
    for path in [&stored, &shouted] {
        let db = Database::open(path).unwrap();
        assert_eq!(count(&db), 150, "through {}", path.display());
    }
}

#[test]
fn a_file_with_a_second_hard_link_is_refused_by_either_name_until_the_link_is_gone() {
    let directory = tempfile::tempdir().unwrap();
    let real = directory.path().join("graph.rhizodb");
    crash_through(&real, &real);
    let link = directory.path().join("link.rhizodb");
    std::fs::hard_link(&real, &link).unwrap();
    let read_only = OpenOptions::new().read_only(true);
    for path in [&real, &link] {
        for opened in [Database::open(path), read_only.open(path)] {
            let error = opened.map(drop).expect_err(&path.display().to_string());
            assert_eq!(error.kind(), ErrorKind::Storage, "{error}");
            assert!(causes(&error).contains("hard links"), "{error}");
        }
    }
    std::fs::remove_file(&link).unwrap();
    let db = Database::open(&real).unwrap();
    assert_eq!(count(&db), 150);
    db.check().unwrap();
}

const SHARED_ENV: &str = "RHIZODB_PATH_SPELLING_SHARED";
const START_ENV: &str = "RHIZODB_PATH_SPELLING_START";

#[test]
#[ignore = "child process of the path spelling tests, selected by RHIZODB_PATH_SPELLING_SHARED"]
fn path_spelling_shared_child() {
    let Ok(path) = std::env::var(SHARED_ENV) else {
        return;
    };
    let start = std::env::var(START_ENV).unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !Path::new(&start).exists() {
        assert!(std::time::Instant::now() < until, "never started");
        std::hint::spin_loop();
    }
    match OpenOptions::new().multi_process(true).open(&path) {
        Ok(db) => {
            run(&db, "INSERT (:Item {i: 1})");
            println!("result ok");
            std::thread::sleep(std::time::Duration::from_millis(500));
            drop(db);
        }
        Err(error) => println!("result err {:?} {error}", error.kind()),
    }
}

// ast-grep-ignore
// The child's result line, read with the rest of its output to the end, so it never writes into a closed pipe.
fn result_of(child: &mut std::process::Child) -> String {
    use std::io::BufRead;
    let lines: Vec<String> = std::io::BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .collect();
    child.wait().unwrap();
    lines
        .into_iter()
        .find(|line| line.starts_with("result "))
        .unwrap_or_else(|| "result none".to_owned())
}

// ast-grep-ignore
// Processes that create one new file at once with multi_process through different letter cases join one session under the name the file is stored with, so every commit lands in one database and every file beside it carries that one name.
#[test]
fn processes_that_create_one_file_at_once_through_different_letter_cases_join_one_session() {
    let spellings = ["Graph.rhizodb", "GRAPH.RHIZODB", "graph.rhizodb"];
    for round in 0..5 {
        let mut failures = Vec::new();
        let directory = tempfile::tempdir().unwrap();
        let start = directory.path().join("start");
        let children: Vec<_> = (0..6)
            .map(|child| {
                Command::new(std::env::current_exe().unwrap())
                    .args([
                        "path_spelling_shared_child",
                        "--exact",
                        "--ignored",
                        "--nocapture",
                    ])
                    .env(SHARED_ENV, directory.path().join(spellings[child % 3]))
                    .env(START_ENV, &start)
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        std::thread::sleep(std::time::Duration::from_millis(500));
        std::fs::write(&start, b"").unwrap();
        for mut child in children {
            let line = result_of(&mut child);
            if line != "result ok" {
                failures.push(format!("round {round}: {line}"));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
        let names: Vec<String> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.to_lowercase().starts_with("graph.rhizodb"))
            .collect();
        let stored: Vec<&String> = names
            .iter()
            .filter(|name| name.eq_ignore_ascii_case("graph.rhizodb"))
            .collect();
        assert_eq!(stored.len(), 1, "round {round}: {names:?}");
        assert!(
            names
                .iter()
                .all(|name| name.starts_with(stored[0].as_str())),
            "round {round}: a file beside the database carries another letter case: {names:?}"
        );
        let db = Database::open(directory.path().join("gRaPh.RhIzOdB")).unwrap();
        assert_eq!(count(&db), 6, "round {round}: {failures:#?}");
        db.check().unwrap();
    }
}

// ast-grep-ignore
// A crash can leave the log under another letter case than the file's stored name, as an exclusive open that resolved the path while another spelling created the file named it; every spelling then reaches the stored name, so the open moves that log under it and replays it rather than refuse the file as one whose log is gone.
#[test]
fn a_log_left_under_another_letter_case_by_a_crash_replays_through_the_stored_name() {
    let directory = tempfile::tempdir().unwrap();
    let quiet = directory.path().join("graph.rhizodb");
    let stored = directory.path().join("Graph.rhizodb");
    crash_through(&quiet, &quiet);
    std::fs::rename(&quiet, &stored).unwrap();
    let names = || -> Vec<String> {
        std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    };
    assert!(
        names()
            .iter()
            .any(|name| name.starts_with("graph.rhizodb-wal-")),
        "{:?}",
        names()
    );
    let db = Database::open(&stored).unwrap();
    assert_eq!(count(&db), 150);
    db.check().unwrap();
    drop(db);
    assert!(
        names().iter().all(|name| name.starts_with("Graph.rhizodb")),
        "{:?}",
        names()
    );
}

/// Leaves 150 commits in `graph.rhizodb`, the last 50 only in a log whose segments a crash left
/// as `GRAPH.RHIZODB-wal-*`, as 0.2.0 named the log after the path it was given.
fn log_left_under_another_case(directory: &Path) -> std::path::PathBuf {
    let quiet = directory.join("graph.rhizodb");
    crash_through(&quiet, &quiet);
    for entry in std::fs::read_dir(directory).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        if let Some(sequence) = name.strip_prefix("graph.rhizodb-wal-") {
            std::fs::rename(
                directory.join(&name),
                directory.join(format!("GRAPH.RHIZODB-wal-{sequence}")),
            )
            .unwrap();
        }
    }
    quiet
}

// ast-grep-ignore
// A log that 0.2.0 named after another letter case of the path replays through every kind of open that writes, and a read-only open refuses as read-only until one has moved it, never as corrupt.
#[test]
fn a_log_an_older_release_named_in_another_letter_case_replays_on_any_open_that_writes() {
    for multi_process in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let quiet = log_left_under_another_case(directory.path());
        let error = OpenOptions::new()
            .read_only(true)
            .open(&quiet)
            .map(drop)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ReadOnly, "{error}");
        let db = OpenOptions::new()
            .multi_process(multi_process)
            .open(&quiet)
            .unwrap();
        assert_eq!(count(&db), 150, "multi_process {multi_process}");
        drop(db);
        let names: Vec<String> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(
            names.iter().all(|name| !name.starts_with("GRAPH.RHIZODB")),
            "{names:?}"
        );
        let db = OpenOptions::new().read_only(true).open(&quiet).unwrap();
        assert_eq!(count(&db), 150);
    }
}

// ast-grep-ignore
// A stale log of another database left beside a cleanly closed file under another letter case of its name holds numbers the file's own new log takes, which a volume that ignores letter case would refuse to create, so the open that writes removes it first and starts its log.
#[test]
fn a_stale_log_under_another_letter_case_beside_a_clean_file_is_removed_before_the_log_starts() {
    let directory = tempfile::tempdir().unwrap();
    let other = directory.path().join("other.rhizodb");
    crash_through(&other, &other);
    let quiet = directory.path().join("graph.rhizodb");
    let db = Database::open(&quiet).unwrap();
    run(&db, "UNWIND range(1, 100) AS i INSERT (:Item {i: i})");
    drop(db);
    let mut moved = 0;
    for entry in std::fs::read_dir(directory.path()).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        if let Some(sequence) = name.strip_prefix("other.rhizodb-wal-") {
            for number in 1..=4_u64 {
                std::fs::copy(
                    directory.path().join(&name),
                    directory
                        .path()
                        .join(format!("GRAPH.RHIZODB-wal-{number:016x}")),
                )
                .unwrap();
            }
            let _ = sequence;
            moved += 1;
        }
    }
    assert!(moved > 0);
    let db = Database::open(&quiet).unwrap();
    assert_eq!(count(&db), 100);
    run(&db, "INSERT (:Item {i: 101})");
    drop(db);
    let names: Vec<String> = std::fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(
        names.iter().all(|name| !name.starts_with("GRAPH.RHIZODB")),
        "{names:?}"
    );
    assert_eq!(count(&Database::open(&quiet).unwrap()), 101);
}

// ast-grep-ignore
// Letter case beyond ASCII and, on macOS, another Unicode normalization of the name reach the same file, so a log a crash left under either spelling replays through the stored one.
#[test]
fn a_log_under_a_non_ascii_case_or_normalization_variant_replays_through_the_stored_name() {
    let mut variants = vec![("gr\u{e4}ph.rhizodb", "GR\u{c4}PH.RHIZODB")];
    if cfg!(target_os = "macos") {
        variants.push(("gr\u{e4}ph.rhizodb", "gra\u{308}ph.rhizodb"));
    }
    for (stored, variant) in variants {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(stored);
        crash_through(&path, &path);
        let prefix = format!("{stored}-wal-");
        for entry in std::fs::read_dir(directory.path()).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            if let Some(sequence) = name.strip_prefix(&prefix) {
                std::fs::rename(
                    directory.path().join(&name),
                    directory.path().join(format!("{variant}-wal-{sequence}")),
                )
                .unwrap();
            }
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(count(&db), 150, "{variant}");
        drop(db);
        let db = Database::open(directory.path().join(variant)).unwrap();
        assert_eq!(count(&db), 150, "{variant}");
    }
}

// ast-grep-ignore
// A log whose oldest segment a peer holds back carries an older log's salt in that segment, and its later segments are the file's live log; left under another letter case by a crash, it is moved and replayed whole, never removed as stale.
#[test]
fn a_log_kept_for_a_peer_under_another_letter_case_is_recovered_whole() {
    let directory = tempfile::tempdir().unwrap();
    let quiet = directory.path().join("graph.rhizodb");
    let db = Database::open(&quiet).unwrap();
    run(&db, "UNWIND range(1, 100) AS i INSERT (:Item {i: i})");
    let early = db.position();
    run(
        &db,
        "UNWIND range(1, 2000) AS i INSERT (:Item {i: i, payload: '0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789'})",
    );
    db.acknowledge(b"peer", &early).unwrap();
    drop(db);
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["path_spelling_child", "--exact", "--ignored", "--nocapture"])
        .env(DATABASE_ENV, &quiet)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    let mut renamed = 0;
    for entry in std::fs::read_dir(directory.path()).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        if let Some(sequence) = name.strip_prefix("graph.rhizodb-wal-") {
            std::fs::rename(
                directory.path().join(&name),
                directory
                    .path()
                    .join(format!("GRAPH.RHIZODB-wal-{sequence}")),
            )
            .unwrap();
            renamed += 1;
        }
    }
    assert!(renamed >= 2, "{renamed}");
    let db = Database::open(&quiet).unwrap();
    assert_eq!(count(&db), 2150);
    db.check().unwrap();
}

// ast-grep-ignore
// An empty segment a crash left under another letter case of the file's name holds nothing, yet its number is one the file's own new log can take, so the open that writes removes it rather than refuse the file.
#[test]
fn an_empty_log_under_another_letter_case_is_removed_and_blocks_no_open() {
    for length in [0_u64, 1 << 20] {
        let directory = tempfile::tempdir().unwrap();
        let quiet = directory.path().join("graph.rhizodb");
        let db = Database::open(&quiet).unwrap();
        run(&db, "UNWIND range(1, 100) AS i INSERT (:Item {i: i})");
        drop(db);
        for number in 1..=3_u64 {
            std::fs::File::create(
                directory
                    .path()
                    .join(format!("GRAPH.RHIZODB-wal-{number:016x}")),
            )
            .unwrap()
            .set_len(length)
            .unwrap();
        }
        let db = Database::open(&quiet).unwrap();
        assert_eq!(count(&db), 100, "{length} bytes");
        run(&db, "INSERT (:Item {i: 101})");
        drop(db);
        let names: Vec<String> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(
            names.iter().all(|name| !name.starts_with("GRAPH.RHIZODB")),
            "{names:?}"
        );
        assert_eq!(count(&Database::open(&quiet).unwrap()), 101);
    }
}

// ast-grep-ignore
// A stale log of another database under another letter case of the file's name is removed only by an open that holds the file alone, so a process that joins a live session past one joins it as on a volume without one, and the next open that holds the file alone removes the set.
#[test]
fn a_stale_log_under_another_letter_case_never_stops_a_process_joining_a_live_session() {
    let directory = tempfile::tempdir().unwrap();
    let other = directory.path().join("other.rhizodb");
    crash_through(&other, &other);
    let quiet = directory.path().join("graph.rhizodb");
    let live = OpenOptions::new().multi_process(true).open(&quiet).unwrap();
    run(&live, "UNWIND range(1, 100) AS i INSERT (:Item {i: i})");
    let mut copied = 0;
    for entry in std::fs::read_dir(directory.path()).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        if name.starts_with("other.rhizodb-wal-") {
            for number in 0x100..=0x103_u64 {
                std::fs::copy(
                    directory.path().join(&name),
                    directory
                        .path()
                        .join(format!("GRAPH.RHIZODB-wal-{number:016x}")),
                )
                .unwrap();
            }
            copied += 1;
        }
    }
    assert!(copied > 0);
    let start = directory.path().join("start");
    std::fs::write(&start, b"").unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "path_spelling_shared_child",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(SHARED_ENV, &quiet)
        .env(START_ENV, &start)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    assert_eq!(result_of(&mut child), "result ok");
    assert_eq!(count(&live), 101);
    drop(live);
    let db = Database::open(&quiet).unwrap();
    assert_eq!(count(&db), 101);
    drop(db);
    let names: Vec<String> = std::fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(
        names.iter().all(|name| !name.starts_with("GRAPH.RHIZODB")),
        "{names:?}"
    );
}

// ast-grep-ignore
// A lone segment under another letter case of a crashed file's name, whose header write tore, names no database, and the file's own log starts beside it under the stored name, so every open opens the file, and the one that writes removes the segment, whose number the file's log could take. A read-only open of a crashed file opens on macOS only, since Windows refuses it until an open that writes made the log durable, whatever lies beside it.
#[test]
fn a_torn_segment_under_another_letter_case_never_blocks_a_file_whose_log_starts_beside_it() {
    let directory = tempfile::tempdir().unwrap();
    let quiet = directory.path().join("graph.rhizodb");
    crash_through(&quiet, &quiet);
    let mut block = vec![0_u8; 4096];
    block[..37].fill(0xab);
    std::fs::write(
        directory.path().join("GRAPH.RHIZODB-wal-0000000000000009"),
        block,
    )
    .unwrap();
    if cfg!(target_os = "macos") {
        let db = OpenOptions::new().read_only(true).open(&quiet).unwrap();
        assert_eq!(count(&db), 150);
        drop(db);
    }
    let db = Database::open(&quiet).unwrap();
    assert_eq!(count(&db), 150);
    run(&db, "INSERT (:Item {i: 151})");
    drop(db);
    let names: Vec<String> = std::fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(
        names.iter().all(|name| !name.starts_with("GRAPH.RHIZODB")),
        "{names:?}"
    );
    assert_eq!(count(&Database::open(&quiet).unwrap()), 151);
}

// ast-grep-ignore
// An install to a name beside which a damaged set lies under another letter case of it starts the new file's log at a number that set may hold, which the volume reaches through the file's own name, so the install takes that number rather than fail once it has put the file in place, and the next open, which finds the file there, judges the rest of the set damaged and removes it.
#[test]
fn an_install_beside_a_torn_set_under_another_letter_case_starts_its_log() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.rhizodb");
    let db = Database::open(&source).unwrap();
    run(&db, "UNWIND range(1, 10) AS i INSERT (:Item {i: i})");
    drop(db);
    let db = Database::open(&source).unwrap();
    let snapshot = db.snapshot().unwrap();
    let mut stream = vec![0; usize::try_from(snapshot.len()).unwrap()];
    let mut offset = 0;
    while offset < stream.len() {
        offset += snapshot
            .read_at(offset as u64, &mut stream[offset..])
            .unwrap();
    }
    drop(snapshot);
    drop(db);
    let quiet = directory.path().join("graph.rhizodb");
    let mut block = vec![0_u8; 4096];
    block[..37].fill(0xab);
    for number in 1..=8_u64 {
        std::fs::write(
            directory
                .path()
                .join(format!("GRAPH.RHIZODB-wal-{number:016x}")),
            &block,
        )
        .unwrap();
    }
    let installed = Database::install_snapshot(&quiet, stream.as_slice()).unwrap();
    assert_eq!(count(&installed), 10);
    let names = || -> Vec<String> {
        std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    };
    let installed_names = names();
    assert!(
        installed_names
            .iter()
            .any(|name| name.starts_with("graph.rhizodb-wal-")),
        "the install started no log: {installed_names:?}"
    );
    drop(installed);
    let reopened = OpenOptions::new().replica(true).open(&quiet).unwrap();
    assert_eq!(count(&reopened), 10);
    drop(reopened);
    let left = names();
    assert!(
        left.iter().all(|name| !name.starts_with("GRAPH.RHIZODB")),
        "a segment of the torn set outlived the next open: {left:?}"
    );
}
