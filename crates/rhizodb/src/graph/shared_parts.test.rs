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

const READ: &str = "MATCH (n) WHERE id(n) = $id RETURN n.p";

fn value(rows: &[Vec<Value>]) -> Option<Value> {
    rows.first().and_then(|row| row.first()).cloned()
}

fn read(db: &Database, id: i64) -> Option<Value> {
    value(
        db.execute(READ, &Parameters::from([("id", id)]))
            .unwrap()
            .rows(),
    )
}

fn read_in(tx: &crate::ReadTransaction<'_>, id: i64) -> Option<Value> {
    value(
        tx.execute(READ, &Parameters::from([("id", id)]))
            .unwrap()
            .rows(),
    )
}

fn set(db: &Database, id: i64, p: i64) {
    db.execute(
        "MATCH (n) WHERE id(n) = $id SET n.p = $p",
        &Parameters::from([("id", id), ("p", p)]),
    )
    .unwrap();
}

#[test]
fn a_statement_reads_a_segment_another_statement_already_read_without_reading_it_again() {
    let db = graph();
    let (_, first) = counted(|| read(&db, 7));
    let (value, second) = counted(|| read(&db, 8));
    assert_eq!(first.part_loads, 1);
    assert_eq!(second.part_loads, 0);
    assert_eq!(value, Some(Value::Integer(8)));
}

#[test]
fn a_commit_of_this_process_is_seen_by_later_snapshots_and_not_by_earlier_ones() {
    let db = graph();
    read(&db, 0);
    let before = db.begin_read().unwrap();
    set(&db, 7, -7);
    assert_eq!(read(&db, 7), Some(Value::Integer(-7)));
    assert_eq!(read(&db, 8), Some(Value::Integer(8)));
    assert_eq!(read_in(&before, 7), Some(Value::Integer(7)));
    assert_eq!(read(&db, 7), Some(Value::Integer(-7)));
}

#[test]
fn a_snapshot_just_before_a_commit_shares_nothing_a_newer_one_trusts() {
    let db = graph();
    for id in 0..super::columns::MAX_DELTAS as i64 + 2 {
        let before = db.begin_read().unwrap();
        set(&db, id, -id - 1);
        for seen in [id, id + 1] {
            assert_eq!(
                read_in(&before, seen),
                Some(Value::Integer(seen)),
                "commit {id}"
            );
        }
        assert_eq!(read(&db, id), Some(Value::Integer(-id - 1)), "commit {id}");
        assert_eq!(
            read(&db, id + 1),
            Some(Value::Integer(id + 1)),
            "commit {id}"
        );
    }
}

#[test]
fn a_snapshot_newer_than_the_one_that_read_a_segment_shares_it_until_a_commit_changes_it() {
    let db = graph();
    let loaded = db.begin_read().unwrap();
    assert_eq!(read_in(&loaded, 3), Some(Value::Integer(3)));
    db.execute("MATCH (n) WHERE id(n) = 4 SET n:M", &Parameters::new())
        .unwrap();
    let (value, reads) = counted(|| read(&db, 3));
    assert_eq!(value, Some(Value::Integer(3)));
    assert_eq!(reads.part_loads, 0);
    set(&db, 3, -3);
    assert_eq!(read(&db, 3), Some(Value::Integer(-3)));
    assert_eq!(read_in(&loaded, 3), Some(Value::Integer(3)));
}

#[test]
fn a_removed_property_and_a_deleted_node_are_gone_after_their_segment_was_shared() {
    let db = graph();
    read(&db, 20);
    db.execute("MATCH (n) WHERE id(n) = 20 REMOVE n.p", &Parameters::new())
        .unwrap();
    assert_eq!(read(&db, 20), Some(Value::Null));
    db.execute("MATCH (n) WHERE id(n) = 21 DELETE n", &Parameters::new())
        .unwrap();
    assert_eq!(read(&db, 21), None);
    assert_eq!(read(&db, 22), Some(Value::Integer(22)));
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
fn a_replica_reads_an_applied_change_to_a_segment_an_older_snapshot_read_meanwhile() {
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
    assert_eq!(read(&replica, 7), Some(Value::Integer(7)));
    let old = replica.begin_read().unwrap();
    set(&writer, 7, -7);
    sync(&writer, &replica);
    assert_eq!(read_in(&old, 8), Some(Value::Integer(8)));
    assert_eq!(read(&replica, 7), Some(Value::Integer(-7)));
    assert_eq!(read_in(&old, 7), Some(Value::Integer(7)));
}

#[test]
fn work_outside_graph_transactions_leaves_no_segment_shared_from_before_it() {
    let db = graph();
    read(&db, 7);
    db.graph.apply_outside(false, false, |_| ()).unwrap();
    let (value, reads) = counted(|| read(&db, 7));
    assert_eq!(value, Some(Value::Integer(7)));
    assert_eq!(reads.part_loads, 1);
}

#[test]
fn a_snapshot_older_than_a_commit_leaves_the_newer_shared_segment_in_place() {
    let db = graph();
    let before = db.begin_read().unwrap();
    for id in 0..super::columns::MAX_DELTAS as i64 + 1 {
        set(&db, id, -id - 1);
    }
    assert_eq!(read(&db, 1), Some(Value::Integer(-2)));
    assert_eq!(read_in(&before, 1), Some(Value::Integer(1)));
    let (value, reads) = counted(|| read(&db, 2));
    assert_eq!(value, Some(Value::Integer(-3)));
    assert_eq!(reads.part_loads, 0);
}

#[test]
fn every_column_key_and_range_bound_of_a_group_names_that_group() {
    use super::columns;
    use crate::graph::Token;
    for group in [0, 1, 255, 256, 1 << 40, u64::MAX] {
        let segment = columns::segment_key(group, Token::new(3), 2, 1);
        let (deltas_start, deltas_end) = columns::deltas_range(group);
        for key in [
            &segment[..],
            &columns::chunk_key(&segment, 2),
            &columns::delta_key(group, 5),
            &columns::segments_start(group),
            &columns::segments_end(group),
            &deltas_start,
            &deltas_end,
        ] {
            assert_eq!(columns::group_of_key(key), Some(group), "{key:?}");
        }
        assert_eq!(
            super::meta::group_of_key(&super::meta::delta_key(group, 4)),
            Some(group)
        );
    }
}

#[test]
fn a_commit_that_writes_a_segment_part_straight_through_its_transaction_ends_its_sharing() {
    use crate::storage::ReadTransaction;
    use crate::storage::Table;
    use crate::storage::WriteTransaction;
    let db = graph();
    assert_eq!(read(&db, 7), Some(Value::Integer(7)));
    let (key, mut bytes) = db
        .graph()
        .read()
        .unwrap()
        .transaction
        .scan_prefix(Table::NodeColumns, &[])
        .unwrap()
        .into_iter()
        .find(|(key, _)| {
            matches!(
                super::columns::parse_key(key),
                Ok(super::columns::ColumnKey::Segment {
                    group: 0,
                    segment: 0,
                    part: 0,
                    ..
                })
            )
        })
        .unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x01;
    let mut write = db.graph().write().unwrap();
    write
        .transaction
        .put(Table::NodeColumns, &key, &bytes)
        .unwrap();
    write.commit().unwrap();
    let (result, reads) = counted(|| db.execute(READ, &Parameters::from([("id", 7)])));
    assert!(result.is_err(), "the damaged part is read again and fails");
    assert_eq!(
        reads.part_loads, 2,
        "read from storage, not shared, by the projected run and again in turn"
    );
}
