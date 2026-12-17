use std::cell::RefCell;

use crate::OpenOptions;
use crate::Parameters;
use crate::Value;

thread_local! {
    static TAKEN: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
}

/// Notes that a run took the way `EXPLAIN` names `operator`.
pub(crate) fn taken(operator: &'static str) {
    TAKEN.with(|taken| taken.borrow_mut().push(operator));
}

const FUSED: [&str; 11] = [
    "NodeCount",
    "RelationshipChunkAggregate",
    "NodeScanAggregate",
    "HopScanAggregate",
    "MatchAggregate",
    "NodeScanProject",
    "NodeScan",
    "Stream",
    "UnwindLookup",
    super::MATCH_PROJECT,
    super::UNWIND_LOOKUP_CREATE,
];

fn database() -> crate::Database {
    let db = OpenOptions::new().threads(1).in_memory().unwrap();
    db.execute(
        "UNWIND range(1, 40) AS i
         CREATE (:P {id: i, name: 'p' + toString(i)})-[:K {since: i}]->(:Q {id: i})",
        &Parameters::new(),
    )
    .unwrap();
    db.create_property_index("person_id", crate::IndexTarget::Label("P"), "id")
        .unwrap();
    db
}

fn explained(db: &crate::Database, query: &str) -> Vec<String> {
    let result = db
        .execute(&format!("EXPLAIN {query}"), &Parameters::new())
        .unwrap();
    result
        .rows()
        .iter()
        .filter_map(|row| match &row[1] {
            Value::String(operator) if FUSED.contains(&operator.as_str()) => Some(operator.clone()),
            _ => None,
        })
        .collect()
}

fn ran(db: &crate::Database, query: &str) -> Vec<String> {
    TAKEN.with(|taken| taken.borrow_mut().clear());
    db.execute(query, &Parameters::new()).unwrap();
    TAKEN.with(|taken| taken.borrow_mut().drain(..).map(str::to_owned).collect())
}

#[test]
fn explain_names_the_ways_the_run_takes() {
    let db = database();
    for query in [
        "MATCH (n) RETURN count(n)",
        "MATCH (n:P) RETURN count(*)",
        "MATCH ()-[r:K]->() RETURN count(r)",
        "MATCH (a:P)-[r:K]->(b) RETURN sum(r.since)",
        "MATCH (n:P) WHERE n.id > 3 RETURN n.name, count(*)",
        "MATCH (n:P)-[:K]->(m) RETURN n.name, count(m)",
        "MATCH (n:P)-[:K]->(m) WHERE m.id > n.id - 1 RETURN count(m)",
        "MATCH (n:P) WHERE n.id > 3 RETURN n.name",
        "MATCH (n:P) WHERE n.id > 3 RETURN n.name ORDER BY n.name LIMIT 3",
        "MATCH (n:P) WHERE n.name STARTS WITH 'p1' WITH n MATCH (n)-[:K]->(m) RETURN m.id",
        "MATCH (n:P {id: 3})-[:K]->(m) RETURN m.id",
        "MATCH (n) WHERE id(n) = 1 RETURN n.id",
        "UNWIND [1, 2] AS x MATCH (a) WHERE id(a) = x RETURN a.id",
        "UNWIND range(1, 3) AS x MATCH (n:P {id: x}) RETURN n.name",
        "MATCH (n:P) RETURN n.id UNION ALL MATCH (n:Q) RETURN n.id",
        "MATCH (n:P) WITH n.id AS id WHERE id < 5 RETURN id",
        "UNWIND [1, 2] AS x MATCH (n:P) RETURN x, count(n)",
        "UNWIND [1, 2] AS x MATCH ()-[r:K]->() RETURN x, count(r)",
        "MATCH (n:P) WITH n LIMIT 2 MATCH ()-[r:K]->() RETURN count(r)",
    ] {
        assert_eq!(explained(&db, query), ran(&db, query), "{query}");
    }
}

#[test]
fn a_fold_of_relationship_chunks_that_gives_up_goes_on_as_explain_says() {
    let db = database();
    db.execute(
        "MATCH ()-[r:K]->() WHERE r.since = 7 SET r.since = 7.5",
        &Parameters::new(),
    )
    .unwrap();
    for query in [
        "MATCH (a:P)-[r:K]->(b) RETURN sum(r.since)",
        "MATCH (a:P)-[r:K]->(b:Q) RETURN max(r.since)",
    ] {
        let explained = db
            .execute(&format!("EXPLAIN {query}"), &Parameters::new())
            .unwrap();
        let details = explained.rows()[0][2].as_str().unwrap().to_owned();
        let taken = ran(&db, query);
        assert_eq!(taken, ["HopScanAggregate"], "{query}");
        assert!(
            details.contains("else HopScanAggregate"),
            "{query}: {details}"
        );
    }
}

#[test]
fn explain_names_the_ways_an_update_takes() {
    let db = database();
    for query in [
        "UNWIND [1, 2] AS x MATCH (a) WHERE id(a) = x CREATE (a)-[:T]->(:Z)",
        "MATCH (n:P) WHERE n.id < 3 SET n.seen = true",
        "MATCH (n:Q) WHERE n.id < 3 SET n.seen = true RETURN n.id",
    ] {
        assert_eq!(explained(&db, query), ran(&db, query), "{query}");
    }
}

#[test]
fn explain_runs_nothing() {
    let db = database();
    let result = db
        .execute("EXPLAIN CREATE (:New) RETURN 1", &Parameters::new())
        .unwrap();
    assert_eq!(result.columns(), ["depth", "operator", "details"]);
    assert_eq!(
        db.execute("MATCH (n:New) RETURN count(n)", &Parameters::new())
            .unwrap()
            .rows(),
        [vec![Value::Integer(0)]]
    );
}
