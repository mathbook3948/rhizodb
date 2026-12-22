use std::cell::Cell;

use crate::Database;
use crate::ErrorKind;
use crate::OpenOptions;
use crate::Parameters;
use crate::QueryResult;
use crate::Value;
use crate::error::Error;
use crate::query::scan::on_row_path;
use crate::test_scale;
use crate::test_scale::Rng;

thread_local! {
    static FOLDS: Cell<usize> = const { Cell::new(0) };
}

pub(crate) fn folded() {
    FOLDS.with(|folds| folds.set(folds.get() + 1));
}

fn folds() -> usize {
    FOLDS.with(Cell::get)
}

type Outcome = Result<Vec<String>, ErrorKind>;

fn outcome(result: Result<QueryResult, Error>) -> Outcome {
    result
        .map(|result| result.rows().iter().map(|row| format!("{row:?}")).collect())
        .map_err(|error| error.kind())
}

fn agrees(query: &str, mut run: impl FnMut(&str) -> Outcome) -> bool {
    let before = folds();
    let fast = run(query);
    let took = folds() > before;
    let row = on_row_path(|| run(query));
    assert_eq!(fast, row, "{query}");
    took
}

const QUERIES: [&str; 34] = [
    "MATCH ()-[r:T]->() RETURN count(*), count(r), count(r.p), sum(r.p), avg(r.p), min(r.p), max(r.p)",
    "MATCH (:A)-[r:T]->(:B) RETURN count(*), sum(r.p), max(r.q)",
    "MATCH (a:A)<-[r]-(b) RETURN count(a), count(b), sum(r.p), min(r.p)",
    "MATCH (a)-[r]->(b:B) RETURN avg(r.p), count(DISTINCT r.p)",
    "MATCH ()-[r:Nope]->() RETURN count(*), sum(r.p)",
    "MATCH (:Nope)-[r]->() RETURN count(*), sum(r.p)",
    "MATCH ()-[r:T]->() RETURN sum(r.nope), max(r.nope), count(r.nope)",
    "MATCH (a)-[r:U]->(a) RETURN count(*), sum(r.p)",
    "MATCH ()-[r:T]->() RETURN sum(r.p) + 1 AS s, count(*) * 2 AS c",
    "MATCH ()-[r]->() RETURN count(*), sum(r.q), min(r.q), max(r.p)",
    "MATCH ()<-[r:U]-(:A) RETURN avg(r.q), count(r.p)",
    "MATCH ()-[r:T]->() RETURN collect(r.p)",
    "MATCH ()-[r:T]->() RETURN sum(DISTINCT r.p)",
    "MATCH ()-[r:T*1..2]->() RETURN count(*)",
    "MATCH ()-[r:T*2]->() RETURN count(*)",
    "MATCH ()-[r:T]->() RETURN count(*)",
    "MATCH ()<-[r:U]-() RETURN count(r), count(*)",
    "MATCH (a)-[r]->(b) RETURN count(a), count(r), count(b)",
    "MATCH ()-[r:Nope]->() RETURN count(*)",
    "MATCH ()-[r:T]->() WHERE r.p > 3 RETURN count(*), sum(r.q)",
    "MATCH ()-[r:T {p: 7}]->() RETURN count(*), max(r.q)",
    "MATCH (:A)-[r]->() WHERE r.p <= -2 AND r.q <> 4 RETURN count(r), min(r.p)",
    "MATCH ()-[r:U]->(:B) WHERE 10 > r.p AND r.q IS NOT NULL RETURN count(*), avg(r.q)",
    "MATCH ()-[r]->() WHERE r.p IS NULL RETURN count(*), sum(r.q)",
    "MATCH ()-[r:T]->() WHERE r.p >= -9223372036854775807 RETURN count(*)",
    "MATCH ()-[r:T]->() WHERE r.p = 1.0 RETURN count(*)",
    "MATCH ()-[r:T]->() WHERE r.p = null RETURN count(*)",
    "MATCH ()-[r:T]->() WHERE r.p = r.q RETURN count(*)",
    "MATCH ()-[r:T {p: 1, q: 2}]->() RETURN count(*)",
    "MATCH ()-[r:T {p: -3}]->() WHERE r.q < 9 RETURN count(*)",
    "MATCH ()-[r:T]->() WHERE r.p = 1 / 0 RETURN count(*)",
    "MATCH (a)-[r:T]->() WHERE r.p < 5 AND a.k > 1 RETURN count(*)",
    "MATCH ()-[r:T]->() WHERE r.p < 5 OR r.q > 1 RETURN count(*)",
    "MATCH ()-[r:T]->() WHERE 1 < r.p < 9 RETURN count(*)",
];

fn value(rng: &mut Rng, mixed: bool) -> Value {
    if !mixed || rng.below(4) != 0 {
        return match rng.below(8) {
            0 => Value::Null,
            _ => Value::Integer(rng.below(100) as i64 - 50),
        };
    }
    match rng.below(7) {
        0 => Value::Integer(i64::MAX - rng.below(3) as i64),
        1 => Value::Integer(i64::MIN + rng.below(3) as i64),
        2 => Value::Float([0.5, -0.0, 1.0, f64::NAN][rng.below(4) as usize]),
        3 => Value::String(["", "a", "b"][rng.below(3) as usize].to_owned()),
        4 => Value::Boolean(rng.below(2) == 0),
        5 => Value::List(vec![Value::Integer(1)]),
        _ => Value::Integer(1 << 53),
    }
}

fn run(tx: &mut crate::WriteTransaction<'_>, query: &str, parameters: Parameters) {
    tx.execute(query, &parameters).unwrap();
}

fn populate(
    tx: &mut crate::WriteTransaction<'_>,
    rng: &mut Rng,
    nodes: u64,
    rels: u64,
    mixed: bool,
) {
    let labels = ["", ":A", ":B", ":A:B"];
    for key in 0..nodes {
        let label = labels[rng.below(4) as usize];
        run(
            tx,
            &format!("CREATE (n{label} {{k: $k}})"),
            Parameters::from([("k", key as i64)]),
        );
    }
    for key in 0..rels {
        let rel_type = ["T", "U"][rng.below(2) as usize];
        let parameters = Parameters::new()
            .with("a", rng.below(nodes) as i64)
            .with("b", rng.below(nodes) as i64)
            .with("k", key as i64)
            .with("p", value(rng, mixed))
            .with("q", value(rng, mixed));
        run(
            tx,
            &format!(
                "MATCH (a {{k: $a}}), (b {{k: $b}}) CREATE (a)-[:{rel_type} {{k: $k, p: $p, q: $q}}]->(b)"
            ),
            parameters,
        );
    }
    let deleted: Vec<Value> = (0..rels)
        .filter(|_| rng.below(5) == 0)
        .map(|key| Value::Integer(key as i64))
        .collect();
    run(
        tx,
        "MATCH ()-[r]->() WHERE r.k IN $keys DELETE r",
        Parameters::new().with("keys", Value::List(deleted)),
    );
}

fn database(threads: usize) -> Database {
    OpenOptions::new()
        .threads(threads)
        .parallel_threshold(2)
        .in_memory()
        .unwrap()
}

fn check_graph(seed: u64, mixed: bool, threads: usize) -> usize {
    let mut shape = Rng(seed);
    let (nodes, rels) = (1 + shape.below(40), shape.below(150));
    let db = database(threads);
    let mut took = 0;
    for query in QUERIES {
        took += usize::from(agrees(query, |query| {
            let mut tx = db.begin_write().unwrap();
            populate(&mut tx, &mut Rng(seed), nodes, rels, mixed);
            outcome(tx.execute(query, &Parameters::new()))
        }));
    }
    let mut tx = db.begin_write().unwrap();
    populate(&mut tx, &mut Rng(seed), nodes, rels, mixed);
    tx.commit().unwrap();
    for query in QUERIES {
        took += usize::from(agrees(query, |query| {
            outcome(db.execute(query, &Parameters::new()))
        }));
    }
    took
}

#[test]
fn random_graphs_fold_as_the_row_path_does() {
    let seed = test_scale::seed();
    let mut took = 0;
    for case in 0..u64::from(test_scale::cases(12)) {
        for mixed in [false, true] {
            for threads in [1, 4] {
                took += check_graph(seed.wrapping_add(case), mixed, threads);
            }
        }
    }
    assert!(took > 0, "no query folded relationship chunks");
}

#[test]
fn the_benchmark_shape_folds_relationship_chunks() {
    let db = database(4);
    db.execute(
        "UNWIND range(0, 999) AS i CREATE (:Person {id: i})",
        &Parameters::new(),
    )
    .unwrap();
    db.execute(
        "MATCH (a:Person), (b:Person) WHERE b.id = (a.id * 7 + 3) % 1000 CREATE (a)-[:KNOWS {since: 1990 + a.id % 35}]->(b)",
        &Parameters::new(),
    )
    .unwrap();
    for query in [
        "MATCH (:Person)-[k:KNOWS]->(:Person) RETURN count(*), sum(k.since)",
        "MATCH ()-[k:KNOWS]->() RETURN sum(k.since)",
        "MATCH ()-[k:KNOWS]->() RETURN min(k.since), max(k.since), avg(k.since)",
    ] {
        assert!(
            agrees(query, |query| outcome(
                db.execute(query, &Parameters::new())
            )),
            "{query} did not fold"
        );
    }
}

#[test]
fn values_whose_fold_depends_on_order_leave_it_to_the_row_path() {
    let db = database(1);
    for (values, query) in [
        ("[9223372036854775807, 1, -1]", "RETURN sum(r.p)"),
        ("[1, -1, 9223372036854775807]", "RETURN sum(r.p)"),
        ("[9007199254740993, 1]", "RETURN avg(r.p)"),
        ("[1, 1.0]", "RETURN min(r.p), max(r.p)"),
        ("[0.1, 0.2, 0.3]", "RETURN sum(r.p)"),
        ("[1, 'a', true]", "RETURN sum(r.p)"),
        ("[1, 'a']", "RETURN max(r.p)"),
    ] {
        db.execute("MATCH (n) DETACH DELETE n", &Parameters::new())
            .unwrap();
        db.execute(
            &format!("UNWIND {values} AS v CREATE ()-[:T {{p: v}}]->()"),
            &Parameters::new(),
        )
        .unwrap();
        let query = format!("MATCH ()-[r:T]->() {query}");
        assert!(
            !agrees(&query, |query| outcome(
                db.execute(query, &Parameters::new())
            )),
            "{query} over {values} folded"
        );
    }
}

#[test]
fn comparisons_of_integer_properties_fold() {
    let db = database(4);
    db.execute(
        "UNWIND range(0, 999) AS i CREATE (:P)-[:T {p: i % 50, q: i}]->(:Q)",
        &Parameters::new(),
    )
    .unwrap();
    let parameters = Parameters::from([("least", 40)]);
    for query in [
        "MATCH ()-[r:T]->() WHERE r.p = 7 RETURN count(*)",
        "MATCH (:P)-[r:T {p: 7}]->(:Q) RETURN count(*), sum(r.q)",
        "MATCH ()-[r:T]->() WHERE r.p >= $least AND r.q < 500 RETURN count(*), max(r.q)",
        "MATCH ()-[r:T]->() WHERE $least + 1 > r.p AND r.nope IS NULL RETURN min(r.q)",
        "MATCH ()-[r:T]->() WHERE r.p <> 3 AND r.q IS NOT NULL RETURN avg(r.q)",
    ] {
        assert!(
            agrees(query, |query| outcome(db.execute(query, &parameters))),
            "{query} did not fold"
        );
    }
}

#[test]
fn comparisons_a_fold_cannot_decide_leave_it_to_the_row_path() {
    let db = database(1);
    db.execute(
        "UNWIND [3, null, 'a', 2.5, -4] AS v CREATE ()-[:T {p: v, q: 1}]->()",
        &Parameters::new(),
    )
    .unwrap();
    for query in [
        "MATCH ()-[r:T]->() WHERE r.p > 0 RETURN count(*)",
        "MATCH ()-[r:T {p: 'a'}]->() RETURN count(*)",
        "MATCH ()-[r:T]->() WHERE r.q = 1.0 RETURN count(*)",
        "MATCH ()-[r:T]->() WHERE r.q > 0 AND r.p <> 3 RETURN sum(r.q)",
    ] {
        assert!(
            !agrees(query, |query| outcome(
                db.execute(query, &Parameters::new())
            )),
            "{query} folded"
        );
    }
    assert!(agrees(
        "MATCH ()-[r:T]->() WHERE r.q > 0 AND r.p IS NOT NULL RETURN count(*)",
        |query| outcome(db.execute(query, &Parameters::new()))
    ));
}

#[test]
fn mixed_values_that_cannot_change_the_result_still_fold() {
    let db = database(1);
    db.execute(
        "UNWIND [3, null, 'a', 2.5, -4] AS v CREATE ()-[:T {p: v}]->()",
        &Parameters::new(),
    )
    .unwrap();
    assert!(agrees(
        "MATCH ()-[r:T]->() RETURN count(r.p), count(*)",
        |query| { outcome(db.execute(query, &Parameters::new())) }
    ));
}

#[test]
fn a_snapshot_folds_the_relationships_it_saw() {
    let db = database(4);
    db.execute(
        "UNWIND range(1, 100) AS i CREATE ()-[:T {p: i}]->()",
        &Parameters::new(),
    )
    .unwrap();
    let read = db.begin_read().unwrap();
    db.execute(
        "MATCH ()-[r:T]->() WHERE r.p > 50 DELETE r",
        &Parameters::new(),
    )
    .unwrap();
    db.execute(
        "UNWIND range(1, 10) AS i CREATE ()-[:T {p: 1000}]->()",
        &Parameters::new(),
    )
    .unwrap();
    db.execute("MATCH ()-[r:T]->() SET r.p = r.p + 1", &Parameters::new())
        .unwrap();
    let query = "MATCH ()-[r:T]->() RETURN count(*), sum(r.p), max(r.p)";
    assert!(agrees(query, |query| outcome(
        read.execute(query, &Parameters::new())
    )));
    assert_eq!(
        read.execute(query, &Parameters::new()).unwrap().rows(),
        [vec![
            Value::Integer(100),
            Value::Integer(5050),
            Value::Integer(100)
        ]]
    );
    assert_eq!(
        db.execute(query, &Parameters::new()).unwrap().rows(),
        [vec![
            Value::Integer(60),
            Value::Integer(11_335),
            Value::Integer(1001)
        ]]
    );
}

#[test]
fn a_write_transaction_folds_its_own_uncommitted_changes() {
    let db = database(1);
    db.execute(
        "UNWIND range(1, 100) AS i CREATE ()-[:T {p: i}]->()",
        &Parameters::new(),
    )
    .unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute(
        "MATCH ()-[r:T]->() WHERE r.p % 2 = 0 DELETE r",
        &Parameters::new(),
    )
    .unwrap();
    tx.execute(
        "MATCH ()-[r:T]->() WHERE r.p < 10 SET r.p = null",
        &Parameters::new(),
    )
    .unwrap();
    tx.execute(
        "CREATE ()-[:T {p: 500}]->(), ()-[:U {p: 7}]->()",
        &Parameters::new(),
    )
    .unwrap();
    let query = "MATCH ()-[r:T]->() RETURN count(*), count(r.p), sum(r.p), min(r.p)";
    assert!(agrees(query, |query| outcome(
        tx.execute(query, &Parameters::new())
    )));
    assert_eq!(
        tx.execute(query, &Parameters::new()).unwrap().rows(),
        [vec![
            Value::Integer(51),
            Value::Integer(46),
            Value::Integer(2475 + 500),
            Value::Integer(11),
        ]]
    );
    tx.rollback().unwrap();
    assert_eq!(
        db.execute(query, &Parameters::new()).unwrap().rows(),
        [vec![
            Value::Integer(100),
            Value::Integer(100),
            Value::Integer(5050),
            Value::Integer(1),
        ]]
    );
}

fn counted(query: &str, mut run: impl FnMut(&str) -> Outcome) -> String {
    assert!(!agrees(query, &mut run), "{query} folded the chunks");
    let rows = run(query).unwrap();
    assert_eq!(rows.len(), 1, "{query}");
    rows.into_iter().next().unwrap_or_default()
}

#[test]
fn a_count_of_relationships_with_unlabelled_ends_reads_the_kept_counts() {
    let db = database(4);
    let none = Parameters::new;
    db.execute(
        "UNWIND range(1, 300) AS i CREATE (a {i: i})-[:T {p: i}]->(b), (a)-[:U]->(a)",
        &none(),
    )
    .unwrap();
    let all = "MATCH ()-[r]->() RETURN count(*)";
    let t = "MATCH ()-[r:T]->() RETURN count(r)";
    let u = "MATCH ()<-[r:U]-() RETURN count(*)";
    let nope = "MATCH ()-[r:Nope]->() RETURN count(*)";
    let on_db = |query: &str| outcome(db.execute(query, &none()));
    assert_eq!(counted(all, on_db), "[Integer(600)]");
    assert_eq!(counted(t, on_db), "[Integer(300)]");
    assert_eq!(counted(u, on_db), "[Integer(300)]");
    assert_eq!(counted(nope, on_db), "[Integer(0)]");

    let read = db.begin_read().unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("MATCH ()-[r:T]->() WHERE r.p > 100 DELETE r", &none())
        .unwrap();
    tx.execute("MATCH (n) WHERE n.i <= 10 DETACH DELETE n", &none())
        .unwrap();
    tx.execute("UNWIND range(1, 5) AS i CREATE ()-[:V]->()", &none())
        .unwrap();
    let mut in_tx = |query: &str| outcome(tx.execute(query, &none()));
    assert_eq!(counted(t, &mut in_tx), "[Integer(90)]");
    assert_eq!(counted(u, &mut in_tx), "[Integer(290)]");
    assert_eq!(
        counted("MATCH ()-[r:V]->() RETURN count(*)", &mut in_tx),
        "[Integer(5)]"
    );
    assert_eq!(counted(all, &mut in_tx), "[Integer(385)]");
    tx.rollback().unwrap();
    assert_eq!(counted(all, on_db), "[Integer(600)]");

    let mut tx = db.begin_write().unwrap();
    tx.execute("MATCH ()-[r:T]->() WHERE r.p > 100 DELETE r", &none())
        .unwrap();
    tx.execute("MATCH ()-[r:U]->() DELETE r", &none()).unwrap();
    tx.commit().unwrap();
    assert_eq!(counted(t, on_db), "[Integer(100)]");
    assert_eq!(counted(u, on_db), "[Integer(0)]");
    assert_eq!(counted(all, on_db), "[Integer(100)]");
    let on_read = |query: &str| outcome(read.execute(query, &none()));
    assert_eq!(counted(all, on_read), "[Integer(600)]");
    db.check().unwrap();
}

#[test]
fn full_chunks_of_every_value_mix_fold_as_the_row_path_does() {
    let full = "i";
    let nulls = "CASE WHEN i % 7 = 0 THEN null ELSE i END";
    let float = "CASE WHEN i = 40 THEN 2.5 ELSE i END";
    let string = "CASE WHEN i = 40 THEN 'a' ELSE i END";
    let large = "9223372036854775807 - i";
    let small = "-9223372036854775807 + i";
    for (values, types) in [
        (full, "'T'"),
        (full, "CASE WHEN i < 96 THEN 'T' ELSE 'U' END"),
        (full, "CASE WHEN i % 3 = 0 THEN 'U' ELSE 'T' END"),
        (nulls, "'T'"),
        (float, "'T'"),
        (string, "'T'"),
        (large, "'T'"),
        (small, "'T'"),
    ] {
        for threads in [1, 4] {
            let db = database(threads);
            db.execute(
                "UNWIND range(0, 95) AS i CREATE (:A {k: i})",
                &Parameters::new(),
            )
            .unwrap();
            db.execute(
                "MATCH (n:A) WHERE n.k % 5 = 0 SET n:B REMOVE n:A",
                &Parameters::new(),
            )
            .unwrap();
            let mut tx = db.begin_write().unwrap();
            for i in 0..192i64 {
                let parameters = Parameters::from([("i", i)]);
                let rel_type = tx
                    .execute(&format!("RETURN {}", types.replace('i', "$i")), &parameters)
                    .unwrap()
                    .rows()[0][0]
                    .clone();
                let Value::String(rel_type) = rel_type else {
                    panic!("{types} names no type");
                };
                run(
                    &mut tx,
                    &format!(
                        "MATCH (a {{k: $i % 96}}), (b {{k: ($i * 7) % 96}}) \
                         CREATE (a)-[:{rel_type} {{p: {}, q: $i}}]->(b)",
                        values.replace('i', "$i")
                    ),
                    parameters,
                );
            }
            tx.commit().unwrap();
            let mut took = 0;
            for query in QUERIES {
                took += usize::from(agrees(query, |query| {
                    outcome(db.execute(query, &Parameters::new()))
                }));
            }
            assert!(took > 0, "nothing folded over {values} with {types}");
        }
    }
}
