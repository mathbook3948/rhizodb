//! The list functions of the `coll` namespace, against the examples and rules of Neo4j's Cypher
//! manual.

mod support;

use rhizodb::ErrorKind;
use rhizodb::Value;
use support::*;

fn value(query: &str) -> Value {
    let db = db();
    let mut rows = run(&db, &format!("RETURN {query} AS v"));
    assert_eq!(rows.len(), 1, "{query}");
    rows.remove(0).remove(0)
}

fn ints(items: &[i64]) -> Value {
    list(items.iter().map(|&item| int(item)))
}

#[test]
fn distinct_keeps_the_first_of_equal_values_in_order() {
    assert_eq!(
        value("coll.distinct([1, 3, 2, 4, 2, 3, 1])"),
        ints(&[1, 3, 2, 4])
    );
    assert_eq!(
        value("coll.distinct([1, true, true, null, 'a', false, true, 1, null])"),
        list([
            int(1),
            Value::Boolean(true),
            Value::Null,
            string("a"),
            Value::Boolean(false),
        ])
    );
    assert_eq!(
        value("coll.distinct([1, 1.0, [1], [1.0]])"),
        list([int(1), ints(&[1])])
    );
    assert_eq!(value("coll.distinct(null)"), Value::Null);
}

#[test]
fn flatten_opens_nested_lists_down_to_a_depth() {
    assert_eq!(
        value("coll.flatten(['a', ['b', ['c']]], 2)"),
        list(["a", "b", "c"].map(string))
    );
    assert_eq!(
        value("coll.flatten(['a', ['b', ['c']]])"),
        list([string("a"), string("b"), list([string("c")])])
    );
    assert_eq!(
        value("coll.flatten([[1], 2], 0)"),
        list([ints(&[1]), int(2)])
    );
    assert_eq!(value("coll.flatten([[1], 2], null)"), Value::Null);
    assert_eq!(value("coll.flatten(null, 1)"), Value::Null);
    assert_eq!(
        error_kind(&db(), "RETURN coll.flatten([1], -1)"),
        ErrorKind::InvalidArgumentValue
    );
}

#[test]
fn has_all_any_and_none_of_compare_as_in_does() {
    for (query, expected) in [
        ("coll.hasAllOf([1, 2, 3, 4], [2, 4])", Value::Boolean(true)),
        (
            "coll.hasAllOf([1, 2, 3], [1, 1, 2, 2, 3, 3])",
            Value::Boolean(true),
        ),
        ("coll.hasAllOf([1, 2, 3], [3, 4])", Value::Boolean(false)),
        ("coll.hasAllOf([1, 2, 3], [1, null])", Value::Null),
        ("coll.hasAllOf([1, 2], [3, null])", Value::Boolean(false)),
        ("coll.hasAllOf([1], [])", Value::Boolean(true)),
        ("coll.hasAnyOf([1, 2, 3], [3, 4, 5])", Value::Boolean(true)),
        ("coll.hasAnyOf([1, 2, 3], [4, 5, 6])", Value::Boolean(false)),
        ("coll.hasAnyOf([1, null], [3])", Value::Null),
        ("coll.hasAnyOf([1, 2], [1, null])", Value::Boolean(true)),
        ("coll.hasAnyOf([], [1])", Value::Boolean(false)),
        ("coll.hasNoneOf([1, 2, 3], [4, 5, 6])", Value::Boolean(true)),
        (
            "coll.hasNoneOf([1, 2, 3], [3, 4, 5])",
            Value::Boolean(false),
        ),
        ("coll.hasNoneOf([1, null], [3])", Value::Null),
        ("coll.hasNoneOf([1], [])", Value::Boolean(true)),
        ("coll.hasAllOf(null, [1])", Value::Null),
        ("coll.hasAnyOf([1], null)", Value::Null),
    ] {
        assert_eq!(value(query), expected, "{query}");
    }
}

#[test]
fn index_of_finds_the_first_equal_item() {
    assert_eq!(value("coll.indexOf(['a', 'b', 'c', 'c'], 'c')"), int(2));
    assert_eq!(value("coll.indexOf([1, 'b', false], 4.3)"), int(-1));
    assert_eq!(value("coll.indexOf([1, 2], 2.0)"), int(1));
    assert_eq!(value("coll.indexOf([1, 2], null)"), Value::Null);
    assert_eq!(value("coll.indexOf(null, 1)"), Value::Null);
}

#[test]
fn insert_and_remove_take_an_index_inside_the_list() {
    assert_eq!(
        value("coll.insert([true, 'a', 1, 5.4], 1, false)"),
        list([
            Value::Boolean(true),
            Value::Boolean(false),
            string("a"),
            int(1),
            Value::Float(5.4),
        ])
    );
    assert_eq!(value("coll.insert([1], 1, 2)"), ints(&[1, 2]));
    assert_eq!(
        value("coll.insert([1], 0, null)"),
        list([Value::Null, int(1)])
    );
    assert_eq!(value("coll.insert([1], null, 2)"), Value::Null);
    assert_eq!(
        value("coll.remove([true, 'a', 1, 5.4], 1)"),
        list([Value::Boolean(true), int(1), Value::Float(5.4)])
    );
    assert_eq!(value("coll.remove([1], null)"), Value::Null);
    let db = db();
    for query in [
        "RETURN coll.insert([1], 2, 0)",
        "RETURN coll.insert([1], -1, 0)",
        "RETURN coll.remove([1], 1)",
        "RETURN coll.remove([1], -1)",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::InvalidArgumentValue,
            "{query}"
        );
    }
}

#[test]
fn min_max_and_sort_follow_the_order_of_order_by() {
    let db = db();
    for list in [
        "[true, 'a', 1, 5.4]",
        "[3, null, 1, 2.5]",
        "[[2], [1, 2], 'b', {a: 1}, false]",
        "[]",
        "[1, 1.0, 2.0, 2]",
    ] {
        let by_order = run(
            &db,
            &format!(
                "UNWIND {list} AS x WITH x ORDER BY x RETURN collect(x) AS sorted, \
                 min(x) AS least, max(x) AS most"
            ),
        );
        let by_coll = run(
            &db,
            &format!(
                "WITH {list} AS l RETURN [x IN coll.sort(l) WHERE x IS NOT NULL] AS sorted, \
                 coll.min(l) AS least, coll.max(l) AS most"
            ),
        );
        assert_eq!(by_coll, by_order, "{list}");
    }
    assert_eq!(
        value("coll.sort([2, null, 1])"),
        list([int(1), int(2), Value::Null])
    );
    assert_eq!(value("coll.max(null)"), Value::Null);
    assert_eq!(value("coll.min([null])"), Value::Null);
}

#[test]
fn zip_pairs_the_items_at_each_index_padded_with_nulls() {
    assert_eq!(
        value("coll.zip([1, 2, 3], ['a', 'b', 'c'])"),
        list([
            list([int(1), string("a")]),
            list([int(2), string("b")]),
            list([int(3), string("c")]),
        ])
    );
    assert_eq!(
        value("coll.zip([1, 2], ['a', 'b'], [true, false], [null])"),
        list([
            list([int(1), string("a"), Value::Boolean(true), Value::Null]),
            list([int(2), string("b"), Value::Boolean(false), Value::Null]),
        ])
    );
    assert_eq!(
        value("coll.zip([1, 2, 3, 4], ['a', 'b', 'c'])").to_string(),
        value("[[1, 'a'], [2, 'b'], [3, 'c'], [4, null]]").to_string()
    );
    assert_eq!(value("coll.zip([1], null)"), Value::Null);
    assert_eq!(value("coll.zip([], [])"), list([]));
    assert_eq!(
        error_kind(&db(), "RETURN coll.zip([1])"),
        ErrorKind::InvalidNumberOfArguments
    );
}

#[test]
fn a_list_a_function_builds_stays_within_the_value_limits() {
    let db = rhizodb::OpenOptions::new()
        .max_value_items(500)
        .in_memory()
        .unwrap();
    assert_eq!(
        run(
            &db,
            "RETURN size(coll.flatten([range(1, 240), range(1, 240)])) AS n"
        ),
        [vec![int(480)]]
    );
    for query in [
        "RETURN coll.zip(range(1, 300), range(1, 300))",
        "RETURN coll.insert(range(1, 500), 0, 0)",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::NumberOutOfRange,
            "{query}"
        );
    }
    assert_eq!(
        run(&db, "RETURN size(coll.sort(range(1, 500))) AS n"),
        [vec![int(500)]]
    );
}
