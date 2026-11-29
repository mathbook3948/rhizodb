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

#[test]
fn commits_through_another_letter_case_survive_a_crash_for_every_case() {
    let directory = tempfile::tempdir().unwrap();
    let created = directory.path().join("Graph.rhizodb");
    let shouted = directory.path().join("GRAPH.RHIZODB");
    let quiet = directory.path().join("graph.rhizodb");
    crash_through(&created, &shouted);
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
