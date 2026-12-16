mod support;

use rhizodb::ErrorKind;
use rhizodb::Value;
use support::*;

fn sorted(db: &rhizodb::Database, query: &str) -> Vec<Vec<Value>> {
    let mut rows = run(db, query);
    rows.sort_by_key(|row| format!("{row:?}"));
    rows
}

#[test]
fn foreach_runs_its_clauses_once_for_each_item_and_keeps_each_row_once() {
    let db = db();
    assert_eq!(
        run(
            &db,
            "UNWIND [0, 1, 2] AS i \
             FOREACH (x IN range(1, i) | CREATE (:N {i: i, x: x})) \
             RETURN i",
        ),
        [[int(0)], [int(1)], [int(2)]]
    );
    assert_eq!(
        sorted(&db, "MATCH (n:N) RETURN n.i, n.x"),
        [[int(1), int(1)], [int(2), int(1)], [int(2), int(2)]]
    );
}

#[test]
fn foreach_sees_outer_variables_and_the_writes_of_items_before() {
    let db = db();
    run(
        &db,
        "CREATE (:P {k: 1})-[:T]->(:P {k: 2})-[:T]->(:P {k: 3})",
    );
    run(
        &db,
        "MATCH p = (:P {k: 1})-[:T*]->(:P {k: 3}) \
         FOREACH (n IN nodes(p) | SET n.marked = true) \
         FOREACH (r IN relationships(p) | SET r.seen = 1)",
    );
    assert_eq!(
        run(&db, "MATCH (n:P) WHERE n.marked RETURN count(n)"),
        [[int(3)]]
    );
    assert_eq!(
        run(&db, "MATCH ()-[r:T {seen: 1}]->() RETURN count(r)"),
        [[int(2)]]
    );
    run(
        &db,
        "CREATE (s:S) FOREACH (x IN [1, 2, 1] | MERGE (s)-[:HAS]->(:V {x: x}))",
    );
    assert_eq!(
        sorted(&db, "MATCH (:S)-[:HAS]->(v) RETURN v.x"),
        [[int(1)], [int(2)]]
    );
}

#[test]
fn foreach_nests_and_what_it_binds_stays_inside() {
    let db = db();
    run(
        &db,
        "FOREACH (x IN [1, 2] | FOREACH (y IN [10, 20] | CREATE (:Y {v: x + y})))",
    );
    assert_eq!(
        sorted(&db, "MATCH (y:Y) RETURN y.v"),
        [[int(11)], [int(12)], [int(21)], [int(22)]]
    );
    assert_eq!(
        error_kind(&db, "FOREACH (x IN [1] | CREATE (a:A)) RETURN a"),
        ErrorKind::UndefinedVariable
    );
    assert_eq!(
        error_kind(&db, "FOREACH (x IN [1] | CREATE (:A)) RETURN x"),
        ErrorKind::UndefinedVariable
    );
    assert_eq!(
        error_kind(&db, "WITH 1 AS x FOREACH (x IN [1] | CREATE (:A))"),
        ErrorKind::VariableAlreadyBound
    );
}

#[test]
fn foreach_takes_a_list_or_null_and_runs_once_for_another_value_it_could_not_see() {
    let db = db();
    run(&db, "FOREACH (x IN null | CREATE (:Z))");
    run(&db, "FOREACH (x IN [] | CREATE (:Z))");
    assert_eq!(run(&db, "MATCH (z:Z) RETURN count(z)"), [[int(0)]]);
    assert_eq!(
        error_kind(&db, "FOREACH (x IN 5 | CREATE (:Z))"),
        ErrorKind::InvalidArgumentType
    );
    run(&db, "UNWIND [5] AS v FOREACH (x IN v | CREATE (:Z {x: x}))");
    assert_eq!(run(&db, "MATCH (z:Z) RETURN z.x"), [[int(5)]]);
}

#[test]
fn foreach_holds_only_updating_clauses_and_is_one_itself() {
    let db = db();
    for query in [
        "FOREACH (x IN [1] | MATCH (n) SET n.y = 1)",
        "FOREACH (x IN [1] | RETURN x)",
        "FOREACH (x IN [1] | )",
        "FOREACH (x IN [1] CREATE ())",
        "FOREACH x IN [1] | CREATE ()",
    ] {
        assert!(
            matches!(error_kind(&db, query), ErrorKind::Syntax(_)),
            "{query}"
        );
    }
    assert_eq!(
        error_kind(&db, "FOREACH (x IN [1] | CREATE (:A)) MATCH (a:A) RETURN a"),
        ErrorKind::InvalidClauseComposition
    );
    assert_eq!(
        error_kind(&db, "RETURN EXISTS { FOREACH (x IN [1] | CREATE ()) }"),
        ErrorKind::InvalidClauseComposition
    );
    assert_eq!(
        run(
            &db,
            "FOREACH (x IN [1] | CREATE (:A)) WITH * MATCH (a:A) RETURN count(a)"
        ),
        [[int(1)]]
    );
}
