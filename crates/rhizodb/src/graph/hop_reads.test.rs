use crate::Database;
use crate::Parameters;
use crate::Value;

use super::counted;

const DEGREE: i64 = 2000;

fn hub() -> Database {
    let db = Database::in_memory().unwrap();
    db.execute(
        "CREATE (h:H) WITH h UNWIND range(1, $degree) AS i CREATE (h)-[:R]->(:B {k: i})",
        &Parameters::from([("degree", DEGREE)]),
    )
    .unwrap();
    db
}

fn ks(db: &Database, query: &str) -> Vec<Value> {
    db.execute(query, &Parameters::new())
        .unwrap()
        .rows()
        .iter()
        .map(|row| row[0].clone())
        .collect()
}

fn integers(values: impl IntoIterator<Item = i64>) -> Vec<Value> {
    values.into_iter().map(Value::Integer).collect()
}

#[test]
fn a_hop_that_stops_at_its_first_match_decodes_few_of_its_nodes_relationships() {
    let db = hub();
    let (rows, reads) = counted(|| ks(&db, "MATCH (:H)-[:R]->(b:B) RETURN b.k LIMIT 1"));
    assert_eq!(rows.len(), 1);
    assert!(
        reads.adjacency_decodes < 10,
        "a LIMIT 1 over {DEGREE} relationships decoded {}",
        reads.adjacency_decodes
    );
    let (exists, reads) = counted(|| {
        ks(
            &db,
            "MATCH (h:H) WHERE EXISTS { (h)-[:R]->(:B) } RETURN count(h)",
        )
    });
    assert_eq!(exists, integers([1]));
    assert!(reads.adjacency_decodes < 10);
    let (all, reads) = counted(|| ks(&db, "MATCH (:H)-[:R]->(b:B) RETURN b.k"));
    assert_eq!(all.len(), DEGREE as usize);
    assert!(reads.adjacency_decodes >= DEGREE as usize, "{reads:?}");
}

#[test]
fn a_hop_read_as_it_goes_sees_the_changes_of_later_commits_and_of_its_own_transaction() {
    let db = hub();
    db.execute(
        "MATCH (:H)-[r:R]->(b:B) WHERE b.k % 500 = 0 DELETE r",
        &Parameters::new(),
    )
    .unwrap();
    db.execute(
        "MATCH (h:H) CREATE (h)-[:R]->(:B {k: 0}), (h)-[:R]->(h)",
        &Parameters::new(),
    )
    .unwrap();
    let kept: Vec<i64> = (0..=DEGREE).filter(|k| *k == 0 || k % 500 != 0).collect();
    assert_eq!(
        ks(&db, "MATCH (:H)-[:R]->(b:B) RETURN b.k ORDER BY b.k"),
        integers(kept.iter().copied())
    );
    assert_eq!(
        ks(&db, "MATCH (h:H)-[:R]-(b) RETURN count(b)"),
        integers([kept.len() as i64 + 1])
    );
    let mut tx = db.begin_write().unwrap();
    tx.execute(
        "MATCH (:H)-[r:R]->(b:B) WHERE b.k = 1 DELETE r",
        &Parameters::new(),
    )
    .unwrap();
    let first = tx
        .execute(
            "MATCH (:H)-[:R]->(b:B) WITH b ORDER BY id(b) RETURN b.k LIMIT 1",
            &Parameters::new(),
        )
        .unwrap();
    assert_eq!(first.rows()[0][0], Value::Integer(2));
    let counted = tx
        .execute("MATCH (:H)-[:R]->(b:B) RETURN count(b)", &Parameters::new())
        .unwrap();
    assert_eq!(counted.rows()[0][0], Value::Integer(kept.len() as i64 - 1));
}
