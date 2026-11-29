use std::collections::BTreeMap;
use std::sync::Arc;

use super::*;
use crate::engine::any_fs::AnyFs;
use crate::engine::block_file::BlockFile as _;
use crate::engine::block_file::BlockSize;
use crate::engine::block_file::FileSystem as _;
use crate::engine::layout::BLOCK;
use crate::engine::sim_fs::Crash;
use crate::engine::sim_fs::SimFs;
use crate::engine::store::CheckpointMode;
use crate::result::Value;

const NAME: &str = "graph.rhizodb";

fn options() -> EngineOptions {
    EngineOptions {
        segment_target: 1 << 20,
        checkpoint: CheckpointMode::Inline,
        ..EngineOptions::default()
    }
}

fn open(fs: &SimFs, replica: bool) -> Result<Database, Error> {
    let engine = Engine::open_deferred(Arc::new(AnyFs::Sim(fs.clone())), NAME, options())
        .map_err(StorageError::from)?;
    Ok(Database::from_parts(
        graph_on(engine, replica)?,
        Statements::default(),
    ))
}

fn open_shared(fs: &SimFs, replica: bool) -> Result<Database, Error> {
    let options = EngineOptions {
        admit_after_open: true,
        ..options()
    };
    let engine = Engine::open_shared(Arc::new(AnyFs::Sim(fs.clone())), NAME, options)
        .map_err(StorageError::from)?;
    Ok(Database::from_parts(
        graph_on(engine, replica)?,
        Statements::default(),
    ))
}

fn image(fs: &SimFs) -> [BTreeMap<String, Vec<u8>>; 2] {
    [fs.clone(), fs.crash(Crash::DropUnsynced)].map(|fs| {
        let sector = BlockSize::new(512).unwrap();
        fs.names()
            .unwrap()
            .into_iter()
            .map(|name| {
                let file = fs.open(&name, sector).unwrap();
                let mut bytes = vec![0; file.block_count().unwrap() as usize * 512];
                file.read(0, &mut bytes).unwrap();
                (name, bytes)
            })
            .collect()
    })
}

fn insert(db: &Database, from: i64, to: i64) {
    for k in from..to {
        db.execute(
            "INSERT (:Doc {k: $k, text: $text})",
            &Parameters::from([
                ("k".to_owned(), Value::Integer(k)),
                (
                    "text".to_owned(),
                    Value::String(format!("doc {k} {}", "w".repeat(300))),
                ),
            ]),
        )
        .unwrap();
    }
}

fn closed() -> SimFs {
    let fs = SimFs::new();
    insert(&open(&fs, false).unwrap(), 0, 15);
    fs
}

fn crashed() -> SimFs {
    let fs = SimFs::new();
    let db = open(&fs, false).unwrap();
    insert(&db, 0, 20);
    db.compact().unwrap();
    insert(&db, 20, 40);
    let crashed = fs.crash(Crash::KeepUnsynced);
    drop(db);
    crashed
}

fn zero_block(fs: &SimFs, block: u64) -> bool {
    let file = fs.open(NAME, BlockSize::new(BLOCK).unwrap()).unwrap();
    if block >= file.block_count().unwrap() {
        return false;
    }
    file.write(block, &[0; BLOCK]).unwrap();
    file.sync().unwrap();
    true
}

fn damaged_opens(
    fs: &SimFs,
    open: impl Fn(&SimFs, bool) -> Result<Database, Error>,
) -> (Vec<u64>, Vec<String>) {
    let mut refused = Vec::new();
    let mut changed = Vec::new();
    for block in 2.. {
        let damaged = fs.fork();
        if !zero_block(&damaged, block) {
            break;
        }
        let before = image(&damaged);
        let Err(error) = open(&damaged, false) else {
            continue;
        };
        refused.push(block);
        if image(&damaged) != before {
            changed.push(format!("block {block}: {error}"));
        }
    }
    (refused, changed)
}

// ast-grep-ignore
// docs/architecture/storage.md: opening an existing file that the engine cannot read never rewrites it.
#[test]
fn an_open_that_fails_on_a_damaged_page_of_a_closed_file_changes_no_file() {
    let (refused, changed) = damaged_opens(&closed(), open);
    assert!(!refused.is_empty(), "no damaged block failed the open");
    assert!(changed.is_empty(), "{changed:#?}");
}

#[test]
fn an_open_that_fails_on_a_damaged_page_after_a_crash_changes_no_file() {
    let (refused, changed) = damaged_opens(&crashed(), open);
    assert!(!refused.is_empty(), "no damaged block failed the open");
    assert!(changed.is_empty(), "{changed:#?}");
}

#[test]
fn an_open_as_a_replica_refuses_a_writers_file_before_it_changes_a_file() {
    for fs in [closed(), crashed()] {
        let before = image(&fs);
        let error = open(&fs, true).map(drop).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotReplica, "{error}");
        assert!(image(&fs) == before, "the refused open changed a file");
        let reopened = open(&fs, false).unwrap();
        assert_eq!(
            reopened
                .execute("MATCH (d:Doc) RETURN count(d)", &Parameters::new())
                .unwrap()
                .rows(),
            [vec![Value::Integer(if before[0].len() > 1 {
                40
            } else {
                15
            })]]
        );
    }
}

#[test]
fn an_open_of_an_undamaged_file_makes_its_writes_before_it_returns() {
    let fs = crashed();
    let db = open(&fs, false).unwrap();
    let names = fs.names().unwrap();
    assert!(
        names.contains(&crate::engine::wal::segment_name(NAME, 2)),
        "the recovery started no new log: {names:?}"
    );
    assert_eq!(
        db.execute("MATCH (d:Doc) RETURN count(d)", &Parameters::new())
            .unwrap()
            .rows(),
        [vec![Value::Integer(40)]]
    );
    insert(&db, 40, 41);
    drop(db);
    let db = open(&fs, true).map(drop);
    assert_eq!(db.unwrap_err().kind(), ErrorKind::NotReplica);
    let empty = SimFs::new();
    drop(open(&empty, true).unwrap());
    assert_eq!(
        open(&empty, false).unwrap().role(),
        crate::replication::Role::Replica
    );
}

#[test]
fn a_first_process_of_a_session_that_fails_on_a_damaged_page_changes_no_file() {
    for fs in [closed(), crashed()] {
        let (refused, changed) = damaged_opens(&fs, open_shared);
        assert!(!refused.is_empty(), "no damaged block failed the open");
        assert!(changed.is_empty(), "{changed:#?}");
    }
}

#[test]
fn a_first_process_of_a_session_asked_for_a_replica_refuses_a_writers_file_unchanged() {
    for fs in [closed(), crashed()] {
        let before = image(&fs);
        let error = open_shared(&fs, true).map(drop).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotReplica, "{error}");
        assert!(image(&fs) == before, "the refused open changed a file");
    }
}

#[test]
fn a_first_process_of_a_session_makes_its_writes_before_another_process_joins() {
    for (fs, count) in [(closed(), 15), (crashed(), 40)] {
        let first = open_shared(&fs, false).unwrap();
        let names = fs.names().unwrap();
        assert!(
            names.contains(&crate::engine::wal::segment_name(NAME, 2)),
            "the open started no new log: {names:?}"
        );
        let engine = Engine::open_read_only(Arc::new(AnyFs::Sim(fs.clone())), NAME, options())
            .map_err(StorageError::from)
            .unwrap();
        let reader = Database::from_parts(graph_on(engine, false).unwrap(), Statements::default());
        let second = open_shared(&fs, false).unwrap();
        assert_eq!(
            fs.names().unwrap(),
            names,
            "a joining process started a log"
        );
        insert(&second, count, count + 1);
        for db in [&reader, &first, &second] {
            assert_eq!(
                db.execute("MATCH (d:Doc) RETURN count(d)", &Parameters::new())
                    .unwrap()
                    .rows(),
                [vec![Value::Integer(count + 1)]]
            );
        }
    }
}

// ast-grep-ignore
// A failure at each operation of an open that recovers, a header's sync among them, must leave a file that opens with every commit, whether the page cache survives or a power loss follows.
#[test]
fn every_failure_of_an_open_after_a_crash_leaves_a_file_that_opens_with_every_commit() {
    use crate::engine::sim_fs::Failure;
    let base = crashed();
    let mut failures = Vec::new();
    let mut successes = 0;
    for fail_at in 0.. {
        let fs = base.crash(Crash::KeepUnsynced);
        fs.fail_after(fail_at, Failure::Once);
        let failed = open(&fs, false).map(drop).is_err();
        fs.heal();
        if !failed {
            successes += 1;
            if successes > 3 {
                break;
            }
        }
        for (image, crash) in [
            (fs.crash(Crash::KeepUnsynced), "kept"),
            (fs.crash(Crash::DropUnsynced), "lost"),
        ] {
            let found = open(&image, false).and_then(|db| {
                db.execute("MATCH (d:Doc) RETURN count(d)", &Parameters::new())
                    .map(|result| result.rows().to_vec())
            });
            if !matches!(&found, Ok(rows) if rows == &vec![vec![Value::Integer(40)]]) {
                failures.push(format!(
                    "fail at {fail_at}, unsynced writes {crash}: {found:?}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

fn docs(db: &Database) -> Result<i64, Error> {
    let rows = db
        .execute("MATCH (d:Doc) RETURN count(d)", &Parameters::new())?
        .rows()
        .to_vec();
    match rows.as_slice() {
        [row] => match row.as_slice() {
            [Value::Integer(found)] => Ok(*found),
            other => panic!("a count gave {other:?}"),
        },
        other => panic!("a count gave {other:?}"),
    }
}

fn insert_more(db: &Database, from: i64, to: i64) -> Result<(), Error> {
    for k in from..to {
        db.execute(
            "INSERT (:Doc {k: $k, text: 'more'})",
            &Parameters::from([("k".to_owned(), Value::Integer(k))]),
        )?;
    }
    Ok(())
}

// ast-grep-ignore
// A failure at each operation of an open that joins a session after its first process published the log's tail leaves the first process writing and every reported commit in the file, whether the page cache survives or a power loss follows.
#[test]
fn every_failure_of_an_open_that_joins_a_session_keeps_every_reported_commit() {
    use crate::engine::sim_fs::Failure;
    let mut findings = Vec::new();
    for (fresh, found) in [(closed as fn() -> SimFs, 15), (crashed, 40)] {
        let mut opened = 0;
        for fail_at in 0.. {
            let fs = fresh();
            let first = open_shared(&fs, false).unwrap();
            insert(&first, found, found + 5);
            let mut reported = found + 5;
            fs.fail_after(fail_at, Failure::Once);
            let joined = open_shared(&fs, false);
            fs.heal();
            let failed = joined.is_err();
            let what = format!("{found} commits, fail at {fail_at}, the join failing {failed}");
            if let Ok(joiner) = &joined {
                let read = docs(joiner);
                if read.as_ref().ok() != Some(&reported) {
                    findings.push(format!("{what}: the joiner reads {read:?} of {reported}"));
                }
                insert(joiner, reported, reported + 3);
                reported += 3;
            }
            drop(joined);
            match insert_more(&first, reported, reported + 3) {
                Ok(()) => reported += 3,
                Err(error) => findings.push(format!("{what}: the first process fails {error}")),
            }
            let read = docs(&first);
            if read.as_ref().ok() != Some(&reported) {
                findings.push(format!(
                    "{what}: the first process reads {read:?} of {reported}"
                ));
            }
            for (image, crash) in [
                (fs.crash(Crash::KeepUnsynced), "kept"),
                (fs.crash(Crash::DropUnsynced), "lost"),
            ] {
                let read = open(&image, false).and_then(|db| docs(&db));
                if read.as_ref().ok() != Some(&reported) {
                    findings.push(format!(
                        "{what}, unsynced writes {crash}: reopened, it reads {read:?} of {reported}"
                    ));
                }
            }
            drop(first);
            if !failed {
                opened += 1;
                if opened > 3 {
                    assert!(
                        fail_at > 20,
                        "{found} commits: only {fail_at} operations failed"
                    );
                    break;
                }
            }
        }
    }
    assert!(findings.is_empty(), "{findings:#?}");
}
