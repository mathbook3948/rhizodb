use std::cell::Cell;

use crate::Database;
use crate::Error;
use crate::ErrorKind;
use crate::OpenOptions;
use crate::Parameters;
use crate::QueryResult;
use crate::Value;
use crate::test_scale;

thread_local! {
    static BATCH: Cell<bool> = const { Cell::new(false) };
    static PRODUCED: Cell<usize> = const { Cell::new(0) };
    static PROJECTED: Cell<usize> = const { Cell::new(0) };
}

pub(crate) fn batch_only() -> bool {
    BATCH.with(Cell::get)
}

/// Runs `run` with every run of read clauses applied in turn, one clause to every row at a time.
pub(crate) fn in_turn<R>(run: impl FnOnce() -> R) -> R {
    BATCH.with(|flag| flag.set(true));
    let result = run();
    BATCH.with(|flag| flag.set(false));
    result
}

pub(crate) fn projected() {
    PROJECTED.with(|projected| projected.set(projected.get() + 1));
}

pub(crate) fn produced() {
    PRODUCED.with(|produced| produced.set(produced.get() + 1));
}

type Outcome = Result<Vec<String>, ErrorKind>;

fn outcome(result: Result<QueryResult, Error>) -> Outcome {
    result
        .map(|result| result.rows().iter().map(|row| format!("{row:?}")).collect())
        .map_err(|error| error.kind())
}

fn counted(batch: bool, run: impl FnOnce() -> Result<QueryResult, Error>) -> (Outcome, usize) {
    BATCH.with(|flag| flag.set(batch));
    let before = PRODUCED.with(Cell::get);
    let result = outcome(run());
    let produced = PRODUCED.with(Cell::get) - before;
    BATCH.with(|flag| flag.set(false));
    (result, produced)
}

fn none() -> Parameters {
    Parameters::new()
}

fn one_at_a_time(db: &Database, text: &str) -> Outcome {
    let tx = db.begin_read().unwrap();
    let mut statement = tx.prepare(text, &none()).map_err(|error| error.kind())?;
    statement
        .rows()
        .map(|row| {
            row.map(|row| format!("{row:?}"))
                .map_err(|error| error.kind())
        })
        .collect()
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len() as u64) as usize]
    }
}

fn graph_writes(rng: &mut Rng) -> Vec<String> {
    let nodes = 20 + rng.below(40);
    let mut writes = vec![format!(
        "UNWIND range(0, {}) AS i CREATE (n {{k: i, a: i % 5, b: CASE i % 4 WHEN 0 THEN 'ab' \
         WHEN 1 THEN 3 WHEN 2 THEN 'b' ELSE null END}})",
        nodes - 1
    )];
    for label in ["A", "B"] {
        writes.push(format!(
            "MATCH (n) WHERE n.k % {} = {} SET n:{label}",
            2 + rng.below(3),
            rng.below(2)
        ));
    }
    for rel in ["R", "S"] {
        let pairs: Vec<String> = (0..nodes + rng.below(nodes))
            .map(|_| format!("[{}, {}]", rng.below(nodes), rng.below(nodes)))
            .collect();
        for chunk in pairs.chunks(8) {
            writes.push(format!(
                "UNWIND [{}] AS p MATCH (a {{k: p[0]}}), (b {{k: p[1]}}) CREATE (a)-[:{rel} {{w: p[0] % 3}}]->(b)",
                chunk.join(", ")
            ));
        }
    }
    writes
}

fn build(writes: &[String], options: OpenOptions) -> Database {
    let db = options.in_memory().unwrap();
    for write in writes {
        db.execute(write, &none()).unwrap();
    }
    db
}

const CONDITIONS: &[&str] = &[
    "a.k > 3",
    "a.a = b.a",
    "a.b STARTS WITH 'a'",
    "a:A",
    "b:$all(['A', 'B']) OR a:!$('B')",
    "b.k IN [1, 2, 3, 5, 8]",
    "a.k % 3 = 0 OR b IS NULL",
    "1 / (a.k - 4) > 0",
    "a.b + 1 > 2",
    "EXISTS { MATCH (a)-[:S]->() }",
    "COUNT { MATCH (a)-->() } > 1",
    "id(a) < id(b)",
    "id(b) % 3 = 0",
    "elementId(a) <> elementId(b)",
    "id(CASE WHEN a.k > 6 THEN a.k ELSE a END) >= 0",
];

const ITEMS: &[&str] = &[
    "a, b",
    "a.k, b.k",
    "a.k AS k, b.a AS ba",
    "a.k / (b.k - 3) AS q",
    "a.b + 1 AS c",
    "b.k AS k",
    "a.k, toInteger(a.b) AS t",
    "id(a), elementId(b) AS e",
];

const AGGREGATES: &[&str] = &[
    "count(*)",
    "a.a AS g, count(*), collect(b.k)",
    "sum(a.k), avg(b.k)",
    "a.a AS g, max(a.k / (b.k - 2))",
    "count(DISTINCT b), min(a.b)",
];

fn query(rng: &mut Rng) -> String {
    let mut parts = Vec::new();
    match rng.below(9) {
        0 => parts.push("MATCH (a)-[:R]->(b)".to_owned()),
        1 => parts.push("MATCH (a:A)-[:R]->(b)-[:S]->(c)".to_owned()),
        2 => parts.push("MATCH (a) OPTIONAL MATCH (a)-[:S]->(b)".to_owned()),
        3 => parts.push(format!(
            "UNWIND range(0, {}) AS i MATCH (a {{k: i}})-->(b)",
            rng.below(30)
        )),
        4 => parts.push(format!(
            "MATCH (a)-[:R]->(b) WHERE id(a) = {}",
            rng.below(12)
        )),
        5 => parts.push(format!(
            "MATCH (a)-->(b)-[:R]->(c) WHERE id(a) = {}",
            rng.below(12)
        )),
        6 => parts.push("UNWIND ['A', 'B', 'A'] AS l MATCH (a)-[:R]->(b:$(l))".to_owned()),
        7 => parts.push(
            "UNWIND [['R'], ['S', 'R'], []] AS t MATCH (a:$any(['A', 'B']))-[:$any(t)]->(b)"
                .to_owned(),
        ),
        _ => parts.push("MATCH (a:B) MATCH (b) WHERE b.k = a.k + 1".to_owned()),
    }
    if rng.below(2) == 0 {
        let joiner = if parts[0].contains("WHERE") {
            "AND"
        } else {
            "WHERE"
        };
        parts.push(format!("{joiner} ({})", rng.pick(CONDITIONS)));
    }
    for _ in 0..rng.below(3) {
        let middle = match rng.below(8) {
            0 => "WITH a, b".to_owned(),
            1 => "WITH DISTINCT a, b".to_owned(),
            2 => "UNWIND [1, 2] AS x WITH a, b".to_owned(),
            3 => format!("WITH a, b WHERE {}", rng.pick(CONDITIONS)),
            4 => format!("WITH a, b ORDER BY a.k DESC, b.k LIMIT {}", rng.below(8)),
            5 => "OPTIONAL MATCH (b)-[:S]->(c) WITH a, b".to_owned(),
            6 => format!(
                "WITH a, b LIMIT {} WHERE {}",
                rng.below(10),
                rng.pick(CONDITIONS)
            ),
            _ => format!("WITH a, b SKIP {} LIMIT {}", rng.below(3), rng.below(10)),
        };
        parts.push(middle);
    }
    if rng.below(3) == 0 {
        parts.push(format!("RETURN {}", rng.pick(AGGREGATES)));
        return parts.join(" ");
    }
    let distinct = if rng.below(4) == 0 { "DISTINCT " } else { "" };
    parts.push(format!("RETURN {distinct}{}", rng.pick(ITEMS)));
    if distinct.is_empty() && rng.below(3) == 0 {
        parts.push("ORDER BY a.k, b.k DESC".to_owned());
    }
    if rng.below(3) == 0 {
        parts.push(format!("SKIP {}", rng.below(4)));
    }
    if rng.below(4) != 0 {
        parts.push(format!("LIMIT {}", rng.below(12)));
    }
    parts.join(" ")
}

#[test]
fn streamed_queries_match_clauses_applied_in_turn() {
    let mut rng = Rng(test_scale::seed());
    let (mut found, mut failed) = (0, 0);
    for _ in 0..test_scale::cases(12) {
        let writes = graph_writes(&mut rng);
        let serial = build(&writes, OpenOptions::new().threads(1));
        let split = build(&writes, OpenOptions::new().threads(4).parallel_threshold(2));
        for _ in 0..30 {
            let text = query(&mut rng);
            let (in_turn, _) = counted(true, || serial.execute(&text, &none()));
            let (streamed, _) = counted(false, || serial.execute(&text, &none()));
            let (parallel, _) = counted(false, || split.execute(&text, &none()));
            if matches!(
                in_turn,
                Err(ErrorKind::Syntax(_) | ErrorKind::UndefinedVariable)
            ) {
                panic!("{text} does not bind: {in_turn:?}");
            }
            assert_eq!(streamed, in_turn, "{text}\n{writes:#?}");
            assert_eq!(
                one_at_a_time(&serial, &text),
                in_turn,
                "{text} one row at a time\n{writes:#?}"
            );
            match &in_turn {
                Ok(_) => found += 1,
                Err(_) => failed += 1,
            }
            assert_eq!(parallel, in_turn, "{text} split\n{writes:#?}");
        }
    }
    assert!(
        found > 0 && failed > 0,
        "{found} queries found rows, {failed} failed"
    );
}

#[test]
fn streamed_writes_match_clauses_applied_in_turn() {
    let mut rng = Rng(test_scale::seed());
    let writes_around_limits = [
        "MATCH (a)-[:R]->(b) WITH a, b LIMIT $n SET a.t = coalesce(a.t, 0) + 1 RETURN count(*)",
        "MATCH (a)-[:R]->(b) SET a.t = coalesce(a.t, 0) + 1 WITH a, b RETURN a.k, a.t LIMIT $n",
        "MATCH (a) SET a.t = a.k WITH a MATCH (a)-[:R]->(b) RETURN b.k, b.t LIMIT $n",
        "MATCH (a)-[:R]->(b) DETACH DELETE b WITH a RETURN a.k LIMIT $n",
        "MATCH (a)-[:R]->(b) DELETE b WITH a, b RETURN b.k LIMIT $n",
        "UNWIND range(1, 5) AS i CREATE (c {k: 100 + i}) WITH c MATCH (a) RETURN a.k LIMIT $n",
    ];
    for _ in 0..test_scale::cases(8) {
        let writes = graph_writes(&mut rng);
        for text in writes_around_limits {
            let parameters = Parameters::new().with("n", rng.below(6) as i64);
            let mut outcomes = Vec::new();
            for batch in [true, false] {
                let db = build(&writes, OpenOptions::new().threads(1));
                let (rows, _) = counted(batch, || db.execute(text, &parameters));
                let graph = outcome(db.execute(
                    "MATCH (n) OPTIONAL MATCH (n)-[r]->(m) RETURN n.k, n.t, m.k ORDER BY n.k, m.k",
                    &none(),
                ));
                outcomes.push((rows, graph));
            }
            assert_eq!(outcomes[1], outcomes[0], "{text} {parameters:?}");
        }
    }
}

fn chain(edges: i64) -> Database {
    let db = Database::in_memory().unwrap();
    db.execute(
        &format!(
            "UNWIND range(0, {edges}) AS i CREATE (:N {{k: i}}) WITH count(*) AS one \
             MATCH (n:N) WITH n ORDER BY n.k WITH collect(n) AS ns \
             UNWIND range(0, size(ns) - 2) AS i WITH ns[i] AS a, ns[i + 1] AS b \
             CREATE (a)-[:R]->(b)"
        ),
        &none(),
    )
    .unwrap();
    db
}

fn matches_produced(db: &Database, text: &str) -> (usize, usize) {
    let (in_turn, all) = counted(true, || db.execute(text, &none()));
    let (streamed, read) = counted(false, || db.execute(text, &none()));
    assert_eq!(streamed, in_turn, "{text}");
    (read, all)
}

#[test]
fn a_limit_stops_the_match_once_it_has_its_rows() {
    let db = chain(500);
    for (text, most) in [
        ("MATCH (a)-[:R]->(b) RETURN a, b LIMIT 3", 3),
        ("MATCH (a)-[:R]->(b)-[:R]->(c) RETURN a.k, c.k LIMIT 10", 10),
        (
            "MATCH (a)-[:R]->(b) WHERE b.k > 100 RETURN a.k SKIP 5 LIMIT 5",
            110,
        ),
        ("MATCH (a)-[:R]->(b) RETURN DISTINCT a LIMIT 3", 3),
        ("MATCH (a)-[:R]->(b) WITH a, b LIMIT 4 RETURN a.k, b.k", 4),
        ("MATCH (a:N) MATCH (a)-[:R]->(b) RETURN b.k LIMIT 2", 4),
        (
            "MATCH (a:N) OPTIONAL MATCH (a)<-[:R]-(b) RETURN a.k, b.k LIMIT 2",
            4,
        ),
        ("MATCH (a)-[:R]->(b) RETURN a.k LIMIT 0", 1),
    ] {
        let (read, all) = matches_produced(&db, text);
        assert!(
            read <= most,
            "{text} produced {read} matches, more than {most}"
        );
        assert!(all > 100, "{text} produced only {all} matches in turn");
    }
}

#[test]
fn a_statement_reads_only_the_matches_of_the_rows_it_gives() {
    let db = chain(500);
    let tx = db.begin_read().unwrap();
    for text in [
        "MATCH (a)-[:R]->(b) RETURN a.k, b.k",
        "MATCH (a:N) RETURN a.k",
        "MATCH (a:N) MATCH (a)-[:R]->(b)-[:R]->(c) RETURN c.k",
    ] {
        let mut statement = tx.prepare(text, &none()).unwrap();
        let before = PRODUCED.with(Cell::get);
        let rows = statement.rows().take(5).map(Result::unwrap).count();
        let read = PRODUCED.with(Cell::get) - before;
        assert_eq!(rows, 5, "{text}");
        assert!(read <= 15, "{text} read {read} matches for 5 rows");
    }
}

#[test]
fn a_statement_projects_only_the_neighbours_of_a_hub_it_gives() {
    let db = OpenOptions::new().threads(1).in_memory().unwrap();
    db.execute(
        "INSERT (h:Hub {id: 0}) WITH h UNWIND range(1, 500) AS n INSERT (h)-[:R]->(:N {k: n})",
        &none(),
    )
    .unwrap();
    db.create_property_index("hub", crate::IndexTarget::Label("Hub"), "id")
        .unwrap();
    let tx = db.begin_read().unwrap();
    let mut statement = tx
        .prepare("MATCH (h:Hub {id: 0})-[:R]->(b) RETURN b.k", &none())
        .unwrap();
    let before = PROJECTED.with(Cell::get);
    let rows = statement.rows().take(3).map(Result::unwrap).count();
    let projected = PROJECTED.with(Cell::get) - before;
    assert_eq!(rows, 3);
    assert_eq!(projected, 3, "projected {projected} matches for 3 rows");
}

#[test]
fn a_limit_stops_a_long_run_of_clauses_once_it_has_its_rows() {
    let db = chain(500);
    let withs = " WITH a, b WHERE b.k >= 0".repeat(200);
    let passed = " WITH b".repeat(200);
    for (text, most) in [
        (format!("MATCH (a)-[:R]->(b){withs} RETURN a.k LIMIT 3"), 3),
        (
            format!("MATCH (a)-[:R]->(b){passed} MATCH (b)-[:R]->(c) RETURN c.k LIMIT 2"),
            4,
        ),
        (
            format!("RETURN EXISTS {{ MATCH (a)-[:R]->(b){withs} RETURN a }} AS found"),
            1,
        ),
    ] {
        let (read, all) = matches_produced(&db, &text);
        assert!(
            read <= most,
            "{} produced {read} matches, more than {most}",
            &text[..80]
        );
        assert!(
            all > 100,
            "{} produced only {all} matches in turn",
            &text[..80]
        );
    }
}

#[test]
fn a_limit_reads_every_match_when_a_later_row_could_fail() {
    let db = chain(500);
    for text in [
        "MATCH (a)-[:R]->(b) RETURN 10 / (b.k - 1000) AS q LIMIT 3",
        "MATCH (a)-[:R]->(b) WHERE 10 / (b.k - 1000) < 0 RETURN a.k LIMIT 3",
        "MATCH (a)-[:R]->(b) RETURN a.k + b.k AS s LIMIT 0",
        "MATCH (a)-[:R]->(b) RETURN id(CASE WHEN b.k > 1000 THEN b.k ELSE b END) LIMIT 3",
    ] {
        let (read, all) = matches_produced(&db, text);
        assert_eq!(read, all, "{text}");
    }
    let (error, _) = counted(false, || {
        db.execute(
            "MATCH (a)-[:R]->(b) RETURN 10 / (b.k - 400) AS q LIMIT 3",
            &none(),
        )
    });
    assert_eq!(error, Err(ErrorKind::DivisionByZero));
    let (error, _) = counted(false, || {
        db.execute(
            "MATCH (a)-[:R]->(b) RETURN id(CASE WHEN b.k > 400 THEN b.k ELSE b END) LIMIT 3",
            &none(),
        )
    });
    assert_eq!(error, Err(ErrorKind::InvalidArgumentValue));
}

#[test]
fn an_exists_subquery_stops_at_its_first_row() {
    let db = chain(500);
    for text in [
        "RETURN EXISTS { MATCH (a)-[:R]->(b) RETURN a } AS found",
        "MATCH (n:N {k: 0}) RETURN EXISTS { MATCH (a)-[:R]->(b) WHERE b.k > n.k RETURN b } AS found",
        "MATCH (n:N {k: 0}) RETURN EXISTS { MATCH (a)-[:R]->(b) WITH b AS c WHERE c.k > n.k \
         RETURN c } AS found",
    ] {
        let (read, all) = matches_produced(&db, text);
        assert!(read <= 2, "{text} produced {read} matches");
        assert!(all > 100, "{text} produced only {all} matches in turn");
    }
    let (read, all) = matches_produced(
        &db,
        "RETURN EXISTS { MATCH (a)-[:R]->(b) WHERE 1 / (b.k - 1000) < 0 RETURN a } AS found",
    );
    assert_eq!(read, all);
}

#[test]
fn a_write_before_a_limit_applies_to_every_row() {
    let db = chain(50);
    let mut tx = db.begin_write().unwrap();
    let returned = tx
        .execute(
            "MATCH (a)-[:R]->(b) SET b.seen = true WITH b RETURN b.k LIMIT 1",
            &none(),
        )
        .unwrap();
    assert_eq!(returned.rows().len(), 1);
    let seen = tx
        .execute("MATCH (n) WHERE n.seen RETURN count(*)", &none())
        .unwrap();
    assert_eq!(seen.rows()[0], vec![Value::Integer(50)]);
}

const ORDER_KEYS: &[&str] = &[
    "a.a",
    "a.a DESC, b.k",
    "b.a, a.k DESC",
    "a.b",
    "a.b DESC",
    "b.b ASC NULLS FIRST, a.k",
    "a.k % 3, b.a DESC NULLS LAST",
    "1 / (a.k - 4)",
    "toInteger(a.b), a.k",
    "EXISTS { MATCH (a)-[:S]->() }, b.k",
];

const SORTED_ITEMS: &[&str] = &["a.k, b.k", "a.a AS g, b.k", "a.k / (b.k - 3) AS q", "a, b"];

fn sorted_query(rng: &mut Rng) -> (String, String, usize, Option<usize>) {
    let mut parts = vec![
        match rng.below(3) {
            0 => "MATCH (a)-[:R]->(b)",
            1 => "MATCH (a) OPTIONAL MATCH (a)-[:S]->(b)",
            _ => "UNWIND range(0, 30) AS i MATCH (a {k: i}) MATCH (b) WHERE b.k = a.k % 7",
        }
        .to_owned(),
    ];
    if rng.below(3) == 0 {
        parts.push(format!("WITH a, b WHERE {}", rng.pick(CONDITIONS)));
    }
    let distinct = if rng.below(4) == 0 { "DISTINCT " } else { "" };
    let items = if distinct.is_empty() {
        rng.pick(SORTED_ITEMS)
    } else {
        "a.a AS g, b.a AS h"
    };
    parts.push(format!("RETURN {distinct}{items}"));
    let keys = if distinct.is_empty() {
        rng.pick(ORDER_KEYS)
    } else {
        "g DESC, h"
    };
    parts.push(format!("ORDER BY {keys}"));
    let plain = parts.join(" ");
    let skip = rng.below(4) as usize;
    let limit = (rng.below(4) != 0).then(|| rng.below(12) as usize);
    if skip > 0 {
        parts.push(format!("SKIP {skip}"));
    }
    if let Some(limit) = limit {
        parts.push(format!("LIMIT {limit}"));
    }
    (parts.join(" "), plain, skip, limit)
}

#[test]
fn an_order_by_with_a_limit_keeps_the_rows_and_the_first_error_of_a_full_sort() {
    let mut rng = Rng(test_scale::seed());
    let (mut found, mut failed) = (0, 0);
    for _ in 0..test_scale::cases(12) {
        let writes = graph_writes(&mut rng);
        let serial = build(&writes, OpenOptions::new().threads(1));
        let split = build(&writes, OpenOptions::new().threads(4).parallel_threshold(2));
        for _ in 0..30 {
            let (text, plain, skip, limit) = sorted_query(&mut rng);
            let (in_turn, _) = counted(true, || serial.execute(&text, &none()));
            let (streamed, _) = counted(false, || serial.execute(&text, &none()));
            let (parallel, _) = counted(false, || split.execute(&text, &none()));
            let (sorted, _) = counted(false, || serial.execute(&plain, &none()));
            let sliced = sorted.map(|rows| {
                rows.into_iter()
                    .skip(skip)
                    .take(limit.unwrap_or(usize::MAX))
                    .collect::<Vec<_>>()
            });
            assert_eq!(in_turn, sliced, "{text}\n{writes:#?}");
            assert_eq!(streamed, in_turn, "{text}\n{writes:#?}");
            assert_eq!(parallel, in_turn, "{text} split\n{writes:#?}");
            match &in_turn {
                Ok(_) => found += 1,
                Err(_) => failed += 1,
            }
        }
    }
    assert!(
        found > 0 && failed > 0,
        "{found} queries found rows, {failed} failed"
    );
}

#[test]
fn an_order_by_with_a_limit_raises_an_error_of_its_last_row() {
    let db = chain(500);
    for (text, error) in [
        (
            "MATCH (a)-[:R]->(b) RETURN b.k ORDER BY 1 / (b.k - 480) LIMIT 2",
            ErrorKind::DivisionByZero,
        ),
        (
            "MATCH (a)-[:R]->(b) RETURN b.k ORDER BY CASE b.k WHEN 480 THEN b.k + true END LIMIT 2",
            ErrorKind::TypeMismatch,
        ),
        (
            "MATCH (a)-[:R]->(b) RETURN 1 / (b.k - 480) AS q \
             ORDER BY CASE b.k WHEN 5 THEN b.k + true END LIMIT 2",
            ErrorKind::DivisionByZero,
        ),
        (
            "MATCH (a)-[:R]->(b) WITH b ORDER BY b.k SKIP 1 LIMIT 1 WHERE 1 / (b.k - 2) > 0 \
             RETURN b.k",
            ErrorKind::DivisionByZero,
        ),
    ] {
        let (in_turn, _) = counted(true, || db.execute(text, &none()));
        let (streamed, _) = counted(false, || db.execute(text, &none()));
        assert_eq!(in_turn, Err(error), "{text}");
        assert_eq!(streamed, in_turn, "{text}");
    }
}

#[test]
fn a_limit_stops_early_on_arithmetic_that_cannot_fail() {
    let db = chain(500);
    for (text, most) in [
        (
            "MATCH (a)-[:R]->(b) UNWIND range(1, 2) AS i WITH a, i WHERE i % 2 = 1 \
             RETURN a.k, i LIMIT 3",
            3,
        ),
        (
            "MATCH (a)-[:R]->(b) UNWIND [1, -2, null] AS i \
             RETURN i ^ 2, i * 1.5, i / 2, i / 2.0, i % -3, +i, -(i * 1.0), i - 0.5, $f * i, i % $n \
             LIMIT 3",
            1,
        ),
        (
            "MATCH (a)-[:R]->(b) WITH count(*) AS c MATCH (x)-[:R]->(y) WHERE c % 2 = 0 \
             RETURN y.k LIMIT 2",
            503,
        ),
    ] {
        let parameters = Parameters::new().with("f", 0.5).with("n", 7);
        let (in_turn, all) = counted(true, || db.execute(text, &parameters));
        let (streamed, read) = counted(false, || db.execute(text, &parameters));
        assert_eq!(streamed, in_turn, "{text}");
        assert!(
            read <= most,
            "{text} produced {read} matches, more than {most}"
        );
        assert!(all > 400, "{text} produced only {all} matches in turn");
    }
}

#[test]
fn arithmetic_that_could_fail_on_a_later_row_raises_its_error_under_a_limit() {
    let db = chain(500);
    db.execute(
        "MATCH (n:N) SET n.s = CASE n.k WHEN 450 THEN 'x' ELSE n.k END",
        &none(),
    )
    .unwrap();
    let grouped = "MATCH (a)-[:R]->(b) UNWIND range(coalesce(b.m, b.k), coalesce(b.m, b.k)) AS i \
                   WITH i, b.s AS s, count(*) AS c";
    for (late, expr, error) in [
        (i64::MIN, "i / -1", ErrorKind::IntegerOverflow),
        (i64::MIN, "-i", ErrorKind::IntegerOverflow),
        (i64::MIN, "i - 1", ErrorKind::IntegerOverflow),
        (i64::MAX, "i + 1", ErrorKind::IntegerOverflow),
        (1 << 62, "i * 2", ErrorKind::IntegerOverflow),
        (1 << 62, "2 * i", ErrorKind::IntegerOverflow),
        (0, "7 % i", ErrorKind::DivisionByZero),
        (0, "7 / i", ErrorKind::DivisionByZero),
        (0, "s % 7", ErrorKind::TypeMismatch),
        (0, "i - s", ErrorKind::TypeMismatch),
    ] {
        db.execute(
            "MATCH (n:N {k: 450}) SET n.m = $late",
            &Parameters::new().with("late", late),
        )
        .unwrap();
        for text in [
            format!("{grouped} RETURN {expr} AS q LIMIT 3"),
            format!("{grouped} WITH i, s WHERE {expr} <> 3 RETURN i LIMIT 3"),
            format!("{grouped} WITH i, s ORDER BY c, i DESC LIMIT 1000 RETURN {expr} AS q LIMIT 3"),
        ] {
            let (in_turn, _) = counted(true, || db.execute(&text, &none()));
            let (streamed, _) = counted(false, || db.execute(&text, &none()));
            assert_eq!(in_turn, Err(error), "{text} with {late}");
            assert_eq!(streamed, in_turn, "{text} with {late}");
        }
    }
    let text = format!("{grouped} RETURN i % $zero AS q LIMIT 3");
    let parameters = Parameters::new().with("zero", 0);
    assert_eq!(
        counted(false, || db.execute(&text, &parameters)).0,
        Err(ErrorKind::DivisionByZero)
    );
}

#[test]
fn arithmetic_with_a_fixed_operand_that_fails_raises_its_error_under_a_limit() {
    let db = chain(500);
    let parameters = Parameters::new().with("zero", 0).with("text", "x");
    for (expr, error) in [
        ("j % 0", ErrorKind::DivisionByZero),
        ("j / 0", ErrorKind::DivisionByZero),
        ("j % $zero", ErrorKind::DivisionByZero),
        ("j / -0", ErrorKind::DivisionByZero),
        ("j - 'x'", ErrorKind::TypeMismatch),
        ("j * $text", ErrorKind::TypeMismatch),
        ("'x' % j", ErrorKind::TypeMismatch),
        ("-j - 'x'", ErrorKind::TypeMismatch),
    ] {
        let text = format!("MATCH (a)-[:R]->(b) UNWIND [null, 1] AS j RETURN {expr} AS q LIMIT 1");
        let (in_turn, _) = counted(true, || db.execute(&text, &parameters));
        let (streamed, _) = counted(false, || db.execute(&text, &parameters));
        assert_eq!(in_turn, Err(error), "{text}");
        assert_eq!(streamed, in_turn, "{text}");
    }
}

#[test]
fn a_sort_raises_its_first_key_error_and_not_a_later_one() {
    let db = chain(2);
    let text = "UNWIND [1, 2, 3] AS i RETURN i \
                ORDER BY CASE i WHEN 2 THEN 1 / (i - 2) WHEN 3 THEN $s - 1 ELSE i END LIMIT 1";
    let parameters = Parameters::new().with("s", "x");
    let (in_turn, _) = counted(true, || db.execute(text, &parameters));
    let (streamed, _) = counted(false, || db.execute(text, &parameters));
    assert_eq!(in_turn, Err(ErrorKind::DivisionByZero));
    assert_eq!(streamed, in_turn);
}

#[test]
fn a_variable_counts_as_an_integer_only_when_every_value_it_takes_is_one() {
    let db = chain(500);
    db.execute("MATCH (n:N) SET n.i = n.k, n.s = 'x'", &none())
        .unwrap();
    for text in [
        "MATCH (n:N) UNWIND [n.i, n.s] AS x RETURN x / 2 LIMIT 1",
        "UNWIND [1, 'a'] AS v WITH v, min(v) AS c RETURN c / 2 LIMIT 1",
        "UNWIND [1, 'a'] AS v WITH v, max(v) AS c RETURN c % 2 LIMIT 1",
        "UNWIND [1, 'a'] AS v WITH v, collect(v) AS c RETURN c / 2 LIMIT 1",
    ] {
        let (in_turn, _) = counted(true, || db.execute(text, &none()));
        let (streamed, _) = counted(false, || db.execute(text, &none()));
        assert_eq!(in_turn, Err(ErrorKind::TypeMismatch), "{text}");
        assert_eq!(streamed, in_turn, "{text}");
    }
}

#[test]
fn a_budget_on_held_rows_changes_no_outcome_of_a_query_that_stays_within_it() {
    let mut rng = Rng(test_scale::seed());
    let (mut within, mut exceeded) = (0, 0);
    for _ in 0..test_scale::cases(8) {
        let writes = graph_writes(&mut rng);
        let free = build(&writes, OpenOptions::new().threads(1));
        let budget = [12 << 10, 48 << 10, 192 << 10][rng.below(3) as usize];
        let serial = build(
            &writes,
            OpenOptions::new().threads(1).max_query_bytes(budget),
        );
        let split = build(
            &writes,
            OpenOptions::new()
                .threads(4)
                .parallel_threshold(2)
                .max_query_bytes(budget),
        );
        for _ in 0..30 {
            let text = query(&mut rng);
            let (unbounded, _) = counted(true, || free.execute(&text, &none()));
            let (in_turn, _) = counted(true, || serial.execute(&text, &none()));
            let (streamed, _) = counted(false, || serial.execute(&text, &none()));
            let (parallel, _) = counted(false, || split.execute(&text, &none()));
            if parallel == Err(ErrorKind::QueryMemoryExceeded) {
                assert_eq!(
                    streamed, parallel,
                    "{text} split under {budget}\n{writes:#?}"
                );
            }
            for bounded in [&in_turn, &streamed, &parallel] {
                match bounded {
                    Err(ErrorKind::QueryMemoryExceeded) => exceeded += 1,
                    _ => {
                        within += 1;
                        assert_eq!(bounded, &unbounded, "{text} under {budget}\n{writes:#?}");
                    }
                }
            }
        }
    }
    assert!(
        within > 0 && exceeded > 0,
        "{within} runs stayed within their budget, {exceeded} passed it"
    );
}

fn graph_of(db: &Database) -> Outcome {
    outcome(db.execute(
        "MATCH (n) OPTIONAL MATCH (n)-[r]->(m) RETURN n.k, n.t, labels(n), type(r), m.k \
         ORDER BY n.k, m.k, type(r)",
        &none(),
    ))
}

#[test]
fn a_query_stopped_at_any_step_fails_as_interrupted_and_leaves_the_graph_as_it_was() {
    let mut rng = Rng(test_scale::seed());
    let writes_to_stop = [
        "MATCH (a)-[:R]->(b) SET a.t = coalesce(a.t, 0) + 1 RETURN count(*)",
        "UNWIND range(1, 200) AS i CREATE (:X {k: 1000 + i}) WITH count(*) AS c MATCH (a) RETURN c, count(a)",
        "MATCH (a)-[:S]->(b) DETACH DELETE b",
    ];
    let (mut stopped, mut finished) = (0, 0);
    for _ in 0..test_scale::cases(4) {
        let writes = graph_writes(&mut rng);
        for threads in [1, 4] {
            let options = || OpenOptions::new().threads(threads).parallel_threshold(2);
            let reader = build(&writes, options());
            for round in 0..24 {
                let reads = round % 4 != 3;
                let text = match reads {
                    true => query(&mut rng),
                    false => writes_to_stop[rng.below(3) as usize].to_owned(),
                };
                let fresh;
                let (db, expected) = if reads {
                    (&reader, outcome(reader.execute(&text, &none())))
                } else {
                    let copy = build(&writes, options());
                    fresh = build(&writes, options());
                    (&fresh, outcome(copy.execute(&text, &none())))
                };
                let before = graph_of(db);
                db.interrupt_after(Some(rng.below(3000) as i64));
                let got = outcome(db.execute(&text, &none()));
                db.interrupt_after(None);
                match got {
                    Err(ErrorKind::QueryInterrupted) => {
                        stopped += 1;
                        assert_eq!(graph_of(db), before, "{text} on {threads} threads");
                    }
                    got => {
                        finished += 1;
                        assert_eq!(got, expected, "{text} on {threads} threads");
                    }
                }
                db.check().unwrap();
            }
        }
    }
    assert!(
        stopped > 0 && finished > 0,
        "{stopped} queries stopped, {finished} finished"
    );
}

#[test]
fn a_scan_projected_by_a_later_clause_streams_into_a_limit_or_an_aggregate() {
    let nodes = 2_000;
    for options in [
        OpenOptions::new().threads(1),
        OpenOptions::new().threads(4).parallel_threshold(2),
    ] {
        let db = options.max_query_bytes(64 << 10).in_memory().unwrap();
        for start in (1..=nodes).step_by(100) {
            db.execute(
                "UNWIND range($start, $start + 99) AS i INSERT (:N {i: i})",
                &Parameters::from([("start", start)]),
            )
            .unwrap();
        }
        for (text, expected) in [
            ("MATCH (n:N) WITH n RETURN count(*)", Value::Integer(nodes)),
            ("MATCH (n:N) WITH n RETURN n.i LIMIT 1", Value::Integer(1)),
            (
                "MATCH (n:N) WITH n.i AS i WITH i RETURN sum(i)",
                Value::Integer(nodes * (nodes + 1) / 2),
            ),
            (
                "MATCH (n:N) WITH n WHERE n.i > 0 RETURN count(*)",
                Value::Integer(nodes),
            ),
        ] {
            let result = db.execute(text, &none()).unwrap_or_else(|error| {
                panic!("{text}: {error}");
            });
            assert_eq!(result.rows(), [vec![expected]], "{text}");
        }
    }
}

#[test]
fn a_projected_seek_that_fails_raises_the_error_applying_the_clauses_in_turn_raises() {
    let db = build(
        &[
            "CREATE (a {k: 0}), (a)-[:R]->({k: 3}), (a)-[:R]->({k: 'x'})".to_owned(),
            "MATCH (a {k: 0}) CREATE (a)-[:R]->({k: 5})".to_owned(),
        ],
        OpenOptions::new().threads(1),
    );
    let text = "MATCH (a)-[:R]->(b) WHERE id(a) = 0 AND b.k - 1 > 0 RETURN 6 / (b.k - 3) AS q";
    let (in_turn, _) = counted(true, || db.execute(text, &none()));
    let (finished, _) = counted(false, || db.execute(text, &none()));
    assert!(in_turn.is_err(), "{in_turn:?}");
    assert_eq!(finished, in_turn);
    let text = "MATCH (a)-[:R]->(b) WHERE id(a) = 0 AND b.k <> 'x' RETURN b.k, 6 / (b.k - 1) AS q";
    let (in_turn, _) = counted(true, || db.execute(text, &none()));
    let before = PROJECTED.with(Cell::get);
    let (finished, _) = counted(false, || db.execute(text, &none()));
    assert!(in_turn.is_ok(), "{in_turn:?}");
    assert_eq!(finished, in_turn);
    assert_eq!(
        PROJECTED.with(Cell::get) - before,
        2,
        "each match is projected in place"
    );
}

#[test]
fn a_projected_seek_counts_the_values_it_keeps_against_the_budget() {
    let db = OpenOptions::new()
        .threads(1)
        .max_query_bytes(64 << 10)
        .in_memory()
        .unwrap();
    db.execute(
        "CREATE (a {k: 0}) WITH a UNWIND range(1, 40) AS i CREATE (a)-[:R]->({s: toString(i)})",
        &none(),
    )
    .unwrap();
    let text = "MATCH (a)-[:R]->(b) WHERE id(a) = 0 RETURN b.s + $pad AS s";
    let small = Parameters::new().with("pad", "x".repeat(10));
    let large = Parameters::new().with("pad", "x".repeat(4 << 10));
    let before = PROJECTED.with(Cell::get);
    let (fits, _) = counted(false, || db.execute(text, &small));
    assert_eq!(fits.map(|rows| rows.len()), Ok(40));
    assert!(
        PROJECTED.with(Cell::get) > before,
        "the seek is projected in place"
    );
    let (held, _) = counted(false, || db.execute(text, &large));
    let (in_turn, _) = counted(true, || db.execute(text, &large));
    assert_eq!(held, Err(ErrorKind::QueryMemoryExceeded));
    assert_eq!(held, in_turn);
}

#[test]
fn an_aggregate_right_after_a_match_raises_the_error_the_match_raises_on_a_later_row() {
    let writes = [
        "UNWIND range(0, 30) AS i CREATE (n {k: i, a: i % 5})".to_owned(),
        "MATCH (n) WHERE n.k % 2 = 1 SET n:B".to_owned(),
        "MATCH (a), (b) WHERE b.k = a.k + 1 CREATE (a)-[:R]->(b)".to_owned(),
    ];
    let serial = build(&writes, OpenOptions::new().threads(1));
    let split = build(&writes, OpenOptions::new().threads(4).parallel_threshold(2));
    let fails = "id(CASE WHEN a.k > 6 THEN a.k ELSE a END) >= 0";
    let late = format!("b.k = a.k + 1 AND {fails}");
    for text in [
        format!("MATCH (a:B) MATCH (b) WHERE {late} RETURN a.a AS g, max(a.k / (b.k - 2))"),
        format!("MATCH (a:B), (b) WHERE {late} RETURN collect(a.k / (b.k - 2))"),
        format!("MATCH (a:B)-->(b) WHERE {fails} RETURN sum(1 / (a.k - 1))"),
    ] {
        for (batch, db) in [(true, &serial), (false, &serial), (false, &split)] {
            let (outcome, _) = counted(batch, || db.execute(&text, &none()));
            assert_eq!(outcome, Err(ErrorKind::InvalidArgumentValue), "{text}");
        }
    }
}

#[test]
fn a_far_label_that_reads_the_row_is_tested_again_for_each_row() {
    let writes = ["CREATE (x:X)-[:R]->(:A), (x)-[:R]->(:A), (x)-[:R]->(:B)".to_owned()];
    let serial = build(&writes, OpenOptions::new().threads(1));
    for text in [
        "UNWIND ['A', 'B'] AS l MATCH (x:X)-->(y:$(l)) RETURN l, count(*)",
        "UNWIND ['B', 'A'] AS l MATCH (x:X)-[:$(['R'])]->(y:$(l)) RETURN l, count(*)",
    ] {
        let (streamed, _) = counted(false, || serial.execute(text, &none()));
        let (in_turn, _) = counted(true, || serial.execute(text, &none()));
        assert_eq!(in_turn, streamed, "{text}");
        let mut counts = streamed.unwrap();
        counts.sort();
        assert_eq!(
            counts,
            [
                format!("{:?}", [Value::from("A"), Value::Integer(2)]),
                format!("{:?}", [Value::from("B"), Value::Integer(1)]),
            ],
            "{text}"
        );
    }
}

#[test]
fn a_redone_run_holds_no_more_than_applying_its_clauses_in_turn() {
    let queries = [
        "CALL { UNWIND range(0, 9) AS i RETURN i AS r UNION ALL MATCH (a) RETURN a.k AS r } \
         RETURN r.k AS z LIMIT 2",
    ];
    let grouped = "UNWIND range(0, 30) AS u MATCH (a) WHERE u = 1 / (a.k - 3) \
                   RETURN u, count(*) AS c";
    let apart = "UNWIND range(0, 30) AS u MATCH (a) WHERE u = 1 / (a.k - 3) \
                 WITH * RETURN u, count(*) AS c";
    for (nodes, budget) in [(5, 6000), (20, 11500), (40, 18500)] {
        for budget in (budget - 4000..budget + 30000).step_by(200) {
            let db = OpenOptions::new()
                .max_query_bytes(budget)
                .in_memory()
                .unwrap();
            db.execute(
                &format!("UNWIND range(0, {}) AS i CREATE (n {{k: i}})", nodes - 1),
                &none(),
            )
            .unwrap();
            for query in queries {
                let streamed = outcome(db.execute(query, &none()));
                let turn = in_turn(|| outcome(db.execute(query, &none())));
                assert!(
                    streamed == turn || turn == Err(ErrorKind::QueryMemoryExceeded),
                    "{nodes} nodes, {budget} bytes, {query}: {streamed:?} vs {turn:?}"
                );
            }
            let folded = in_turn(|| outcome(db.execute(grouped, &none())));
            let alone = in_turn(|| outcome(db.execute(apart, &none())));
            assert!(
                folded == alone || alone == Err(ErrorKind::QueryMemoryExceeded),
                "{nodes} nodes, {budget} bytes: {folded:?} vs {alone:?}"
            );
        }
    }
}
