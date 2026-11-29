//! Kills a child process that writes and backs its database up in turn, at varied points, and
//! checks that each backup file it left opens and holds one whole commit, and that the files a
//! killed backup left behind are only its staging file, the staging file's log segments, and
//! the file its creation staged it under.

mod support;

use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use rhizodb::Database;
use rhizodb::IndexTarget;
use rhizodb::Parameters;
use rhizodb::Value;
use support::*;

const DIRECTORY_ENV: &str = "RHIZODB_BACKUP_DIRECTORY";
const FAST_TRIALS: u64 = 6;

fn tick(db: &Database, i: i64) {
    let parameters = Parameters::from([("i".to_owned(), Value::Integer(i))]);
    let mut tx = db.begin_write().unwrap();
    tx.execute(
        "UNWIND range(1, 200) AS j INSERT (:Tick {i: $i, j: j, text: 'tick ' + toString($i) + \
         ' ' + toString(j), pad: 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'})",
        &parameters,
    )
    .unwrap();
    tx.execute("MATCH (c:Counter) SET c.n = $i", &parameters)
        .unwrap();
    tx.commit().unwrap();
}

#[test]
#[ignore = "child process of the backup kill test, selected by RHIZODB_BACKUP_DIRECTORY"]
fn backup_child() {
    let Ok(directory) = std::env::var(DIRECTORY_ENV) else {
        return;
    };
    let directory = Path::new(&directory);
    let db = Database::open(directory.join("source")).unwrap();
    db.create_keyword_index("tick_text", IndexTarget::Label("Tick"), &["text"])
        .unwrap();
    run(&db, "INSERT (:Counter {n: 0})");
    let mut stdout = std::io::stdout();
    for i in 1..i64::MAX {
        tick(&db, i);
        db.backup_to(directory.join(format!("backup-{i}"))).unwrap();
        writeln!(stdout, "backed up {i}").unwrap();
        stdout.flush().unwrap();
    }
}

fn check_backup(path: &Path, i: i64) {
    let db = Database::open(path).unwrap();
    let n = match single(&db, "MATCH (c:Counter) RETURN c.n") {
        Value::Integer(n) => n,
        other => panic!("{other:?}"),
    };
    assert_eq!(n, i, "backup-{i} holds the commit before it");
    assert_eq!(
        single(&db, "MATCH (t:Tick) RETURN count(t)"),
        Value::Integer(n * 200)
    );
    assert_eq!(
        single(
            &db,
            "CALL db.index.keyword.queryNodes('tick_text', 'tick', 100000000) YIELD node \
             RETURN count(node)"
        ),
        Value::Integer(n * 200)
    );
    run(&db, "INSERT (:Tick {i: -1})");
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_killed_backup_leaves_its_target_absent_or_whole() {
    for trial in 0..cases(FAST_TRIALS) {
        let directory = tempfile::tempdir().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["backup_child", "--exact", "--ignored", "--nocapture"])
            .env(DIRECTORY_ENV, directory.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let wanted = 1 + trial % 4;
        let mut reported = Vec::new();
        let mut line = String::new();
        while reported.len() < wanted as usize {
            line.clear();
            assert!(stdout.read_line(&mut line).unwrap() > 0, "the child exited");
            if let Some(i) = line.trim_end().strip_prefix("backed up ") {
                reported.push(i.parse::<u64>().unwrap());
            }
        }
        let started = Instant::now();
        std::thread::sleep(Duration::from_micros(1 + trial * 7919 % 40_000));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(started.elapsed() < Duration::from_secs(60));
        for i in &reported {
            assert!(directory.path().join(format!("backup-{i}")).is_file());
        }
        for entry in std::fs::read_dir(directory.path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            if let Some(i) = name.strip_prefix("backup-") {
                check_backup(&directory.path().join(&name), i.parse().unwrap());
            } else {
                assert!(
                    name == "source"
                        || name.starts_with(".source")
                        || name.starts_with("source-wal-")
                        || name.contains(".backup-"),
                    "unexpected file {name}"
                );
            }
        }
    }
}

#[test]
#[ignore = "child process of the backup crash point test, selected by RHIZODB_BACKUP_DIRECTORY"]
fn backup_once_child() {
    let Ok(directory) = std::env::var(DIRECTORY_ENV) else {
        return;
    };
    let directory = Path::new(&directory);
    let db = Database::open(directory.join("source")).unwrap();
    db.backup_to(directory.join("backup")).unwrap();
    let mut stdout = std::io::stdout();
    writeln!(stdout, "backed up").unwrap();
    stdout.flush().unwrap();
}

/// The staging name of a backup that `name` belongs to: the staging file itself, one of its
/// log segments, or the file its creation staged it under.
#[cfg(crash_points)]
fn staging_of(name: &str) -> &str {
    if let Some(created) = name.strip_suffix(".creating") {
        return created.strip_prefix('.').unwrap_or(created);
    }
    match name.rsplit_once("-wal-") {
        Some((staging, digits))
            if digits.len() == 16 && digits.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            staging
        }
        _ => name,
    }
}

#[cfg(crash_points)]
#[test]
fn a_backup_killed_inside_its_copy_leaves_only_files_of_its_staging_name() {
    let points = [
        "commit-durable:1",
        "header-written:1",
        "header-published:1",
        "checkpoint-trimmed:1",
    ];
    for point in points {
        let directory = tempfile::tempdir().unwrap();
        {
            let db = Database::open(directory.path().join("source")).unwrap();
            db.create_keyword_index("tick_text", IndexTarget::Label("Tick"), &["text"])
                .unwrap();
            run(&db, "INSERT (:Counter {n: 0})");
            for i in 1..=5 {
                tick(&db, i);
            }
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["backup_once_child", "--exact", "--ignored", "--nocapture"])
            .env(DIRECTORY_ENV, directory.path())
            .env("RHIZODB_CRASH_POINT", point)
            .output()
            .unwrap();
        assert!(
            !output.status.success()
                && !String::from_utf8_lossy(&output.stdout).contains("backed up"),
            "{point}: the backup never reached its crash point: {output:?}"
        );
        let left: Vec<String> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| !name.starts_with("source") && name != "backup")
            .collect();
        let stagings: std::collections::BTreeSet<&str> =
            left.iter().map(|name| staging_of(name)).collect();
        assert!(stagings.len() <= 1, "{point}: left {left:?}");
        for staging in &stagings {
            assert!(
                staging.starts_with(".backup.backup-"),
                "{point}: left {left:?}"
            );
        }
        for name in &left {
            std::fs::remove_file(directory.path().join(name)).unwrap();
        }
        let target = directory.path().join("backup");
        if target.exists() {
            check_backup(&target, 5);
        }
        let source = Database::open(directory.path().join("source")).unwrap();
        source.check().unwrap();
        assert_eq!(
            single(&source, "MATCH (c:Counter) RETURN c.n"),
            Value::Integer(5)
        );
    }
}
