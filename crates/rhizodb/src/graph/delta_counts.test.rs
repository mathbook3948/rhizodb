use crate::Database;
use crate::Parameters;
use crate::Value;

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

const READ: &str = "MATCH (n) WHERE id(n) = $id RETURN n.p";

fn read(db: &Database, id: i64) -> Vec<Vec<Value>> {
    db.execute(READ, &Parameters::from([("id", id)]))
        .unwrap()
        .rows()
        .to_vec()
}

fn value(rows: Vec<Vec<Value>>) -> Option<Value> {
    rows.into_iter().next().map(|mut row| row.remove(0))
}

fn learn(db: &Database) {
    for id in [0, 100, 200, 299] {
        read(db, id);
    }
}

#[test]
fn a_commit_of_this_process_is_seen_by_later_snapshots_and_not_by_earlier_ones() {
    let db = graph();
    learn(&db);
    let before = db.begin_read().unwrap();
    db.execute("MATCH (n) WHERE id(n) = 7 SET n.p = -7", &Parameters::new())
        .unwrap();
    assert_eq!(value(read(&db, 7)), Some(Value::Integer(-7)));
    assert_eq!(value(read(&db, 8)), Some(Value::Integer(8)));
    let old = before
        .execute(READ, &Parameters::from([("id", 7)]))
        .unwrap();
    assert_eq!(old.rows(), [vec![Value::Integer(7)]]);
    learn(&db);
    db.execute("MATCH (n) WHERE id(n) = 7 SET n.p = 70", &Parameters::new())
        .unwrap();
    assert_eq!(value(read(&db, 7)), Some(Value::Integer(70)));
}

#[test]
fn a_write_transaction_reads_a_delta_it_wrote_in_the_same_statement_run_and_in_an_earlier_one() {
    let db = graph();
    learn(&db);
    let mut tx = db.begin_write().unwrap();
    let read_in = |tx: &mut crate::WriteTransaction<'_>, id: i64| {
        tx.execute(READ, &Parameters::from([("id", id)]))
            .unwrap()
            .rows()
            .to_vec()
    };
    assert_eq!(value(read_in(&mut tx, 9)), Some(Value::Integer(9)));
    tx.execute("MATCH (n) WHERE id(n) = 9 SET n.p = -9", &Parameters::new())
        .unwrap();
    assert_eq!(value(read_in(&mut tx, 9)), Some(Value::Integer(-9)));
    tx.execute(
        "MATCH (n) WHERE id(n) = 10 SET n.p = -10 WITH n MATCH (m) WHERE id(m) = 9 RETURN m.p",
        &Parameters::new(),
    )
    .unwrap();
    assert_eq!(value(read_in(&mut tx, 10)), Some(Value::Integer(-10)));
    tx.commit().unwrap();
    assert_eq!(value(read(&db, 9)), Some(Value::Integer(-9)));
    assert_eq!(value(read(&db, 10)), Some(Value::Integer(-10)));
    assert_eq!(value(read(&db, 11)), Some(Value::Integer(11)));
}

#[test]
fn a_detach_delete_after_the_counts_were_learned_leaves_the_node_gone_and_its_group_read_right() {
    let db = graph();
    db.execute(
        "MATCH (a) WHERE id(a) = 20 MATCH (b) WHERE id(b) = 21 CREATE (a)-[:R]->(b)",
        &Parameters::new(),
    )
    .unwrap();
    learn(&db);
    db.execute(
        "MATCH (n) WHERE id(n) = 20 DETACH DELETE n",
        &Parameters::new(),
    )
    .unwrap();
    assert!(read(&db, 20).is_empty());
    assert_eq!(value(read(&db, 21)), Some(Value::Integer(21)));
    learn(&db);
    db.execute(
        "MATCH (n) WHERE id(n) = 21 SET n.p = null",
        &Parameters::new(),
    )
    .unwrap();
    assert_eq!(value(read(&db, 21)), Some(Value::Null));
    db.check().unwrap();
}

#[test]
fn a_snapshot_older_than_a_fold_still_reads_the_delta_its_group_held() {
    let db = graph();
    db.execute("MATCH (n) WHERE id(n) = 3 SET n.p = -3", &Parameters::new())
        .unwrap();
    let before = db.begin_read().unwrap();
    for id in 0..super::columns::MAX_DELTAS as i64 {
        db.execute(
            "MATCH (n) WHERE id(n) = $id SET n.p = $id * 10",
            &Parameters::from([("id", 10 + id)]),
        )
        .unwrap();
    }
    learn(&db);
    assert_eq!(value(read(&db, 3)), Some(Value::Integer(-3)));
    let old = before
        .execute(READ, &Parameters::from([("id", 3)]))
        .unwrap();
    assert_eq!(old.rows(), [vec![Value::Integer(-3)]]);
    db.check().unwrap();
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
fn a_replica_reads_an_applied_change_to_a_group_an_older_snapshot_learned_meanwhile() {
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
    assert_eq!(value(read(&replica, 7)), Some(Value::Integer(7)));
    let old = replica.begin_read().unwrap();
    writer
        .execute("MATCH (n) WHERE id(n) = 7 SET n.p = -7", &Parameters::new())
        .unwrap();
    sync(&writer, &replica);
    let held = old.execute(READ, &Parameters::from([("id", 8)])).unwrap();
    assert_eq!(held.rows(), [vec![Value::Integer(8)]]);
    assert_eq!(value(read(&replica, 7)), Some(Value::Integer(-7)));
    let held = old.execute(READ, &Parameters::from([("id", 7)])).unwrap();
    assert_eq!(held.rows(), [vec![Value::Integer(7)]]);
}

#[test]
fn a_snapshot_just_before_a_commit_learns_nothing_a_newer_one_trusts() {
    let db = graph();
    learn(&db);
    let before = db.begin_read().unwrap();
    db.execute("MATCH (n) WHERE id(n) = 7 SET n.p = -7", &Parameters::new())
        .unwrap();
    let old = before
        .execute(READ, &Parameters::from([("id", 8)]))
        .unwrap();
    assert_eq!(old.rows(), [vec![Value::Integer(8)]]);
    assert_eq!(value(read(&db, 7)), Some(Value::Integer(-7)));
}

#[test]
fn every_snapshot_one_commit_before_a_fold_reads_the_delta_it_held() {
    let db = graph();
    db.execute("MATCH (n) WHERE id(n) = 3 SET n.p = -3", &Parameters::new())
        .unwrap();
    let mut snapshots = Vec::new();
    for id in 0..super::columns::MAX_DELTAS as i64 + 2 {
        snapshots.push(db.begin_read().unwrap());
        db.execute(
            "MATCH (n) WHERE id(n) = $id SET n.p = $id * 10",
            &Parameters::from([("id", 10 + id)]),
        )
        .unwrap();
        learn(&db);
        let rows = snapshots
            .last()
            .unwrap()
            .execute(READ, &Parameters::from([("id", 3)]))
            .unwrap();
        assert_eq!(rows.rows(), [vec![Value::Integer(-3)]], "snapshot {id}");
    }
}

#[test]
fn outside_work_that_panics_leaves_the_counts_trusted_again() {
    let db = graph();
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = db
            .graph
            .apply_outside(false, false, |_| -> () { panic!("the work fails") });
    }));
    assert!(caught.is_err());
    {
        let counts = super::lock(&db.graph.committed_column_deltas);
        assert_eq!(counts.outside, 0);
        assert!(counts.floor.is_some());
    }
    learn(&db);
    let position = crate::storage::Storage::position(&db.graph.storage).unwrap();
    assert_eq!(
        super::lock(&db.graph.committed_column_deltas).at(0, position),
        Some(0)
    );
    assert_eq!(value(read(&db, 7)), Some(Value::Integer(7)));
}
