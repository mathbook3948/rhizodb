mod support;

use rhizodb::ErrorKind;
use rhizodb::Parameters;
use rhizodb::Value;
use support::*;

fn indexes(db: &rhizodb::Database) -> Vec<Vec<Value>> {
    run(
        db,
        "CALL db.indexes() YIELD name, kind, label, relationshipType, properties, dimension, metric \
         RETURN name, kind, coalesce(label, relationshipType), properties, dimension, metric",
    )
}

fn names(items: &[&str]) -> Value {
    list(items.iter().map(|item| string(item)))
}

#[test]
fn each_kind_of_index_is_created_as_neo4j_writes_it() {
    let db = db();
    for query in [
        "CREATE INDEX person_id FOR (p:Person) ON (p.id)",
        "CREATE RANGE INDEX since IF NOT EXISTS FOR ()-[k:KNOWS]-() ON (k.since)",
        "CREATE CONSTRAINT person_email FOR (p:Person) REQUIRE p.email IS UNIQUE",
        "CREATE CONSTRAINT key FOR ()-[r:LINK]->() REQUIRE r.key IS RELATIONSHIP UNIQUE",
        "CREATE FULLTEXT INDEX bios FOR (p:Person) ON EACH [p.bio, p.name]",
        "CREATE VECTOR INDEX `person embedding` FOR (p:Person) ON (p.embedding) \
         OPTIONS {indexConfig: {`vector.dimensions`: 3, `vector.similarity_function`: 'euclidean'}}",
        "create vector index plain for (d:Doc) on d.v options {indexConfig: {`vector.dimensions`: 2}}",
    ] {
        assert_eq!(run(&db, query), Vec::<Vec<Value>>::new(), "{query}");
    }
    assert_eq!(
        indexes(&db),
        [
            vec![
                string("bios"),
                string("keyword"),
                string("Person"),
                names(&["bio", "name"]),
                Value::Null,
                Value::Null,
            ],
            vec![
                string("key"),
                string("unique"),
                string("LINK"),
                names(&["key"]),
                Value::Null,
                Value::Null,
            ],
            vec![
                string("person embedding"),
                string("vector"),
                string("Person"),
                names(&["embedding"]),
                int(3),
                string("euclidean"),
            ],
            vec![
                string("person_email"),
                string("unique"),
                string("Person"),
                names(&["email"]),
                Value::Null,
                Value::Null,
            ],
            vec![
                string("person_id"),
                string("property"),
                string("Person"),
                names(&["id"]),
                Value::Null,
                Value::Null,
            ],
            vec![
                string("plain"),
                string("vector"),
                string("Doc"),
                names(&["v"]),
                int(2),
                string("cosine"),
            ],
            vec![
                string("since"),
                string("property"),
                string("KNOWS"),
                names(&["since"]),
                Value::Null,
                Value::Null,
            ],
        ]
    );
}

#[test]
fn a_created_index_serves_queries_and_a_unique_one_holds_its_values() {
    let db = db();
    run(&db, "UNWIND range(1, 20) AS i CREATE (:Person {id: i})");
    run(&db, "CREATE INDEX person_id FOR (p:Person) ON (p.id)");
    let plan = run(&db, "EXPLAIN MATCH (p:Person {id: 7}) RETURN p.id");
    assert!(
        plan.iter().any(|row| row
            .get(2)
            .and_then(Value::as_str)
            .is_some_and(|text| { text.contains("index seek :Person(id)") })),
        "{plan:?}"
    );
    assert_eq!(ints(&run(&db, "MATCH (p:Person {id: 7}) RETURN p.id")), [7]);
    run(
        &db,
        "CREATE CONSTRAINT unique_id FOR (p:Person) REQUIRE p.id IS NODE UNIQUE",
    );
    assert_eq!(
        error_kind(&db, "CREATE (:Person {id: 3})"),
        ErrorKind::UniqueViolation
    );
    run(&db, "CREATE (:Person {id: 21})");
}

#[test]
fn if_not_exists_and_if_exists_turn_a_name_clash_or_a_missing_name_into_nothing() {
    let db = db();
    run(&db, "CREATE INDEX i FOR (n:A) ON (n.k)");
    for query in [
        "CREATE INDEX i FOR (n:A) ON (n.k)",
        "CREATE INDEX i FOR (n:B) ON (n.j)",
        "CREATE CONSTRAINT i FOR (n:A) REQUIRE n.k IS UNIQUE",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::IndexAlreadyExists,
            "{query}"
        );
    }
    run(&db, "CREATE INDEX i IF NOT EXISTS FOR (n:B) ON (n.j)");
    assert_eq!(indexes(&db)[0][2], string("A"));
    assert_eq!(
        error_kind(&db, "DROP INDEX missing"),
        ErrorKind::IndexNotFound
    );
    assert_eq!(
        error_kind(&db, "DROP CONSTRAINT i"),
        ErrorKind::IndexNotFound
    );
    run(&db, "DROP CONSTRAINT i IF EXISTS");
    run(&db, "DROP INDEX missing IF EXISTS");
    assert_eq!(indexes(&db).len(), 1);
    run(&db, "DROP INDEX i");
    assert!(indexes(&db).is_empty());
    run(&db, "CREATE CONSTRAINT u FOR (n:A) REQUIRE n.k IS UNIQUE");
    assert_eq!(error_kind(&db, "DROP INDEX u"), ErrorKind::IndexNotFound);
    run(&db, "DROP CONSTRAINT u");
    assert!(indexes(&db).is_empty());
}

#[test]
fn an_index_name_may_be_a_parameter() {
    let db = db();
    let parameters = Parameters::new().with("name", "by key");
    db.execute("CREATE INDEX $name FOR (n:A) ON (n.k)", &parameters)
        .unwrap();
    assert_eq!(indexes(&db)[0][0], string("by key"));
    db.execute("DROP INDEX $name", &parameters).unwrap();
    assert!(indexes(&db).is_empty());
    let parameters = Parameters::new().with("name", 1);
    assert_eq!(
        db.execute("CREATE INDEX $name FOR (n:A) ON (n.k)", &parameters)
            .unwrap_err()
            .kind(),
        ErrorKind::TypeMismatch
    );
}

#[test]
fn a_schema_command_runs_in_a_write_transaction_and_rolls_back_with_it() {
    let db = db();
    let mut tx = db.begin_write().unwrap();
    tx.execute("CREATE INDEX i FOR (n:A) ON (n.k)", &Parameters::new())
        .unwrap();
    drop(tx);
    assert!(indexes(&db).is_empty());
    let read = db.begin_read().unwrap();
    assert_eq!(
        read.execute("CREATE INDEX i FOR (n:A) ON (n.k)", &Parameters::new())
            .unwrap_err()
            .kind(),
        ErrorKind::ReadOnlyTransaction
    );
}

#[test]
fn a_definition_rhizodb_cannot_hold_fails_with_its_own_error() {
    let db = db();
    for (query, expected) in [
        (
            "CREATE VECTOR INDEX v FOR (n:A) ON (n.v)",
            ErrorKind::InvalidIndexDefinition,
        ),
        (
            "CREATE VECTOR INDEX v FOR (n:A) ON (n.v) OPTIONS {indexConfig: {`vector.dimensions`: 0}}",
            ErrorKind::InvalidIndexDefinition,
        ),
        (
            "CREATE VECTOR INDEX v FOR (n:A) ON (n.v) \
             OPTIONS {indexConfig: {`vector.dimensions`: 2, `vector.similarity_function`: 'manhattan'}}",
            ErrorKind::InvalidIndexDefinition,
        ),
        (
            "CREATE VECTOR INDEX v FOR (n:A) ON (n.v) OPTIONS {indexProvider: 'x'}",
            ErrorKind::InvalidIndexDefinition,
        ),
        (
            "CREATE INDEX i FOR (n:A) ON (n.k) OPTIONS {indexConfig: {`spatial.wgs-84.min`: [0, 0]}}",
            ErrorKind::InvalidIndexDefinition,
        ),
        (
            "CREATE FULLTEXT INDEX f FOR (n:A) ON EACH [n.k] \
             OPTIONS {indexConfig: {`fulltext.analyzer`: 'english'}}",
            ErrorKind::InvalidIndexDefinition,
        ),
        (
            "CREATE INDEX i FOR (n:A) ON (n.k) OPTIONS {provider: 'range-1.0'}",
            ErrorKind::InvalidIndexDefinition,
        ),
        (
            "CREATE VECTOR INDEX v FOR (n:A) ON (n.v) OPTIONS {indexConfig: {`vector.dimensions`: '2'}}",
            ErrorKind::TypeMismatch,
        ),
        (
            "CREATE INDEX `` FOR (n:A) ON (n.k)",
            ErrorKind::InvalidIndexDefinition,
        ),
    ] {
        assert_eq!(error_kind(&db, query), expected, "{query}");
    }
    assert!(indexes(&db).is_empty());
}

#[test]
fn schema_commands_rhizodb_does_not_support_or_that_do_not_stand_alone_fail_to_parse() {
    let db = db();
    for query in [
        "CREATE TEXT INDEX t FOR (n:A) ON (n.k)",
        "CREATE POINT INDEX t FOR (n:A) ON (n.k)",
        "CREATE LOOKUP INDEX t FOR (n) ON EACH labels(n)",
        "CREATE INDEX c FOR (n:A) ON (n.a, n.b)",
        "CREATE FULLTEXT INDEX f FOR (n:A|B) ON EACH [n.k]",
        "CREATE CONSTRAINT c FOR (n:A) REQUIRE n.k IS NOT NULL",
        "CREATE CONSTRAINT c FOR (n:A) REQUIRE n.k IS NODE KEY",
        "CREATE CONSTRAINT c FOR (n:A) REQUIRE (n.a, n.b) IS UNIQUE",
        "CREATE INDEX FOR (n:A) ON (n.k)",
        "CREATE INDEX IF NOT EXISTS FOR (n:A) ON (n.k)",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::Syntax(rhizodb::SyntaxErrorKind::UnsupportedFeature),
            "{query}"
        );
    }
    for query in [
        "CREATE INDEX i FOR (n:A) ON n.k",
        "CREATE INDEX i FOR ()<-[r:T]->() ON (r.k)",
        "CREATE CONSTRAINT c FOR (n:A) REQUIRE n.k IS RELATIONSHIP UNIQUE",
    ] {
        assert!(
            matches!(error_kind(&db, query), ErrorKind::Syntax(_)),
            "{query}"
        );
    }
    for query in [
        "CREATE INDEX i FOR (n:A) ON (m.k)",
        "MATCH (n) CREATE INDEX i FOR (n:A) ON (n.k)",
        "CREATE INDEX i FOR (n:A) ON (n.k) RETURN 1",
        "DROP INDEX",
    ] {
        assert!(
            matches!(error_kind(&db, query), ErrorKind::Syntax(_)),
            "{query}"
        );
    }
    assert_eq!(
        single(&db, "CREATE (index:INDEX) RETURN labels(index)"),
        names(&["INDEX"])
    );
    assert_eq!(
        single(&db, "CREATE index = (:A) RETURN length(index)"),
        int(0)
    );
    assert_eq!(
        single(&db, "CREATE vector = (:A) RETURN length(vector)"),
        int(0)
    );
}

#[test]
fn a_script_that_neo4j_exports_runs_unchanged() {
    let db = db();
    for query in [
        "CREATE CONSTRAINT `c` FOR (n:`A`) REQUIRE (n.`k`) IS UNIQUE OPTIONS {indexConfig: {}, indexProvider: 'range-1.0'}",
        "CREATE RANGE INDEX `r` FOR (n:`A`) ON (n.`j`) OPTIONS {indexConfig: {}, indexProvider: 'range-1.0'}",
        "CREATE FULLTEXT INDEX `f` FOR (n:`A`) ON EACH [n.`t`] \
         OPTIONS {indexConfig: {`fulltext.eventually_consistent`: false}, indexProvider: 'fulltext-1.0'}",
        "CREATE VECTOR INDEX `v` FOR (n:`A`) ON (n.`e`) OPTIONS {indexConfig: {`vector.dimensions`: 4, \
         `vector.hnsw.ef_construction`: 100, `vector.hnsw.m`: 16, `vector.quantization.enabled`: true, \
         `vector.similarity_function`: 'COSINE'}, indexProvider: 'vector-2.0'}",
    ] {
        run(&db, query);
    }
    assert_eq!(indexes(&db).len(), 4);
}

#[test]
fn explain_names_the_schema_command_without_running_it() {
    let db = db();
    let plan = run(
        &db,
        "EXPLAIN CREATE CONSTRAINT u FOR (n:A) REQUIRE n.k IS UNIQUE",
    );
    assert!(
        plan.iter()
            .any(|row| row.get(1) == Some(&string("CreateIndex"))),
        "{plan:?}"
    );
    assert!(indexes(&db).is_empty());
}
