mod support;

use proptest::prelude::*;
use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::IndexDetails;
use rhizodb::IndexTarget;
use rhizodb::Parameters;
use rhizodb::Value;
use support::*;

fn unique_db() -> Database {
    let db = db();
    db.create_unique_index("p_k", IndexTarget::Label("P"), "k")
        .unwrap();
    db.create_unique_index("t_k", IndexTarget::RelationshipType("T"), "k")
        .unwrap();
    db
}

fn with(parameters: &[(&str, Value)]) -> Parameters {
    parameters
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

fn keys(db: &Database) -> String {
    format!("{:?}", rows_of(db))
}

fn rows_of(db: &Database) -> Vec<Vec<Value>> {
    run(
        db,
        "MATCH (n) RETURN 'node' AS of, id(n) AS id, labels(n) AS names, n.k AS k \
         UNION ALL MATCH ()-[r]->() RETURN 'relationship' AS of, id(r) AS id, [type(r)] AS names, r.k AS k",
    )
}

#[test]
fn a_statement_that_leaves_two_elements_with_one_value_fails_and_writes_nothing() {
    let db = unique_db();
    run(&db, "INSERT (:P {k: 1})-[:T {k: 'x'}]->(:P {k: 2})");
    let before = keys(&db);
    for query in [
        "INSERT (:P {k: 1})",
        "INSERT (:P {k: 3}), (:P {k: 3})",
        "INSERT (:P {k: 1.0})",
        "MATCH (n:P {k: 2}) SET n.k = 1",
        "INSERT (:Q {k: 2}) WITH 1 AS one MATCH (n:Q) SET n:P",
        "MATCH (a:P {k: 1}), (b:P {k: 2}) INSERT (a)-[:T {k: 'x'}]->(b)",
        "MATCH ()-[r:T]->() INSERT (:P)-[:T {k: r.k}]->(:P)",
        "UNWIND [5, 5.0] AS k INSERT (:P {k: k})",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::UniqueViolation,
            "{query}"
        );
        assert_eq!(keys(&db), before, "{query}");
    }
}

#[test]
fn elements_without_a_comparable_value_never_collide() {
    let db = unique_db();
    run(
        &db,
        "INSERT (:P), (:P), (:P {other: 1}), (:Q {k: 1}), (:Q {k: 1})",
    );
    let nan = with(&[("nan", Value::Float(f64::NAN))]);
    db.execute("INSERT (:P {k: $nan}), (:P {k: $nan})", &nan)
        .unwrap();
    db.execute("INSERT (:P {k: [1, $nan]}), (:P {k: [1, $nan]})", &nan)
        .unwrap();
    run(
        &db,
        "INSERT (:P {k: 1}), (:P {k: '1'}), (:P {k: [1]}), (:P {k: true})",
    );
    assert_eq!(single(&db, "MATCH (n:P) RETURN count(n)"), int(11));
}

#[test]
fn a_statement_may_pass_through_a_shared_value_and_free_a_value_for_a_new_element() {
    let db = unique_db();
    run(&db, "INSERT (:P {k: 1, name: 'a'}), (:P {k: 2, name: 'b'})");
    run(
        &db,
        "MATCH (a:P {name: 'a'}), (b:P {name: 'b'}) WITH a, b, a.k AS x, b.k AS y \
         SET a.k = y, b.k = x",
    );
    assert_eq!(
        run(&db, "MATCH (n:P) RETURN n.name, n.k ORDER BY n.name"),
        [vec![string("a"), int(2)], vec![string("b"), int(1)]]
    );
    run(
        &db,
        "MATCH (n:P {name: 'a'}) DELETE n INSERT (:P {k: 2, name: 'c'})",
    );
    run(&db, "MATCH (n:P {name: 'c'}) SET n.k = 2.0");
    run(
        &db,
        "MATCH (n:P {name: 'b'}) REMOVE n:P INSERT (:P {k: 1, name: 'd'})",
    );
    assert_eq!(
        run(&db, "MATCH (n:P) RETURN n.name, n.k ORDER BY n.name"),
        [vec![string("c"), float(2.0)], vec![string("d"), int(1)]]
    );
}

#[test]
fn each_statement_of_a_transaction_is_checked_where_it_ends() {
    let db = unique_db();
    run(&db, "INSERT (:P {k: 1})");
    let mut tx = db.begin_write().unwrap();
    tx.execute("INSERT (:P {k: 2})", &Parameters::new())
        .unwrap();
    let error = tx
        .execute("INSERT (:P {k: 2})", &Parameters::new())
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UniqueViolation);
    assert!(error.to_string().contains("`p_k`"), "{error}");
    let error = tx.execute("RETURN 1", &Parameters::new()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::TransactionAborted);
    tx.rollback().unwrap();
    assert_eq!(run(&db, "MATCH (n:P) RETURN n.k"), [vec![int(1)]]);
}

#[test]
fn merge_finds_the_element_that_holds_the_value_instead_of_adding_one() {
    let db = unique_db();
    run(&db, "UNWIND [1, 1, 1.0, 2] AS k MERGE (:P {k: k})");
    assert_eq!(
        run(&db, "MATCH (n:P) RETURN n.k ORDER BY n.k"),
        [vec![int(1)], vec![int(2)]]
    );
}

#[test]
fn creating_a_unique_index_over_shared_values_fails_and_leaves_no_index() {
    let db = db();
    run(&db, "INSERT (:P {k: 1}), (:P {k: 2}), (:P {k: 1.0})");
    let error = db
        .create_unique_index("p_k", IndexTarget::Label("P"), "k")
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UniqueViolation);
    assert!(error.to_string().contains("nodes 0 and 2"), "{error}");
    assert!(db.indexes().unwrap().is_empty());
    run(&db, "MATCH (n:P {k: 2}) DELETE n");
    run(&db, "MATCH (n:P) WHERE n.k = 1.0 AND id(n) = 2 DELETE n");
    db.create_unique_index("p_k", IndexTarget::Label("P"), "k")
        .unwrap();
    assert_eq!(
        error_kind(&db, "INSERT (:P {k: 1})"),
        ErrorKind::UniqueViolation
    );
}

#[test]
fn a_unique_index_is_its_own_kind_of_definition() {
    let db = unique_db();
    db.create_unique_index("p_k", IndexTarget::Label("P"), "k")
        .unwrap();
    let error = db
        .create_property_index("p_k", IndexTarget::Label("P"), "k")
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::IndexAlreadyExists);
    db.create_property_index("p_k_plain", IndexTarget::Label("P"), "k")
        .unwrap();
    let listed = db.indexes().unwrap();
    assert!(matches!(
        listed[0].details(),
        IndexDetails::Unique { property, .. } if property == "k"
    ));
    assert!(matches!(
        listed[1].details(),
        IndexDetails::Property { property, .. } if property == "k"
    ));
    assert_eq!(
        run(
            &db,
            "CALL db.indexes() YIELD name, kind, label, relationshipType, properties \
             RETURN name, kind, label, relationshipType, properties"
        ),
        [
            vec![
                string("p_k"),
                string("unique"),
                string("P"),
                Value::Null,
                list([string("k")])
            ],
            vec![
                string("p_k_plain"),
                string("property"),
                string("P"),
                Value::Null,
                list([string("k")])
            ],
            vec![
                string("t_k"),
                string("unique"),
                Value::Null,
                string("T"),
                list([string("k")])
            ],
        ]
    );
    assert!(db.drop_index("p_k_plain").unwrap());
    assert_eq!(
        error_kind(&db, "INSERT (:P {k: 1}), (:P {k: 1})"),
        ErrorKind::UniqueViolation
    );
    assert!(db.drop_index("p_k").unwrap());
    run(&db, "INSERT (:P {k: 1}), (:P {k: 1})");
}

#[test]
fn a_lookup_through_a_unique_index_finds_the_element() {
    let db = unique_db();
    run(
        &db,
        "UNWIND range(1, 50) AS k INSERT (:P {k: k})-[:T {k: k}]->(:P)",
    );
    let found = db
        .execute(
            "MATCH (n:P {k: $k}) RETURN n.k",
            &with(&[("k", float(17.0))]),
        )
        .unwrap();
    assert_eq!(found.rows(), [vec![int(17)]]);
    assert_eq!(
        run(
            &db,
            "MATCH ()-[r:T]->() WHERE r.k >= 49 RETURN r.k ORDER BY r.k"
        ),
        [vec![int(49)], vec![int(50)]]
    );
}

#[test]
fn a_unique_index_made_in_a_transaction_checks_its_later_statements() {
    let db = db();
    let mut tx = db.begin_write().unwrap();
    tx.execute("INSERT (:P {k: 1})", &Parameters::new())
        .unwrap();
    tx.create_unique_index("p_k", IndexTarget::Label("P"), "k")
        .unwrap();
    let error = tx
        .execute("INSERT (:P {k: 1})", &Parameters::new())
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UniqueViolation);
    tx.rollback().unwrap();
    assert!(db.indexes().unwrap().is_empty());
}

#[test]
fn a_unique_index_keeps_its_rule_across_reopening_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    {
        let db = options().open(&path).unwrap();
        db.create_unique_index("p_k", IndexTarget::Label("P"), "k")
            .unwrap();
        run(&db, "INSERT (:P {k: 'a'})");
    }
    let db = options().open(&path).unwrap();
    assert_eq!(
        error_kind(&db, "INSERT (:P {k: 'a'})"),
        ErrorKind::UniqueViolation
    );
    db.check().unwrap();
}

#[test]
fn a_dump_names_a_unique_index_and_its_import_keeps_the_rule() {
    let source = unique_db();
    run(&source, "INSERT (:P {k: 1})-[:T {k: 'x'}]->(:P {k: 2.5})");
    let mut dump = Vec::new();
    source.export(&mut dump).unwrap();
    let text = String::from_utf8(dump.clone()).unwrap();
    assert!(
        text.contains(
            r#"{"type":"index","name":"p_k","index":"unique","label":"P","property":"k"}"#
        ),
        "{text}"
    );
    let copy = db();
    copy.import(dump.as_slice()).unwrap();
    let mut again = Vec::new();
    copy.export(&mut again).unwrap();
    assert_eq!(again, dump);
    assert_eq!(
        error_kind(&copy, "INSERT (:P {k: 2.5})"),
        ErrorKind::UniqueViolation
    );
}

#[test]
fn an_import_with_two_elements_of_one_value_fails() {
    let dump = [
        r#"{"type":"header","format":"rhizodb-dump","version":2,"next_node_id":2,"next_relationship_id":0}"#,
        r#"{"type":"index","name":"p_k","index":"unique","label":"P","property":"k"}"#,
        r#"{"type":"node","id":0,"labels":["P"],"properties":{"k":1}}"#,
        r#"{"type":"node","id":1,"labels":["P"],"properties":{"k":1.0}}"#,
        r#"{"type":"end","nodes":2,"relationships":0}"#,
    ]
    .join("\n");
    let error = db().import(dump.as_bytes()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UniqueViolation);
}

#[derive(Clone, Debug)]
enum Write {
    Insert(Value),
    InsertTwo(Value, Value),
    InsertOther(Value),
    Set(i64, Value),
    Remove(i64),
    Label(i64),
    Unlabel(i64),
    Delete(i64),
    Swap(i64, i64),
    Merge(Value),
}

fn value() -> impl Strategy<Value = Value> {
    prop_oneof![
        (0i64..4).prop_map(Value::Integer),
        (0i64..4).prop_map(|k| Value::Float(k as f64)),
        Just(Value::Float(0.5)),
        Just(Value::Float(f64::NAN)),
        Just(string("a")),
        Just(list([int(1), int(2)])),
        Just(list([float(1.0), int(2)])),
    ]
}

fn write() -> impl Strategy<Value = Write> {
    let id = 0i64..12;
    prop_oneof![
        value().prop_map(Write::Insert),
        (value(), value()).prop_map(|(a, b)| Write::InsertTwo(a, b)),
        value().prop_map(Write::InsertOther),
        (id.clone(), value()).prop_map(|(i, v)| Write::Set(i, v)),
        id.clone().prop_map(Write::Remove),
        id.clone().prop_map(Write::Label),
        id.clone().prop_map(Write::Unlabel),
        id.clone().prop_map(Write::Delete),
        (id.clone(), id).prop_map(|(i, j)| Write::Swap(i, j)),
        value().prop_map(Write::Merge),
    ]
}

fn statement(write: &Write) -> (&'static str, Parameters) {
    let none = Value::Null;
    let (query, i, j, v, w) = match write {
        Write::Insert(v) => ("INSERT (:P {k: $v})", 0, 0, v, &none),
        Write::InsertTwo(v, w) => ("INSERT (:P {k: $v}), (:P {k: $w})", 0, 0, v, w),
        Write::InsertOther(v) => ("INSERT (:Q {k: $v})", 0, 0, v, &none),
        Write::Set(i, v) => ("MATCH (n) WHERE id(n) = $i SET n.k = $v", *i, 0, v, &none),
        Write::Remove(i) => ("MATCH (n) WHERE id(n) = $i REMOVE n.k", *i, 0, &none, &none),
        Write::Label(i) => ("MATCH (n) WHERE id(n) = $i SET n:P", *i, 0, &none, &none),
        Write::Unlabel(i) => ("MATCH (n) WHERE id(n) = $i REMOVE n:P", *i, 0, &none, &none),
        Write::Delete(i) => (
            "MATCH (n) WHERE id(n) = $i DETACH DELETE n",
            *i,
            0,
            &none,
            &none,
        ),
        Write::Swap(i, j) => (
            "MATCH (a), (b) WHERE id(a) = $i AND id(b) = $j WITH a, b, a.k AS x, b.k AS y \
             SET a.k = y, b.k = x",
            *i,
            *j,
            &none,
            &none,
        ),
        Write::Merge(v) => ("MERGE (:P {k: $v})", 0, 0, v, &none),
    };
    (
        query,
        with(&[
            ("i", int(i)),
            ("j", int(j)),
            ("v", v.clone()),
            ("w", w.clone()),
        ]),
    )
}

const SHARED: &str = "MATCH (a:P), (b:P) WHERE id(a) < id(b) AND a.k = b.k RETURN count(*)";

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn a_write_succeeds_exactly_when_it_leaves_no_two_nodes_with_one_value(
        writes in prop::collection::vec(write(), 1..40),
    ) {
        let unique = db();
        unique.create_unique_index("p_k", IndexTarget::Label("P"), "k").unwrap();
        let plain = db();
        for write in &writes {
            let (query, parameters) = statement(write);
            let mut tx = plain.begin_write().unwrap();
            let shares = match tx.execute(query, &parameters) {
                Err(error) => {
                    prop_assert_eq!(
                        unique.execute(query, &parameters).unwrap_err().kind(),
                        error.kind(),
                        "{:?}",
                        write
                    );
                    continue;
                }
                Ok(_) => tx.execute(SHARED, &Parameters::new()).unwrap().rows()[0][0] != int(0),
            };
            if shares {
                tx.rollback().unwrap();
                prop_assert_eq!(
                    unique.execute(query, &parameters).map(|_| ()).map_err(|error| error.kind()),
                    Err(ErrorKind::UniqueViolation),
                    "{:?}",
                    write
                );
            } else {
                tx.commit().unwrap();
                prop_assert!(unique.execute(query, &parameters).is_ok(), "{:?}", write);
            }
            prop_assert_eq!(keys(&unique), keys(&plain));
        }
        unique.check().unwrap();
    }
}
