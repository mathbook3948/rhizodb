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
