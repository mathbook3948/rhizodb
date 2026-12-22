//! Checks that every way a query gathers rows counts them toward its budget as it keeps them:
//! a query that would hold more than it may fails before its heap grows far past the budget,
//! which a counting allocator for this test binary alone reports, and a query that fits gives
//! the rows it gives under the default budget.

#[path = "support/heap.rs"]
mod heap;

use std::sync::Mutex;
use std::sync::PoisonError;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::Value;

#[global_allocator]
static ALLOCATOR: heap::Counting = heap::Counting;

// Held by each test while it measures, since the counts are for the whole process.
static MEASURING: Mutex<()> = Mutex::new(());

const BUDGET: usize = 1 << 20;

// A query stopped as it passes its budget has held the budget, the rows of one clause's input,
// and what its transaction wrote so far, which stays far below this.
const ROOM: usize = 16 * BUDGET;

fn none() -> Parameters {
    Parameters::new()
}

fn graph(options: OpenOptions) -> Database {
    let db = options.in_memory().unwrap();
    for text in [
        "UNWIND range(1, 1000) AS i CREATE (:M {i: i})",
        "CREATE (:Hub)",
        "MATCH (h:Hub), (m:M) WHERE m.i <= 500 CREATE (h)-[:H]->(m)",
    ] {
        db.execute(text, &none()).unwrap();
    }
    db
}

fn count(db: &Database, text: &str) -> Value {
    db.execute(text, &none()).unwrap().rows()[0][0].clone()
}

fn fails_before_its_heap_grows(db: &Database, text: &str) {
    let (held, result) = heap::peak_growth(|| db.execute(text, &none()).map(drop));
    assert_eq!(
        result.map_err(|error| error.kind()),
        Err(ErrorKind::QueryMemoryExceeded),
        "{text}"
    );
    assert!(
        (held as usize) <= ROOM,
        "{text} held {held} bytes before it failed under a budget of {BUDGET}"
    );
}

#[test]
fn a_scan_counts_each_row_it_keeps_before_it_keeps_the_next() {
    let _measuring = MEASURING.lock().unwrap_or_else(PoisonError::into_inner);
    for threads in [1, 4] {
        let db = graph(OpenOptions::new().threads(threads).max_query_bytes(BUDGET));
        for text in [
            "UNWIND range(1, 2000) AS x MATCH (m:M) RETURN x, m",
            "UNWIND range(1, 2000) AS x MATCH (m:M) RETURN x, m.i",
            "UNWIND range(1, 2000) AS x MATCH (m:M) RETURN x, m ORDER BY m.i",
            "UNWIND range(1, 2000) AS x MATCH (m:M) RETURN DISTINCT x, m",
            "UNWIND range(1, 2000) AS x MATCH (m:M) RETURN DISTINCT x, m.i ORDER BY m.i LIMIT 5",
            "MATCH (a:M), (m:M) RETURN DISTINCT a.i, m.i ORDER BY m.i LIMIT 5",
            "UNWIND range(1, 2000) AS x MATCH (m:M) WHERE m.i > 0 RETURN x, m SKIP 10",
            "UNWIND range(1, 2000) AS x MATCH (m:M) WITH x, m RETURN x, m",
            "UNWIND range(1, 2000) AS x MATCH (m:M) UNWIND [1] AS y RETURN x, m, y",
            "UNWIND range(1, 2000) AS x MATCH (m:M) MATCH (n:M {i: 1}) RETURN x, m, n",
            "UNWIND range(1, 2000) AS x MATCH (m) RETURN x, m",
            "MATCH (a:M) MATCH (b:M) RETURN a, b",
            "MATCH (a:M) WITH a MATCH (b:M) RETURN a, b",
            "UNWIND range(1, 2000) AS x MATCH (m:M) RETURN x, m \
             UNION ALL UNWIND range(1, 2000) AS x MATCH (m:M) RETURN x, m",
            "UNWIND range(1, 2000) AS x MATCH (m:M) SET m.t = 1",
            "UNWIND range(1, 2000) AS x MATCH (m:M) WITH x, m SET m.t = 1",
            "UNWIND range(1, 2000) AS x MATCH (m:M) DELETE m",
            "UNWIND range(1, 2000) AS x MATCH (m:M) CREATE (:Q) RETURN count(*)",
            "UNWIND range(1, 2000) AS x MATCH (m:M) \
             CALL (m) { SET m.t = 1 } IN TRANSACTIONS OF 1000 ROWS RETURN count(*)",
        ] {
            fails_before_its_heap_grows(&db, text);
        }
        assert_eq!(count(&db, "MATCH (q:Q) RETURN count(q)"), Value::Integer(0));
        assert_eq!(
            count(&db, "MATCH (m:M) WHERE m.t IS NULL RETURN count(m)"),
            Value::Integer(1000)
        );
    }
}

#[test]
fn an_updating_clause_counts_each_row_it_gives_toward_the_budget_of_its_statement() {
    let _measuring = MEASURING.lock().unwrap_or_else(PoisonError::into_inner);
    let db = graph(OpenOptions::new().max_query_bytes(BUDGET));
    for text in [
        "UNWIND range(1, 2000) AS x MERGE (m:M) SET m.t = 1",
        "UNWIND range(1, 2000) AS x MERGE (m:M) ON MATCH SET m.t = 1 RETURN count(*)",
        "UNWIND range(1, 2000) AS x CALL (x) { MATCH (m:M) SET m.t = x RETURN m } FINISH",
        "UNWIND range(1, 2000) AS x CALL (x) { MATCH (m:M) SET m.t = x RETURN m } \
         RETURN count(*)",
        "UNWIND range(1, 2000) AS x CALL { MATCH (m:M) SET m.t = 1 RETURN m } RETURN count(*)",
        "MATCH (a:M) CALL (a) { MATCH (m:M) SET m.t = 1 RETURN m } SET a.t = 2",
        "MATCH (h:Hub) UNWIND range(1, 3000) AS x \
         CALL (h) { MATCH (h)-[:H]->(m) SET m.t = 1 RETURN m } FINISH",
        "UNWIND range(1, 2000) AS x \
         CALL (x) { MATCH (m:M) SET m.t = 1 RETURN m AS q } IN TRANSACTIONS OF 10 ROWS \
         RETURN count(*)",
        "WITH 1 AS a, 2 AS b, 3 AS c, 4 AS d, 5 AS e, 6 AS f, 7 AS g, 8 AS h, 9 AS j, 10 AS k \
         UNWIND [i IN range(0, 5000) | i % 1000] AS i MATCH (n) WHERE id(n) = i \
         CREATE (n)-[:Z]->(:Q) RETURN count(*)",
    ] {
        fails_before_its_heap_grows(&db, text);
    }
    assert_eq!(count(&db, "MATCH (q:Q) RETURN count(q)"), Value::Integer(0));
}

#[test]
fn the_records_a_delete_keeps_to_return_count_toward_the_budget() {
    let _measuring = MEASURING.lock().unwrap_or_else(PoisonError::into_inner);
    let db = graph(OpenOptions::new().max_query_bytes(BUDGET));
    let text = Parameters::new().with("s", Value::String("x".repeat(20_000)));
    for _ in 0..4 {
        db.execute("UNWIND range(1, 50) AS i CREATE (:Big {s: $s})", &text)
            .unwrap();
    }
    db.execute(
        "MATCH (a:Big) WITH a LIMIT 100 CREATE (a)-[:B {s: $s}]->(:End)",
        &text,
    )
    .unwrap();
    fails_before_its_heap_grows(&db, "MATCH (n:Big) DETACH DELETE n RETURN count(n)");
    fails_before_its_heap_grows(&db, "MATCH (:Big)-[r:B]->() DELETE r RETURN count(r)");
    assert_eq!(
        count(&db, "MATCH (n:Big) RETURN count(n)"),
        Value::Integer(200)
    );
    fails_before_its_heap_grows(
        &db,
        "MATCH (n:Big) CALL (n) { DETACH DELETE n RETURN 1 AS one } IN TRANSACTIONS OF 20 ROWS \
         RETURN count(n)",
    );
    let left = match count(&db, "MATCH (n:Big) RETURN count(n)") {
        Value::Integer(left) => left,
        other => panic!("expected a count, got {other:?}"),
    };
    assert!(
        (100..200).contains(&left),
        "the batches that committed before the budget was passed stay deleted, and {left} of \
         200 nodes are left"
    );
    assert_eq!(
        count(
            &db,
            "MATCH (n:Big) WITH n LIMIT 20 DETACH DELETE n RETURN count(n)"
        ),
        Value::Integer(20)
    );
    assert_eq!(
        count(&db, "MATCH (n:Big) DETACH DELETE n RETURN count(*)"),
        Value::Integer(left - 20),
        "a delete that returns none of what it deleted keeps no record"
    );
}

#[test]
fn the_relationships_a_detach_delete_gathers_count_toward_the_budget() {
    let _measuring = MEASURING.lock().unwrap_or_else(PoisonError::into_inner);
    let budget = 64 << 10;
    let db = OpenOptions::new()
        .max_query_bytes(budget)
        .in_memory()
        .unwrap();
    db.execute("CREATE (:Hub {k: 1}), (:Hub {k: 2})", &none())
        .unwrap();
    for (hub, batches) in [(1, 50), (2, 5)] {
        for _ in 0..batches {
            db.execute(
                "MATCH (h:Hub {k: $k}) UNWIND range(1, 200) AS i CREATE (h)-[:T]->(:Leaf)",
                &Parameters::new().with("k", hub),
            )
            .unwrap();
        }
    }
    let error = db
        .execute("MATCH (h:Hub {k: 1}) DETACH DELETE h", &none())
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::QueryMemoryExceeded);
    assert_eq!(
        count(&db, "MATCH (:Hub {k: 1})-[r]->() RETURN count(r)"),
        Value::Integer(10_000)
    );
    db.execute("MATCH (h:Hub {k: 2}) DETACH DELETE h", &none())
        .unwrap();
    assert_eq!(
        count(&db, "MATCH (h:Hub) RETURN count(h)"),
        Value::Integer(1)
    );
}

#[test]
fn a_collect_subquery_stops_gathering_once_its_list_passes_a_limit() {
    let _measuring = MEASURING.lock().unwrap_or_else(PoisonError::into_inner);
    for threads in [1, 4] {
        let db = graph(OpenOptions::new().threads(threads).max_value_items(1000));
        for text in [
            "RETURN size(COLLECT { MATCH (a:M), (b:M) RETURN a.i })",
            "RETURN size(COLLECT { MATCH (a:M), (b:M) RETURN 10 / a.i })",
            "MATCH (h:Hub) RETURN h, COLLECT { MATCH (a:M), (b:M) RETURN [a.i, b.i] }",
        ] {
            let (held, result) = heap::peak_growth(|| db.execute(text, &none()).map(drop));
            assert_eq!(
                result.map_err(|error| error.kind()),
                Err(ErrorKind::NumberOutOfRange),
                "{text}"
            );
            assert!(
                (held as usize) <= ROOM,
                "{text} held {held} bytes before it failed at a list of 1,001 items"
            );
        }
        let error = db
            .execute(
                "RETURN COLLECT { MATCH (a:M), (b:M) RETURN 1 / (a.i - 1000) }",
                &none(),
            )
            .unwrap_err();
        assert_eq!(
            error.kind(),
            ErrorKind::DivisionByZero,
            "a row past the limit that fails still fails the subquery first"
        );
        assert_eq!(
            count(&db, "RETURN size(COLLECT { MATCH (a:M) RETURN a.i })"),
            Value::Integer(1000)
        );
        let error = db
            .execute("RETURN size(COLLECT { MATCH (a) RETURN id(a) })", &none())
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NumberOutOfRange);
        assert_eq!(
            count(&db, "RETURN VALUE { RETURN range(1, 1000) AS all }"),
            count(&db, "RETURN range(1, 1000)")
        );
    }
}

#[test]
fn a_collect_subquery_counts_the_values_it_gathers_toward_the_budget() {
    let _measuring = MEASURING.lock().unwrap_or_else(PoisonError::into_inner);
    for threads in [1, 4] {
        let db = graph(OpenOptions::new().threads(threads).max_query_bytes(BUDGET));
        for text in [
            "RETURN size(COLLECT { MATCH (a:M), (b:M) RETURN a.i })",
            "RETURN size(COLLECT { MATCH (a:M), (b:M) RETURN 10 / a.i })",
            "RETURN size(COLLECT { UNWIND range(1, 3000000) AS x RETURN x })",
            "MATCH (h:Hub) RETURN size(COLLECT { MATCH (a:M), (b:M) RETURN [a.i, b.i, h] })",
        ] {
            fails_before_its_heap_grows(&db, text);
        }
        assert_eq!(
            db.execute(
                "UNWIND range(1, 200) AS z \
                 RETURN sum(size(COLLECT { MATCH (a:M) RETURN a.i + z }))",
                &none()
            )
            .unwrap()
            .rows()[0][0],
            Value::Integer(200_000),
            "the values of a subquery that ended no longer count"
        );
    }
}

// A query of `parts` parts joined by `kind`, each giving 50 rows that hold 8,000 bytes of text
// of their own, with `first` as a clause of the first part.
fn combined(parts: usize, kind: &str, first: &str) -> String {
    (0..parts)
        .map(|part| {
            let first = if part == 0 { first } else { "" };
            format!("MATCH (w:Wide) {first} RETURN w.s AS s, {part} AS part")
        })
        .collect::<Vec<_>>()
        .join(kind)
}

#[test]
fn the_rows_of_an_earlier_part_count_while_a_later_part_of_a_union_runs() {
    let _measuring = MEASURING.lock().unwrap_or_else(PoisonError::into_inner);
    for threads in [1, 4] {
        let db = OpenOptions::new()
            .threads(threads)
            .max_query_bytes(BUDGET)
            .in_memory()
            .unwrap();
        db.execute(
            "UNWIND range(1, 50) AS i CREATE (:Wide {i: i, s: $s})",
            &Parameters::new().with("s", Value::String("x".repeat(8000))),
        )
        .unwrap();
        for kind in [" UNION ", " EXCEPT ALL ", " INTERSECT ", " OTHERWISE "] {
            let read = combined(40, kind, "");
            for text in [
                read.clone(),
                combined(40, kind, "SET w.t = 1"),
                format!("CALL {{ {read} }} RETURN count(*)"),
                format!("UNWIND [1] AS z CALL (z) {{ {read} }} RETURN count(*)"),
                format!("RETURN COUNT {{ {read} }}"),
                format!("CREATE (:T) WITH 1 AS z CALL {{ {read} }} RETURN count(*)"),
                format!("CREATE (:T) WITH 1 AS z CALL (z) {{ {read} }} RETURN count(*)"),
                format!(
                    "CALL {{ {} }} RETURN count(*)",
                    combined(40, kind, "SET w.t = 1")
                ),
                format!(
                    "UNWIND [1] AS z CALL (z) {{ {} }} RETURN count(*)",
                    combined(40, kind, "SET w.t = z")
                ),
            ] {
                fails_before_its_heap_grows(&db, &text);
            }
        }
        for text in [
            combined(40, " UNION ALL ", ""),
            combined(40, " UNION ALL ", "SET w.t = 1"),
        ] {
            fails_before_its_heap_grows(&db, &text);
        }
        let (held, result) = heap::peak_growth(|| {
            let tx = db.begin_read().unwrap();
            let mut statement = tx.prepare(&combined(40, " UNION ", ""), &none()).unwrap();
            statement.rows().collect::<Result<Vec<_>, _>>().map(drop)
        });
        assert_eq!(
            result.map_err(|error| error.kind()),
            Err(ErrorKind::QueryMemoryExceeded)
        );
        assert!(
            (held as usize) <= ROOM,
            "a streamed union held {held} bytes before it failed"
        );
        assert_eq!(
            count(
                &db,
                "MATCH (n) WHERE n:T OR n.t IS NOT NULL RETURN count(n)"
            ),
            Value::Integer(0)
        );
        assert_eq!(
            count(
                &db,
                &format!(
                    "UNWIND range(1, 30) AS z CALL (z) {{ {} }} RETURN count(*)",
                    combined(2, " UNION ", "WHERE w.i <= 20")
                )
            ),
            Value::Integer(60),
            "the rows of the parts of a subquery that ended no longer count"
        );
    }
}

#[test]
fn the_records_of_the_elements_a_result_returns_count_toward_the_budget() {
    let _measuring = MEASURING.lock().unwrap_or_else(PoisonError::into_inner);
    for threads in [1, 4] {
        let db = OpenOptions::new()
            .threads(threads)
            .max_query_bytes(BUDGET)
            .in_memory()
            .unwrap();
        let text = Parameters::new().with("s", Value::String("x".repeat(20_000)));
        for _ in 0..4 {
            db.execute("UNWIND range(1, 50) AS i CREATE (:Big {s: $s})", &text)
                .unwrap();
        }
        db.execute(
            "MATCH (a:Big) WITH a LIMIT 100 CREATE (a)-[:B {s: $s}]->(:End)",
            &text,
        )
        .unwrap();
        for text in [
            "MATCH (n:Big) RETURN n",
            "MATCH (:Big)-[r:B]->() RETURN r",
            "MATCH p = (:Big)-[:B]->() RETURN p",
            "MATCH (n:Big) RETURN collect(n)",
            "MATCH (n:Big) RETURN {n: n}",
            "MATCH (n:Big) SET n.t = 1 RETURN n",
            "MATCH (:Big)-[r:B]->() SET r.t = 1 RETURN [r]",
        ] {
            fails_before_its_heap_grows(&db, text);
        }
        assert_eq!(
            count(&db, "MATCH (n) WHERE n.t IS NOT NULL RETURN count(n)"),
            Value::Integer(0)
        );
        let fitting = db
            .execute(
                "MATCH (n:Big)-[r:B]->() WITH n, r LIMIT 10 RETURN n, r",
                &none(),
            )
            .unwrap();
        assert_eq!(fitting.rows().len(), 10);
        let tx = db.begin_read().unwrap();
        let mut statement = tx.prepare("MATCH (n:Big) RETURN n", &none()).unwrap();
        assert_eq!(
            statement.rows().filter(Result::is_ok).count(),
            200,
            "rows read one at a time are the reader's once it has them"
        );
    }
}

#[test]
fn a_query_that_fits_its_budget_gives_the_rows_it_gives_without_one() {
    let small = graph(OpenOptions::new().max_query_bytes(BUDGET));
    let large = graph(OpenOptions::new());
    for text in [
        "UNWIND range(1, 3) AS x MATCH (m:M) WHERE m.i <= 100 RETURN x, m.i",
        "UNWIND range(1, 2) AS x MATCH (m:M) WHERE m.i <= 200 WITH x, m RETURN x, m.i",
        "MATCH (m:M) RETURN m.i ORDER BY m.i DESC LIMIT 7",
        "MATCH (m:M) RETURN DISTINCT m.i % 7 AS k",
        "MATCH (m:M) RETURN DISTINCT m.i % 7 AS k ORDER BY k DESC SKIP 2",
        "MATCH (m:M) RETURN DISTINCT m.i % 7 AS k ORDER BY k DESC LIMIT 3",
        "MATCH (a:M) WHERE a.i <= 30 MATCH (b:M) WHERE b.i <= 30 RETURN a.i, b.i",
        "UNWIND range(1, 3) AS x MERGE (m:M {i: x}) ON MATCH SET m.seen = x RETURN x, m.seen",
        "UNWIND range(1001, 1003) AS x MERGE (m:M {i: x}) RETURN x, m.i",
        "UNWIND range(1, 3) AS x \
         CALL (x) { MATCH (m:M) WHERE m.i <= 50 SET m.t = x RETURN m.i AS i } RETURN x, i",
        "MATCH (a:M) WHERE a.i <= 5 CALL (a) { MATCH (m:M {i: a.i + 1}) SET m.u = 1 } \
         RETURN a.i",
        "UNWIND range(1, 40) AS x \
         CALL (x) { MATCH (m:M {i: x}) SET m.v = x RETURN m.v AS v } IN TRANSACTIONS OF 7 ROWS \
         RETURN x, v",
        "UNWIND range(0, 20) AS i MATCH (n) WHERE id(n) = i CREATE (n)-[:Z]->(q:Q {i: i}) \
         RETURN i, q.i",
        "UNWIND range(1, 3) AS x RETURN x, COLLECT { MATCH (m:M) WHERE m.i <= 50 RETURN m.i * x }",
        "MATCH (m:M) WHERE m.i <= 3 \
         RETURN m.i, VALUE { MATCH (n:M) WHERE n.i = m.i + 1 RETURN n.i }, \
         COUNT { MATCH (n:M) WHERE n.i > m.i }, EXISTS { MATCH (n:M) WHERE n.i < m.i }",
        "MATCH (m:M) WHERE m.i <= 100 RETURN m.i AS i UNION MATCH (m:M) WHERE m.i > 950 RETURN m.i - 950 AS i",
        "MATCH (m:M) WHERE m.i <= 100 RETURN m.i AS i UNION ALL MATCH (m:M) WHERE m.i > 950 RETURN m.i - 950 AS i",
        "MATCH (m:M) WHERE m.i <= 100 RETURN m.i AS i EXCEPT MATCH (m:M) WHERE m.i > 950 RETURN m.i - 950 AS i",
        "MATCH (m:M) WHERE m.i <= 100 SET m.w = 1 RETURN m.i AS i \
         INTERSECT ALL MATCH (m:M) WHERE m.i > 950 RETURN m.i - 950 AS i",
        "MATCH (m:M) WHERE m.i > 1000000 RETURN m.i AS i OTHERWISE MATCH (m:M) WHERE m.i <= 9 RETURN m.i AS i",
        "UNWIND range(1, 3) AS x CALL (x) { \
         MATCH (m:M) WHERE m.i <= 40 RETURN m.i AS i UNION MATCH (m:M) WHERE m.i <= x RETURN -m.i AS i \
         } RETURN x, i",
        "CALL { MATCH (m:M) WHERE m.i <= 40 RETURN m.i AS i EXCEPT MATCH (m:M) WHERE m.i <= 7 RETURN m.i AS i } \
         RETURN i",
        "UNWIND range(1, 3) AS x CALL (x) { \
         MATCH (m:M) WHERE m.i <= 40 SET m.y = x RETURN m.i AS i \
         UNION MATCH (m:M) WHERE m.i <= x RETURN -m.i AS i \
         } RETURN x, i",
        "MATCH (m:M) WHERE m.i <= 3 \
         RETURN m.i, COUNT { MATCH (n:M) WHERE n.i < m.i RETURN n UNION MATCH (n:M) WHERE n.i > 990 RETURN n }",
        "MATCH (m:M) WHERE m.i <= 20 RETURN m, [m], {m: m}",
        "MATCH p = (h:Hub)-[r:H]->(m) WHERE m.i <= 5 RETURN p, r",
        "MATCH (m:M) WHERE m.i <= 5 SET m.z = 1 RETURN m",
        "MATCH (m:M) WHERE m.i > 900 DETACH DELETE m RETURN count(m)",
        "MATCH (h:Hub) DETACH DELETE h RETURN count(h)",
        "MATCH (m:M) RETURN count(m), sum(m.t), sum(m.seen), sum(m.u), sum(m.v)",
    ] {
        let rows = |db: &Database| {
            let result = db
                .execute(text, &none())
                .unwrap_or_else(|error| panic!("{text}: {error}"));
            let mut rows: Vec<String> =
                result.rows().iter().map(|row| format!("{row:?}")).collect();
            rows.sort();
            rows
        };
        let got = rows(&small);
        assert!(!got.is_empty(), "{text}");
        assert_eq!(got, rows(&large), "{text}");
    }
}
