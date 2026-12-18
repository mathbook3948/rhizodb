use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::engine::any_fs::AnyFs;
use crate::engine::sim_fs::Crash;
use crate::engine::sim_fs::Failure;
use crate::engine::sim_fs::SimFs;
use crate::engine::store::Engine;
use crate::engine::store::EngineOptions;
use crate::graph::IndexTarget;
use crate::replication::Position;
use crate::replication::Role;
use crate::result::Value;
use crate::test_scale;

const FAST_STEPS_PER_CALL: u32 = 6;
const NODES: u32 = 4_000;

fn open(fs: &SimFs) -> Result<Database, Error> {
    let options = EngineOptions {
        cache_bytes: 256 * crate::engine::layout::BLOCK,
        ..EngineOptions::default()
    };
    let engine = Engine::open(Arc::new(AnyFs::Sim(fs.clone())), "errors.rhizodb", options)
        .map_err(crate::storage::StorageError::from)?;
    Ok(Database::from_parts(
        graph_on(engine, false)?,
        Statements::default(),
    ))
}

fn none() -> Parameters {
    Parameters::new()
}

// ast-grep-ignore
// A file whose graph lies in pages that a small cache must read back, with a tail of log beside it, so calls touch the disk while they read and while they write.
fn base() -> SimFs {
    filled(NODES)
}

fn filled(nodes: u32) -> SimFs {
    let fs = SimFs::new();
    let db = open(&fs).unwrap();
    db.promote(1, b"w").unwrap();
    db.execute(
        &format!(
            "UNWIND range(1, {nodes}) AS i INSERT (:N {{k: i, text: 'word ' + toString(i), \
             pad: 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'}})"
        ),
        &none(),
    )
    .unwrap();
    db.execute(
        "MATCH (a:N), (b:N) WHERE b.k = a.k + 1 INSERT (a)-[:R]->(b)",
        &none(),
    )
    .unwrap();
    db.create_property_index("by_k", IndexTarget::Label("N"), "k")
        .unwrap();
    db.compact().unwrap();
    db.execute("UNWIND range(1, 20) AS i INSERT (:Tail {i: i})", &none())
        .unwrap();
    drop(db);
    fs.crash(Crash::KeepUnsynced)
}

struct Call {
    name: &'static str,
    documented: &'static [ErrorKind],
    run: fn(&Database) -> Result<(), Error>,
}

fn read_snapshot(db: &Database) -> Result<(), Error> {
    let snapshot = db.snapshot()?;
    let mut buffer = vec![0; 1 << 16];
    let mut at = 0;
    while at < snapshot.len() {
        let read = snapshot.read_at(at, &mut buffer)?;
        if read == 0 {
            break;
        }
        at += read as u64;
    }
    Ok(())
}

fn calls() -> Vec<Call> {
    vec![
        Call {
            name: "a writing query",
            documented: &[],
            run: |db| {
                db.execute("UNWIND range(1, 50) AS i INSERT (:M {i: i})", &none())
                    .map(drop)
            },
        },
        Call {
            name: "an indexed read",
            documented: &[],
            run: |db| {
                db.execute("MATCH (n:N) WHERE n.k > 100 RETURN count(n)", &none())
                    .map(drop)
            },
        },
        Call {
            name: "a scanning read",
            documented: &[],
            run: |db| {
                db.execute(
                    "MATCH (a:N)-[:R]->(b) WHERE a.pad STARTS WITH 'x' RETURN count(*), sum(b.k)",
                    &none(),
                )
                .map(drop)
            },
        },
        Call {
            name: "a read transaction",
            documented: &[],
            run: |db| {
                db.begin_read()?
                    .execute("MATCH (n) RETURN count(n)", &none())
                    .map(drop)
            },
        },
        Call {
            name: "a deleting query",
            documented: &[],
            run: |db| {
                db.execute("MATCH (n:N) WHERE n.k < 500 DETACH DELETE n", &none())
                    .map(drop)
            },
        },
        Call {
            name: "a write transaction",
            documented: &[ErrorKind::TransactionAborted],
            run: |db| {
                let mut transaction = db.begin_write()?;
                transaction.execute("MATCH (n:N) WHERE n.k < 50 SET n.v = 1", &none())?;
                transaction.execute("INSERT (:M)", &none())?;
                transaction.commit()
            },
        },
        Call {
            name: "a compaction",
            documented: &[],
            run: Database::compact,
        },
        Call {
            name: "a check",
            documented: &[ErrorKind::FormatUpgradePending],
            run: Database::check,
        },
        Call {
            name: "the stats",
            documented: &[],
            run: |db| db.stats().map(drop),
        },
        Call {
            name: "a property index",
            documented: &[
                ErrorKind::IndexAlreadyExists,
                ErrorKind::InvalidIndexDefinition,
            ],
            run: |db| {
                db.create_property_index("by_text", IndexTarget::Label("N"), "text")
                    .map(drop)
            },
        },
        Call {
            name: "a keyword index",
            documented: &[
                ErrorKind::IndexAlreadyExists,
                ErrorKind::InvalidIndexDefinition,
            ],
            run: |db| {
                db.create_keyword_index("words", IndexTarget::Label("N"), &["text"])
                    .map(drop)
            },
        },
        Call {
            name: "an index drop",
            documented: &[],
            run: |db| db.drop_index("by_k").map(drop),
        },
        Call {
            name: "an export",
            documented: &[ErrorKind::Io, ErrorKind::ImportIncomplete],
            run: |db| db.export(Vec::new()),
        },
        Call {
            name: "a demotion",
            documented: &[
                ErrorKind::Diverged,
                ErrorKind::NotWriter,
                ErrorKind::WriterBusy,
            ],
            run: |db| db.demote(Duration::from_secs(1)).map(drop),
        },
        Call {
            name: "a promotion to a higher term",
            documented: &[
                ErrorKind::Diverged,
                ErrorKind::Fenced,
                ErrorKind::ImportIncomplete,
            ],
            run: |db| db.promote(2, b"w").map(drop),
        },
        Call {
            name: "an acknowledgement",
            documented: &[ErrorKind::InvalidPeerId, ErrorKind::TooManyPeers],
            run: |db| db.acknowledge(b"peer", &db.position()),
        },
        Call {
            name: "a forgotten peer",
            documented: &[ErrorKind::InvalidPeerId],
            run: |db| db.forget_peer(b"peer").map(drop),
        },
        Call {
            name: "the changes since the start",
            documented: &[ErrorKind::Diverged, ErrorKind::TooFarBehind],
            run: |db| db.changes_since(&Position::start(), 1 << 20).map(drop),
        },
        Call {
            name: "a snapshot read whole",
            documented: &[ErrorKind::SnapshotExpired],
            run: read_snapshot,
        },
    ]
}

fn kind_allowed(call: &Call, kind: ErrorKind) -> bool {
    call.documented.contains(&kind)
        || matches!(kind, ErrorKind::Storage | ErrorKind::IdSpaceExhausted)
}

// ast-grep-ignore
// The steps of `calls` to fail, in order: every one at a scale whose case count reaches the call's whole length, and otherwise a sample drawn from the seed.
fn steps(length: u64, seed: u64, sampled: u64) -> Vec<u64> {
    if sampled >= length {
        return (0..length).collect();
    }
    let mut state = seed;
    let mut picked: Vec<u64> = (0..sampled)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % length
        })
        .collect();
    picked.sort_unstable();
    picked.dedup();
    picked
}

fn length(base: &SimFs, call: &Call) -> u64 {
    let fs = base.crash(Crash::KeepUnsynced);
    let db = open(&fs).unwrap();
    db.promote(1, b"w").unwrap();
    let before = fs.operations();
    let _ = (call.run)(&db);
    fs.operations() - before
}

// ast-grep-ignore
// One failed step of `call`: its error has a kind its docs name, or one every call may fail with, and never CorruptData, which tells a host to restore a backup; the same `Database` still reads, refuses a write only as storage that failed; and the file reopens whole and takes writes after either crash.
fn fail_once(base: &SimFs, call: &Call, step: u64, failure: Failure) {
    let context = format!("{} failing at step {step}, {failure:?}", call.name);
    let fs = base.crash(Crash::KeepUnsynced);
    let db = open(&fs).unwrap();
    db.promote(1, b"w").unwrap();
    fs.fail_after(step, failure);
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| (call.run)(&db)));
    fs.stop_failing();
    match outcome {
        Err(_) => panic!("{context}: panicked"),
        Ok(Err(error)) => assert!(
            kind_allowed(call, error.kind()),
            "{context}: failed with {:?}, which its docs do not name: {error}",
            error.kind()
        ),
        Ok(Ok(())) => {}
    }
    db.execute("MATCH (n:N) RETURN count(n)", &none())
        .unwrap_or_else(|error| panic!("{context}: a read afterwards failed: {error}"));
    if let Err(error) = db.execute("INSERT (:After)", &none()) {
        assert!(
            matches!(
                error.kind(),
                ErrorKind::Storage | ErrorKind::NotWriter | ErrorKind::Fenced
            ),
            "{context}: a write afterwards failed with {:?}: {error}",
            error.kind()
        );
    }
    drop(db);
    for crash in [Crash::KeepUnsynced, Crash::DropUnsynced] {
        let reopened = open(&fs.crash(crash)).unwrap_or_else(|error| {
            panic!("{context}: the reopen after {crash:?} failed: {error}")
        });
        reopened
            .check()
            .unwrap_or_else(|error| panic!("{context}, {crash:?}: the check failed: {error}"));
        let promoted = reopened
            .promote(1, b"w")
            .or_else(|_| reopened.promote(3, b"w"));
        promoted.unwrap_or_else(|error| panic!("{context}, {crash:?}: no promotion: {error}"));
        reopened
            .execute("INSERT (:Again)", &none())
            .unwrap_or_else(|error| panic!("{context}, {crash:?}: no write: {error}"));
    }
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn every_call_that_fails_on_the_disk_keeps_its_error_contract() {
    let base = base();
    let seed = test_scale::seed();
    let sampled = u64::from(test_scale::cases(FAST_STEPS_PER_CALL));
    for (index, call) in calls().iter().enumerate() {
        let length = length(&base, call);
        for failure in [Failure::Once, Failure::FromThenOn] {
            for step in steps(length + 1, seed.wrapping_add(index as u64), sampled) {
                fail_once(&base, call, step, failure);
            }
        }
    }
}

fn kind<T>(result: Result<T, Error>) -> Option<ErrorKind> {
    result.err().map(|error| error.kind())
}

#[test]
fn a_read_only_database_refuses_every_change_as_read_only() {
    let fs = filled(10);
    drop(open(&fs).unwrap());
    let engine = Engine::open_read_only(
        Arc::new(AnyFs::Sim(fs.clone())),
        "errors.rhizodb",
        EngineOptions::default(),
    )
    .unwrap();
    let db = Database::from_parts(graph_on(engine, false).unwrap(), Statements::default());
    let read_only = Some(ErrorKind::ReadOnly);
    assert_eq!(kind(db.execute("INSERT (:X)", &none())), read_only);
    assert_eq!(kind(db.begin_write().map(drop)), read_only);
    assert_eq!(
        kind(db.create_property_index("x", IndexTarget::Label("X"), "k")),
        read_only
    );
    assert_eq!(kind(db.drop_index("by_k")), read_only);
    assert_eq!(kind(db.compact()), read_only);
    assert_eq!(kind(db.import("".as_bytes())), read_only);
    assert_eq!(kind(db.promote(9, b"z")), read_only);
    assert_eq!(kind(db.demote(Duration::from_millis(10))), read_only);
    assert_eq!(kind(db.acknowledge(b"p", &db.position())), read_only);
    assert_eq!(kind(db.forget_peer(b"p")), read_only);
    assert_eq!(kind(db.check()), None);
    assert_eq!(kind(db.export(Vec::new())), None);
}

#[test]
fn a_replica_and_a_fenced_writer_refuse_every_local_write_as_not_the_writer() {
    let replica = crate::database::OpenOptions::new()
        .replica(true)
        .in_memory()
        .unwrap();
    let fs = filled(10);
    let fenced = open(&fs).unwrap();
    assert_eq!(fenced.role(), Role::Fenced);
    for db in [&replica, &fenced] {
        let not_writer = Some(ErrorKind::NotWriter);
        assert_eq!(kind(db.execute("INSERT (:X)", &none())), not_writer);
        assert_eq!(kind(db.begin_write().map(drop)), not_writer);
        assert_eq!(
            kind(db.create_property_index("x", IndexTarget::Label("X"), "k")),
            not_writer
        );
        assert_eq!(kind(db.import("".as_bytes())), not_writer);
        assert_eq!(kind(db.compact()), None);
        assert_eq!(kind(db.check()), None);
    }
}

#[test]
fn a_failed_query_aborts_its_transaction_and_a_read_transaction_refuses_writes() {
    let db = Database::in_memory().unwrap();
    let mut transaction = db.begin_write().unwrap();
    assert_eq!(
        kind(transaction.execute("RETURN 1 / 0", &none())),
        Some(ErrorKind::DivisionByZero)
    );
    let aborted = Some(ErrorKind::TransactionAborted);
    assert_eq!(kind(transaction.execute("INSERT (:Y)", &none())), aborted);
    assert_eq!(
        kind(transaction.execute("MATCH (n) RETURN count(n)", &none())),
        aborted
    );
    assert_eq!(kind(transaction.commit()), aborted);
    let read = db.begin_read().unwrap();
    assert_eq!(
        kind(read.execute("INSERT (:Z)", &none())),
        Some(ErrorKind::ReadOnlyTransaction)
    );
}

#[test]
fn calls_that_need_the_write_lock_refuse_on_the_thread_that_holds_it() {
    let db = Database::in_memory().unwrap();
    db.promote(5, b"q").unwrap();
    let _transaction = db.begin_write().unwrap();
    let held = Some(ErrorKind::WriteTransactionOnThisThread);
    assert_eq!(kind(db.execute("INSERT (:Q)", &none())), held);
    assert_eq!(kind(db.compact()), held);
    assert_eq!(kind(db.check()), held);
    assert_eq!(kind(db.import("".as_bytes())), held);
    assert_eq!(kind(db.promote(6, b"q")), held);
    assert_eq!(
        kind(db.create_property_index("j", IndexTarget::Label("Q"), "k")),
        held
    );
    assert_eq!(kind(db.drop_index("j")), held);
    assert_eq!(kind(db.execute("MATCH (n) RETURN count(n)", &none())), None);
    assert_eq!(kind(db.export(Vec::new())), None);
    assert_eq!(kind(db.snapshot().map(drop)), None);
}

#[test]
fn a_demotion_refused_on_the_thread_that_holds_the_write_lock_changes_nothing() {
    let db = Database::in_memory().unwrap();
    db.promote(5, b"q").unwrap();
    let transaction = db.begin_write().unwrap();
    assert_eq!(
        kind(db.demote(Duration::from_millis(10))),
        Some(ErrorKind::WriteTransactionOnThisThread)
    );
    drop(transaction);
    assert_eq!(db.role(), Role::Writer);
    db.execute("INSERT (:Q)", &none()).unwrap();
}

#[test]
fn an_expired_snapshot_fails_every_read_as_expired() {
    let fs = SimFs::new();
    let options = EngineOptions {
        pin_limit: Duration::from_millis(1),
        ..EngineOptions::default()
    };
    let engine = Engine::open(Arc::new(AnyFs::Sim(fs)), "expired.rhizodb", options).unwrap();
    let db = Database::from_parts(graph_on(engine, false).unwrap(), Statements::default());
    db.execute("UNWIND range(1, 2000) AS i INSERT (:S {i: i})", &none())
        .unwrap();
    let snapshot = db.snapshot().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    db.execute("UNWIND range(1, 2000) AS i INSERT (:S {i: i})", &none())
        .unwrap();
    db.compact().unwrap();
    let mut buffer = vec![0; 1 << 16];
    for offset in [0, snapshot.len() / 2] {
        assert_eq!(
            kind(snapshot.read_at(offset, &mut buffer)),
            Some(ErrorKind::SnapshotExpired)
        );
    }
    let failure = std::io::Read::read(&mut snapshot.reader(), &mut buffer).unwrap_err();
    let inner = failure
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<Error>());
    assert_eq!(inner.map(Error::kind), Some(ErrorKind::SnapshotExpired));
    assert!(matches!(
        db.execute("MATCH (s:S) RETURN count(s)", &none())
            .unwrap()
            .rows()[0][0],
        Value::Integer(4000)
    ));
}

#[test]
fn a_transaction_past_the_record_limit_writes_nothing_and_leaves_the_database_writable() {
    let fs = SimFs::new();
    let open = || {
        let options = EngineOptions {
            record_limit: 64 << 10,
            ..EngineOptions::default()
        };
        let engine =
            Engine::open(Arc::new(AnyFs::Sim(fs.clone())), "large.rhizodb", options).unwrap();
        Database::from_parts(graph_on(engine, false).unwrap(), Statements::default())
    };
    let db = open();
    let large = Parameters::from([("text".to_owned(), Value::String("x".repeat(100 << 10)))]);
    assert_eq!(
        kind(db.execute("INSERT (:L {text: $text})", &large)),
        Some(ErrorKind::TransactionTooLarge)
    );
    let mut transaction = db.begin_write().unwrap();
    transaction.execute("INSERT (:S {k: 1})", &none()).unwrap();
    transaction
        .execute("INSERT (:L {text: $text})", &large)
        .unwrap();
    assert_eq!(
        kind(transaction.commit()),
        Some(ErrorKind::TransactionTooLarge)
    );
    db.execute("INSERT (:S {k: 2})", &none()).unwrap();
    drop(db);
    let db = open();
    let rows = db
        .execute("MATCH (n) RETURN labels(n), n.k", &none())
        .unwrap();
    assert_eq!(
        rows.rows(),
        [vec![
            Value::List(vec![Value::String("S".to_owned())]),
            Value::Integer(2)
        ]]
    );
}
