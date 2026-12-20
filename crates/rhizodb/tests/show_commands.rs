mod support;

use rhizodb::ErrorKind;
use rhizodb::Value;
use support::*;

const SCHEMA: [&str; 5] = [
    "CREATE INDEX person_id FOR (p:Person) ON (p.id)",
    "CREATE CONSTRAINT `link key` FOR ()-[r:LINK]-() REQUIRE r.key IS UNIQUE",
    "CREATE CONSTRAINT email FOR (p:Person) REQUIRE p.email IS UNIQUE",
    "CREATE FULLTEXT INDEX bios FOR (p:Person) ON EACH [p.bio, p.name]",
    "CREATE VECTOR INDEX faces FOR (p:Person) ON (p.face) \
     OPTIONS {indexConfig: {`vector.dimensions`: 3, `vector.similarity_function`: 'euclidean'}}",
];

fn schema() -> rhizodb::Database {
    let db = db();
    for query in SCHEMA {
        run(&db, query);
    }
    db
}

fn names(items: &[&str]) -> Value {
    list(items.iter().map(|item| string(item)))
}

#[test]
fn show_indexes_gives_neo4j_default_columns_for_every_index_by_name() {
    let db = schema();
    assert_eq!(
        columns(&db, "SHOW INDEXES"),
        [
            "id",
            "name",
            "state",
            "populationPercent",
            "type",
            "entityType",
            "labelsOrTypes",
            "properties",
            "indexProvider",
            "owningConstraint",
            "lastRead",
            "readCount",
        ]
    );
    assert_eq!(
        run(&db, "SHOW INDEXES"),
        [
            (
                "bios",
                "FULLTEXT",
                "NODE",
                "Person",
                &["bio", "name"][..],
                None
            ),
            (
                "email",
                "RANGE",
                "NODE",
                "Person",
                &["email"],
                Some("email")
            ),
            ("faces", "VECTOR", "NODE", "Person", &["face"], None),
            (
                "link key",
                "RANGE",
                "RELATIONSHIP",
                "LINK",
                &["key"],
                Some("link key")
            ),
            ("person_id", "RANGE", "NODE", "Person", &["id"], None),
        ]
        .map(|(name, kind, entity, target, properties, owner)| vec![
            Value::Null,
            string(name),
            string("ONLINE"),
            float(100.0),
            string(kind),
            string(entity),
            names(&[target]),
            names(properties),
            Value::Null,
            owner.map_or(Value::Null, string),
            Value::Null,
            Value::Null,
        ])
    );
}

#[test]
fn a_type_word_and_where_choose_which_indexes_are_shown() {
    let db = schema();
    let shown = |query: &str| -> Vec<Value> {
        run(&db, query)
            .into_iter()
            .map(|row| row[1].clone())
            .collect()
    };
    assert_eq!(
        shown("SHOW RANGE INDEXES"),
        [string("email"), string("link key"), string("person_id")]
    );
    assert_eq!(shown("show fulltext index"), [string("bios")]);
    assert_eq!(shown("SHOW VECTOR INDEXES"), [string("faces")]);
    assert_eq!(shown("SHOW ALL INDEXES").len(), 5);
    for absent in ["TEXT", "POINT", "LOOKUP"] {
        assert_eq!(
            shown(&format!("SHOW {absent} INDEXES")),
            Vec::<Value>::new()
        );
    }
    assert_eq!(
        shown("SHOW RANGE INDEXES WHERE owningConstraint IS NULL"),
        [string("person_id")]
    );
}

#[test]
fn yield_picks_columns_and_a_later_return_reads_them() {
    let db = schema();
    assert_eq!(
        run(
            &db,
            "SHOW INDEXES YIELD name, type AS kind WHERE kind <> 'RANGE' RETURN kind, name ORDER BY kind"
        ),
        [
            vec![string("FULLTEXT"), string("bios")],
            vec![string("VECTOR"), string("faces")],
        ]
    );
    assert_eq!(
        columns(&db, "SHOW INDEXES YIELD *").len(),
        16,
        "YIELD * adds trackedSince, options, failureMessage, and createStatement"
    );
    assert_eq!(
        run(
            &db,
            "SHOW VECTOR INDEXES YIELD * WHERE name = 'faces' RETURN options, failureMessage, trackedSince"
        ),
        [vec![
            map(&[(
                "indexConfig",
                map(&[
                    ("vector.dimensions", int(3)),
                    ("vector.similarity_function", string("EUCLIDEAN")),
                ])
            )]),
            Value::Null,
            Value::Null,
        ]]
    );
    assert_eq!(
        run(&db, "SHOW INDEXES YIELD name WITH count(*) AS n RETURN n"),
        [vec![int(5)]]
    );
}

#[test]
fn create_statements_recreate_the_same_schema() {
    let db = schema();
    let statements: Vec<String> = run(&db, "SHOW INDEXES YIELD createStatement")
        .into_iter()
        .map(|row| row[0].as_str().expect("a statement").to_owned())
        .collect();
    let copy = support::db();
    for statement in &statements {
        run(&copy, statement);
    }
    assert_eq!(
        run(&copy, "SHOW INDEXES YIELD *"),
        run(&db, "SHOW INDEXES YIELD *"),
        "{statements:#?}"
    );
    assert_eq!(
        run(&copy, "SHOW CONSTRAINTS YIELD *"),
        run(&db, "SHOW CONSTRAINTS YIELD *")
    );
}

#[test]
fn show_constraints_lists_the_unique_indexes() {
    let db = schema();
    assert_eq!(
        columns(&db, "SHOW CONSTRAINTS"),
        [
            "id",
            "name",
            "type",
            "entityType",
            "labelsOrTypes",
            "properties",
            "ownedIndex",
            "propertyType",
        ]
    );
    assert_eq!(
        run(&db, "SHOW CONSTRAINTS"),
        [
            vec![
                Value::Null,
                string("email"),
                string("NODE_PROPERTY_UNIQUENESS"),
                string("NODE"),
                names(&["Person"]),
                names(&["email"]),
                string("email"),
                Value::Null,
            ],
            vec![
                Value::Null,
                string("link key"),
                string("RELATIONSHIP_PROPERTY_UNIQUENESS"),
                string("RELATIONSHIP"),
                names(&["LINK"]),
                names(&["key"]),
                string("link key"),
                Value::Null,
            ],
        ]
    );
    assert_eq!(
        run(&db, "SHOW CONSTRAINTS YIELD createStatement"),
        [
            vec![string(
                "CREATE CONSTRAINT `email` FOR (n:`Person`) REQUIRE n.`email` IS UNIQUE"
            )],
            vec![string(
                "CREATE CONSTRAINT `link key` FOR ()-[r:`LINK`]-() REQUIRE r.`key` IS UNIQUE"
            )],
        ]
    );
    let count = |query: &str| run(&db, query).len();
    assert_eq!(count("SHOW ALL CONSTRAINTS"), 2);
    assert_eq!(count("SHOW UNIQUE CONSTRAINTS"), 2);
    assert_eq!(count("SHOW NODE UNIQUENESS CONSTRAINTS"), 1);
    assert_eq!(count("SHOW RELATIONSHIP UNIQUE CONSTRAINT"), 1);
    assert_eq!(count("SHOW REL PROPERTY UNIQUENESS CONSTRAINTS"), 1);
    for absent in [
        "KEY",
        "NODE KEY",
        "EXISTENCE",
        "NODE PROPERTY EXISTENCE",
        "REL EXIST",
        "PROPERTY TYPE",
        "RELATIONSHIP PROPERTY TYPE",
    ] {
        assert_eq!(count(&format!("SHOW {absent} CONSTRAINTS")), 0, "{absent}");
    }
}

#[test]
fn show_sees_the_schema_changes_of_its_own_transaction() {
    let db = db();
    let mut tx = db.begin_write().unwrap();
    tx.execute(
        "CREATE INDEX ids FOR (n:Item) ON (n.id)",
        &rhizodb::Parameters::new(),
    )
    .unwrap();
    let shown = tx
        .execute("SHOW INDEXES YIELD name", &rhizodb::Parameters::new())
        .unwrap();
    assert_eq!(shown.rows().to_vec(), [vec![string("ids")]]);
    tx.rollback().unwrap();
    assert_eq!(run(&db, "SHOW INDEXES"), Vec::<Vec<Value>>::new());
}

#[test]
fn misused_show_commands_are_refused() {
    let db = schema();
    assert_eq!(
        error_kind(&db, "SHOW INDEXES YIELD nope"),
        ErrorKind::UnknownProcedureOutput
    );
    assert_eq!(
        error_kind(&db, "SHOW INDEXES WHERE createStatement IS NULL"),
        ErrorKind::UndefinedVariable,
        "a column outside the defaults needs YIELD"
    );
    for query in [
        "SHOW INDEXES RETURN name",
        "MATCH (n) SHOW INDEXES",
        "CALL { SHOW INDEXES YIELD name RETURN name } RETURN name",
        "SHOW NODE CONSTRAINTS",
        "SHOW ALL",
        "SHOW INDEXES YIELD name NEXT SHOW INDEXES YIELD name",
        "SHOW INDEXES YIELD name WHERE name = 'bios' ORDER BY name",
        "SHOW FUNCTIONS EXECUTABLE BY",
        "SHOW BUILT FUNCTIONS",
        "SHOW USER FUNCTIONS",
    ] {
        assert!(
            matches!(error_kind(&db, query), ErrorKind::Syntax(_)),
            "{query}: {:?}",
            error_kind(&db, query)
        );
    }
    assert_eq!(
        error_kind(&db, "SHOW INDEXES YIELD name, type AS name"),
        ErrorKind::VariableAlreadyBound
    );
}

#[test]
fn order_by_skip_and_limit_after_yield_page_the_rows_before_where() {
    let db = schema();
    let rows = |query: &str| run(&db, query);
    assert_eq!(
        rows("SHOW INDEXES YIELD name, type ORDER BY name DESC SKIP 1 LIMIT 2"),
        [
            vec![string("link key"), string("RANGE")],
            vec![string("faces"), string("VECTOR")],
        ]
    );
    assert_eq!(
        columns(&db, "SHOW INDEXES YIELD type AS kind, name ORDER BY name"),
        ["kind", "name"]
    );
    assert_eq!(
        rows("SHOW INDEXES YIELD name ORDER BY name LIMIT 3 WHERE name <> 'bios'"),
        [vec![string("email")], vec![string("faces")]],
        "WHERE filters the rows LIMIT kept"
    );
    assert_eq!(
        rows("SHOW CONSTRAINTS YIELD * ORDER BY name DESC LIMIT 1 RETURN name, type"),
        [vec![
            string("link key"),
            string("RELATIONSHIP_PROPERTY_UNIQUENESS")
        ]]
    );
    assert_eq!(columns(&db, "SHOW CONSTRAINTS YIELD * LIMIT 1").len(), 10);
}

#[test]
fn show_commands_join_other_queries_with_union() {
    let db = schema();
    assert_eq!(
        run(
            &db,
            "SHOW FULLTEXT INDEXES YIELD name RETURN name, 'index' AS kind \
             UNION ALL SHOW CONSTRAINTS YIELD name WHERE name = 'email' RETURN name, 'constraint' AS kind \
             UNION ALL RETURN 'none' AS name, 'other' AS kind"
        ),
        [
            vec![string("bios"), string("index")],
            vec![string("email"), string("constraint")],
            vec![string("none"), string("other")],
        ]
    );
}

#[test]
fn show_functions_lists_each_function_with_its_signature() {
    let db = db();
    assert_eq!(
        columns(&db, "SHOW FUNCTIONS"),
        ["name", "category", "description"]
    );
    assert_eq!(columns(&db, "SHOW FUNCTIONS YIELD *").len(), 12);
    assert_eq!(
        run(
            &db,
            "SHOW FUNCTIONS YIELD name, signature, isBuiltIn, aggregating, returnDescription \
             WHERE name IN ['toLower', 'count'] RETURN *"
        ),
        [
            vec![
                Value::Boolean(true),
                Value::Boolean(true),
                string("count"),
                string("INTEGER"),
                string("count(input :: ANY) :: INTEGER"),
            ],
            vec![
                Value::Boolean(false),
                Value::Boolean(true),
                string("toLower"),
                string("STRING"),
                string("toLower(input :: STRING) :: STRING"),
            ],
        ]
    );
    assert_eq!(
        run(
            &db,
            "SHOW FUNCTIONS YIELD name, argumentDescription WHERE name = 'date' \
             RETURN argumentDescription"
        ),
        [vec![list([
            map(&[
                ("default", string("DEFAULT_TEMPORAL_ARGUMENT")),
                (
                    "description",
                    string("input = DEFAULT_TEMPORAL_ARGUMENT :: ANY")
                ),
                ("isDeprecated", Value::Boolean(false)),
                ("name", string("input")),
                ("type", string("ANY")),
            ]),
            map(&[
                ("default", string("null")),
                ("description", string("pattern = null :: STRING")),
                ("isDeprecated", Value::Boolean(false)),
                ("name", string("pattern")),
                ("type", string("STRING")),
            ]),
        ])]]
    );
    assert_eq!(
        run(
            &db,
            "SHOW BUILT IN FUNCTIONS YIELD name WHERE name STARTS WITH 'round' RETURN count(*) AS n"
        ),
        [vec![int(3)]],
        "one row for each signature"
    );
    assert_eq!(
        run(
            &db,
            "SHOW FUNCTIONS YIELD name, isDeprecated, deprecatedBy \
             WHERE isDeprecated OR name IN ['elementId', 'stDev'] \
             RETURN name, deprecatedBy"
        ),
        [
            vec![string("elementId"), Value::Null],
            vec![string("id"), string("elementId")],
            vec![string("stDev"), Value::Null],
            vec![string("stdev_pop"), string("stdDev_pop")],
            vec![string("stdev_samp"), string("stdDev_samp")],
        ]
    );
    assert!(run(&db, "SHOW USER DEFINED FUNCTIONS").is_empty());
    assert_eq!(
        run(
            &db,
            "SHOW ALL FUNCTIONS EXECUTABLE BY CURRENT USER YIELD name RETURN count(*) AS n"
        ),
        run(&db, "SHOW FUNCTIONS YIELD name RETURN count(*) AS n"),
    );
    assert_eq!(
        run(
            &db,
            "SHOW PROCEDURES EXECUTABLE BY current YIELD name RETURN count(*) AS n"
        ),
        [vec![int(8)]],
        "a user may be named current"
    );
}

#[test]
fn show_procedures_lists_the_engines_and_the_hosts_procedures_by_name() {
    let db = db();
    db.register_procedure(
        rhizodb::Procedure::new("text.words", |_| Ok(rhizodb::ProcedureOutput::new()))
            .parameter("text", rhizodb::ValueType::String)
            .output("word")
            .description("Splits a text into words."),
    )
    .unwrap();
    db.register_procedure(rhizodb::Procedure::new("app.ping", |_| {
        Ok(rhizodb::ProcedureOutput::new())
    }))
    .unwrap();
    assert_eq!(
        columns(&db, "SHOW PROCEDURES"),
        ["name", "description", "mode", "worksOnSystem"]
    );
    assert_eq!(columns(&db, "SHOW PROCEDURES YIELD *").len(), 13);
    let names: Vec<_> = run(&db, "SHOW PROCEDURES YIELD name RETURN name")
        .into_iter()
        .map(|row| row[0].clone())
        .collect();
    assert_eq!(
        names,
        [
            "app.ping",
            "db.index.keyword.queryNodes",
            "db.index.keyword.queryRelationships",
            "db.index.vector.queryNodes",
            "db.index.vector.queryRelationships",
            "db.indexes",
            "db.labels",
            "db.propertyKeys",
            "db.relationshipTypes",
            "text.words",
        ]
        .map(string)
    );
    assert_eq!(
        run(
            &db,
            "SHOW PROCEDURES YIELD name, description, signature, argumentDescription, \
             returnDescription WHERE name IN ['text.words', 'app.ping', 'db.labels'] \
             RETURN name, description, signature, argumentDescription, returnDescription"
        ),
        [
            vec![
                string("app.ping"),
                Value::Null,
                string("app.ping()"),
                list([]),
                list([]),
            ],
            vec![
                string("db.labels"),
                string("Lists the labels that nodes of the database carry."),
                string("db.labels() :: (label :: STRING)"),
                list([]),
                list([map(&[
                    ("description", string("label :: STRING")),
                    ("isDeprecated", Value::Boolean(false)),
                    ("name", string("label")),
                    ("type", string("STRING")),
                ])]),
            ],
            vec![
                string("text.words"),
                string("Splits a text into words."),
                string("text.words(text :: STRING) :: (word :: ANY)"),
                list([map(&[
                    ("description", string("text :: STRING")),
                    ("isDeprecated", Value::Boolean(false)),
                    ("name", string("text")),
                    ("type", string("STRING")),
                ])]),
                list([map(&[
                    ("description", string("word :: ANY")),
                    ("isDeprecated", Value::Boolean(false)),
                    ("name", string("word")),
                    ("type", string("ANY")),
                ])]),
            ],
        ]
    );
    assert_eq!(
        run(
            &db,
            "SHOW PROCEDURES EXECUTABLE YIELD name, mode, worksOnSystem, admin, option \
             WHERE name = 'db.labels' RETURN mode, worksOnSystem, admin, option"
        ),
        [vec![
            string("READ"),
            Value::Boolean(false),
            Value::Boolean(false),
            map(&[("deprecated", Value::Boolean(false))]),
        ]]
    );
}
