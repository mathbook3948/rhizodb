use std::cell::Cell;

use crate::Database;
use crate::ErrorKind;
use crate::Parameters;
use crate::Value;
use crate::graph::counted;
use crate::test_scale;

use super::search::HELD_NODES;

const EDGES: i64 = 40;

thread_local! {
    static EVALUATED: Cell<usize> = const { Cell::new(0) };
    static ARRIVED: Cell<usize> = const { Cell::new(0) };
    static STARTED: Cell<usize> = const { Cell::new(0) };
    static WHOLE_WHERE_ALONE: Cell<bool> = const { Cell::new(false) };
    static WIDE: Cell<Option<usize>> = const { Cell::new(None) };
    static CONFINED: Cell<usize> = const { Cell::new(0) };
    static FAR: Cell<Option<usize>> = const { Cell::new(None) };
    static TURNED: Cell<usize> = const { Cell::new(0) };
}

pub(crate) fn far() -> Option<usize> {
    FAR.with(Cell::get)
}

pub(crate) fn turned() {
    TURNED.with(|turned| turned.set(turned.get() + 1));
}

fn turning_from<R>(far: usize, run: impl FnOnce() -> R) -> R {
    FAR.with(|held| held.set(Some(far)));
    let result = run();
    FAR.with(|held| held.set(None));
    result
}

pub(crate) fn wide() -> Option<usize> {
    WIDE.with(Cell::get)
}

pub(crate) fn confined() {
    CONFINED.with(|confined| confined.set(confined.get() + 1));
}

fn racing_after<R>(wide: usize, run: impl FnOnce() -> R) -> R {
    WIDE.with(|held| held.set(Some(wide)));
    let result = run();
    WIDE.with(|held| held.set(None));
    result
}

pub(crate) fn started() {
    STARTED.with(|started| started.set(started.get() + 1));
}

fn starts(run: impl FnOnce()) -> usize {
    let before = STARTED.with(Cell::get);
    run();
    STARTED.with(Cell::get) - before
}

pub(crate) fn whole_where_alone() -> bool {
    WHOLE_WHERE_ALONE.with(Cell::get)
}

fn tested_whole<R>(run: impl FnOnce() -> R) -> R {
    WHOLE_WHERE_ALONE.with(|flag| flag.set(true));
    let result = run();
    WHOLE_WHERE_ALONE.with(|flag| flag.set(false));
    result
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

const PEOPLE: i64 = 40;
const CITIES: i64 = 12;

fn pairs() -> Database {
    pairs_of(PEOPLE, CITIES)
}

fn pairs_of(people: i64, cities: i64) -> Database {
    let db = Database::in_memory().unwrap();
    for write in [
        "UNWIND range(0, $people - 1) AS i INSERT (:P {id: i, g: i % 4, s: toString(i)})",
        "UNWIND range(0, $cities - 1) AS i INSERT (:Q {id: i, g: i % 3})",
        "MATCH (p:P), (q:Q) WHERE p.id % 12 = q.id INSERT (p)-[:IN {w: p.g}]->(q)",
        "MATCH (p:P), (o:P) WHERE o.id = p.id + 1 AND p.g < 2 INSERT (p)-[:NEXT]->(o)",
    ] {
        let parameters = Parameters::from([("people", people), ("cities", cities)]);
        db.execute(write, &parameters).unwrap();
    }
    db
}

fn started_by(db: &Database, query: &str) -> (i64, usize) {
    let mut found = 0;
    let started = starts(|| found = count(db, query, &Parameters::new()));
    (found, started)
}

#[test]
fn a_condition_is_tested_before_the_parts_after_those_it_reads_are_searched() {
    let db = pairs();
    let (people, cities) = (PEOPLE as usize, CITIES as usize);
    for (query, found, started) in [
        (
            "MATCH (a:P), (b:Q) WHERE a.id = 3 RETURN count(*)",
            CITIES,
            people + cities,
        ),
        (
            "MATCH (a:P), (b:Q), (c:P) WHERE a.id = 5 AND b.g = a.g AND c.id < 2 RETURN count(*)",
            2 * (CITIES / 3),
            people + cities + 2 * people + (CITIES as usize / 3 - 2) * 2,
        ),
        (
            "MATCH (a:P)-[:IN]->(q), (b:Q) WHERE q.id = 100 RETURN count(*)",
            0,
            people,
        ),
        (
            "UNWIND [1, 50] AS x MATCH (a:P), (b:Q) WHERE x = 50 AND a.id < 2 RETURN count(*)",
            2 * CITIES,
            2 * people + 2 * cities,
        ),
    ] {
        assert_eq!(started_by(&db, query), (found, started), "{query}");
        assert_eq!(tested_whole(|| started_by(&db, query)).0, found, "{query}");
    }
}

#[test]
fn a_lone_node_part_is_searched_twice_however_many_matches_come_before_it() {
    let db = pairs();
    let (people, cities) = (PEOPLE as usize, CITIES as usize);
    for (query, found, started) in [
        (
            "MATCH (a:P), (b:Q) WHERE b.id = 3 RETURN count(*)",
            PEOPLE,
            people + 2 * cities + (people - 2),
        ),
        (
            "MATCH (a:P), (b:Q {id: 3}) RETURN count(*)",
            PEOPLE,
            people + 2 * cities + (people - 2),
        ),
        (
            "MATCH (a:P), (b:Q) WHERE b.id < 2 AND b.g = a.g RETURN count(*)",
            2 * (PEOPLE / 4),
            people + 2 * cities + (people - 2) * 2,
        ),
        (
            "MATCH (a:P), (b:Q), (c:Q) WHERE a.id < 3 AND b.id = 0 AND c.id = 1 RETURN count(*)",
            3,
            people + (2 * cities + 1) * 2,
        ),
        (
            "MATCH (a:P), (b:Q) RETURN count(*)",
            PEOPLE * CITIES,
            people + people * cities,
        ),
    ] {
        assert_eq!(started_by(&db, query), (found, started), "{query}");
        assert_eq!(tested_whole(|| started_by(&db, query)).0, found, "{query}");
    }
}

#[test]
fn a_match_of_many_parts_tests_conditions_early_and_keeps_nodes_in_every_part() {
    let db = pairs();
    db.execute("INSERT (:S)", &Parameters::new()).unwrap();
    let (people, cities) = (PEOPLE as usize, CITIES as usize);
    for parts in [20, 80] {
        let each: Vec<String> = (0..parts).map(|at| format!("(q{at}:Q)")).collect();
        let tests: Vec<String> = (0..parts).map(|at| format!("q{at}.id = 3")).collect();
        let filtered = format!(
            "MATCH {} WHERE {} RETURN count(*)",
            each.join(", "),
            tests.join(" AND ")
        );
        assert_eq!(started_by(&db, &filtered), (1, parts * cities));
        let ones: Vec<String> = (0..parts).map(|at| format!("(s{at}:S)")).collect();
        let kept = format!(
            "MATCH {}, (a:P), (b:Q) WHERE b.id = 3 RETURN count(*)",
            ones.join(", ")
        );
        assert_eq!(
            started_by(&db, &kept),
            (PEOPLE, parts + people + 2 * cities + (people - 2))
        );
    }
}

#[test]
fn a_part_that_reads_an_earlier_part_is_searched_for_each_match_before_it() {
    let db = pairs();
    for (query, found) in [
        ("MATCH (a:P), (b:Q {g: a.g}) RETURN count(*)", 120),
        ("MATCH (a:P), (b:Q)<-[:IN]-(a) RETURN count(*)", PEOPLE),
    ] {
        let (counted, started) = started_by(&db, query);
        assert_eq!(counted, found, "{query}");
        assert_eq!(
            tested_whole(|| started_by(&db, query)),
            (found, started),
            "{query}"
        );
    }
}

#[test]
fn a_lone_node_part_an_index_finds_from_an_earlier_part_is_looked_up_each_time() {
    let query = "MATCH (a:P), (b:Q) WHERE b.id < 2 AND b.g = a.g RETURN count(*)";
    let found = 2 * (PEOPLE / 4);
    let (people, cities) = (PEOPLE as usize, CITIES as usize);
    let db = pairs();
    assert_eq!(
        started_by(&db, query),
        (found, people + 2 * cities + (people - 2) * 2)
    );
    db.execute("CREATE INDEX q_g FOR (q:Q) ON (q.g)", &Parameters::new())
        .unwrap();
    assert_eq!(
        started_by(&db, query),
        (found, people + (people * 3 / 4) * (cities / 3))
    );
    assert_eq!(
        tested_whole(|| started_by(&db, query)),
        (found, people + (people * 3 / 4) * (cities / 3))
    );
}

#[test]
fn a_part_a_lookup_finds_tests_its_conditions_from_its_second_match() {
    let db = pairs();
    db.execute("CREATE INDEX p_id FOR (p:P) ON (p.id)", &Parameters::new())
        .unwrap();
    let cities = CITIES as usize;
    let query = "MATCH (a:P), (b:Q) WHERE a.id < 30 AND a.g = 1 RETURN count(*)";
    assert_eq!(started_by(&db, query), (8 * CITIES, 30 + (1 + 8) * cities));
    let query = "MATCH (a:P), (b:Q) WHERE a.id = 5 AND b.id = 7 RETURN count(*)";
    assert_eq!(started_by(&db, query), (1, 1 + cities));
    assert_eq!(tested_whole(|| started_by(&db, query)), (1, 1 + cities));
}

#[test]
fn a_lone_node_part_of_many_nodes_is_searched_each_time() {
    let db = Database::in_memory().unwrap();
    let many = HELD_NODES as i64 + 1;
    db.execute(
        "UNWIND range(1, $many) AS i INSERT (:B {id: i})",
        &Parameters::from([("many", many)]),
    )
    .unwrap();
    db.execute("UNWIND range(1, 4) AS i INSERT (:A)", &Parameters::new())
        .unwrap();
    let query = "MATCH (a:A), (b:B) RETURN count(*)";
    assert_eq!(
        started_by(&db, query),
        (4 * many, 4 + 4 * many as usize),
        "{query}"
    );
    let query = "MATCH (a:A), (b:B) WHERE b.id <= 2 RETURN count(*)";
    assert_eq!(
        started_by(&db, query),
        (8, 4 + 2 * many as usize + 2 * 2),
        "{query}"
    );
}

#[test]
fn a_condition_that_can_fail_is_tested_on_whole_matches_alone() {
    let db = pairs();
    for query in [
        "MATCH (a:P), (b:Z) WHERE a.id / 0 = 1 RETURN count(*)",
        "MATCH (a:P), (b:Q), (c:Z) WHERE b.id / 0 = 1 RETURN count(*)",
    ] {
        assert_eq!(count(&db, query, &Parameters::new()), 0, "{query}");
    }
    let query = "MATCH (a:P), (b:Q) WHERE a.id = 1 AND b.id / 0 = 1 RETURN count(*)";
    assert_eq!(
        outcome(&db, query, &Parameters::new()),
        Err(ErrorKind::DivisionByZero)
    );
}

#[test]
fn a_match_a_condition_drops_raises_no_error_of_another_condition() {
    let db = pairs();
    for query in [
        "MATCH (a:P), (b:Q) WHERE a.id > 100 AND b.id / 0 = 1 RETURN count(*)",
        "MATCH (a:P), (b:Q) WHERE b.id > 100 AND a.id / 0 = 1 RETURN count(*)",
        "MATCH (a:P), (b:Q {id: 1 / (a.id - a.id)}) WHERE a.id > 100 RETURN count(*)",
    ] {
        assert_eq!(count(&db, query, &Parameters::new()), 0, "{query}");
        assert_eq!(
            tested_whole(|| outcome(&db, query, &Parameters::new())),
            Err(ErrorKind::DivisionByZero),
            "{query}"
        );
    }
}

fn sampled_match(rng: &mut test_scale::Rng) -> String {
    const PARTS: [&str; 12] = [
        "({v}:P)",
        "({v}:Q)",
        "({v})",
        "({v}:P {g: 1})",
        "({v}:Q {g: $two})",
        "({v}:P|Q)",
        "({v}:$(label))",
        "({v}:P)-[{v}r:IN]->({v}q)",
        "({v}q:Q)<-[{v}r]-({v}:P)",
        "({v}:P)-[{v}r:NEXT*0..2]->({v}q)",
        "{v}p = ({v}:P)-[:NEXT]->()",
        "({v} {id: x})",
    ];
    const CONDITIONS: [&str; 16] = [
        "{a}.id = {n}",
        "{a}.id < {n}",
        "{a}.g = {b}.g",
        "{a}.id = {b}.id",
        "{a}.id + 1 = {b}.id",
        "{a}.id >= {b}.g AND {a}.g <> 2",
        "({a}.id = {n} OR {b}.id = {n})",
        "NOT {a}.g = {b}.g",
        "{a}.g = x",
        "x < {n}",
        "{a} <> {b}",
        "{a}.s STARTS WITH '1'",
        "{a}.id / ({b}.id - {n}) >= 0",
        "toInteger({a}.s) < {n}",
        "{a}.g IN [0, $two]",
        "({a})-->()",
    ];
    let names = ["a", "b", "c"];
    let count = 2 + rng.below(2) as usize;
    let parts: Vec<String> = names[..count]
        .iter()
        .map(|name| rng.pick(&PARTS).replace("{v}", name))
        .collect();
    let conditions: Vec<String> = (0..rng.below(4))
        .map(|_| {
            rng.pick(&CONDITIONS)
                .replace("{a}", rng.pick(&names[..count]))
                .replace("{b}", rng.pick(&names[..count]))
                .replace("{n}", &rng.below(14).to_string())
        })
        .collect();
    let filter = match conditions.as_slice() {
        [] => String::new(),
        conditions => format!(" WHERE {}", conditions.join(" AND ")),
    };
    let optional = if rng.below(4) == 0 { "OPTIONAL " } else { "" };
    let ending = rng.pick(&[
        "RETURN a.id, b.id, x",
        "RETURN a.id, b.id, x LIMIT 3",
        "RETURN count(*), min(b.id)",
        "RETURN a.id, count(b) ORDER BY a.id",
        "RETURN DISTINCT b.g ORDER BY b.g",
    ]);
    format!(
        "UNWIND [1, 2, 11] AS x WITH x, 'Q' AS label {optional}MATCH {}{filter} {ending}",
        parts.join(", ")
    )
}

#[test]
fn conditions_tested_early_and_held_nodes_give_the_matches_of_testing_each_whole_match() {
    let db = pairs_of(10, 6);
    let parameters = Parameters::from([("two", 2)]);
    let mut rng = test_scale::Rng(test_scale::seed());
    let mut passed = 0;
    for _ in 0..test_scale::cases(400) {
        let query = sampled_match(&mut rng);
        let whole = tested_whole(|| outcome(&db, &query, &parameters));
        let early = outcome(&db, &query, &parameters);
        match (&early, &whole) {
            (Ok(_), Err(ErrorKind::DivisionByZero)) => {}
            _ => assert_eq!(early, whole, "{query}"),
        }
        passed += usize::from(whole.is_ok_and(|rows| !rows.is_empty()));
    }
    assert!(passed > 0, "no sampled query gave a row");
}

fn sampled_graph(rng: &mut test_scale::Rng) -> (Database, i64) {
    let db = crate::OpenOptions::new().threads(1).in_memory().unwrap();
    let most = *rng.pick(&[5, 12, 40]);
    let nodes = 2 + rng.below(most) as i64;
    for i in 0..nodes {
        let label = *rng.pick(&["N", "N", "N:M"]);
        db.execute(
            &format!("INSERT (:{label} {{i: $i}})"),
            &Parameters::from([("i", i)]),
        )
        .unwrap();
    }
    if rng.chance(3, 4) {
        db.execute("CREATE INDEX n_i FOR (n:N) ON (n.i)", &Parameters::new())
            .unwrap();
    }
    let spread = *rng.pick(&[1, 2, 4]);
    for _ in 0..rng.below(nodes as u64 * spread + 1) {
        let rel_type = *rng.pick(&["K", "K", "K", "L"]);
        db.execute(
            &format!(
                "MATCH (a:N {{i: $a}}), (b:N {{i: $b}}) INSERT (a)-[:{rel_type} {{w: $w}}]->(b)"
            ),
            &Parameters::new()
                .with("a", rng.below(nodes as u64) as i64)
                .with("b", rng.below(nodes as u64) as i64)
                .with("w", rng.below(3) as i64),
        )
        .unwrap();
    }
    (db, nodes)
}

const WALK: &str = "[n IN nodes(p) | n.i], [r IN relationships(p) | id(r)]";

const SHORTEST: [&str; 20] = [
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH p = shortestPath((a)-[:K*]->(b)) RETURN",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH p = allShortestPaths((a)-[:K*]->(b)) RETURN",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH p = allShortestPaths((a)-[*]-(b)) RETURN",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH p = shortestPath((a)<-[*]-(b)) RETURN",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH p = shortestPath((a)-[:K|L*2..]-(b)) RETURN",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH p = allShortestPaths((a)-[*..3]->(b)) RETURN",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH p = allShortestPaths((a)-[*0..]-(b)) RETURN",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH p = shortestPath((a)-[* {w: 1}]-(b)) RETURN",
    "MATCH p = shortestPath((a:N {i: $s})-[:K*]->(b:N {i: $t})) RETURN",
    "MATCH p = allShortestPaths((a:N {i: $s})-[*]-(b:N {i: $t})) RETURN",
    "MATCH p = allShortestPaths((a:N {i: $s})-[*2..4]-(b:N {i: $t})) RETURN",
    "MATCH p = shortestPath((a:N {i: $s})<-[*0..]-(b:N {i: $t})) RETURN",
    "MATCH p = allShortestPaths((a:N {i: $s})-[*]->(b:M)) RETURN",
    "MATCH p = shortestPath((a:N)-[*]->(b:N {i: $t})) RETURN a.i,",
    "MATCH (b:N {i: $t}) MATCH p = allShortestPaths((a:N {i: $s})-[:K*]-(b)), (a)-[r]->() RETURN id(r),",
    "MATCH (a:N {i: $s}) OPTIONAL MATCH p = shortestPath((a)-[*]->(b:N {i: $t})) RETURN a.i,",
    "MATCH p = ANY SHORTEST (a:N {i: $s})-[:K*]->(b:N {i: $t}) RETURN",
    "MATCH p = ALL SHORTEST (a:N {i: $s})-[*]-(b:N {i: $t}) RETURN",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH p = ALL SHORTEST (a)-[:K|L*]->(b) RETURN",
    "MATCH (b:N {i: $t}) MATCH p = ANY SHORTEST (a:N {i: $s})-[*2..]-(b) RETURN",
];

#[test]
fn a_search_from_both_ends_gives_the_shortest_walks_a_search_from_the_start_gives() {
    let mut rng = test_scale::Rng(test_scale::seed());
    let mut rows = 0;
    let before = CONFINED.with(Cell::get);
    for _ in 0..test_scale::cases(80) {
        let (db, nodes) = sampled_graph(&mut rng);
        for query in SHORTEST {
            let query = format!("{query} {WALK}");
            let parameters = Parameters::new()
                .with("s", rng.below(nodes as u64) as i64)
                .with("t", rng.below(nodes as u64 + 1) as i64);
            let alone = racing_after(usize::MAX, || outcome(&db, &query, &parameters));
            for wide in [0, 3, 17] {
                let raced = racing_after(wide, || outcome(&db, &query, &parameters));
                assert_eq!(
                    raced, alone,
                    "{query} with {parameters:?} racing after {wide}"
                );
            }
            assert_eq!(outcome(&db, &query, &parameters), alone, "{query}");
            rows += alone.map_or(0, |rows| rows.len());
        }
    }
    assert!(rows > 0, "no sampled query gave a row");
    assert!(CONFINED.with(Cell::get) > before, "no search was confined");
}

const BETWEEN: [&str; 14] = [
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH (a)-[r:K]->(b) RETURN id(r)",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH (a)<-[r]-(b) RETURN id(r), type(r)",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH (a)-[r]-(b) RETURN id(r), type(r)",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH (a)-[r:L]-(b) RETURN id(r)",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH (a)-[r:K|L]->(b) RETURN id(r)",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH (a)-[r {w: 1}]-(b) RETURN id(r)",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH p = (a)-[]-(b) RETURN [r IN relationships(p) | id(r)]",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH (a)-[r]->(c)-[q]-(b) RETURN id(r), id(q)",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH (a)-[r]-(b)-[q]-(a) RETURN id(r), id(q)",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MATCH (a)-[r]->(b) RETURN count(r), min(id(r))",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) OPTIONAL MATCH (a)-[r:K]-(b) RETURN id(r) LIMIT 2",
    "MATCH (a:N {i: $s}), (b:N) WHERE b.i < 3 MATCH (b)-[r]-(a) RETURN b.i, id(r)",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) RETURN EXISTS { (a)-[:K]-(b) }, COUNT { (a)-[]->(b) }",
    "MATCH (a:N {i: $s})-[r]-(b:N {i: $t}), (b)-[q]-(a) RETURN id(r), id(q)",
];

const WRITTEN_BETWEEN: [&str; 4] = [
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MERGE (a)-[r:K]->(b) RETURN id(r)",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) MERGE (a)-[r:L]-(b) ON MATCH SET r.w = 7 RETURN id(r)",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) INSERT (a)-[:K {w: 5}]->(b) WITH a, b \
     MATCH (a)-[r]-(b) RETURN id(r), r.w",
    "MATCH (a:N {i: $s}), (b:N {i: $t}) UNWIND [1, 2, 3] AS x MERGE (b)-[r:M {w: x % 2}]->(a) \
     RETURN id(r)",
];

const EVERY_RELATIONSHIP: &str =
    "MATCH (a)-[r]->(b) RETURN id(r), a.i, type(r), r.w, b.i ORDER BY id(r)";

#[test]
fn a_hop_between_two_nodes_read_from_its_end_gives_the_matches_of_one_read_from_its_start() {
    let mut rng = test_scale::Rng(test_scale::seed());
    let mut rows = 0;
    let before = TURNED.with(Cell::get);
    let none = Parameters::new();
    for _ in 0..test_scale::cases(80) {
        let seed = rng.0;
        let (db, nodes) = sampled_graph(&mut rng);
        let (twin, _) = sampled_graph(&mut test_scale::Rng(seed));
        for query in BETWEEN {
            let parameters = Parameters::new()
                .with("s", rng.below(nodes as u64) as i64)
                .with("t", rng.below(nodes as u64 + 1) as i64);
            let from_start = turning_from(usize::MAX, || outcome(&db, query, &parameters));
            for far in [0, 2, 5] {
                let turned = turning_from(far, || outcome(&db, query, &parameters));
                assert_eq!(turned, from_start, "{query} with {parameters:?} from {far}");
            }
            rows += from_start.map_or(0, |rows| rows.len());
        }
        for _ in 0..4 {
            let query = *rng.pick(&WRITTEN_BETWEEN);
            let parameters = Parameters::new()
                .with("s", rng.below(nodes as u64) as i64)
                .with("t", rng.below(nodes as u64) as i64);
            let far = *rng.pick(&[0, 2, 5]);
            let from_start = turning_from(usize::MAX, || outcome(&db, query, &parameters));
            let turned = turning_from(far, || outcome(&twin, query, &parameters));
            assert_eq!(turned, from_start, "{query} with {parameters:?} from {far}");
            assert_eq!(
                outcome(&twin, EVERY_RELATIONSHIP, &none),
                outcome(&db, EVERY_RELATIONSHIP, &none),
                "{query} with {parameters:?} from {far}"
            );
        }
    }
    assert!(rows > 0, "no sampled query gave a row");
    assert!(
        TURNED.with(Cell::get) > before,
        "no hop was read from its end"
    );
}

const ENDS: [(&str, &str); 10] = [
    ("MATCH (a:N {i: $s}), (b:N {i: $t}) ", "(a)-[:K*]->(b)"),
    ("MATCH (a:N {i: $s}), (b:N {i: $t}) ", "(a)-[*]-(b)"),
    ("MATCH (a:N {i: $s}), (b:N {i: $t}) ", "(a)<-[*1..3]-(b)"),
    ("MATCH (b:N {i: $t}) ", "(a:N {i: $s})-[*]-(b)"),
    ("", "(a:N {i: $s})-[:K*]->(b:N {i: $t})"),
    ("", "(a:N {i: $s})-[*]-(b:N {i: $t})"),
    ("", "(a:N {i: $s})-[*0..]-(b:N {i: $t})"),
    ("", "(a:N {i: $s})-[*]-(b:N)"),
    ("", "(a:N {i: $s})<-[*]-(b)"),
    ("", "(a:N)-[:K*]-(b:N {i: $t})"),
];

fn walk_length(row: &[Value]) -> usize {
    match &row[1] {
        Value::List(relationships) => relationships.len(),
        other => panic!("expected a list, got {other:?}"),
    }
}

fn walk_ends(row: &[Value]) -> String {
    match &row[0] {
        Value::List(nodes) => format!("{:?} {:?}", nodes.first(), nodes.last()),
        other => panic!("expected a list, got {other:?}"),
    }
}

#[test]
fn a_selector_gives_the_shortest_walks_of_its_pattern_alone_also_back_to_the_start() {
    let mut rng = test_scale::Rng(test_scale::seed());
    let mut circuits = 0;
    for _ in 0..test_scale::cases(40) {
        let db = crate::OpenOptions::new().threads(1).in_memory().unwrap();
        let nodes = 1 + rng.below(5) as i64;
        for i in 0..nodes {
            db.execute("INSERT (:N {i: $i})", &Parameters::from([("i", i)]))
                .unwrap();
        }
        if rng.chance(1, 2) {
            db.execute("CREATE INDEX n_i FOR (n:N) ON (n.i)", &Parameters::new())
                .unwrap();
        }
        for _ in 0..rng.below(8) {
            let rel_type = *rng.pick(&["K", "K", "L"]);
            db.execute(
                &format!("MATCH (a:N {{i: $a}}), (b:N {{i: $b}}) INSERT (a)-[:{rel_type}]->(b)"),
                &Parameters::new()
                    .with("a", rng.below(nodes as u64) as i64)
                    .with("b", rng.below(nodes as u64) as i64),
            )
            .unwrap();
        }
        for (prefix, pattern) in ENDS {
            let s = rng.below(nodes as u64) as i64;
            let t = match rng.chance(1, 2) {
                true => s,
                false => rng.below(nodes as u64) as i64,
            };
            let parameters = Parameters::new().with("s", s).with("t", t);
            let query =
                |selector: &str| format!("{prefix}MATCH p = {selector}{pattern} RETURN {WALK}");
            let mut kept: std::collections::BTreeMap<String, Vec<Vec<Value>>> = Default::default();
            for row in outcome(&db, &query(""), &parameters).unwrap() {
                let held = kept.entry(walk_ends(&row)).or_default();
                match held
                    .first()
                    .map(|first| walk_length(first).cmp(&walk_length(&row)))
                {
                    Some(std::cmp::Ordering::Less) => {}
                    Some(std::cmp::Ordering::Greater) => *held = vec![row],
                    _ => held.push(row),
                }
            }
            circuits += kept
                .values()
                .filter(|walks| match &walks[0][0] {
                    Value::List(nodes) => nodes.len() > 1 && nodes.first() == nodes.last(),
                    _ => false,
                })
                .count();
            let sorted = |mut rows: Vec<Vec<Value>>| {
                rows.sort_by_key(|row| format!("{row:?}"));
                rows
            };
            let want = sorted(kept.values().flatten().cloned().collect());
            for wide in [usize::MAX, 0, 2] {
                let all = query("ALL SHORTEST ");
                let got = racing_after(wide, || outcome(&db, &all, &parameters)).unwrap();
                assert_eq!(
                    sorted(got),
                    want,
                    "{all} with {parameters:?} racing after {wide}"
                );
                let any = query("ANY SHORTEST ");
                let got = racing_after(wide, || outcome(&db, &any, &parameters)).unwrap();
                assert_eq!(got.len(), kept.len(), "{any} with {parameters:?}: {got:?}");
                for row in got {
                    assert!(
                        kept[&walk_ends(&row)].contains(&row),
                        "{any} with {parameters:?} racing after {wide}: {row:?} is not shortest"
                    );
                }
            }
        }
    }
    assert!(circuits > 0, "no sampled walk came back to its start");
}

#[test]
fn a_search_whose_one_end_is_its_start_is_not_run_from_both_ends() {
    let db = crate::OpenOptions::new().threads(1).in_memory().unwrap();
    let run = |query: &str| outcome(&db, query, &Parameters::new()).unwrap();
    run("CREATE INDEX n_i FOR (n:N) ON (n.i)");
    run("CREATE (s:N {i: 0})-[:K]->(:N {i: 1})-[:K]->(:N {i: 2})-[:K]->(s)");
    run(
        "MATCH (s:N {i: 0}) UNWIND range(3, 10) AS i CREATE (s)-[:K]->(:N {i: i})-[:K]->(:N {i: -i})",
    );
    let walk = [[Value::List([0, 1, 2, 0].map(Value::Integer).to_vec())]];
    for query in [
        "MATCH (a:N {i: 0}), (b:N {i: 0}) MATCH p = allShortestPaths((a)-[*]->(b))",
        "MATCH (a:N {i: 0}), (b:N {i: 0}) MATCH p = shortestPath((a)-[*]->(b))",
        "MATCH p = ALL SHORTEST (a:N {i: 0})-[*]->(b:N {i: 0})",
        "MATCH p = ANY SHORTEST (a:N {i: 0})-[*]->(b:N {i: 0})",
        "MATCH p = ANY SHORTEST (a:N {i: 0})<-[*]-(b:N {i: 0})",
        "MATCH (a:N {i: 0}), (b:N {i: 0}) MATCH p = ANY SHORTEST (a)-[*]-(b)",
        "MATCH p = ANY SHORTEST (a:N {i: 0})-[*]-(b:N {i: 0})",
    ] {
        let query = format!("{query} RETURN [n IN nodes(p) | abs(n.i)]");
        for wide in [usize::MAX, 0, 2] {
            let mut rows = racing_after(wide, || run(&query));
            if query.contains("<-") || query.contains("]-(") {
                rows = rows
                    .into_iter()
                    .map(|row| match &row[0] {
                        Value::List(nodes) if nodes[1] == Value::Integer(2) => {
                            vec![Value::List(nodes.iter().rev().cloned().collect())]
                        }
                        _ => row,
                    })
                    .collect();
            }
            assert_eq!(rows, walk, "{query} racing after {wide}");
        }
    }
}
