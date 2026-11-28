//! Concurrent random transactions over list-append registers, checked for isolation anomalies
//! the way Elle checks a history (Kingsbury and Alvaro, "Elle: Inferring Isolation Anomalies
//! from Experimental Observations", VLDB 2020).
//!
//! Every key is a `:K` node holding a list. A write transaction appends unique values to some
//! keys, and every append also inserts one `:V` node, so a read that sees the list and the `:V`
//! nodes of a key in one snapshot also checks that a commit is visible across records at once.
//! The final lists give the version order of each key, and from it the checker derives
//! write-write, write-read, and read-write dependencies, adds real-time order, and requires the
//! graph to be acyclic. The transactions doc promises one writer at a time and snapshot reads,
//! which together make the history strictly serializable, so any cycle is a bug. A cycle names
//! lost updates, write skew, and read skew alike; aborted and intermediate reads are checked
//! value by value.

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use rhizodb::Database;

use support::history::*;
use support::*;

const FAST_TRANSACTIONS_PER_THREAD: u64 = 40;

fn check(db: Arc<Database>, seed: u64, per_thread: u64) -> BTreeMap<i64, Vec<i64>> {
    for key in 0..KEYS {
        db.execute("INSERT (:K {k: $k, l: []})", &key_parameters(key))
            .unwrap();
    }
    let history = run_history(&db, seed, per_thread);
    let finals = final_lists(&db);
    let found = anomalies(&history, &finals);
    assert!(
        found.is_empty(),
        "seed {seed} (replay with RHIZODB_TEST_SEED={seed}):\n{}",
        found.join("\n")
    );
    let committed = history
        .iter()
        .filter(|txn| txn.outcome == Outcome::Committed && txn.appends().next().is_some())
        .count();
    assert!(committed > 0, "seed {seed}: no write committed");
    finals
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn concurrent_transactions_in_memory_are_strictly_serializable() {
    let replays = regression_seeds("concurrent_transactions_in_memory_are_strictly_serializable");
    for seed in replays.into_iter().chain([seed()]) {
        let _ = check(Arc::new(db()), seed, cases(FAST_TRANSACTIONS_PER_THREAD));
    }
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn concurrent_transactions_on_a_file_are_strictly_serializable() {
    let replays = regression_seeds("concurrent_transactions_on_a_file_are_strictly_serializable");
    for seed in replays.into_iter().chain([seed()]) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("isolation.rhizodb");
        let finals = check(
            Arc::new(Database::open(&path).unwrap()),
            seed,
            cases(FAST_TRANSACTIONS_PER_THREAD),
        );
        let reopened = Database::open(&path).unwrap();
        assert_eq!(
            final_lists(&reopened),
            finals,
            "seed {seed}: reopening changed the lists"
        );
    }
}

fn txn(id: usize, ops: Vec<Op>, start: Moment, end: Moment) -> Txn {
    Txn {
        id,
        thread: 0,
        style: "write",
        start,
        end,
        ops,
        outcome: Outcome::Committed,
    }
}

#[test]
fn the_checker_reports_a_lost_update() {
    let now = monotonic();
    let history = vec![
        txn(
            0,
            vec![
                Op::Read {
                    key: 0,
                    list: vec![],
                },
                Op::Append { key: 0, value: 1 },
            ],
            now,
            now,
        ),
        txn(
            1,
            vec![
                Op::Read {
                    key: 0,
                    list: vec![],
                },
                Op::Append { key: 0, value: 2 },
            ],
            now,
            now,
        ),
    ];
    let finals = BTreeMap::from([(0, vec![1, 2])]);
    let found = anomalies(&history, &finals);
    assert!(
        found.iter().any(|anomaly| anomaly.contains("cycle")),
        "{found:?}"
    );
}

#[test]
fn the_checker_reports_write_skew() {
    let now = monotonic();
    let history = vec![
        txn(
            0,
            vec![
                Op::Read {
                    key: 1,
                    list: vec![],
                },
                Op::Append { key: 0, value: 1 },
            ],
            now,
            now,
        ),
        txn(
            1,
            vec![
                Op::Read {
                    key: 0,
                    list: vec![],
                },
                Op::Append { key: 1, value: 2 },
            ],
            now,
            now,
        ),
    ];
    let finals = BTreeMap::from([(0, vec![1]), (1, vec![2])]);
    let found = anomalies(&history, &finals);
    assert!(
        found.iter().any(|anomaly| anomaly.contains("cycle")),
        "{found:?}"
    );
}

#[test]
fn the_checker_reports_a_stale_read_after_a_commit_returned() {
    let first = monotonic();
    let later = first + 1_000_000;
    let history = vec![
        txn(0, vec![Op::Append { key: 0, value: 1 }], first, first),
        txn(
            1,
            vec![Op::Read {
                key: 0,
                list: vec![],
            }],
            later,
            later,
        ),
    ];
    let finals = BTreeMap::from([(0, vec![1])]);
    let found = anomalies(&history, &finals);
    assert!(
        found.iter().any(|anomaly| anomaly.contains("cycle")),
        "{found:?}"
    );
}

#[test]
fn the_checker_reports_an_aborted_read_and_an_intermediate_read() {
    let now = monotonic();
    let mut aborted = txn(0, vec![Op::Append { key: 0, value: 1 }], now, now);
    aborted.outcome = Outcome::Aborted;
    let history = vec![
        aborted,
        txn(
            1,
            vec![
                Op::Append { key: 1, value: 2 },
                Op::Append { key: 1, value: 3 },
            ],
            now,
            now,
        ),
        txn(
            2,
            vec![
                Op::Read {
                    key: 0,
                    list: vec![1],
                },
                Op::Read {
                    key: 1,
                    list: vec![2],
                },
            ],
            now,
            now,
        ),
    ];
    let finals = BTreeMap::from([(0, vec![]), (1, vec![2, 3])]);
    let found = anomalies(&history, &finals);
    assert!(
        found.iter().any(|anomaly| anomaly.starts_with("G1a")),
        "{found:?}"
    );
    assert!(
        found.iter().any(|anomaly| anomaly.starts_with("G1b")),
        "{found:?}"
    );
}

#[test]
fn the_checker_accepts_a_serial_history() {
    let first = monotonic();
    let later = first + 1_000_000;
    let history = vec![
        txn(
            0,
            vec![
                Op::Read {
                    key: 0,
                    list: vec![],
                },
                Op::Append { key: 0, value: 1 },
                Op::Read {
                    key: 0,
                    list: vec![1],
                },
            ],
            first,
            first,
        ),
        txn(
            1,
            vec![
                Op::Read {
                    key: 0,
                    list: vec![1],
                },
                Op::Append { key: 0, value: 2 },
            ],
            later,
            later,
        ),
    ];
    let finals = BTreeMap::from([(0, vec![1, 2])]);
    assert_eq!(anomalies(&history, &finals), Vec::<String>::new());
}
