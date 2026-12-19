mod support;

use rhizodb::ErrorKind;
use rhizodb::SyntaxErrorKind;
use rhizodb::Value;
use support::*;

fn people() -> rhizodb::Database {
    let db = db();
    run(
        &db,
        "CREATE (:P {name: 'Alice', age: 65}), (:P {name: 'Bob', age: 25}), \
         (:P {name: 'Carl', age: 41})",
    );
    db
}

#[test]
fn the_first_branch_whose_condition_holds_runs() {
    let db = db();
    for (query, expected) in [
        (
            "WHEN false THEN RETURN 1 AS x WHEN true THEN RETURN 2 AS x ELSE RETURN 3 AS x",
            vec![vec![int(2)]],
        ),
        (
            "WHEN null THEN RETURN 1 AS x WHEN 1 = 2 THEN RETURN 2 AS x ELSE RETURN 3 AS x",
            vec![vec![int(3)]],
        ),
        (
            "WHEN true THEN RETURN 1 AS x WHEN true THEN RETURN 2 AS x",
            vec![vec![int(1)]],
        ),
        ("WHEN false THEN RETURN 1 AS x", Vec::new()),
    ] {
        assert_eq!(run(&db, query), expected, "{query}");
        assert_eq!(columns(&db, query), ["x"], "{query}");
    }
}

#[test]
fn a_branch_is_a_whole_query_with_or_without_braces() {
    let db = people();
    assert_eq!(
        run(
            &db,
            "WHEN 1 = 2 THEN RETURN 'none' AS name \
             ELSE { MATCH (p:P) WHERE p.age > 30 RETURN p.name AS name ORDER BY name }"
        ),
        [[string("Alice")], [string("Carl")]]
    );
}

#[test]
fn inside_call_each_row_chooses_its_branch() {
    let db = people();
    assert_eq!(
        run(
            &db,
            "MATCH (p:P) CALL (p) { WHEN p.age > 60 THEN RETURN 'old' AS g \
             WHEN p.age > 40 THEN RETURN 'mid' AS g ELSE RETURN 'young' AS g } \
             RETURN p.name, g ORDER BY p.name"
        ),
        [
            [string("Alice"), string("old")],
            [string("Bob"), string("young")],
            [string("Carl"), string("mid")],
        ]
    );
    assert_eq!(
        run(
            &db,
            "MATCH (p:P) OPTIONAL CALL (p) { WHEN p.age > 60 THEN RETURN 'old' AS g } \
             RETURN p.name, g ORDER BY p.name"
        ),
        [
            [string("Alice"), string("old")],
            [string("Bob"), Value::Null],
            [string("Carl"), Value::Null],
        ]
    );
}

#[test]
fn a_condition_is_read_once_for_each_row_before_its_branch_writes() {
    let db = people();
    run(
        &db,
        "MATCH (p:P) WITH p ORDER BY p.name CALL (p) { \
         WHEN NOT EXISTS { MATCH (:Tag) } THEN CREATE (:Tag {by: p.name, n: 0}) \
         ELSE MATCH (t:Tag) SET t.n = t.n + 1 }",
    );
    assert_eq!(
        run(&db, "MATCH (t:Tag) RETURN t.by, t.n"),
        [[string("Alice"), int(2)]]
    );
    run(&db, "WHEN true THEN CREATE (:W) ELSE CREATE (:Never)");
    assert_eq!(ints(&run(&db, "MATCH (w:W) RETURN count(w)")), [1]);
    assert_eq!(ints(&run(&db, "MATCH (n:Never) RETURN count(n)")), [0]);
}

#[test]
fn conditions_see_the_variables_the_call_imports() {
    let db = db();
    assert_eq!(
        run(
            &db,
            "WITH 5 AS v CALL (v) { WHEN v > 1 THEN RETURN v AS x } RETURN x"
        ),
        [[int(5)]]
    );
    assert_eq!(
        run(
            &db,
            "WITH 5 AS v CALL (*) { WHEN v > 9 THEN RETURN 0 AS x ELSE RETURN v AS x } RETURN x"
        ),
        [[int(5)]]
    );
    assert_eq!(
        error_kind(
            &db,
            "WITH 5 AS v CALL { WHEN v > 1 THEN RETURN 1 AS x } RETURN x"
        ),
        ErrorKind::UndefinedVariable
    );
}

#[test]
fn every_branch_returns_the_same_columns() {
    let db = db();
    for query in [
        "WHEN true THEN RETURN 1 AS x ELSE RETURN 2 AS y",
        "WHEN true THEN RETURN 1 AS x ELSE RETURN 2 AS x, 3 AS y",
        "WHEN true THEN RETURN 1 AS x ELSE CREATE (:N)",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::DifferentColumnsInUnion,
            "{query}"
        );
    }
    assert_eq!(
        error_kind(&db, "WHEN 1 THEN RETURN 1 AS x"),
        ErrorKind::InvalidArgumentType
    );
}

#[test]
fn it_stands_where_a_query_starts_and_not_in_next_or_expression_subqueries() {
    let db = people();
    assert_eq!(
        error_kind(&db, "MATCH (n) WHEN true THEN RETURN 1 AS x"),
        ErrorKind::Syntax(SyntaxErrorKind::UnexpectedToken)
    );
    for query in [
        "WHEN true THEN RETURN 1 AS x NEXT RETURN x",
        "RETURN 1 AS x NEXT WHEN x = 1 THEN RETURN 'one' AS y",
        "WHEN true THEN RETURN 1 AS x UNION RETURN 2 AS x",
        "RETURN 2 AS x UNION WHEN true THEN RETURN 1 AS x",
        "UNWIND [1] AS i CALL (i) { WHEN i = 1 THEN RETURN 'a' AS t UNION RETURN 'b' AS t } \
         RETURN t",
        "MATCH (p:P) WHERE EXISTS { WHEN p.age > 60 THEN RETURN 1 AS one } RETURN p",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::Syntax(SyntaxErrorKind::UnsupportedFeature),
            "{query}"
        );
    }
}

#[test]
fn explain_marks_each_part_and_call_as_conditional() {
    let db = db();
    let texts = |query: &str| -> Vec<String> {
        run(&db, query)
            .iter()
            .filter_map(|row| row.get(2).and_then(Value::as_str).map(str::to_owned))
            .collect()
    };
    let top = texts("EXPLAIN WHEN true THEN RETURN 1 AS x ELSE RETURN 2 AS x");
    for part in ["1 of 2, chosen by WHEN", "2 of 2, chosen by WHEN"] {
        assert!(top.iter().any(|text| text == part), "{top:?}");
    }
    let call = texts(
        "EXPLAIN UNWIND [1] AS i CALL (i) { WHEN i = 1 THEN RETURN 1 AS x ELSE RETURN 2 AS x } \
         RETURN x",
    );
    assert!(
        call.iter()
            .any(|text| text.contains("2 branches, run from each row, conditional")),
        "{call:?}"
    );
}

#[test]
fn a_whole_query_streams_the_branch_it_chooses() {
    let db = rhizodb::OpenOptions::new()
        .max_query_bytes(1 << 20)
        .in_memory()
        .unwrap();
    let mut statement = db
        .prepare(
            "WHEN $go THEN UNWIND range(1, 10000000) AS i RETURN i ELSE RETURN 0 AS i",
            &rhizodb::Parameters::from([("go".to_owned(), Value::from(true))]),
        )
        .unwrap();
    let first: Vec<_> = statement.rows().take(2).collect::<Result<_, _>>().unwrap();
    assert_eq!(first, [[int(1)], [int(2)]]);
}

#[test]
fn a_branch_sees_only_the_variables_its_call_imports() {
    let db = db();
    assert_eq!(
        error_kind(
            &db,
            "WITH 1 AS a CALL { WHEN true THEN WITH a RETURN a AS b } RETURN b"
        ),
        ErrorKind::UndefinedVariable
    );
    assert_eq!(
        run(
            &db,
            "WITH 1 AS a CALL (a) { WHEN a = 1 THEN RETURN a AS b } RETURN b"
        ),
        [[int(1)]]
    );
}
