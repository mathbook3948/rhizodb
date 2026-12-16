use std::collections::BTreeMap;
use std::collections::HashMap;

use rhizodb::Database;
use rhizodb::Date;
use rhizodb::NodeId;
use rhizodb::Parameters;
use rhizodb::QueryResult;
use rhizodb::Temporal;
use rhizodb::Value;

fn run(db: &Database, query: &str, parameters: &Parameters) -> QueryResult {
    db.execute(query, parameters).unwrap()
}

#[test]
fn each_accessor_reads_its_own_variant_and_no_other() {
    let db = Database::in_memory().unwrap();
    run(&db, "INSERT (:A {k: 1})-[:R]->(:B)", &Parameters::new());
    let result = run(
        &db,
        "MATCH p = (a:A)-[r:R]->() \
         RETURN null, true, 1, 1.0, 's', $bytes, [1], {k: 1}, a, r, p, date('2024-02-29')",
        &Parameters::new().with("bytes", Value::Bytes(vec![0, 255])),
    );
    let row = &result.rows()[0];
    let reads = |value: &Value| {
        [
            value.is_null(),
            value.as_bool().is_some(),
            value.as_i64().is_some(),
            value.as_f64().is_some(),
            value.as_str().is_some(),
            value.as_bytes().is_some(),
            value.as_list().is_some(),
            value.as_map().is_some(),
            value.as_node().is_some(),
            value.as_relationship().is_some(),
            value.as_path().is_some(),
            value.as_temporal().is_some(),
        ]
    };
    for (at, value) in row.iter().enumerate() {
        let read = reads(value);
        let which: Vec<usize> = (0..read.len()).filter(|&kind| read[kind]).collect();
        assert_eq!(which, [at], "{value}");
    }
    assert_eq!(row[1].as_bool(), Some(true));
    assert_eq!(row[2].as_i64(), Some(1));
    assert_eq!(row[3].as_f64(), Some(1.0));
    assert_eq!(row[4].as_str(), Some("s"));
    assert_eq!(row[5].as_bytes(), Some([0, 255].as_slice()));
    assert_eq!(row[6].as_list(), Some([Value::Integer(1)].as_slice()));
    assert_eq!(
        row[7].as_map().and_then(|map| map.get("k")),
        Some(&Value::Integer(1))
    );
    assert!(row[8].as_node().is_some_and(|node| node.has_label("A")));
    assert_eq!(
        row[9].as_relationship().map(|r| r.relationship_type()),
        Some("R")
    );
    assert_eq!(row[10].as_path().map(|path| path.nodes().len()), Some(2));
    assert_eq!(
        row[11].as_temporal(),
        Some(&Temporal::Date(Date::from_ymd(2024, 2, 29).unwrap()))
    );
}

#[test]
fn rust_values_become_the_query_values_they_name() {
    let db = Database::in_memory().unwrap();
    let floats: [f32; 2] = [0.5, -2.0];
    let names = vec!["a".to_owned(), "b".to_owned()];
    let parameters = Parameters::new()
        .with("none", None::<i64>)
        .with("some", Some("x"))
        .with("floats", floats.as_slice())
        .with("names", names.as_slice())
        .with("nested", vec![vec![1_i64], vec![]])
        .with("bytes", Value::Bytes(vec![1, 2]))
        .with("integers", vec![1, 3_000_000_000])
        .with("ordered", BTreeMap::from([("k", 1_i64)]))
        .with("hashed", HashMap::from([("k".to_owned(), "v")]))
        .with("date", Date::from_ymd(2024, 2, 29).unwrap())
        .with("single", 1.5_f32);
    let result = run(
        &db,
        "RETURN $none IS NULL, $some, $floats, $names, $nested, $bytes, $integers, $ordered.k, \
         $hashed.k, $date = date('2024-02-29'), $single",
        &parameters,
    );
    assert_eq!(
        result.rows()[0],
        [
            Value::Boolean(true),
            Value::from("x"),
            Value::List(vec![Value::Float(0.5), Value::Float(-2.0)]),
            Value::List(vec![Value::from("a"), Value::from("b")]),
            Value::List(vec![
                Value::List(vec![Value::Integer(1)]),
                Value::List(vec![])
            ]),
            Value::Bytes(vec![1, 2]),
            Value::List(vec![Value::Integer(1), Value::Integer(3_000_000_000)]),
            Value::Integer(1),
            Value::from("v"),
            Value::Boolean(true),
            Value::Float(1.5),
        ]
    );
}

#[test]
fn an_element_id_finds_the_element_that_id_names() {
    let db = Database::in_memory().unwrap();
    run(&db, "INSERT (:Skip)", &Parameters::new());
    let created = run(
        &db,
        "INSERT (a:A)-[r:R]->(:B) RETURN a, r",
        &Parameters::new(),
    );
    let node = created.rows()[0][0].as_node().unwrap().id();
    let relationship = created.rows()[0][1].as_relationship().unwrap().id();
    let found = run(
        &db,
        "MATCH (a)-[r]->() WHERE id(a) = $node AND id(r) = $relationship RETURN labels(a)",
        &Parameters::new()
            .with("node", node)
            .with("relationship", relationship),
    );
    assert_eq!(found.single(), Some(&Value::List(vec![Value::from("A")])));
    assert_eq!(Value::from(NodeId::from_u64(7)), Value::Integer(7));
}

#[test]
fn a_result_reads_by_column_name_and_gives_up_its_rows() {
    let db = Database::in_memory().unwrap();
    let result = run(
        &db,
        "UNWIND [1, 2, 3] AS x RETURN x, x * 10 AS tens",
        &Parameters::new(),
    );
    assert_eq!(result.column_index("tens"), Some(1));
    assert_eq!(result.column_index("missing"), None);
    assert_eq!(result.get(2, "tens"), Some(&Value::Integer(30)));
    assert_eq!(result.get(3, "tens"), None);
    assert_eq!(result.get(0, "missing"), None);
    assert_eq!(result.single(), None);
    let borrowed: Vec<&Value> = (&result).into_iter().map(|row| &row[0]).collect();
    assert_eq!(
        borrowed,
        [&Value::Integer(1), &Value::Integer(2), &Value::Integer(3)]
    );
    let rows = result.clone().into_rows();
    assert_eq!(rows, result.rows());
    assert_eq!(result.into_iter().count(), 3);

    let one = run(&db, "RETURN 42 AS answer", &Parameters::new());
    assert_eq!(one.single(), Some(&Value::Integer(42)));
    let none = run(&db, "UNWIND [] AS x RETURN x", &Parameters::new());
    assert_eq!(none.single(), None);
    let wide = run(&db, "RETURN 1 AS a, 2 AS b", &Parameters::new());
    assert_eq!(wide.single(), None);
}
