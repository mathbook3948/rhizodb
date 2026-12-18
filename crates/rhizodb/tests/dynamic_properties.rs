mod support;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::Parameters;
use rhizodb::Value;
use support::*;

fn with(db: &Database, query: &str, parameters: &Parameters) -> Vec<Vec<Value>> {
    match db.execute(query, parameters) {
        Ok(result) => result.rows().to_vec(),
        Err(error) => panic!("{query}: {error} ({:?})", error.kind()),
    }
}

#[test]
fn set_and_remove_write_the_property_a_string_in_brackets_names() {
    let db = db();
    run(&db, "CREATE (:A {k: 1}), (:A {k: 2})-[:R {w: 1}]->(:B)");
    let parameters = Parameters::new().with("key", "name").with("value", "x");
    with(&db, "MATCH (n:A) SET n[$key] = $value", &parameters);
    with(
        &db,
        "MATCH ()-[r:R]->() SET r['since'] = 2020, r[$key] = 'rel'",
        &parameters,
    );
    assert_eq!(
        run(&db, "MATCH (n:A) RETURN n.name ORDER BY n.k"),
        [[string("x")], [string("x")]]
    );
    assert_eq!(
        run(&db, "MATCH ()-[r:R]->() RETURN r.since, r.name"),
        [[int(2020), string("rel")]]
    );
    run(
        &db,
        "UNWIND [{key: 'a', value: 1}, {key: 'b', value: 2}] AS e MATCH (n:B) SET n[e.key] = e.value",
    );
    assert_eq!(
        single(&db, "MATCH (n:B) RETURN properties(n)"),
        map(&[("a", int(1)), ("b", int(2))])
    );
    with(&db, "MATCH (n:A) REMOVE n[$key]", &parameters);
    assert_eq!(single(&db, "MATCH (n:A) RETURN count(n.name)"), int(0));
    run(
        &db,
        "MATCH (n:B) WITH n, keys(n) AS ks UNWIND ks AS k REMOVE n[k]",
    );
    assert_eq!(single(&db, "MATCH (n:B) RETURN properties(n)"), map(&[]));
    run(&db, "MATCH (n:A {k: 1}) SET n['k'] = null");
    assert_eq!(single(&db, "MATCH (n:A) RETURN count(n.k)"), int(1));
}

#[test]
fn merge_sets_a_dynamic_property_on_create_and_on_match() {
    let db = db();
    let parameters = Parameters::new().with("key", "seen");
    for _ in 0..2 {
        with(
            &db,
            "MERGE (n:A {id: 1}) ON CREATE SET n[$key] = 1 ON MATCH SET n[$key] = n[$key] + 1",
            &parameters,
        );
    }
    assert_eq!(single(&db, "MATCH (n:A) RETURN n.seen"), int(2));
}

#[test]
fn a_key_that_is_not_a_string_fails() {
    let db = db();
    run(&db, "CREATE (:A)");
    assert_eq!(
        error_kind(&db, "MATCH (n:A) SET n[1] = 1"),
        ErrorKind::InvalidArgumentType
    );
    for key in [Value::Null, int(1), list([string("a")])] {
        let parameters = Parameters::new().with("key", key.clone());
        for query in ["MATCH (n:A) SET n[$key] = 1", "MATCH (n:A) REMOVE n[$key]"] {
            assert_eq!(
                db.execute(query, &parameters).unwrap_err().kind(),
                ErrorKind::TypeMismatch,
                "{query} with {key:?}"
            );
        }
    }
    assert_eq!(
        error_kind(&db, "WITH [1] AS list SET list['a'] = 1"),
        error_kind(&db, "WITH [1] AS list SET list.a = 1")
    );
    assert_eq!(
        error_kind(&db, "MATCH (n:A) SET n[n.missing] = 1"),
        ErrorKind::TypeMismatch
    );
}

#[test]
fn a_null_target_writes_nothing_whatever_its_key() {
    let db = db();
    let parameters = Parameters::new().with("key", "a");
    with(
        &db,
        "OPTIONAL MATCH (n:Missing) SET n[$key] = 1 REMOVE n[$key] RETURN n",
        &parameters,
    );
}
