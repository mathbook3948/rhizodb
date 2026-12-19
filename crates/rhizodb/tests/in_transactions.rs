mod support;

use rhizodb::ErrorKind;
use rhizodb::Parameters;
use rhizodb::SyntaxErrorKind;
use rhizodb::Value;
use support::*;

fn count(db: &rhizodb::Database, label: &str) -> i64 {
    ints(&run(db, &format!("MATCH (n:{label}) RETURN count(n)")))[0]
}

#[test]
fn each_batch_commits_so_a_failure_keeps_the_batches_before_it() {
    for (rows, kept) in [("OF 1 ROW", 2), ("OF 2 ROWS", 2), ("OF 3 ROWS", 0), ("", 0)] {
        let db = db();
        let query = format!(
            "UNWIND [1, 2, 0, 4] AS x CALL (x) {{ CREATE (:N {{v: 1 / x}}) }} IN TRANSACTIONS {rows}"
        );
        assert_eq!(
            error_kind(&db, &query),
            ErrorKind::DivisionByZero,
            "{query}"
        );
        assert_eq!(count(&db, "N"), kept, "{query}");
    }
}

#[test]
fn a_batched_call_gives_the_same_rows_as_a_plain_one() {
    let db = db();
    let query = "UNWIND range(1, 7) AS i CALL (i) { CREATE (n:N {v: i}) RETURN n.v * 10 AS w } \
                 IN TRANSACTIONS OF 3 ROWS RETURN i, w ORDER BY i";
    let rows = run(&db, query);
    assert_eq!(rows.len(), 7);
    assert_eq!(rows[6], [int(7), int(70)]);
    assert_eq!(count(&db, "N"), 7);
    assert_eq!(
        run(
            &db,
            "MATCH (n:N) CALL (n) { SET n.w = n.v + 1 } IN TRANSACTIONS OF 2 ROWS \
             WITH n RETURN sum(n.w)"
        ),
        [[int(35)]]
    );
}

#[test]
fn a_later_batch_sees_what_an_earlier_one_committed() {
    let db = db();
    run(
        &db,
        "UNWIND range(1, 4) AS i CALL (i) { OPTIONAL MATCH (c:C) WITH count(c) AS seen \
         CREATE (:C {seen: seen}) } IN TRANSACTIONS OF 1 ROW",
    );
    assert_eq!(
        ints(&run(&db, "MATCH (c:C) RETURN c.seen ORDER BY c.seen")),
        [0, 1, 2, 3]
    );
}

#[test]
fn detach_delete_in_batches_removes_every_node() {
    let db = db();
    run(
        &db,
        "UNWIND range(1, 50) AS i CREATE (:N {v: i})-[:R]->(:M {v: i})",
    );
    run(
        &db,
        "MATCH (n:N) CALL (n) { DETACH DELETE n } IN TRANSACTIONS OF 7 ROWS",
    );
    assert_eq!(count(&db, "N"), 0);
    assert_eq!(count(&db, "M"), 50);
    assert_eq!(ints(&run(&db, "MATCH ()-[r]->() RETURN count(r)")), [0]);
}

#[test]
fn the_batch_size_reads_parameters_but_no_variables() {
    let db = db();
    let mut parameters = Parameters::new();
    parameters.insert("size", Value::Integer(2));
    db.execute(
        "UNWIND range(1, 5) AS i CALL (i) { CREATE (:N) } IN TRANSACTIONS OF $size ROWS",
        &parameters,
    )
    .unwrap();
    assert_eq!(count(&db, "N"), 5);
    assert_eq!(
        error_kind(
            &db,
            "UNWIND range(1, 5) AS i CALL (i) { CREATE (:N) } IN TRANSACTIONS OF i ROWS"
        ),
        ErrorKind::NonConstantExpression
    );
    for (size, kept) in [
        ("size([y IN [1, 2] WHERE y > 1]) + 1", 2),
        ("reduce(a = 0, y IN [1, 2] | a + y)", 3),
        ("[y IN [3] WHERE y > 1][0]", 3),
    ] {
        let db = support::db();
        let query = format!(
            "UNWIND [1, 1, 1, 0] AS x CALL (x) {{ CREATE (:Z {{v: 1 / x}}) }} \
             IN TRANSACTIONS OF {size} ROWS"
        );
        assert_eq!(
            error_kind(&db, &query),
            ErrorKind::DivisionByZero,
            "{query}"
        );
        assert_eq!(count(&db, "Z"), kept, "{query}");
    }
    for (size, kind) in [
        ("0", ErrorKind::InvalidArgumentValue),
        ("-1", ErrorKind::NegativeIntegerArgument),
        ("'2'", ErrorKind::InvalidArgumentType),
    ] {
        let query =
            format!("UNWIND [1] AS i CALL (i) {{ CREATE (:N) }} IN TRANSACTIONS OF {size} ROWS");
        assert_eq!(error_kind(&db, &query), kind, "{query}");
    }
    assert_eq!(count(&db, "N"), 5);
}

#[test]
fn it_runs_only_in_a_query_of_its_own() {
    let db = db();
    let query = "UNWIND [1] AS i CALL (i) { CREATE (:N) } IN TRANSACTIONS";
    let mut tx = db.begin_write().unwrap();
    assert_eq!(
        tx.execute(query, &Parameters::new()).unwrap_err().kind(),
        ErrorKind::ImplicitTransactionRequired
    );
    tx.execute("CREATE (:M)", &Parameters::new()).unwrap();
    tx.commit().unwrap();
    let read = db.begin_read().unwrap();
    assert_eq!(
        read.execute(query, &Parameters::new()).unwrap_err().kind(),
        ErrorKind::ImplicitTransactionRequired
    );
    assert_eq!(
        db.prepare(query, &Parameters::new()).unwrap_err().kind(),
        ErrorKind::UpdatingStatement
    );
    assert_eq!(count(&db, "N"), 0);
    assert_eq!(count(&db, "M"), 1);
}

#[test]
fn it_stands_only_in_the_outermost_query_before_any_other_update() {
    let db = db();
    for query in [
        "CALL { CALL { CREATE (:N) } IN TRANSACTIONS } RETURN 1 AS x",
        "UNWIND [1] AS i CALL (i) { CREATE (:N) } IN TRANSACTIONS RETURN 1 AS x \
         UNION CALL { CREATE (:N) } RETURN 1 AS x",
        "CREATE (:N) WITH 1 AS i CALL (i) { CREATE (:N) } IN TRANSACTIONS",
        "MATCH (n) WHERE EXISTS { CALL { CREATE (:N) } IN TRANSACTIONS } RETURN n",
        "FOREACH (i IN [1] | CREATE (:N)) WITH 1 AS x CALL { CREATE (:N) } IN TRANSACTIONS",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::InvalidClauseComposition,
            "{query}"
        );
    }
    run(
        &db,
        "CALL { CREATE (:N) } IN TRANSACTIONS WITH 1 AS x CALL { CREATE (:N) } IN TRANSACTIONS \
         CREATE (:N)",
    );
    assert_eq!(count(&db, "N"), 3);
}

#[test]
fn the_options_it_does_not_offer_are_refused_as_unsupported() {
    let db = db();
    for query in [
        "CALL { CREATE (:N) } IN BATCHES",
        "CALL { CREATE (:N) } IN TRANSACTIONS ON ERROR IGNORE",
        "CALL { CREATE (:N) } IN TRANSACTIONS REPORT AS s",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::Syntax(SyntaxErrorKind::UnexpectedToken),
            "{query}"
        );
    }
    run(
        &db,
        "UNWIND [1, 2] AS i CALL (i) { CREATE (:N) } IN TRANSACTIONS ON ERROR FAIL OF 1 ROW",
    );
    assert_eq!(count(&db, "N"), 2);
}

#[test]
fn deleted_elements_returned_from_a_batch_keep_their_values() {
    let db = db();
    run(&db, "UNWIND range(1, 3) AS i CREATE (:N {v: i})");
    let rows = run(
        &db,
        "MATCH (n:N) CALL (n) { DELETE n RETURN n AS gone } IN TRANSACTIONS OF 1 ROW \
         RETURN gone ORDER BY id(gone)",
    );
    let values: Vec<_> = rows
        .iter()
        .map(|row| match &row[0] {
            Value::Node(node) => node.property("v").cloned(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(values, [Some(int(1)), Some(int(2)), Some(int(3))]);
    assert_eq!(count(&db, "N"), 0);
    run(&db, "UNWIND range(1, 3) AS i CREATE (:N {v: i})");
    assert_eq!(
        error_kind(
            &db,
            "MATCH (n:N) CALL (n) { DELETE n } IN TRANSACTIONS OF 1 ROW RETURN n.v"
        ),
        ErrorKind::DeletedEntityAccess
    );
    assert_eq!(count(&db, "N"), 0);
}

#[test]
fn explain_describes_a_batched_call_without_running_it() {
    let db = db();
    let plan = run(
        &db,
        "EXPLAIN UNWIND [1] AS i CALL (i) { CREATE (:N) } IN TRANSACTIONS OF 5 ROWS",
    );
    assert!(
        plan.iter().any(|row| row
            .get(2)
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains("in transactions"))),
        "{plan:?}"
    );
    assert_eq!(count(&db, "N"), 0);
}

#[test]
fn the_clauses_after_a_batched_call_see_its_commits() {
    let db = db();
    assert_eq!(
        run(
            &db,
            "UNWIND range(1, 5) AS i CALL (i) { CREATE (:N {v: i}) } IN TRANSACTIONS OF 2 ROWS \
             WITH count(*) AS calls MATCH (n:N) RETURN calls, sum(n.v)"
        ),
        [[int(5), int(15)]]
    );
    assert_eq!(
        run(
            &db,
            "CALL { RETURN 1 AS x } IN TRANSACTIONS MATCH (n:N) RETURN x, count(n)"
        ),
        [[int(1), int(5)]]
    );
}

#[test]
fn elements_a_batch_deleted_follow_the_rules_of_one_transaction() {
    let plain = "MATCH (m:A)-[r:R]->(n) CALL (m, r) { DETACH DELETE m } RETURN type(r), r.w";
    let batched = "MATCH (m:A)-[r:R]->(n) CALL (m, r) { DETACH DELETE m } \
                   IN TRANSACTIONS OF 1 ROW RETURN type(r), r.w";
    for query in [plain, batched] {
        let db = db();
        run(&db, "UNWIND range(1, 3) AS i CREATE (:A)-[:R {w: i}]->(:B)");
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::DeletedEntityAccess,
            "{query}"
        );
        let db = support::db();
        run(&db, "UNWIND range(1, 3) AS i CREATE (:A)-[:R {w: i}]->(:B)");
        let query = query.replace(", r.w", "");
        assert_eq!(
            run(&db, &query),
            [[string("R")], [string("R")], [string("R")]],
            "{query}"
        );
    }
    let db = db();
    run(&db, "UNWIND range(1, 3) AS i CREATE (:N {v: i})");
    assert_eq!(
        error_kind(
            &db,
            "MATCH (n:N) WITH collect(n) AS ns UNWIND [0, 1] AS i \
             CALL (ns, i) { WITH ns[0] AS first, i SET first.v = i DELETE first } \
             IN TRANSACTIONS OF 1 ROW"
        ),
        ErrorKind::DeletedEntityAccess
    );
    assert_eq!(count(&db, "N"), 2);
}

#[test]
fn explain_describes_a_batched_query_in_a_transaction() {
    let db = db();
    let query = "EXPLAIN UNWIND [1] AS i CALL (i) { CREATE (:N) } IN TRANSACTIONS";
    assert!(
        !db.begin_read()
            .unwrap()
            .execute(query, &Parameters::new())
            .unwrap()
            .rows()
            .is_empty()
    );
    let mut tx = db.begin_write().unwrap();
    assert!(
        !tx.execute(query, &Parameters::new())
            .unwrap()
            .rows()
            .is_empty()
    );
    tx.commit().unwrap();
    assert_eq!(count(&db, "N"), 0);
}

const FAILING: &str = "UNWIND [1, 2, 0, 4] AS x CALL (x) { CREATE (:N {v: x}) RETURN 10 / x AS r } \
                       IN TRANSACTIONS OF 1 ROW";

fn statuses(db: &rhizodb::Database, on_error: &str) -> Vec<Vec<Value>> {
    run(
        db,
        &format!(
            "{FAILING} ON ERROR {on_error} REPORT STATUS AS s \
             RETURN x, r, s.started, s.committed, s.transactionId, s.errorMessage IS NULL"
        ),
    )
}

#[test]
fn on_error_continue_gives_null_outputs_for_a_failed_batch_and_runs_the_rest() {
    let db = db();
    assert_eq!(
        statuses(&db, "CONTINUE"),
        [
            vec![
                int(1),
                int(10),
                boolean(true),
                boolean(true),
                Value::Null,
                boolean(true)
            ],
            vec![
                int(2),
                int(5),
                boolean(true),
                boolean(true),
                Value::Null,
                boolean(true)
            ],
            vec![
                int(0),
                Value::Null,
                boolean(true),
                boolean(false),
                Value::Null,
                boolean(false)
            ],
            vec![
                int(4),
                int(2),
                boolean(true),
                boolean(true),
                Value::Null,
                boolean(true)
            ],
        ]
    );
    assert_eq!(
        ints(&run(&db, "MATCH (n:N) RETURN n.v ORDER BY n.v")),
        [1, 2, 4]
    );
    let message = run(
        &db,
        &format!(
            "{FAILING} ON ERROR CONTINUE REPORT STATUS AS s WITH x, s WHERE x = 0 RETURN s.errorMessage"
        ),
    );
    assert!(
        message[0][0].as_str().is_some_and(|text| !text.is_empty()),
        "{message:?}"
    );
}

#[test]
fn on_error_break_gives_null_outputs_from_the_failed_batch_on_without_running_them() {
    let db = db();
    assert_eq!(
        statuses(&db, "BREAK"),
        [
            vec![
                int(1),
                int(10),
                boolean(true),
                boolean(true),
                Value::Null,
                boolean(true)
            ],
            vec![
                int(2),
                int(5),
                boolean(true),
                boolean(true),
                Value::Null,
                boolean(true)
            ],
            vec![
                int(0),
                Value::Null,
                boolean(true),
                boolean(false),
                Value::Null,
                boolean(false)
            ],
            vec![
                int(4),
                Value::Null,
                boolean(false),
                boolean(false),
                Value::Null,
                boolean(true)
            ],
        ]
    );
    assert_eq!(
        ints(&run(&db, "MATCH (n:N) RETURN n.v ORDER BY n.v")),
        [1, 2]
    );
    let db = support::db();
    assert_eq!(
        run(
            &db,
            "UNWIND [1, 2, 0, 4] AS x CALL (x) { CREATE (:N {v: 1 / x}) } \
             IN TRANSACTIONS OF 2 ROWS ON ERROR BREAK RETURN count(*)"
        ),
        [[int(4)]]
    );
    assert_eq!(count(&db, "N"), 2);
}

#[test]
fn a_failed_batch_takes_back_what_it_deleted() {
    let db = db();
    run(&db, "UNWIND range(1, 3) AS i CREATE (:N {v: i})");
    assert_eq!(
        run(
            &db,
            "MATCH (n:N) WITH n ORDER BY n.v WITH collect(n) AS ns UNWIND range(0, 2) AS i \
             WITH ns[i] AS n, i CALL (n, i) { DELETE n RETURN 1 / i AS r } \
             IN TRANSACTIONS OF 1 ROW ON ERROR CONTINUE \
             WITH n, i, r WHERE r IS NULL RETURN i, n.v"
        ),
        [[int(0), int(1)]]
    );
    assert_eq!(ints(&run(&db, "MATCH (n:N) RETURN n.v")), [1]);
}

#[test]
fn report_status_needs_continue_or_break_and_a_new_name() {
    let db = db();
    for (query, kind) in [
        (
            "CALL { CREATE (:N) } IN TRANSACTIONS REPORT STATUS AS s",
            ErrorKind::InvalidClauseComposition,
        ),
        (
            "CALL { CREATE (:N) } IN TRANSACTIONS ON ERROR FAIL REPORT STATUS AS s",
            ErrorKind::InvalidClauseComposition,
        ),
        (
            "UNWIND [1] AS s CALL (s) { CREATE (:N) } IN TRANSACTIONS ON ERROR CONTINUE \
             REPORT STATUS AS s",
            ErrorKind::VariableAlreadyBound,
        ),
        (
            "CALL { CREATE (n:N) RETURN 1 AS s } IN TRANSACTIONS ON ERROR CONTINUE \
             REPORT STATUS AS s RETURN s",
            ErrorKind::VariableAlreadyBound,
        ),
    ] {
        assert_eq!(error_kind(&db, query), kind, "{query}");
    }
    assert_eq!(count(&db, "N"), 0);
    assert_eq!(
        run(
            &db,
            "UNWIND [1, 2] AS x CALL (x) { CREATE (:N) } IN TRANSACTIONS \
             REPORT STATUS AS s ON ERROR CONTINUE RETURN x, s.committed"
        ),
        [[int(1), boolean(true)], [int(2), boolean(true)]]
    );
}

#[test]
fn a_failed_batch_forgets_its_deletions_so_a_later_one_checks_them_again() {
    let db = db();
    run(&db, "CREATE (:A {v: 1})-[:R]->(:B)");
    let rows = run(
        &db,
        "MATCH (n:A) UNWIND [0, 1] AS i WITH n, i \
         CALL (n, i) { DELETE n WITH 1 / i AS q RETURN q } \
         IN TRANSACTIONS OF 1 ROW ON ERROR CONTINUE REPORT STATUS AS s \
         RETURN i, q, s.committed",
    );
    assert_eq!(
        rows,
        [
            vec![int(0), Value::Null, boolean(false)],
            vec![int(1), Value::Null, boolean(false)],
        ]
    );
    assert_eq!(ints(&run(&db, "MATCH (:A)-[r]->() RETURN count(r)")), [1]);
    assert_eq!(
        run(
            &db,
            "MATCH ()-[r:R]->() UNWIND [0, 1] AS i WITH r, i \
             CALL (r, i) { DELETE r RETURN 1 / i AS q } \
             IN TRANSACTIONS OF 1 ROW ON ERROR CONTINUE RETURN i, q, type(r)"
        ),
        [
            vec![int(0), Value::Null, string("R")],
            vec![int(1), int(1), string("R")],
        ]
    );
    assert_eq!(ints(&run(&db, "MATCH ()-[r]->() RETURN count(r)")), [0]);
}

#[test]
fn on_error_continue_catches_a_unique_violation_of_one_batch() {
    let db = db();
    run(&db, "CREATE CONSTRAINT k FOR (n:K) REQUIRE n.k IS UNIQUE");
    assert_eq!(
        run(
            &db,
            "UNWIND [1, 1, 2] AS k CALL (k) { CREATE (:K {k: k}) } \
             IN TRANSACTIONS OF 1 ROW ON ERROR CONTINUE REPORT STATUS AS s \
             RETURN k, s.committed"
        ),
        [
            vec![int(1), boolean(true)],
            vec![int(1), boolean(false)],
            vec![int(2), boolean(true)],
        ]
    );
    assert_eq!(
        ints(&run(&db, "MATCH (n:K) RETURN n.k ORDER BY n.k")),
        [1, 2]
    );
}

#[test]
fn explain_names_the_error_mode_and_the_status() {
    let db = db();
    let plan = run(
        &db,
        "EXPLAIN UNWIND [1] AS i CALL (i) { CREATE (:N) } \
         IN TRANSACTIONS ON ERROR BREAK REPORT STATUS AS s RETURN s",
    );
    assert!(
        plan.iter().any(|row| row
            .get(2)
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains("on error break, report status"))),
        "{plan:?}"
    );
}

#[test]
fn on_error_continue_still_fails_on_the_memory_limit() {
    let db = rhizodb::OpenOptions::new()
        .max_query_bytes(64 * 1024)
        .in_memory()
        .unwrap();
    assert_eq!(
        error_kind(
            &db,
            "UNWIND range(1, 4) AS i CALL (i) { UNWIND range(1, 100000) AS j \
             WITH collect(j) AS big CREATE (:N {n: size(big)}) } \
             IN TRANSACTIONS OF 1 ROW ON ERROR CONTINUE"
        ),
        ErrorKind::QueryMemoryExceeded
    );
    assert_eq!(count(&db, "N"), 0);
}

#[test]
fn concurrent_transactions_run_one_after_another() {
    let db = db();
    for query in [
        "UNWIND range(1, 5) AS i CALL (i) { CREATE (:N {i: i}) } IN CONCURRENT TRANSACTIONS OF 2 ROWS",
        "UNWIND range(6, 10) AS i CALL (i) { CREATE (:N {i: i}) } \
         IN $n CONCURRENT TRANSACTIONS OF 1 ROW ON ERROR CONTINUE",
    ] {
        db.execute(
            query,
            &rhizodb::Parameters::from([("n", rhizodb::Value::Integer(3))]),
        )
        .unwrap();
    }
    assert_eq!(count(&db, "N"), 10);
    let rows = run(
        &db,
        "UNWIND [1, 0, 2] AS i CALL (i) { CREATE (:M) RETURN 1 / i AS r } \
         IN 4 CONCURRENT TRANSACTIONS OF 1 ROW ON ERROR CONTINUE REPORT STATUS AS s \
         RETURN i, r, s.committed AS ok",
    );
    assert_eq!(
        rows,
        [
            vec![int(1), int(1), rhizodb::Value::Boolean(true)],
            vec![int(0), rhizodb::Value::Null, rhizodb::Value::Boolean(false)],
            vec![int(2), int(0), rhizodb::Value::Boolean(true)],
        ]
    );
    run(&db, "CALL { CREATE (:Z) } IN -1 CONCURRENT TRANSACTIONS");
    assert_eq!(count(&db, "Z"), 1);
    assert_eq!(
        error_kind(&db, "CALL { CREATE (:N) } IN 'two' CONCURRENT TRANSACTIONS"),
        ErrorKind::InvalidArgumentType
    );
    for (query, kind) in [
        (
            "CALL { CREATE (:N) } IN 2 TRANSACTIONS",
            SyntaxErrorKind::UnexpectedToken,
        ),
        (
            "CALL { CREATE (:N) } IN TRANSACTIONS CONCURRENT",
            SyntaxErrorKind::UnexpectedToken,
        ),
        (
            "CALL { CREATE (:N) } IN CONCURRENT CONCURRENT TRANSACTIONS",
            SyntaxErrorKind::UnexpectedToken,
        ),
        (
            "CALL { CREATE (:N) } IN (1 CONCURRENT TRANSACTIONS",
            SyntaxErrorKind::UnexpectedToken,
        ),
    ] {
        assert_eq!(error_kind(&db, query), ErrorKind::Syntax(kind), "{query}");
    }
    assert_eq!(
        error_kind(
            &db,
            "UNWIND [1] AS i CALL (i) { CREATE (:N) } IN i CONCURRENT TRANSACTIONS"
        ),
        ErrorKind::NonConstantExpression
    );
}

#[test]
fn on_error_retry_runs_like_its_fallback_when_nothing_is_transient() {
    let db = db();
    for query in [
        "UNWIND range(1, 4) AS i CALL (i) { CREATE (:N) } IN TRANSACTIONS OF 2 ROWS ON ERROR RETRY",
        "UNWIND [1] AS i CALL (i) { CREATE (:N) } IN TRANSACTIONS ON ERROR RETRY FOR 2 SECONDS",
        "UNWIND [1] AS i CALL (i) { CREATE (:N) } IN TRANSACTIONS ON ERROR RETRY 0.5 SEC THEN FAIL",
        "UNWIND [1] AS i CALL (i) { CREATE (:N) } IN 2 CONCURRENT TRANSACTIONS \
         ON ERROR RETRY FOR $s SECOND THEN BREAK",
    ] {
        db.execute(
            query,
            &rhizodb::Parameters::from([("s", rhizodb::Value::Integer(0))]),
        )
        .unwrap();
    }
    assert_eq!(count(&db, "N"), 7);
    let rows = run(
        &db,
        "UNWIND [1, 0, 2] AS i CALL (i) { CREATE (:M) RETURN 1 / i AS r } \
         IN TRANSACTIONS OF 1 ROW ON ERROR RETRY FOR 5 SECONDS THEN CONTINUE \
         REPORT STATUS AS s RETURN i, r, s.committed AS ok",
    );
    assert_eq!(
        rows,
        [
            vec![int(1), int(1), rhizodb::Value::Boolean(true)],
            vec![int(0), rhizodb::Value::Null, rhizodb::Value::Boolean(false)],
            vec![int(2), int(0), rhizodb::Value::Boolean(true)],
        ]
    );
    assert_eq!(
        error_kind(
            &db,
            "UNWIND [0] AS i CALL (i) { CREATE (:M) RETURN 1 / i AS r } \
             IN TRANSACTIONS ON ERROR RETRY RETURN r"
        ),
        ErrorKind::DivisionByZero
    );
    for (query, kind) in [
        (
            "CALL { CREATE (:N) } IN TRANSACTIONS ON ERROR RETRY FOR -1 SECONDS",
            ErrorKind::InvalidArgumentValue,
        ),
        (
            "CALL { CREATE (:N) } IN TRANSACTIONS ON ERROR RETRY FOR 'a' SECONDS",
            ErrorKind::InvalidArgumentType,
        ),
        (
            "UNWIND [1] AS i CALL (i) { CREATE (:N) } IN TRANSACTIONS ON ERROR RETRY FOR i SECONDS",
            ErrorKind::NonConstantExpression,
        ),
        (
            "CALL { CREATE (:N) } IN TRANSACTIONS ON ERROR RETRY REPORT STATUS AS s",
            ErrorKind::InvalidClauseComposition,
        ),
        (
            "CALL { CREATE (:N) } IN TRANSACTIONS ON ERROR RETRY THEN IGNORE",
            ErrorKind::Syntax(SyntaxErrorKind::UnexpectedToken),
        ),
    ] {
        assert_eq!(error_kind(&db, query), kind, "{query}");
    }
    let plan = run(
        &db,
        "EXPLAIN CALL { CREATE (:N) } IN TRANSACTIONS ON ERROR RETRY THEN CONTINUE",
    );
    assert!(
        plan.iter().any(|row| row
            .get(2)
            .and_then(rhizodb::Value::as_str)
            .is_some_and(|text| text.contains("on error retry then continue"))),
        "{plan:?}"
    );
}
