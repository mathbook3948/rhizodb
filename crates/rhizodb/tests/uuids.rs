mod support;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::Parameters;
use rhizodb::Uuid;
use rhizodb::Value;
use support::*;

const ID: &str = "550e8400-e29b-41d4-a716-446655440000";

fn uuid(text: &str) -> Value {
    Value::Uuid(text.parse().unwrap())
}

#[test]
fn uuid_builds_from_text_from_bits_and_at_random() {
    let db = db();
    assert_eq!(
        run(
            &db,
            "RETURN uuid('550E8400-E29B-41D4-A716-446655440000'), uuid(42, 42), uuid(-1, -1), \
             uuid.mostSignificantBits(uuid('550e8400-e29b-41d4-a716-446655440000')), \
             uuid.leastSignificantBits(uuid('550e8400-e29b-41d4-a716-446655440000'))"
        )[0],
        [
            uuid(ID),
            uuid("00000000-0000-002a-0000-00000000002a"),
            uuid("ffffffff-ffff-ffff-ffff-ffffffffffff"),
            int(6_128_981_282_234_515_924),
            int(-6_406_858_213_580_079_104),
        ]
    );
    assert_eq!(
        run(
            &db,
            "RETURN uuid(null), uuid(42, null), uuid(null, 42), uuid(null, null), \
             uuid.mostSignificantBits(null), uuid.leastSignificantBits(null)"
        )[0],
        vec![Value::Null; 6]
    );
    let rows = run(&db, "UNWIND range(1, 50) AS i RETURN uuid() AS id");
    let mut seen = std::collections::BTreeSet::new();
    for row in &rows {
        let Value::Uuid(id) = row[0] else {
            panic!("{row:?}")
        };
        let bits = id.as_u128();
        assert_eq!((bits >> 76) & 0xf, 4, "{id} is version 4");
        assert_eq!((bits >> 62) & 0x3, 2, "{id} has the RFC variant");
        seen.insert(id);
    }
    assert_eq!(seen.len(), 50);
    for query in [
        "WITH 'x' AS text RETURN uuid(text)",
        "WITH '550e8400e29b41d4a716446655440000' AS text RETURN uuid(text)",
        "WITH 1 AS one RETURN uuid(one)",
        "WITH 'a' AS text RETURN uuid(text, 1)",
        "WITH 1 AS one RETURN uuid.mostSignificantBits(one)",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::InvalidArgumentValue,
            "{query}"
        );
    }
    assert_eq!(
        error_kind(&db, "RETURN uuid.leastSignificantBits('x')"),
        ErrorKind::InvalidArgumentType
    );
    assert_eq!(
        error_kind(&db, "RETURN uuid(1, 2, 3)"),
        ErrorKind::InvalidNumberOfArguments
    );
}

#[test]
fn uuids_display_compare_sort_and_have_their_own_type() {
    let db = db();
    let shown: Vec<String> = run(
        &db,
        &format!(
            "WITH uuid('{ID}') AS id RETURN id, toString(id), CAST(id AS STRING), valueType(id)"
        ),
    )[0]
    .iter()
    .map(Value::to_string)
    .collect();
    assert_eq!(
        shown,
        [
            format!("uuid('{ID}')"),
            format!("'{ID}'"),
            format!("'{ID}'"),
            "'UUID NOT NULL'".to_owned(),
        ]
    );
    assert_eq!(single(&db, &format!("RETURN {}", uuid(ID))), uuid(ID));
    assert_eq!(
        single(
            &db,
            "RETURN valueType([1, uuid(0, 1), point({x: 1, y: 2}), 'a', true])"
        ),
        Value::from(
            "LIST<BOOLEAN NOT NULL | STRING NOT NULL | UUID NOT NULL | INTEGER NOT NULL | POINT NOT NULL> NOT NULL"
        ),
        "Neo4j orders a union's types with UUID between STRING and INTEGER"
    );
    assert_eq!(
        run(
            &db,
            "WITH uuid(0, 1) AS low, uuid(0, -1) AS high RETURN low < high, low = uuid(0, 1), \
             low = '00000000-0000-0000-0000-000000000001', low IS :: UUID, 'x' IS :: UUID, \
             low <> high, low <= uuid(0, 1), low >= uuid(0, 1), low < uuid(0, 1), low <= high, \
             low < 1, [low] = [uuid(0, 1)]"
        )[0],
        [
            Value::Null,
            Value::Boolean(true),
            Value::Boolean(false),
            Value::Boolean(true),
            Value::Boolean(false),
            Value::Boolean(true),
            Value::Boolean(true),
            Value::Boolean(true),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Boolean(true),
        ]
    );
    let sorted: Vec<String> = run(
        &db,
        "UNWIND [1, uuid(1, 0), true, uuid(0, 5), 'a', uuid(-1, 0)] AS v RETURN v ORDER BY v",
    )
    .into_iter()
    .map(|row| row[0].to_string())
    .collect();
    assert_eq!(
        sorted,
        [
            "'a'",
            "true",
            "uuid('00000000-0000-0000-0000-000000000005')",
            "uuid('00000000-0000-0001-0000-000000000000')",
            "uuid('ffffffff-ffff-ffff-0000-000000000000')",
            "1",
        ]
    );
    assert_eq!(
        single(
            &db,
            "UNWIND [uuid(1, 2), uuid(1, 2), uuid(2, 1)] AS v RETURN count(DISTINCT v)"
        ),
        int(2)
    );
}

#[test]
fn uuids_are_stored_indexed_and_passed_as_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("uuids.rhizo");
    {
        let db = options().open(&path).unwrap();
        run(&db, "CREATE INDEX by_id FOR (n:Item) ON (n.id)");
        run(
            &db,
            "UNWIND range(1, 20) AS i CREATE (:Item {n: i, id: uuid(0, i), ids: [uuid(i, 0)]})",
        );
    }
    let db = options().open(&path).unwrap();
    assert_eq!(
        run(&db, "MATCH (n:Item {id: uuid(0, 7)}) RETURN n.n"),
        [[int(7)]]
    );
    assert_eq!(
        run(&db, "MATCH (n:Item) WHERE n.id > uuid(0, 17) RETURN n.n"),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        run(&db, "MATCH (n:Item) WHERE n.id >= uuid(0, 17) RETURN n.n"),
        [[int(17)]]
    );
    assert_eq!(
        run(
            &db,
            "MATCH (n:Item) WHERE n.id <= uuid(0, 17) AND n.id >= uuid(0, 17) RETURN n.n"
        ),
        [[int(17)]]
    );
    assert_eq!(
        single(&db, "MATCH (n:Item {n: 3}) RETURN n.ids"),
        Value::List(vec![Value::Uuid(Uuid::from_bits(3, 0))])
    );
    let result = db
        .execute(
            "MATCH (n:Item) WHERE n.id = $id RETURN n.n, uuid.leastSignificantBits($id)",
            &Parameters::from([("id".to_owned(), Value::from(Uuid::from_bits(0, 11)))]),
        )
        .unwrap();
    assert_eq!(result.rows(), [[int(11), int(11)]]);
}

#[test]
fn uuids_survive_a_dump_in_version_four() {
    let db = db();
    run(
        &db,
        &format!("CREATE ({{id: uuid('{ID}'), ids: [uuid(1, 2)], at: point({{x: 1, y: 2}})}})"),
    );
    let mut dump = Vec::new();
    db.export(&mut dump).unwrap();
    let text = String::from_utf8(dump.clone()).unwrap();
    assert!(text.starts_with(r#"{"type":"header","format":"rhizodb-dump","version":4,"#));
    assert!(
        text.contains(&format!(
            r#""id":{{"$uuid":"{ID}"}},"ids":[{{"$uuid":"00000000-0000-0001-0000-000000000002"}}]"#
        )),
        "{text}"
    );
    let copy = Database::in_memory().unwrap();
    copy.import(&dump[..]).unwrap();
    let mut again = Vec::new();
    copy.export(&mut again).unwrap();
    assert_eq!(again, dump);
    for bad in [
        "550E8400-E29B-41D4-A716-446655440000",
        "550e8400e29b41d4a716446655440000",
    ] {
        let changed = text.replace(ID, bad);
        let error = Database::in_memory()
            .unwrap()
            .import(changed.as_bytes())
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidDump, "{bad}");
    }
    run(&db, "MATCH (n) REMOVE n.id, n.ids");
    let mut points_only = Vec::new();
    db.export(&mut points_only).unwrap();
    assert!(
        points_only.starts_with(br#"{"type":"header","format":"rhizodb-dump","version":4,"#),
        "the database once stored a UUID"
    );
}
