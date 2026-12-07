use crate::Database;
use crate::Parameters;
use crate::Value;

use super::counted;

const NODES: i64 = 300;

fn graph() -> Database {
    let db = Database::in_memory().unwrap();
    db.execute(
        &format!("UNWIND range(0, {}) AS i CREATE (:N {{p: i}})", NODES - 1),
        &Parameters::new(),
    )
    .unwrap();
    db
}

const LABELS: &str = "MATCH (n) WHERE id(n) = $id RETURN labels(n)";

fn labels(rows: &[Vec<Value>]) -> Vec<String> {
    match rows {
        [row] => match row.as_slice() {
            [Value::List(labels)] => labels
                .iter()
                .map(|label| match label {
                    Value::String(label) => label.clone(),
                    other => panic!("a label is {other:?}"),
                })
                .collect(),
            other => panic!("a row is {other:?}"),
        },
        other => panic!("the rows are {other:?}"),
    }
}

fn read(db: &Database, id: i64) -> Vec<String> {
    labels(
        db.execute(LABELS, &Parameters::from([("id", id)]))
            .unwrap()
            .rows(),
    )
}

fn read_in(tx: &crate::ReadTransaction<'_>, id: i64) -> Vec<String> {
    labels(
        tx.execute(LABELS, &Parameters::from([("id", id)]))
            .unwrap()
            .rows(),
    )
}

fn set_label(db: &Database, id: i64, label: &str) {
    db.execute(
        &format!("MATCH (n) WHERE id(n) = $id SET n:{label}"),
        &Parameters::from([("id", id)]),
    )
    .unwrap();
}

#[test]
fn a_statement_reads_node_meta_another_statement_already_loaded_without_loading_it_again() {
    let db = graph();
    let (_, first) = counted(|| read(&db, 7));
    let (labels, second) = counted(|| read(&db, 8));
    assert_eq!(first.meta_loads, 1);
    assert_eq!(second.meta_loads, 0);
    assert_eq!(labels, ["N"]);
}

#[test]
fn a_commit_of_this_process_is_seen_by_later_snapshots_and_not_by_earlier_ones() {
    let db = graph();
    read(&db, 0);
    let before = db.begin_read().unwrap();
    set_label(&db, 7, "M");
    assert_eq!(read(&db, 7), ["M", "N"]);
    assert_eq!(read(&db, 8), ["N"]);
    assert_eq!(read_in(&before, 7), ["N"]);
    assert_eq!(read(&db, 7), ["M", "N"]);
}

#[test]
fn a_snapshot_just_before_a_commit_shares_nothing_a_newer_one_trusts() {
    let db = graph();
    let before = db.begin_read().unwrap();
    set_label(&db, 7, "M");
    assert_eq!(read_in(&before, 7), ["N"]);
    assert_eq!(read(&db, 7), ["M", "N"]);
    let older = db.begin_read().unwrap();
    set_label(&db, 9, "M");
    assert_eq!(read_in(&older, 9), ["N"]);
    assert_eq!(read_in(&before, 9), ["N"]);
    assert_eq!(read(&db, 9), ["M", "N"]);
    assert_eq!(read(&db, 7), ["M", "N"]);
}

#[test]
fn a_snapshot_newer_than_the_one_that_loaded_a_group_shares_it_until_a_commit_changes_it() {
    let db = graph();
    set_label(&db, 3, "M");
    let loaded = db.begin_read().unwrap();
    assert_eq!(read_in(&loaded, 3), ["M", "N"]);
    db.execute("MATCH (n) WHERE id(n) = 4 SET n.p = -4", &Parameters::new())
        .unwrap();
    let (labels, reads) = counted(|| read(&db, 3));
    assert_eq!(labels, ["M", "N"]);
    assert_eq!(reads.meta_loads, 0);
    db.execute("MATCH (n) WHERE id(n) = 3 REMOVE n:M", &Parameters::new())
        .unwrap();
    assert_eq!(read(&db, 3), ["N"]);
    assert_eq!(read_in(&loaded, 3), ["M", "N"]);
}

#[test]
fn a_deleted_node_is_gone_for_later_snapshots_after_its_group_was_shared() {
    let db = graph();
    read(&db, 20);
    db.execute("MATCH (n) WHERE id(n) = 20 DELETE n", &Parameters::new())
        .unwrap();
    let rows = db.execute(LABELS, &Parameters::from([("id", 20)])).unwrap();
    assert!(rows.rows().is_empty());
    assert_eq!(read(&db, 21), ["N"]);
}

fn sync(from: &Database, to: &Database) {
    loop {
        let changes = from.changes_since(&to.position(), 1 << 14).unwrap();
        if changes.is_empty() {
            return;
        }
        to.apply(&changes).unwrap();
    }
}

#[test]
fn a_replica_reads_an_applied_label_change_to_a_group_an_older_snapshot_loaded_meanwhile() {
    let writer = Database::in_memory().unwrap();
    writer.promote(1, b"w").unwrap();
    writer
        .execute(
            &format!("UNWIND range(0, {}) AS i CREATE (:N {{p: i}})", NODES - 1),
            &Parameters::new(),
        )
        .unwrap();
    let replica = crate::OpenOptions::new().replica(true).in_memory().unwrap();
    sync(&writer, &replica);
    assert_eq!(read(&replica, 7), ["N"]);
    let old = replica.begin_read().unwrap();
    set_label(&writer, 7, "M");
    sync(&writer, &replica);
    assert_eq!(read_in(&old, 8), ["N"]);
    assert_eq!(read(&replica, 7), ["M", "N"]);
    assert_eq!(read_in(&old, 7), ["N"]);
}

#[test]
fn work_outside_graph_transactions_leaves_no_node_meta_shared_from_before_it() {
    let db = graph();
    read(&db, 7);
    db.graph.apply_outside(false, false, |_| ()).unwrap();
    let (labels, reads) = counted(|| read(&db, 7));
    assert_eq!(labels, ["N"]);
    assert_eq!(reads.meta_loads, 1);
}
