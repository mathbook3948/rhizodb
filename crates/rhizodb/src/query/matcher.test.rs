use std::cell::Cell;

use crate::Database;
use crate::ErrorKind;
use crate::Parameters;
use crate::Value;
use crate::graph::counted;

const EDGES: i64 = 40;

thread_local! {
    static EVALUATED: Cell<usize> = const { Cell::new(0) };
    static ARRIVED: Cell<usize> = const { Cell::new(0) };
}

pub(crate) fn arrived() {
    ARRIVED.with(|arrived| arrived.set(arrived.get() + 1));
}

fn arrivals(run: impl FnOnce()) -> usize {
    let before = ARRIVED.with(Cell::get);
    run();
    ARRIVED.with(Cell::get) - before
}

pub(crate) fn evaluated() {
    EVALUATED.with(|evaluated| evaluated.set(evaluated.get() + 1));
}

fn evaluations(run: impl FnOnce()) -> usize {
    let before = EVALUATED.with(Cell::get);
    run();
    EVALUATED.with(Cell::get) - before
}

fn graph() -> Database {
    graph_of(EDGES)
}

fn graph_of(edges: i64) -> Database {
    let db = Database::in_memory().unwrap();
    db.execute(
        "UNWIND range(0, $edges - 1) AS i \
         INSERT (:A {k: i % 4})-[:R {w: i % 5, name: 'r' + toString(i), list: [i, 1]}]->\
         (:B {k: i % 4, active: i % 2 = 0})",
        &Parameters::from([("edges", edges)]),
    )
    .unwrap();
    db
}

fn count(db: &Database, query: &str, parameters: &Parameters) -> i64 {
    match db.execute(query, parameters).unwrap().rows() {
        [row] => match row.as_slice() {
            [Value::Integer(count)] => *count,
            other => panic!("expected one count, got {other:?}"),
        },
        other => panic!("expected one row, got {other:?}"),
    }
}

#[test]
fn relationship_maps_match_as_before() {
    let db = graph();
    let none = Parameters::new();
    let cases: [(&str, Parameters, i64); 10] = [
        ("MATCH ()-[r:R {w: 1}]->() RETURN count(*)", none.clone(), 8),
        (
            "MATCH ()-[r:R {w: $w}]->() RETURN count(*)",
            Parameters::from([("w", 1)]),
            8,
        ),
        (
            "MATCH ()-[r:R {w: 1, name: 'r6'}]->() RETURN count(*)",
            none.clone(),
            1,
        ),
        (
            "MATCH ()-[r:R {w: 1, name: 'r7'}]->() RETURN count(*)",
            none.clone(),
            0,
        ),
        (
            "MATCH ()-[r:R {list: [3, 1]}]->() RETURN count(*)",
            none.clone(),
            1,
        ),
        (
            "MATCH ()-[r:R {w: 1.0}]->() RETURN count(*)",
            none.clone(),
            8,
        ),
        (
            "MATCH ()-[r:R {w: null}]->() RETURN count(*)",
            none.clone(),
            0,
        ),
        (
            "MATCH ()-[r:R {absent: 1}]->() RETURN count(*)",
            none.clone(),
            0,
        ),
        ("MATCH ()-[r:R {}]->() RETURN count(*)", none.clone(), EDGES),
        (
            "MATCH (a:A)-[r:R {w: a.k}]->() RETURN count(*)",
            none.clone(),
            8,
        ),
    ];
    for (query, parameters, expected) in cases {
        assert_eq!(count(&db, query, &parameters), expected, "{query}");
    }
}

#[test]
fn node_maps_match_as_before() {
    let db = graph();
    let none = Parameters::new();
    let cases: [(&str, Parameters, i64); 6] = [
        (
            "MATCH (:A)-[:R]->(b {active: true}) RETURN count(*)",
            none.clone(),
            20,
        ),
        (
            "MATCH (:A)-[:R]->(b {active: $t, k: 2}) RETURN count(*)",
            Parameters::from([("t", true)]),
            10,
        ),
        (
            "MATCH (:A)-[:R]->(b {k: 2, active: false}) RETURN count(*)",
            none.clone(),
            0,
        ),
        (
            "MATCH (a:A)-[:R]->(b {k: a.k}) RETURN count(*)",
            none.clone(),
            EDGES,
        ),
        (
            "MATCH (:A)-[:R]->(b {absent: null}) RETURN count(*)",
            none.clone(),
            0,
        ),
        (
            "MATCH (:A)-[:R*1..2]->(b {active: true}) RETURN count(*)",
            none.clone(),
            20,
        ),
    ];
    for (query, parameters, expected) in cases {
        assert_eq!(count(&db, query, &parameters), expected, "{query}");
    }
}

#[test]
fn a_map_that_fails_fails_as_before() {
    let db = graph();
    for (query, parameters) in [
        (
            "MATCH (:A)-[:R]->(b {k: 1 / $zero}) RETURN count(*)",
            Parameters::from([("zero", 0)]),
        ),
        (
            "MATCH (a:A)-[:R]->(b {k: a.k / 0}) RETURN count(*)",
            Parameters::new(),
        ),
        (
            "MATCH ()-[r:R {w: 1 / $zero}]->() RETURN count(*)",
            Parameters::from([("zero", 0)]),
        ),
    ] {
        let error = db.execute(query, &parameters).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DivisionByZero, "{query}");
    }
}

#[test]
fn a_relationship_map_reads_only_its_keys() {
    let db = graph();
    for query in [
        "MATCH ()-[r:R {w: 1}]->() RETURN count(*)",
        "MATCH ()-[r:R {w: 1, name: 'r6'}]->() RETURN count(*)",
        "MATCH (a:A)-[r:R {w: a.k}]->() RETURN count(*)",
    ] {
        let (_, reads) = counted(|| count(&db, query, &Parameters::new()));
        assert_eq!(reads.relationship_decodes, 0, "{query}");
    }
}

#[test]
fn a_map_looks_its_keys_up_as_often_however_many_elements_it_tests() {
    let small = graph_of(EDGES);
    let large = graph_of(4 * EDGES);
    for query in [
        "MATCH ()-[r:R {w: 1, name: 'r6'}]->() RETURN count(*)",
        "MATCH ()-[r:R {absent: 1}]->() RETURN count(*)",
        "MATCH (:A)-[:R]->(b {active: true, k: 2}) RETURN count(*)",
        "MATCH (a:A)-[r:R {w: a.k}]->(b {k: a.k}) RETURN count(*)",
    ] {
        let lookups = |db: &Database| {
            counted(|| count(db, query, &Parameters::new()))
                .1
                .token_lookups
        };
        assert_eq!(lookups(&small), lookups(&large), "{query}");
    }
}

#[test]
fn a_map_no_row_decides_is_evaluated_once_per_search() {
    let small = graph_of(EDGES);
    let large = graph_of(4 * EDGES);
    let parameters = Parameters::from([("w", 1)]);
    for (query, fixed) in [
        (
            "MATCH ()-[r:R {w: 1, list: [1, 2]}]->() RETURN count(*)",
            true,
        ),
        ("MATCH ()-[r:R {w: $w}]->() RETURN count(*)", true),
        (
            "MATCH (:A)-[:R]->(b {active: true, k: {a: [$w]}.a[0]}) RETURN count(*)",
            false,
        ),
        (
            "MATCH (:A)-[:R*1..2]->(b {active: true}) RETURN count(*)",
            true,
        ),
        ("MATCH (a:A)-[r:R {w: a.k}]->() RETURN count(*)", false),
    ] {
        let evaluated = |db: &Database| evaluations(|| _ = count(db, query, &parameters));
        let (small, large) = (evaluated(&small), evaluated(&large));
        assert_eq!(small == large, fixed, "{query}: {small} then {large}");
    }
}

fn hub(spokes: i64) -> (Database, Parameters) {
    let db = Database::in_memory().unwrap();
    let id = db
        .execute(
            "INSERT (h:H {k: 1}) WITH h \
             UNWIND range(1, $spokes) AS i \
             INSERT (h)-[:R {w: i % 3}]->(:B {k: CASE i % 7 WHEN 0 THEN 0 WHEN 5 THEN 'x' ELSE i END}) \
             RETURN DISTINCT id(h)",
            &Parameters::from([("spokes", spokes)]),
        )
        .unwrap()
        .rows()[0][0]
        .clone();
    db.execute(
        "MATCH (h:H) INSERT (h)-[:R {w: 1}]->(h), (h)-[:S]->(:A:B {k: 2}), (h)-[:S]->(:A {k: 3}) \
         WITH h MATCH (h)-[:R]->(b:B {k: 2}) INSERT (h)-[:R {w: 2}]->(b)",
        &Parameters::new(),
    )
    .unwrap();
    (db, Parameters::from([("id", id)]))
}

type Outcome = Result<Vec<Vec<Value>>, ErrorKind>;

fn outcome(db: &Database, query: &str, parameters: &Parameters) -> Outcome {
    db.execute(query, parameters)
        .map(|result| result.rows().to_vec())
        .map_err(|error| error.kind())
}

#[test]
fn a_last_hop_gives_the_matches_and_errors_of_a_walk_one_relationship_at_a_time() {
    let (db, parameters) = hub(30);
    let endings = [
        "-[:R]->(b:B)",
        "-[r:R]->(b)",
        "-[r]-(b)",
        "<-[r]-(b)",
        "-[r:R|S]->(b:A|B)",
        "-[r:R {w: 1}]->(b)",
        "-[r:R {w: $id}]->(b:B)",
        "-[r:S]->(b:!B)",
        "-[r:Missing]->(b)",
        "-[r]->(b:Missing)",
    ];
    let projections = [
        "RETURN b.k",
        "RETURN b, r.w, b.k AS k, b.absent",
        "RETURN 10 / b.k",
        "RETURN b.k + 1 AS k, h.k",
        "RETURN count(DISTINCT b), collect(b.k)",
    ];
    let mut failed = 0;
    for ending in endings {
        for projection in projections {
            let ending = ending.replace("-[:R]", "-[r:R]");
            let at_once = format!("MATCH (h){ending} WHERE id(h) = $id {projection}");
            let walked = format!("MATCH p = (h){ending} WHERE id(h) = $id {projection}");
            let filtered = format!("MATCH (h){ending} WHERE id(h) = $id AND r.w <> 2 {projection}");
            let walked_filtered =
                format!("MATCH p = (h){ending} WHERE id(h) = $id AND r.w <> 2 {projection}");
            let expected = outcome(&db, &walked, &parameters);
            failed += usize::from(expected.is_err());
            assert_eq!(outcome(&db, &at_once, &parameters), expected, "{at_once}");
            assert_eq!(
                outcome(&db, &filtered, &parameters),
                outcome(&db, &walked_filtered, &parameters),
                "{filtered}"
            );
        }
    }
    assert!(failed > 0, "no projection failed");
}

#[test]
fn a_last_hop_looks_up_names_without_tokens_as_often_however_many_relationships_it_reads() {
    let (small, small_id) = hub(10);
    let (large, large_id) = hub(40);
    for query in [
        "MATCH (h)-[:R]->(b:Missing) WHERE id(h) = $id RETURN b.k",
        "MATCH (h)-[:R]->(b:B) WHERE id(h) = $id RETURN b.absent",
        "MATCH (h)-[r:R]->(b:B) WHERE id(h) = $id RETURN r.absent",
    ] {
        let lookups = |db: &Database, parameters: &Parameters| {
            counted(|| outcome(db, query, parameters).unwrap())
                .1
                .token_lookups
        };
        assert_eq!(
            lookups(&small, &small_id),
            lookups(&large, &large_id),
            "{query}"
        );
    }
}

#[test]
fn a_last_hop_that_needs_only_some_matches_tests_as_many_relationships_however_many_it_reads() {
    let (small, small_id) = hub(10);
    let (large, large_id) = hub(40);
    for query in [
        "MATCH (h:H {k: 1})-[:R]->(b:B) RETURN b.k LIMIT 1",
        "MATCH (h:H {k: 1})-[r:R]->(b) RETURN r.w, b LIMIT 2",
        "MATCH (h:H {k: 1}) WHERE EXISTS { (h)-[:R]->(:B) } RETURN h.k",
        "MATCH (h) WHERE id(h) = $id RETURN EXISTS { (h)-[:R]->(:B) }",
        "MATCH (h)-[:R]->(b:B) WHERE id(h) = $id RETURN b LIMIT 1",
        "MATCH (h)-[r:R]->(b) WHERE id(h) = $id RETURN id(b) % 5, elementId(r) LIMIT 2",
        "MATCH (h) WHERE id(h) = $id MATCH (h)-[:R]->(b:B) WHERE id(b) <> id(h) RETURN b.k LIMIT 1",
    ] {
        let tested = |db: &Database, parameters: &Parameters| {
            arrivals(|| _ = outcome(db, query, parameters).unwrap())
        };
        let (few, many) = (tested(&small, &small_id), tested(&large, &large_id));
        assert!(few > 0, "{query}: no relationship tested");
        assert_eq!(few, many, "{query}");
    }
}

#[test]
fn a_pattern_begins_at_a_relationship_an_earlier_clause_binds() {
    for query in [
        "MATCH ()-[r]->() WHERE id(r) = $id WITH r MATCH (a)-[r]->(b) RETURN count(*)",
        "MATCH ()-[r]->() WHERE id(r) = $id WITH r MATCH (b)<-[r]-(a:A) RETURN count(*)",
        "MATCH ()-[r]->() WHERE id(r) = $id WITH r MATCH (a)-[r]-(b) RETURN count(*)",
        "MATCH ()-[r]->() WHERE id(r) = $id WITH r MATCH (x)-->(a)-[r]->(b) RETURN count(*)",
    ] {
        let tested = |edges: i64| {
            let db = graph_of(edges);
            let id = match db
                .execute("MATCH ()-[r]->() RETURN id(r) LIMIT 1", &Parameters::new())
                .unwrap()
                .rows()
            {
                [row] => row[0].clone(),
                other => panic!("expected one relationship, got {other:?}"),
            };
            let parameters = Parameters::from([("id", id)]);
            let mut found = 0;
            let arrived = arrivals(|| found = count(&db, query, &parameters));
            (found, arrived)
        };
        let (few, many) = (tested(10), tested(EDGES));
        assert_eq!(few, many, "{query}");
    }
}
