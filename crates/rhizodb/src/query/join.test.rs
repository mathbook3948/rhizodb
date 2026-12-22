use std::cell::Cell;

use crate::Database;
use crate::ErrorKind;
use crate::IndexTarget;
use crate::OpenOptions;
use crate::Parameters;
use crate::Value;
use crate::query::scan::on_row_path;
use crate::query::stream::in_turn;
use crate::test_scale;
use crate::test_scale::Rng;

thread_local! {
    static BUILT: Cell<usize> = const { Cell::new(0) };
    static LOOKED_UP: Cell<usize> = const { Cell::new(0) };
    static EVERY_NODE: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn built() {
    BUILT.set(BUILT.get() + 1);
}

pub(super) fn looked_up() {
    LOOKED_UP.set(LOOKED_UP.get() + 1);
}

pub(super) fn tests_every_node() -> bool {
    EVERY_NODE.get()
}

fn testing_every_node<R>(run: impl FnOnce() -> R) -> R {
    EVERY_NODE.set(true);
    let result = run();
    EVERY_NODE.set(false);
    result
}

type Outcome = Result<Vec<Vec<Value>>, ErrorKind>;

fn outcome(db: &Database, query: &str) -> Outcome {
    db.execute(query, &Parameters::from([("two", 2)]))
        .map(|result| result.rows().to_vec())
        .map_err(|error| error.kind())
}

fn printed(outcome: &Outcome) -> String {
    format!("{outcome:?}")
}

fn joined(db: &Database, query: &str) -> (Outcome, usize, usize) {
    BUILT.set(0);
    LOOKED_UP.set(0);
    let outcome = outcome(db, query);
    (outcome, BUILT.get(), LOOKED_UP.get())
}

const NODES: usize = 100;

fn graph(options: OpenOptions) -> Database {
    let db = options.in_memory().unwrap();
    for setup in [
        "UNWIND range($from, $from + 9) AS i CREATE (:P {id: i, x: i * 2, name: 'n' + toString(i), g: i % 5})",
        "UNWIND range($from, $from + 9) AS i \
         CREATE (:Q {id: i, y: 99 - i, name: 'n' + toString(i), g: i % 5, zero: 0})-[:R {w: i}]->(:T {id: i})",
    ] {
        for from in (0..NODES).step_by(10) {
            db.execute(setup, &Parameters::from([("from", from as i64)]))
                .unwrap();
        }
    }
    db
}

fn serial() -> Database {
    graph(OpenOptions::new().threads(1))
}

const JOINS: [&str; 18] = [
    "MATCH (a:P), (b:Q) WHERE a.x = b.y RETURN a.id, b.id",
    "MATCH (a:P), (b:Q {y: a.x}) RETURN a.id, b.id",
    "MATCH (a:P), (b:Q) WHERE b.id < 18 AND b.g = a.g RETURN a.id, b.id",
    "MATCH (a:P), (b:Q) WHERE b.id < 90 AND b.g = a.g RETURN a.id, b.id",
    "MATCH (a:P) MATCH (b:Q) WHERE b.y = a.x RETURN a.id, b.id",
    "MATCH (a:P) MATCH (b:Q) WHERE b.y = a.x + 1 AND b.g < 3 RETURN a.id, b.id",
    "MATCH (a:P) MATCH (b:Q) WHERE b.g = a.g AND b.name = a.name RETURN count(b)",
    "MATCH (a:P) OPTIONAL MATCH (b:Q) WHERE b.y = a.x RETURN a.id, b.id",
    "MATCH (a:P) MATCH (b:Q)-[r:R]->(c) WHERE b.y = a.x RETURN a.id, c.id, r.w",
    "MATCH (a:P) WHERE EXISTS { MATCH (b:Q) WHERE b.y = a.x } RETURN a.id",
    "MATCH (a:P) RETURN a.id, COUNT { MATCH (b:Q) WHERE b.y = a.x } AS c",
    "MATCH (a:P) CALL (a) { MATCH (b:Q) WHERE b.y = a.x RETURN b.id AS i } RETURN a.id, i",
    "MATCH (a:P) WITH a.x AS x MATCH (b:Q) WHERE b.y = x RETURN x, b.id",
    "MATCH (a:P) WITH a.x AS x ORDER BY x DESC MATCH (b:Q) WHERE b.y = x RETURN x, b.id",
    "MATCH (a:P) WITH a.x AS x ORDER BY x DESC MATCH (b:Q) WHERE b.y = x RETURN count(b.id)",
    "UNWIND range(0, 150) AS v MATCH (b:Q {y: v}) RETURN v, b.id",
    "UNWIND [{y: 1}, {y: 2.0}, {y: null}, {y: 'n'}, {y: 5}, {y: 6}, {y: 7}] AS r MATCH (b:Q {y: r.y}) RETURN r.y, b.id",
    "MATCH (a:P) MATCH (b {y: a.x}) RETURN a.id, b.id",
];

#[test]
fn a_join_builds_one_table_and_gives_the_rows_of_testing_every_node_in_order() {
    let db = serial();
    for query in JOINS {
        let every = testing_every_node(|| outcome(&db, query));
        let (found, built, looked_up) = joined(&db, query);
        assert_eq!(printed(&found), printed(&every), "{query}");
        assert_eq!(built, 1, "{query}");
        assert!(looked_up > 1, "{looked_up} lookups for {query}");
        for run in [
            on_row_path(|| joined(&db, query)),
            in_turn(|| joined(&db, query)),
        ] {
            assert_eq!(printed(&run.0), printed(&every), "{query}");
            assert_eq!(run.1, 1, "{query}");
        }
    }
}

#[test]
fn a_join_on_several_threads_gives_the_rows_of_one() {
    let one = serial();
    let four = graph(OpenOptions::new().threads(4).parallel_threshold(2));
    for query in JOINS {
        assert_eq!(
            printed(&outcome(&four, query)),
            printed(&outcome(&one, query)),
            "{query}"
        );
    }
}

#[test]
fn each_later_match_of_a_join_tests_only_the_nodes_its_lookup_finds() {
    let db = serial();
    let (found, built, looked_up) =
        joined(&db, "MATCH (a:P), (b:Q) WHERE a.x = b.y RETURN count(*)");
    assert_eq!(found, Ok(vec![vec![Value::Integer(50)]]));
    assert_eq!((built, looked_up), (1, NODES - 3));
}

#[test]
fn two_parts_joined_by_the_same_properties_share_a_table() {
    let db = serial();
    let query = "MATCH (a:P) MATCH (b:Q) WHERE b.y = a.x MATCH (c:Q) WHERE c.y = b.id \
        RETURN count(*)";
    assert_eq!(joined(&db, query).1, 1);
}

#[test]
fn a_match_that_needs_no_table_builds_none() {
    let db = serial();
    for query in [
        "MATCH (a:P {id: 1}) MATCH (b:Q) WHERE b.y = a.x RETURN b.id",
        "MATCH (a:P) MATCH (b:Q) WHERE b.y = 5 RETURN count(*)",
        "MATCH (a:P) MATCH (b:Q) WHERE b.y < a.x RETURN count(*)",
        "MATCH (a:P) MATCH (b:Q) WHERE b.y = a.x OR b.id = 1 RETURN count(*)",
        "MATCH (a:P) MATCH (b:Q) WHERE b.y = b.id RETURN count(*)",
        "MATCH (a:P), (b:Q) WHERE b.id < 2 AND b.g = a.g RETURN count(*)",
        "MATCH (a:P) MATCH (b) WHERE id(b) = a.x AND b.y = a.x RETURN count(*)",
        "UNWIND range(0, 9) AS v MATCH (a:P {id: v}) RETURN count(*) LIMIT 0",
    ] {
        let every = testing_every_node(|| outcome(&db, query));
        let (found, built, _) = joined(&db, query);
        assert_eq!(printed(&found), printed(&every), "{query}");
        assert_eq!(built, usize::from(query.ends_with("LIMIT 0")), "{query}");
    }
    db.create_property_index("by_y", IndexTarget::Label("Q"), "y")
        .unwrap();
    let query = "MATCH (a:P) MATCH (b:Q) WHERE b.y = a.x RETURN count(*)";
    assert_eq!(
        joined(&db, query),
        (Ok(vec![vec![Value::Integer(50)]]), 0, 0)
    );
}

#[test]
fn a_join_hides_no_error() {
    let db = serial();
    for (query, built) in [
        (
            "MATCH (a:P) MATCH (b:Q) WHERE b.y = a.x AND 1 / b.zero = 1 RETURN count(*)",
            0,
        ),
        (
            "MATCH (a:P) MATCH (b:Q) WHERE b.y = a.x AND 1 / (b.id - 99 - a.x) = 1 RETURN count(*)",
            0,
        ),
        (
            "MATCH (a:P) MATCH (b:Q)-[:R {w: 1 / b.zero}]->() WHERE b.y = a.x RETURN count(*)",
            0,
        ),
        (
            "MATCH (a:P) MATCH (b:Q) WHERE b.y = 1 / (a.x - 80) RETURN count(*)",
            1,
        ),
        (
            "MATCH (a:P) MATCH (b:Q) WHERE b.y = a.x AND b.id > 1 / (a.x - 80) RETURN count(*)",
            1,
        ),
        (
            "UNWIND [true, true, true, 5] AS v MATCH (b:Q) WHERE b.y = v AND v RETURN count(*)",
            1,
        ),
        (
            "UNWIND [{y: 1}, {y: 2}, 3] AS v MATCH (b:Q {y: v.y}) RETURN count(*)",
            1,
        ),
    ] {
        let every = testing_every_node(|| outcome(&db, query));
        assert!(every.is_err(), "{query}");
        let (found, tables, _) = joined(&db, query);
        assert_eq!(found, every, "{query}");
        assert!(tables <= 2 * built, "{tables} tables for {query}");
    }
}

#[test]
fn a_join_past_its_share_of_the_budget_tests_every_node() {
    let query = "MATCH (a:P) MATCH (b:Q) WHERE b.y = a.x RETURN count(*)";
    let share = NODES * 40;
    for (bytes, built) in [(4 * share, 1), (4 * share - 4, 0)] {
        let db = graph(OpenOptions::new().threads(1).max_query_bytes(bytes));
        let (found, tables, _) = joined(&db, query);
        assert_eq!(found, Ok(vec![vec![Value::Integer(50)]]));
        assert_eq!(tables, built, "with {bytes} bytes");
    }
}

#[test]
fn a_join_in_a_write_reads_what_the_transaction_wrote() {
    let db = serial();
    let mut tx = db.begin_write().unwrap();
    let none = Parameters::new();
    tx.execute("MATCH (b:Q) WHERE b.id < 50 SET b.y = b.id * 2", &none)
        .unwrap();
    tx.execute("MATCH (b:Q) WHERE b.id = 7 REMOVE b.y", &none)
        .unwrap();
    BUILT.set(0);
    let query = "MATCH (a:P) MATCH (b:Q) WHERE b.y = a.x AND b.id < 50 SET b.seen = a.id \
        RETURN count(*), sum(b.seen - b.id)";
    let result = tx.execute(query, &none).unwrap();
    assert_eq!(result.rows(), [vec![Value::Integer(49), Value::Integer(0)]]);
    assert_eq!(BUILT.get(), 1);
}

#[test]
fn a_join_after_a_write_of_the_same_statement_reads_what_it_wrote() {
    let db = serial();
    let query = "MATCH (a:P) MATCH (b:Q) WHERE b.y = a.x SET b.y = b.y + 1000 \
        WITH count(*) AS first MATCH (a:P) MATCH (b:Q) WHERE b.y = a.x + 1000 \
        RETURN first, count(*)";
    let (outcome, built, _) = joined(&db, query);
    assert_eq!(
        outcome.unwrap(),
        [vec![Value::Integer(50), Value::Integer(50)]]
    );
    assert_eq!(built, 2);
}

#[test]
fn an_interrupt_stops_a_join_wherever_it_comes() {
    let db = serial();
    let query = "MATCH (a:P) MATCH (b:Q) WHERE b.y = a.x RETURN count(*)";
    let steps = db.interrupt_after(Some(i64::MAX)).unwrap();
    outcome(&db, query).unwrap();
    let taken = i64::MAX - steps.load(std::sync::atomic::Ordering::Relaxed);
    for after in (1..taken).step_by(7) {
        db.interrupt_after(Some(after));
        assert_eq!(
            outcome(&db, query),
            Err(ErrorKind::QueryInterrupted),
            "after {after} of {taken} steps"
        );
    }
}

const VALUES: [&str; 22] = [
    "0",
    "1",
    "2",
    "1.0",
    "-0.0",
    "0.0",
    "2.5",
    "0.0 / 0.0",
    "9007199254740993",
    "9007199254740992.0",
    "'a'",
    "'1'",
    "''",
    "true",
    "[1, 2]",
    "[1.0, 2]",
    "date('2024-01-01')",
    "time('12:00:00+01:00')",
    "time('11:00:00Z')",
    "duration({days: 1})",
    "point({x: 0.0, y: -0.0})",
    "point({x: -0.0, y: 0.0})",
];

fn mixed(rng: &mut Rng) -> Vec<String> {
    let mut statements = Vec::new();
    for id in 0..40 {
        let label = rng.pick(&["P", "Q", "P:Q"]);
        let mut properties = vec![format!("id: {id}")];
        for key in ["x", "y"] {
            if rng.below(5) > 0 {
                let value = rng.pick(&VALUES);
                properties.push(format!("{key}: {value}"));
            }
        }
        statements.push(format!("CREATE (:{label} {{{}}})", properties.join(", ")));
    }
    for _ in 0..40 {
        statements.push(format!(
            "MATCH (a {{id: {}}}), (b {{id: {}}}) CREATE (a)-[:R {{x: {}}}]->(b)",
            rng.below(40),
            rng.below(40),
            rng.below(3)
        ));
    }
    statements
}

fn sampled(rng: &mut Rng) -> String {
    const FIRST: [&str; 5] = [
        "MATCH (a:P)",
        "MATCH (a)",
        "MATCH (a:P) WITH a ORDER BY a.id DESC",
        "MATCH (p:P) WITH p.x AS v, p AS a",
        "UNWIND [1, 2.0, 'a', null, true, 1] AS u MATCH (a:P {x: u})",
    ];
    const JOINED: [&str; 9] = [
        "(b:Q {KEY: VALUE})",
        "(b {KEY: VALUE})",
        "(b:Q) WHERE b.KEY = VALUE",
        "(b:Q) WHERE VALUE = b.KEY AND TEST",
        "(b:P|Q) WHERE TEST AND b.KEY = VALUE",
        "(b:Q)-[r:R]->(c) WHERE b.KEY = VALUE AND TEST",
        "(b:Q)-[r:R*0..2]-(c) WHERE b.KEY = VALUE",
        "(b:Q {KEY: VALUE}), (d:P {x: b.y}) WHERE d.id > 3",
        "p = (b:Q)-[:R {x: a.y}]->() WHERE b.x = VALUE AND b.y = VALUE",
    ];
    const VALUE: [&str; 6] = [
        "a.x",
        "a.y",
        "a.id",
        "a.id + 1",
        "a.x + 1",
        "coalesce(a.x, 1)",
    ];
    const TEST: [&str; 9] = [
        "b.id > a.id",
        "b.y IS NOT NULL",
        "NOT b.x = a.y",
        "b <> a",
        "b.id % 5 > 0",
        "b.y + 1 > 0",
        "a.id < 30",
        "(b.x = 1 OR a.x STARTS WITH 'a')",
        "a.x",
    ];
    const LAST: [&str; 6] = [
        "RETURN a.id, b.id",
        "RETURN a.id, b.id LIMIT 5",
        "RETURN count(b)",
        "RETURN a.id, count(*) ORDER BY a.id",
        "RETURN DISTINCT b.id",
        "WITH b.id AS i WHERE i > 9 RETURN i",
    ];
    let mut pick = |items: &[&'static str]| *rng.pick(items);
    let clause = pick(&["MATCH", "MATCH", "OPTIONAL MATCH"]);
    let joined = pick(&JOINED)
        .replace("KEY", pick(&["x", "y"]))
        .replace("VALUE", pick(&VALUE))
        .replace("TEST", pick(&TEST));
    format!("{} {clause} {joined} {}", pick(&FIRST), pick(&LAST))
}

#[test]
fn a_sampled_join_gives_what_testing_every_node_gives() {
    let mut rng = Rng(test_scale::seed());
    let (mut tables, mut rows) = (0, 0);
    for _ in 0..test_scale::cases(2) {
        let statements = mixed(&mut rng);
        let serial = OpenOptions::new().threads(1).in_memory().unwrap();
        let four = OpenOptions::new()
            .threads(4)
            .parallel_threshold(2)
            .in_memory()
            .unwrap();
        for statement in &statements {
            serial.execute(statement, &Parameters::new()).unwrap();
            four.execute(statement, &Parameters::new()).unwrap();
        }
        for _ in 0..60 {
            let query = sampled(&mut rng);
            let every = testing_every_node(|| outcome(&serial, &query));
            let (found, built, _) = joined(&serial, &query);
            assert_eq!(printed(&found), printed(&every), "{query}");
            assert_eq!(
                printed(&on_row_path(|| outcome(&serial, &query))),
                printed(&every),
                "{query}"
            );
            assert_eq!(printed(&outcome(&four, &query)), printed(&every), "{query}");
            tables += built;
            rows += every.map_or(0, |rows| rows.len());
        }
    }
    assert!(tables > 0 && rows > 0, "{tables} tables gave {rows} rows");
}

fn merged(rng: &mut Rng) -> String {
    const PATTERN: [&str; 9] = [
        "(n:P {KEY: VALUE})",
        "(n:Q {KEY: VALUE})",
        "(n {KEY: VALUE})",
        "(n:Z {KEY: VALUE})",
        "(n:P {KEY: VALUE, x: VALUE})",
        "(n:P {born: VALUE})",
        "(n:P:Q {KEY: VALUE})",
        "(n:P {KEY: VALUE})-[:R]->(m:T {id: VALUE})",
        "p = (n:Q {KEY: VALUE})-[:R {w: VALUE}]->(m)",
    ];
    const VALUE: [&str; 9] = [
        "i",
        "i % 7",
        "i * 3",
        "i / 2.0",
        "toString(i % 40)",
        "'n' + toString(i)",
        "CASE WHEN i % 9 = 0 THEN null ELSE i END",
        "CASE i % 4 WHEN 0 THEN 'a' WHEN 1 THEN 1.0 WHEN 2 THEN true ELSE i END",
        "300 - i",
    ];
    const ACTION: [&str; 12] = [
        "",
        "",
        "ON CREATE SET n.made = i",
        "ON MATCH SET n.seen = i",
        "ON CREATE SET n.made = i ON MATCH SET n.seen = i",
        "ON CREATE SET n.KEY = i + 1000",
        "ON MATCH SET n.KEY = i % 3",
        "ON CREATE SET n:Q",
        "ON MATCH SET n:P",
        "ON CREATE SET n += {g: 1, x: i}",
        "ON MATCH SET n = {id: i, KEY: i}",
        "ON MATCH SET n.KEY = null",
    ];
    let mut pick = |items: &[&'static str]| *rng.pick(items);
    let key = pick(&["id", "g", "name", "x"]);
    let pattern = pick(&PATTERN)
        .replacen("VALUE", pick(&VALUE), 1)
        .replace("VALUE", pick(&VALUE))
        .replace("KEY", key);
    let action = pick(&ACTION).replace("KEY", key);
    let rows = pick(&[
        "UNWIND range(0, 260) AS i",
        "UNWIND range(60, 330) AS i",
        "UNWIND range(0, 130) + range(0, 130) AS i",
        "UNWIND range(250, 0, -1) AS i",
        "MATCH (a:P) WITH a.id + 50 AS i",
    ]);
    format!("{rows} MERGE {pattern} {action} RETURN i, id(n), n.id, labels(n)")
}

#[test]
fn a_sampled_merge_writes_what_testing_every_node_writes() {
    let mut rng = Rng(test_scale::seed());
    let state = "MATCH (n) OPTIONAL MATCH (n)-[r]->(m) \
        RETURN id(n), labels(n), properties(n), id(r), properties(r), id(m) ORDER BY id(n), id(r)";
    let (mut tables, mut lookups, mut rows) = (0, 0, 0);
    for _ in 0..test_scale::cases(12) {
        let statements = [merged(&mut rng), merged(&mut rng)];
        let (every, joins) = (serial(), serial());
        for statement in &statements {
            let expected = testing_every_node(|| outcome(&every, statement));
            let (found, built, looked_up) = joined(&joins, statement);
            assert_eq!(printed(&found), printed(&expected), "{statements:?}");
            assert_eq!(
                printed(&outcome(&joins, state)),
                printed(&outcome(&every, state)),
                "{statements:?}"
            );
            tables += built;
            lookups += looked_up;
            rows += found.map_or(0, |rows| rows.len());
        }
    }
    assert!(tables > 0 && lookups > tables && rows > 0);
}

#[test]
fn a_merge_finds_the_nodes_it_created_in_the_table_it_built_before_them() {
    let db = serial();
    let query = "UNWIND range(0, 999) AS i MERGE (n:P {id: 500 + i % 250}) \
        ON CREATE SET n.made = i RETURN count(DISTINCT n), count(n.made)";
    let (outcome, built, looked_up) = joined(&db, query);
    assert_eq!(
        outcome.unwrap(),
        [vec![Value::Integer(250), Value::Integer(1000)]]
    );
    assert_eq!(built, 1);
    assert!(looked_up > 900, "{looked_up} lookups");
    let count = "MATCH (n:P) RETURN count(n)";
    assert_eq!(
        self::outcome(&db, count).unwrap(),
        [vec![Value::Integer(350)]]
    );
}

#[test]
fn a_merge_that_writes_what_its_table_hashes_builds_the_table_again() {
    let db = serial();
    let query = "UNWIND range(0, 599) AS i MERGE (n:P {id: i % 300}) \
        ON MATCH SET n.id = n.id + 1000 RETURN count(DISTINCT n)";
    let expected = testing_every_node(|| outcome(&serial(), query));
    let (found, built, _) = joined(&db, query);
    assert_eq!(printed(&found), printed(&expected));
    assert!(built > 1, "{built} tables");
}

#[test]
fn a_merge_that_gives_a_node_the_label_of_its_table_builds_the_table_again() {
    let db = serial();
    let query = "MATCH (a:Q) UNWIND [1, 2] AS turn MERGE (n:P {id: a.id}) ON MATCH SET a:P \
        RETURN count(*)";
    let (found, built, _) = joined(&db, query);
    assert_eq!(found.unwrap(), [vec![Value::Integer(300)]]);
    assert!(built > 1, "{built} tables");
}

#[test]
fn a_merge_whose_created_nodes_pass_the_share_of_its_tables_begins_its_tables_again() {
    let db = graph(OpenOptions::new().threads(1).max_query_bytes(256 << 10));
    let query = "UNWIND range(0, 999) AS i MERGE (n:P {id: 1000 + i}) RETURN count(*)";
    let (found, built, looked_up) = joined(&db, query);
    assert_eq!(found.unwrap(), [vec![Value::Integer(1000)]]);
    assert_eq!(built, 2);
    assert!(looked_up > 900, "{looked_up} lookups");
    let again = "UNWIND range(0, 999, 7) AS i MERGE (n:P {id: 1000 + i}) RETURN count(*)";
    assert_eq!(outcome(&db, again).unwrap(), [vec![Value::Integer(143)]]);
    let count = "MATCH (n:P) RETURN count(n)";
    assert_eq!(outcome(&db, count).unwrap(), [vec![Value::Integer(1100)]]);
}

#[test]
fn a_merge_that_an_index_serves_or_of_two_rows_builds_no_table() {
    let db = serial();
    let few = "UNWIND [3, 400] AS i MERGE (n:P {id: i}) RETURN count(n)";
    let (found, built, looked_up) = joined(&db, few);
    assert_eq!(found.unwrap(), [vec![Value::Integer(2)]]);
    assert_eq!((built, looked_up), (0, 0));
    db.execute("CREATE INDEX p_id FOR (n:P) ON (n.id)", &Parameters::new())
        .unwrap();
    let query = "UNWIND range(0, 299) AS i MERGE (n:P {id: i}) RETURN count(DISTINCT n)";
    let (found, built, looked_up) = joined(&db, query);
    assert_eq!(found.unwrap(), [vec![Value::Integer(300)]]);
    assert_eq!((built, looked_up), (0, 0));
}
