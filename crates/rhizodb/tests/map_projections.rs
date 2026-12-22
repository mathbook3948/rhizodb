//! Map projections: `variable {.key, .*, name, key: value}` over nodes, relationships, and maps.

mod support;

use rhizodb::ErrorKind;
use rhizodb::Value;
use support::boolean;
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

#[test]
fn a_variable_named_like_a_subquery_keyword_takes_a_projection() {
    let db = db();
    for name in ["value", "count", "collect", "exists", "VALUE", "Count"] {
        assert_eq!(
            run(
                &db,
                &format!(
                    "WITH {{id: 1, name: 'x'}} AS {name}, 2 AS other \
                     RETURN {name} {{.id, .name}}, {name} {{.*}}, {name} {{}}, {name} {{other}}, \
                     {name} {{other, .id}}, {name} {{match: other}}, {name} {{return: 1, .id}}"
                )
            ),
            [[
                map(&[("id", int(1)), ("name", string("x"))]),
                map(&[("id", int(1)), ("name", string("x"))]),
                map(&[]),
                map(&[("other", int(2))]),
                map(&[("other", int(2)), ("id", int(1))]),
                map(&[("match", int(2))]),
                map(&[("return", int(1)), ("id", int(1))]),
            ]],
            "{name}"
        );
    }
    run(&db, "INSERT (:P {n: 1})-[:K]->(:P {n: 2})");
    assert_eq!(
        run(
            &db,
            "MATCH (count:P {n: 1}) \
             RETURN count {.n}, COUNT { (count)-->() }, COUNT { MATCH (count)-->(x) RETURN x }, \
             EXISTS { (count)-->() }, EXISTS { MATCH (count) }, COLLECT { RETURN 1 }, \
             VALUE { RETURN 2 }, COUNT { p = (count)-->() }"
        ),
        [[
            map(&[("n", int(1))]),
            int(1),
            int(1),
            boolean(true),
            boolean(true),
            list([int(1)]),
            int(2),
            int(1),
        ]]
    );
    assert_eq!(
        error_kind(&db, "RETURN EXISTS { FINISH }"),
        ErrorKind::InvalidClauseComposition
    );
}
