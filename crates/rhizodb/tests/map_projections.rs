//! Map projections: `variable {.key, .*, name, key: value}` over nodes, relationships, and maps.

mod support;

use rhizodb::ErrorKind;
use rhizodb::Value;
use support::db;
use support::error_kind;
use support::int;
use support::list;
use support::map;
use support::run;
use support::single;
use support::string;

fn graph() -> rhizodb::Database {
    let db = db();
    run(
        &db,
        "CREATE (a:P {n: 1, m: 'x'})-[:K {w: 5}]->(:P {n: 2}), (a)-[:K {w: 6}]->(:P {n: 3})",
    );
    db
}

#[test]
fn a_property_selector_reads_the_property_and_a_missing_one_is_null() {
    let db = graph();
    assert_eq!(
        single(&db, "MATCH (a:P {n: 1}) RETURN a {.n, .m, .gone}"),
        map(&[("gone", Value::Null), ("m", string("x")), ("n", int(1))])
    );
}

#[test]
fn entries_go_in_from_left_to_right_so_a_later_one_wins() {
    let db = graph();
    assert_eq!(
        single(&db, "MATCH (a:P {n: 1}) RETURN a {.*, m: 'y', extra: true}"),
        map(&[
            ("extra", Value::Boolean(true)),
            ("m", string("y")),
            ("n", int(1)),
        ])
    );
    assert_eq!(
        single(&db, "MATCH (a:P {n: 1}) RETURN a {m: 'y', .*}"),
        map(&[("m", string("x")), ("n", int(1))])
    );
}

#[test]
fn a_variable_selector_takes_the_name_and_value_of_the_variable() {
    let db = graph();
    assert_eq!(
        run(
            &db,
            "MATCH (:P {n: 1})-[k]->(b) WITH b, k.w AS w RETURN b {.n, w} ORDER BY w"
        ),
        [
            [map(&[("n", int(2)), ("w", int(5))])],
            [map(&[("n", int(3)), ("w", int(6))])],
        ]
    );
}

#[test]
fn relationships_and_maps_project_like_nodes() {
    let db = graph();
    assert_eq!(
        run(&db, "MATCH ()-[k:K]->() RETURN k {.*} ORDER BY k.w"),
        [[map(&[("w", int(5))])], [map(&[("w", int(6))])]]
    );
    assert_eq!(
        single(&db, "WITH {x: 1, y: 2} AS m RETURN m {.x, .*, z: 3}"),
        map(&[("x", int(1)), ("y", int(2)), ("z", int(3))])
    );
}

#[test]
fn the_projection_of_null_is_null_and_of_another_value_is_a_type_error() {
    let db = graph();
    assert_eq!(
        single(&db, "OPTIONAL MATCH (z:Missing) RETURN z {.n, k: 1}"),
        Value::Null
    );
    assert_eq!(
        error_kind(&db, "UNWIND [5] AS x RETURN x {.n}"),
        ErrorKind::TypeMismatch
    );
    assert_eq!(
        error_kind(&db, "RETURN missing {.n}"),
        ErrorKind::UndefinedVariable
    );
}

#[test]
fn a_projection_that_aggregates_groups_by_its_variable() {
    let db = graph();
    assert_eq!(
        single(
            &db,
            "MATCH (a:P)-[:K]->(b) RETURN a {.n, next: collect(b {.n}), count: count(*)}"
        ),
        map(&[
            ("count", int(2)),
            ("n", int(1)),
            ("next", list([map(&[("n", int(2))]), map(&[("n", int(3))])])),
        ])
    );
    assert_eq!(
        single(
            &db,
            "MATCH (a:P)-[:K]->() WITH a {.m, count: count(*)} AS row RETURN row"
        ),
        map(&[("count", int(2)), ("m", string("x"))])
    );
}

#[test]
fn projections_nest_and_read_like_any_map() {
    let db = graph();
    assert_eq!(
        single(
            &db,
            "MATCH (a:P {n: 1}) RETURN a {.n, inner: a {.m}}.inner.m"
        ),
        string("x")
    );
    assert_eq!(
        run(
            &db,
            "MATCH (a:P) WHERE a {.n}.n > 1 RETURN a.n ORDER BY a.n"
        ),
        [[int(2)], [int(3)]]
    );
}
