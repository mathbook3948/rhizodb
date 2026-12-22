//! The peak heap of a DETACH DELETE grows with the elements it deletes, not with the rows that
//! name them. The scenario runs in one test, since other tests on other threads would move the
//! count.

#[path = "support/heap.rs"]
mod heap;

use rhizodb::Database;
use rhizodb::Parameters;
use rhizodb::Value;

#[global_allocator]
static ALLOCATOR: heap::Counting = heap::Counting;

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn detach_deleting_a_hub_named_by_every_matched_row_reads_its_adjacency_once() {
    let db = Database::in_memory().unwrap();
    let followers = 3000;
    db.execute(
        &format!(
            "CREATE (h:Hub) WITH h UNWIND range(1, {followers}) AS i \
             CREATE (:Fan)-[:FOLLOWS]->(h)"
        ),
        &Parameters::new(),
    )
    .unwrap();
    let (growth, _) = heap::peak_growth(|| {
        db.execute(
            "MATCH (h:Hub)<-[:FOLLOWS]-(f) DETACH DELETE h",
            &Parameters::new(),
        )
        .unwrap()
    });
    assert!(
        growth < 16 << 20,
        "the delete's heap peaked {growth} bytes above its start"
    );
    let left = db
        .execute(
            "MATCH (n) OPTIONAL MATCH (n)-[r]-() RETURN count(DISTINCT n), count(r)",
            &Parameters::new(),
        )
        .unwrap();
    assert_eq!(
        left.rows()[0],
        vec![Value::Integer(followers), Value::Integer(0)]
    );
}
