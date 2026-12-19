mod support;

use rhizodb::ErrorKind;
use rhizodb::Value;
use support::*;

#[test]
fn all_reduce_checks_the_predicate_on_each_accumulated_value() {
    let db = db();
    let cases = [
        (
            "allReduce(acc = 0, x IN [1, 2, 3] | acc + x, acc < 10)",
            Value::Boolean(true),
        ),
        (
            "allReduce(acc = 0, x IN [1, 2, 3] | acc + x, acc < 6)",
            Value::Boolean(false),
        ),
        (
            "allReduce(acc = 0, x IN [1, 2, 3] | acc + x, acc <= 6)",
            Value::Boolean(true),
        ),
        (
            "allReduce(acc = 100, x IN [] | acc + x, acc < 0)",
            Value::Boolean(true),
        ),
        (
            "allReduce(acc = 0, x IN null | acc + x, acc < 0)",
            Value::Null,
        ),
        (
            "allReduce(acc = 0, x IN [1, null, 2] | acc + x, acc < 10)",
            Value::Null,
        ),
        (
            "allReduce(acc = 0, x IN [1, null, 20] | x, acc < 10)",
            Value::Boolean(false),
        ),
        (
            "allReduce(acc = 0, x IN [5, 4, 3] | x, x = acc)",
            Value::Boolean(true),
        ),
        (
            "ALLREDUCE(acc = '', s IN ['a', 'b'] | acc + s, size(acc) < 3)",
            Value::Boolean(true),
        ),
    ];
    for (expression, expected) in cases {
        let query = format!("RETURN {expression} AS v");
        assert_eq!(single(&db, &query), expected, "{query}");
    }
}

#[test]
fn all_reduce_compares_neighbours_through_a_map_accumulator() {
    let db = db();
    let increasing = "allReduce(span = {}, s IN years | {previous: span.current, current: s}, \
                      (span.previous IS NULL OR span.previous < span.current) AND span.current > 2000)";
    for (years, expected) in [
        ("[2005, 2010, 2012]", true),
        ("[2005, 2003, 2012]", false),
        ("[1999, 2010]", false),
    ] {
        let query = format!("WITH {years} AS years RETURN {} AS v", increasing);
        assert_eq!(single(&db, &query), Value::Boolean(expected), "{years}");
    }
}

#[test]
fn all_reduce_filters_paths_in_where() {
    let db = db();
    run(
        &db,
        "CREATE (:P {age: 10})-[:K]->(:P {age: 20})-[:K]->(:P {age: 30})",
    );
    assert_eq!(
        ints(&run(
            &db,
            "MATCH p = (a:P)-[:K*]->(b:P) WHERE allReduce(acc = 0, n IN nodes(p) | acc + n.age, acc <= 30) \
             RETURN length(p) AS l ORDER BY l"
        )),
        [1]
    );
    assert_eq!(
        ints(&run(
            &db,
            "MATCH (a:P {age: 10})-[r:K]->{1,2}(b) \
             WHERE allReduce(acc = a.age, k IN r | acc + endNode(k).age, acc < 40) \
             RETURN size(r) AS l"
        )),
        [1]
    );
}

#[test]
fn reduce_without_a_predicate_is_unchanged_and_the_predicate_needs_all_reduce() {
    let db = db();
    assert_eq!(
        single(&db, "RETURN reduce(acc = 0, x IN [1, 2, 3] | acc + x) AS v"),
        int(6)
    );
    for query in [
        "RETURN reduce(acc = 0, x IN [1] | acc + x, acc > 0) AS v",
        "RETURN allReduce(acc = 0, x IN [1] | acc + x) AS v",
    ] {
        assert!(
            matches!(error_kind(&db, query), ErrorKind::Syntax(_)),
            "{query}"
        );
    }
    assert_eq!(
        error_kind(
            &db,
            "RETURN allReduce(acc = 0, x IN [1] | acc + x, count(*) > 0) AS v"
        ),
        ErrorKind::InvalidAggregation
    );
}

#[test]
fn all_reduce_reads_outer_variables_and_skips_the_initial_value() {
    let db = db();
    assert_eq!(
        single(
            &db,
            "WITH 10 AS cap RETURN allReduce(acc = 0, x IN [1, 2] | acc + x, acc < cap) AS v"
        ),
        boolean(true)
    );
    assert_eq!(
        single(
            &db,
            "WITH 2 AS cap CALL () { RETURN 1 AS one } \
             RETURN allReduce(acc = 0, x IN [1, 2] | acc + x, acc < cap) AS v"
        ),
        boolean(false)
    );
    assert_eq!(
        single(
            &db,
            "UNWIND [3] AS cap RETURN EXISTS { WITH 1 AS one WHERE allReduce(acc = 0, x IN [1, 2] | acc + x, acc <= cap) } AS v"
        ),
        boolean(true)
    );
    assert_eq!(
        single(
            &db,
            "RETURN allReduce(acc = 100, x IN [1] | 0, acc < 10) AS v"
        ),
        boolean(true)
    );
}

#[test]
fn all_reduce_rejects_bad_predicates_and_names() {
    let db = db();
    assert_eq!(
        error_kind(
            &db,
            "WITH [1] AS l RETURN allReduce(acc = 0, x IN l | acc + x, acc) AS v"
        ),
        ErrorKind::TypeMismatch
    );
    assert_eq!(
        error_kind(&db, "RETURN allReduce(x = 0, x IN [1] | x, true) AS v"),
        ErrorKind::VariableAlreadyBound
    );
    assert_eq!(
        single(
            &db,
            "WITH {allReduce: 1} AS allReduce RETURN allReduce.allReduce AS v"
        ),
        int(1)
    );
}

#[test]
fn all_reduce_grows_a_built_accumulator_in_linear_time() {
    let db = db();
    assert_eq!(
        single(
            &db,
            "RETURN allReduce(l = [], i IN range(1, 100000) | l + i, size(l) > 0) AS v"
        ),
        boolean(true)
    );
    assert_eq!(
        single(
            &db,
            "RETURN allReduce(s = '', i IN range(1, 100000) | s + 'x', size(s) > 0) AS v"
        ),
        boolean(true)
    );
}

#[test]
fn show_functions_lists_all_reduce_as_a_predicate() {
    let db = db();
    assert_eq!(
        run(
            &db,
            "SHOW FUNCTIONS YIELD name, category, returnDescription WHERE name = 'allReduce' \
             RETURN category, returnDescription"
        ),
        [vec![string("Predicate"), string("BOOLEAN")]]
    );
}
