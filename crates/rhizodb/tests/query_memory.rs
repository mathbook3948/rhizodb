use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::OpenOptions;
use rhizodb::Parameters;

fn none() -> Parameters {
    Parameters::new()
}

fn complete_digraph(options: OpenOptions, nodes: i64) -> Database {
    let db = options.in_memory().unwrap();
    db.execute(
        "UNWIND range(0, $n - 1) AS i CREATE (:N {i: i})",
        &Parameters::new().with("n", nodes),
    )
    .unwrap();
    db.execute(
        "MATCH (a:N), (b:N) WHERE a <> b CREATE (a)-[:E]->(b)",
        &none(),
    )
    .unwrap();
    db
}

fn kind(db: &Database, text: &str) -> Option<ErrorKind> {
    db.execute(text, &none()).err().map(|error| error.kind())
}

#[test]
fn an_explosive_match_fails_with_an_error_instead_of_taking_the_host_down() {
    for threads in [1, 4] {
        let db = complete_digraph(
            OpenOptions::new().threads(threads).max_query_bytes(1 << 20),
            30,
        );
        for text in [
            "MATCH (a:N {i: 0})-[*1..12]->(b) RETURN DISTINCT b.i",
            "MATCH (a:N {i: 0})-[r*]->(b) RETURN DISTINCT b",
            "MATCH (a:N {i: 0})-[*]->(b) RETURN b",
        ] {
            assert_eq!(
                kind(&db, text),
                Some(ErrorKind::QueryMemoryExceeded),
                "{text} on {threads} threads"
            );
        }
        for text in [
            "MATCH (a:N {i: 0})-[*1..2]->(b) RETURN DISTINCT b",
            "MATCH (a:N {i: 0})-[*]->(b) RETURN DISTINCT b",
            "MATCH (a:N {i: 0})-[*]->(b) WITH DISTINCT b RETURN b",
        ] {
            let rows = db.execute(text, &none()).unwrap();
            assert_eq!(rows.rows().len(), 30, "{text} on {threads} threads");
        }
    }
}

#[test]
fn a_walk_that_gives_each_end_once_counts_every_relationship_it_takes() {
    let db = OpenOptions::new()
        .max_query_bytes(1 << 20)
        .in_memory()
        .unwrap();
    db.execute("INSERT (:A), (:B)", &none()).unwrap();
    for _ in 0..400 {
        db.execute(
            "MATCH (a:A), (b:B) UNWIND range(1, 500) AS i INSERT (a)-[:R]->(b)",
            &none(),
        )
        .unwrap();
    }
    assert_eq!(
        kind(&db, "MATCH (a:A)-[*]-(b) RETURN DISTINCT b"),
        Some(ErrorKind::QueryMemoryExceeded)
    );
    assert_eq!(kind(&db, "MATCH (a:A)-[*]->(b) RETURN DISTINCT b"), None);
}

#[test]
fn the_default_budget_stops_an_explosive_match() {
    let db = complete_digraph(OpenOptions::new(), 30);
    assert_eq!(
        kind(&db, "MATCH (a:N {i: 0})-[*1..7]->(b) RETURN b.i"),
        Some(ErrorKind::QueryMemoryExceeded)
    );
}

#[test]
fn rows_that_share_one_list_count_it_once_as_a_slot() {
    let db = OpenOptions::new()
        .max_query_bytes(1 << 20)
        .in_memory()
        .unwrap();
    let rows = db
        .execute(
            "WITH range(1, 100000) AS l UNWIND range(1, 1000) AS i \
             WITH i, l ORDER BY i DESC RETURN i, size(l)",
            &none(),
        )
        .unwrap();
    assert_eq!(rows.rows().len(), 1000);
}

#[test]
fn rows_that_each_hold_a_list_of_their_own_count_it_as_a_slot_too() {
    let db = OpenOptions::new()
        .max_query_bytes(1 << 20)
        .in_memory()
        .unwrap();
    let rows = db
        .execute(
            "UNWIND range(1, 1000) AS i WITH i, range(i, i + 1000) AS l \
             WITH i, l ORDER BY i DESC RETURN i, size(l)",
            &none(),
        )
        .unwrap();
    assert_eq!(rows.rows().len(), 1000);
}

#[test]
fn the_result_counts_every_list_in_it_in_full() {
    let db = OpenOptions::new()
        .max_query_bytes(1 << 20)
        .in_memory()
        .unwrap();
    assert_eq!(
        kind(
            &db,
            "WITH range(1, 100000) AS l UNWIND range(1, 10) AS i RETURN i, l"
        ),
        Some(ErrorKind::QueryMemoryExceeded)
    );
    assert_eq!(
        kind(
            &db,
            "WITH range(1, 1000) AS l UNWIND range(1, 10) AS i RETURN i, l"
        ),
        None
    );
}

#[test]
fn an_error_of_a_clause_applied_first_comes_before_the_budget_of_a_later_one() {
    let db = OpenOptions::new()
        .max_query_bytes(1 << 20)
        .in_memory()
        .unwrap();
    assert_eq!(
        kind(&db, "UNWIND range(1, 100000) AS i RETURN 1 / (i - 1)"),
        Some(ErrorKind::QueryMemoryExceeded)
    );
    assert_eq!(
        kind(&db, "UNWIND range(1, 1000) AS i RETURN 1 / (i - 1)"),
        Some(ErrorKind::DivisionByZero)
    );
    assert_eq!(
        kind(
            &db,
            "UNWIND [0, 1] AS z UNWIND range(1, 100000) AS i RETURN 1 / z"
        ),
        Some(ErrorKind::QueryMemoryExceeded)
    );
    assert_eq!(
        kind(&db, "UNWIND range(1, 100000) AS i RETURN count(*)"),
        None
    );
}

#[test]
fn a_write_that_passes_the_budget_rolls_back() {
    let db = OpenOptions::new()
        .max_query_bytes(1 << 20)
        .in_memory()
        .unwrap();
    assert_eq!(
        kind(&db, "UNWIND range(1, 100000) AS i CREATE (:X {i: i})"),
        Some(ErrorKind::QueryMemoryExceeded)
    );
    let count = db.execute("MATCH (x:X) RETURN count(*)", &none()).unwrap();
    assert_eq!(format!("{:?}", count.rows()), "[[Integer(0)]]");
}

#[test]
fn what_the_aggregates_of_a_group_keep_counts_toward_the_budget() {
    for threads in [1, 4] {
        let db = OpenOptions::new()
            .threads(threads)
            .max_query_bytes(16 << 20)
            .in_memory()
            .unwrap();
        for text in [
            "UNWIND range(1, 100) AS g UNWIND range(1, 100000) AS i RETURN g, size(collect(i))",
            "UNWIND range(1, 3000) AS a UNWIND range(1, 3000) AS b RETURN count(DISTINCT a * 10000 + b)",
            "UNWIND range(1, 3000) AS a UNWIND range(1, 1000) AS b RETURN percentileDisc(a * 1000 + b, 0.5)",
            "UNWIND range(1, 2000000) AS i RETURN size(collect('some text ' + toString(i)))",
        ] {
            assert_eq!(
                kind(&db, text),
                Some(ErrorKind::QueryMemoryExceeded),
                "{text} on {threads} threads"
            );
        }
        let rows = db
            .execute(
                "UNWIND range(1, 100) AS g UNWIND range(1, 100) AS i RETURN g, size(collect(i)), count(DISTINCT i) ORDER BY g LIMIT 1",
                &none(),
            )
            .unwrap();
        assert_eq!(rows.rows().len(), 1);
    }
}

fn strings(db: &Database, text: &str, n: i64) -> Result<usize, ErrorKind> {
    let parameters = Parameters::new()
        .with("n", n)
        .with("s", rhizodb::Value::String("x".repeat(1 << 20)));
    db.execute(text, &parameters)
        .map(|result| result.rows().len())
        .map_err(|error| error.kind())
}

#[test]
fn the_result_counts_each_string_of_its_rows_once() {
    for threads in [1, 4] {
        let db = OpenOptions::new()
            .threads(threads)
            .max_query_bytes(10 << 20)
            .in_memory()
            .unwrap();
        let text = "UNWIND range(1, $n) AS i RETURN $s + toString(i)";
        assert_eq!(strings(&db, text, 8), Ok(8), "{threads} threads");
        assert_eq!(
            strings(&db, text, 12),
            Err(ErrorKind::QueryMemoryExceeded),
            "{threads} threads"
        );
    }
}

#[test]
fn a_clause_counts_the_rows_it_gives_once_the_rows_it_read_are_gone() {
    for threads in [1, 4] {
        let db = OpenOptions::new()
            .threads(threads)
            .max_query_bytes(10 << 20)
            .in_memory()
            .unwrap();
        for text in [
            "UNWIND range(1, $n) AS i WITH $s + toString(i) AS v RETURN size(v)",
            "UNWIND range(1, $n) AS i WITH $s + toString(i) AS v ORDER BY v RETURN size(v)",
        ] {
            assert_eq!(strings(&db, text, 8), Ok(8), "{text} on {threads} threads");
            assert_eq!(
                strings(&db, text, 12),
                Err(ErrorKind::QueryMemoryExceeded),
                "{text} on {threads} threads"
            );
        }
        assert_eq!(
            strings(
                &db,
                "UNWIND range(1, $n) AS i WITH $s + toString(i) AS v WITH v + 'k' AS w RETURN size(w)",
                7
            ),
            Err(ErrorKind::QueryMemoryExceeded),
            "a projection that copies each string holds both, on {threads} threads"
        );
    }
}

#[test]
fn a_sort_counts_a_key_that_names_a_column_of_its_rows_once() {
    for threads in [1, 4] {
        let db = OpenOptions::new()
            .threads(threads)
            .max_query_bytes(10 << 20)
            .in_memory()
            .unwrap();
        let text = "UNWIND range(1, $n) AS i WITH $s + toString(i) AS v ORDER BY v DESC LIMIT 100 RETURN size(v)";
        assert_eq!(strings(&db, text, 8), Ok(8), "{threads} threads");
        assert_eq!(
            strings(&db, text, 12),
            Err(ErrorKind::QueryMemoryExceeded),
            "{threads} threads"
        );
        for (text, expected) in [
            (
                "UNWIND [3, 1, 2] AS i WITH i, 'k' + toString(i) AS v ORDER BY v DESC RETURN i",
                "[[Integer(3)], [Integer(2)], [Integer(1)]]",
            ),
            (
                "UNWIND [3, 1, 2, 3] AS i WITH i, 'k' + toString(i) AS v ORDER BY v, i DESC LIMIT 3 RETURN i",
                "[[Integer(1)], [Integer(2)], [Integer(3)]]",
            ),
            (
                "UNWIND [2, 1, 3] AS i WITH i AS v ORDER BY -v RETURN v",
                "[[Integer(3)], [Integer(2)], [Integer(1)]]",
            ),
        ] {
            let ordered = db.execute(text, &none()).unwrap();
            assert_eq!(format!("{:?}", ordered.rows()), expected, "{text}");
        }
    }
}

#[test]
fn an_aggregate_over_a_long_run_of_clauses_holds_its_groups_rather_than_its_input() {
    let db = OpenOptions::new()
        .max_query_bytes(1 << 20)
        .in_memory()
        .unwrap();
    let withs = " WITH i WHERE i > 0".repeat(100);
    let rows = db
        .execute(
            &format!("UNWIND range(1, 200000) AS i{withs} RETURN count(*)"),
            &none(),
        )
        .unwrap();
    assert_eq!(rows.rows(), [vec![rhizodb::Value::Integer(200_000)]]);
}

#[test]
fn rows_that_share_one_long_string_count_it_once() {
    for threads in [1, 4] {
        let db = OpenOptions::new()
            .threads(threads)
            .max_query_bytes(10 << 20)
            .in_memory()
            .unwrap();
        assert_eq!(strings(&db, "CREATE (:S {s: $s})", 0), Ok(0));
        for text in [
            "MATCH (n:S) WITH n.s AS s UNWIND range(1, $n) AS i WITH s, i ORDER BY i DESC RETURN count(s)",
            "MATCH (n:S) WITH n.s AS s UNWIND range(1, $n / 5) AS i RETURN size(collect(s))",
            "MATCH (n:S) WITH n.s AS s UNWIND range(1, $n) AS i WITH DISTINCT [s, i] AS r RETURN count(r)",
        ] {
            assert_eq!(
                strings(&db, text, 1000),
                Ok(1),
                "{text} on {threads} threads"
            );
        }
        for text in [
            "MATCH (n:S) UNWIND range(1, $n) AS i WITH n.s AS s, i ORDER BY i DESC RETURN count(s)",
            "MATCH (n:S) WITH n.s AS s UNWIND range(1, $n) AS i RETURN s",
        ] {
            assert_eq!(
                strings(&db, text, 12),
                Err(ErrorKind::QueryMemoryExceeded),
                "a string read per row, or copied into the result, counts per row: {text} on {threads} threads"
            );
        }
    }
}

#[test]
fn a_shortest_walk_search_from_both_ends_answers_the_same_or_stops_under_any_limit() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let width = 3000_i64;
    {
        let db = Database::open(&path).unwrap();
        db.execute("CREATE INDEX n_i FOR (n:N) ON (n.i)", &none())
            .unwrap();
        db.execute(
            "UNWIND range(0, $w + 1) AS i CREATE (:N {i: i})",
            &Parameters::new().with("w", width),
        )
        .unwrap();
        db.execute(
            "MATCH (a:N {i: 0}), (m:N), (b:N {i: $w + 1}) WHERE 0 < m.i <= $w \
             CREATE (a)-[:E]->(m)-[:E]->(b)",
            &Parameters::new().with("w", width),
        )
        .unwrap();
    }
    let query = "MATCH p = allShortestPaths((a:N {i: 0})-[:E*]->(b:N {i: $w + 1})) \
                 RETURN count(p), min(length(p))";
    let mut answered = 0;
    let mut stopped = 0;
    let mut limit = 16 << 10;
    while limit < 8 << 20 {
        let db = OpenOptions::new()
            .max_query_bytes(limit)
            .open(&path)
            .unwrap();
        match db.execute(query, &Parameters::new().with("w", width)) {
            Ok(rows) => {
                assert_eq!(
                    format!("{:?}", rows.rows()),
                    format!("[[Integer({width}), Integer(2)]]"),
                    "under a limit of {limit} bytes"
                );
                answered += 1;
            }
            Err(error) => {
                assert_eq!(error.kind(), ErrorKind::QueryMemoryExceeded, "{error}");
                assert_eq!(answered, 0, "a limit of {limit} bytes stopped a search");
                stopped += 1;
            }
        }
        limit += limit / 16;
    }
    assert!(
        answered > 0 && stopped > 0,
        "{answered} answered, {stopped} stopped"
    );
}
