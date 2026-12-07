//! A match begins at the node of its pattern that the row binds or that a lookup serves, and
//! still gives the rows, paths, and errors of the pattern as written.

mod support;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::IndexTarget;
use rhizodb::Parameters;
use rhizodb::Value;
use support::*;

/// A chain `a -> b -> c` of `T` relationships, a second `T` from `a` to `b`, and a `Q` node that
/// no relationship touches.
fn chain() -> Database {
    let db = db();
    run(
        &db,
        "INSERT (a:P {name: 'a'}), (b:P {name: 'b'}), (c:P {name: 'c'}), (:Q {k: 0}), \
         (a)-[:T {name: 'ab'}]->(b), (b)-[:T {name: 'bc'}]->(c), (a)-[:T {name: 'ab2'}]->(b)",
    );
    db
}

fn rows(db: &Database, query: &str, parameters: &Parameters) -> Result<Vec<Vec<Value>>, ErrorKind> {
    db.execute(query, parameters)
        .map(|result| result.rows().to_vec())
        .map_err(|error| error.kind())
}

fn strings(items: &[&str]) -> Value {
    list(items.iter().map(|item| string(item)))
}

#[test]
fn a_path_bound_at_its_end_keeps_its_written_order() {
    let db = chain();
    for query in [
        "MATCH (c:P {name: 'c'}) MATCH p = (a)-[:T]->(b)-[:T]->(c) \
         RETURN [n IN nodes(p) | n.name], [r IN relationships(p) | r.name] AS rs ORDER BY rs",
        "MATCH (b:P {name: 'b'}) MATCH p = (a)-[:T]->(b)-[:T]->(c) \
         RETURN [n IN nodes(p) | n.name], [r IN relationships(p) | r.name] AS rs ORDER BY rs",
        "MATCH (c:P {name: 'c'}) MATCH p = (a)-[:T*2]->(c) \
         RETURN [n IN nodes(p) | n.name], [r IN relationships(p) | r.name] AS rs ORDER BY rs",
    ] {
        assert_eq!(
            run(&db, query),
            [
                vec![strings(&["a", "b", "c"]), strings(&["ab", "bc"])],
                vec![strings(&["a", "b", "c"]), strings(&["ab2", "bc"])],
            ],
            "{query}"
        );
    }
}

#[test]
fn a_variable_length_list_bound_at_its_end_keeps_its_written_order() {
    let db = chain();
    let query = "MATCH (c:P {name: 'c'}) MATCH (a)-[rs:T*1..2]->(c) \
                 RETURN a.name AS a, [r IN rs | r.name] AS rs ORDER BY a, rs";
    assert_eq!(
        run(&db, query),
        [
            vec![string("a"), strings(&["ab", "bc"])],
            vec![string("a"), strings(&["ab2", "bc"])],
            vec![string("b"), strings(&["bc"])],
        ]
    );
}

#[test]
fn a_match_from_a_bound_later_node_keeps_direction_and_multiplicity() {
    let db = chain();
    assert_eq!(
        run(
            &db,
            "MATCH (b:P {name: 'b'}) MATCH (x)-[r:T]->(b) RETURN x.name, r.name ORDER BY r.name"
        ),
        [
            vec![string("a"), string("ab")],
            vec![string("a"), string("ab2")],
        ]
    );
    assert_eq!(
        run(
            &db,
            "MATCH (b:P {name: 'b'}) OPTIONAL MATCH (x)-[:T]->(y)-[:T]->(b) RETURN x, y"
        ),
        [vec![Value::Null, Value::Null]]
    );
    assert_eq!(
        single(
            &db,
            "MATCH (b:P {name: 'b'}) MATCH (x)-[r]-(b)-[s]-(y) RETURN count(*)"
        ),
        int(6)
    );
}

#[test]
fn a_bound_later_node_starts_the_match() {
    let db = chain();
    let trap = Parameters::new().with("zero", 0i64);
    let query = "MATCH (q:Q) MATCH (a:P {name: 1 / $zero})-[:T]->(q) RETURN a";
    assert_eq!(rows(&db, query, &trap), Ok(Vec::new()));
    let query = "MATCH (a:P {name: 1 / $zero})-[:T]->(q:Q) RETURN a";
    assert_eq!(rows(&db, query, &trap), Err(ErrorKind::DivisionByZero));
}

#[test]
fn a_later_node_that_an_index_serves_starts_the_match() {
    let db = chain();
    let trap = Parameters::new().with("zero", 0i64);
    let query = "MATCH (a:P {k: 1 / $zero})-[:T]->(b:P {name: 'z'}) RETURN a";
    assert_eq!(rows(&db, query, &trap), Err(ErrorKind::DivisionByZero));
    db.create_property_index("p_name", IndexTarget::Label("P"), "name")
        .unwrap();
    assert_eq!(rows(&db, query, &trap), Ok(Vec::new()));
    let query =
        "MATCH (a)-[r:T]->(b:P) WHERE b.name IN ['b'] RETURN a.name, r.name ORDER BY r.name";
    assert_eq!(
        run(&db, query),
        [
            vec![string("a"), string("ab")],
            vec![string("a"), string("ab2")],
        ]
    );
}

#[test]
fn a_later_lookup_that_finds_more_nodes_than_the_leftmost_start_does_not_start_the_match() {
    let db = db();
    run(
        &db,
        "INSERT (:Solo {n: 1}), (:Solo {n: 2}) WITH 1 AS one \
         UNWIND range(0, 19) AS i INSERT (:P {id: i, g: 3, active: true})",
    );
    for (name, property) in [("p_id", "id"), ("p_g", "g"), ("p_active", "active")] {
        db.create_property_index(name, IndexTarget::Label("P"), property)
            .unwrap();
    }
    let trap = Parameters::new().with("zero", 0i64);
    for query in [
        "MATCH (s:Solo)-[:F]->(b:P {active: true, t: 1 / $zero}) RETURN count(*)",
        "MATCH (s:Solo)-[:F]->(b:P {t: 1 / $zero}) WHERE b.g = 3 RETURN count(*)",
        "MATCH (s:Solo)-[:F]->(b:P {t: 1 / $zero}) WHERE b.id >= 10 RETURN count(*)",
        "MATCH (s:Solo)-[:F]->(m)-[:F]->(b:P {t: 1 / $zero}) WHERE b.g IN [1, 2, 3] \
         RETURN count(*)",
        "MATCH (s:Solo {n: 1})-[:F]->(b:P {active: true, t: 1 / $zero}) RETURN count(*)",
    ] {
        assert_eq!(rows(&db, query, &trap), Ok(vec![vec![int(0)]]), "{query}");
    }
    let query = "MATCH (s:P)-[:F]->(b:P {id: 5, t: 1 / $zero}) RETURN count(*)";
    assert_eq!(rows(&db, query, &trap), Err(ErrorKind::DivisionByZero));
}

#[test]
fn relationships_from_lists_of_ids_skip_the_ids_that_find_no_node() {
    let db = db();
    let ids = ints(&run(
        &db,
        "UNWIND range(1, 4) AS k INSERT (n {k: k}) RETURN id(n) ORDER BY n.k",
    ));
    run(&db, &format!("MATCH (n) WHERE id(n) = {} DELETE n", ids[3]));
    let load = "UNWIND range(0, size($from) - 1) AS i \
                MATCH (a) WHERE id(a) = $from[i] MATCH (b) WHERE id(b) = $to[i] \
                INSERT (a)-[:K {since: $since[i]}]->(b) RETURN i";
    let parameters = |from: Value, to: Value| {
        Parameters::new()
            .with("from", from)
            .with("to", to)
            .with("since", list((0..7).map(int)))
    };
    let from = list([
        int(ids[0]),
        int(ids[0]),
        int(ids[3]),
        int(999),
        Value::Null,
        string("x"),
        int(ids[1]),
    ]);
    let to = list([ids[1], ids[2], ids[0], ids[0], ids[0], ids[0]].map(int));
    assert_eq!(
        rows(&db, load, &parameters(from, to)),
        Ok(vec![vec![int(0)], vec![int(1)]])
    );
    assert_eq!(
        run(
            &db,
            "MATCH (a)-[r:K]->(b) RETURN a.k, b.k, r.since ORDER BY r.since"
        ),
        vec![vec![int(1), int(2), int(0)], vec![int(1), int(3), int(1)],]
    );
    let from = || list([int(ids[0])]);
    assert_eq!(
        rows(&db, load, &parameters(from(), map(&[("x", int(0))]))),
        Err(ErrorKind::MapElementAccessByNonString)
    );
    assert_eq!(
        rows(&db, load, &parameters(from(), string("ab"))),
        Err(ErrorKind::TypeMismatch)
    );
}
