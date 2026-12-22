mod support;

use rhizodb::CoordinateType;
use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::Parameters;
use rhizodb::Value;
use rhizodb::Vector;
use support::*;

fn shown(db: &Database, query: &str) -> Vec<String> {
    run(db, query)[0].iter().map(Value::to_string).collect()
}

#[test]
fn vector_builds_from_a_list_or_its_text() {
    let db = db();
    assert_eq!(
        shown(
            &db,
            "RETURN vector([1, 2, 3], 3, INTEGER), vector('[1.05000e+00, 0.123, 5]', 3, FLOAT), \
             vector([987374677], 1, FLOAT32), vector([1.2], 1, INT), \
             vector([1, 2, 3, 4, 5], 5, INTEGER8), vector([-1.9, 2.9], 2, SIGNED INTEGER), \
             vector('[ 1 , -2 ]', 2, int16), vector([1.5, 2], 2, FLOAT64)"
        ),
        [
            "vector([1, 2, 3], 3, INTEGER NOT NULL)",
            "vector([1.05, 0.123, 5.0], 3, FLOAT NOT NULL)",
            "vector([9.8737466E8], 1, FLOAT32 NOT NULL)",
            "vector([1], 1, INTEGER NOT NULL)",
            "vector([1, 2, 3, 4, 5], 5, INTEGER8 NOT NULL)",
            "vector([-1, 2], 2, INTEGER NOT NULL)",
            "vector([1, -2], 2, INTEGER16 NOT NULL)",
            "vector([1.5, 2.0], 2, FLOAT NOT NULL)",
        ]
    );
    assert_eq!(
        run(
            &db,
            "RETURN vector(null, 3, FLOAT32), vector([1, 2, 3], null, INTEGER8)"
        )[0],
        [Value::Null, Value::Null]
    );
    for kind in CoordinateType::ALL {
        let vector = Vector::from_floats(&[0.1, -2.0, 1e9], kind)
            .or_else(|_| Vector::from_floats(&[0.1, -2.0, 100.0], kind))
            .unwrap();
        let value = Value::Vector(vector);
        assert_eq!(single(&db, &format!("RETURN {value}")), value, "{value}");
    }
    let hard = Vector::from_floats(
        &[f64::from("-7.038531e-26".parse::<f32>().unwrap())],
        CoordinateType::Float32,
    )
    .unwrap();
    let value = Value::Vector(hard);
    assert_eq!(single(&db, &format!("RETURN {value}")), value, "{value}");
    assert_eq!(
        single(&db, "RETURN vector([1, 2], 2, INTEGER32)"),
        Value::Vector(Vector::from_integers(&[1, 2], CoordinateType::Integer32).unwrap())
    );
}

#[test]
fn vector_rejects_bad_coordinates_and_dimensions() {
    let db = db();
    for query in [
        "RETURN vector([1, 2], 3, INTEGER)",
        "RETURN vector([1, 2, 3], 2, INTEGER)",
        "RETURN vector([], 0, INTEGER)",
        "RETURN vector([1], -1, INTEGER)",
        "RETURN vector(range(1, 4097), 4097, INTEGER)",
        "RETURN vector([1, null], 2, INTEGER)",
        "RETURN vector([1, 'a'], 2, INTEGER)",
        "RETURN vector([1, [2]], 2, INTEGER)",
        "RETURN vector([0.0 / 0.0], 1, FLOAT)",
        "RETURN vector([1.0 / 0.0], 1, FLOAT32)",
        "RETURN vector([0.0 / 0.0], 1, INTEGER)",
        "RETURN vector([128], 1, INTEGER8)",
        "RETURN vector([-32769], 1, INTEGER16)",
        "RETURN vector([2147483648.5], 1, INTEGER32)",
        "RETURN vector([1e300], 1, FLOAT32)",
        "RETURN vector('1, 2', 2, INTEGER)",
        "RETURN vector('[1, NaN]', 2, FLOAT)",
        "RETURN vector('[1, Infinity]', 2, FLOAT)",
        "RETURN vector('[1, inf]', 2, FLOAT)",
        "RETURN vector('[1, 2, 3]', 2, FLOAT)",
        "RETURN vector('[1,, 2]', 3, FLOAT)",
        "RETURN vector('[]', 1, FLOAT)",
        "RETURN vector('[1,]', 1, INT8)",
        "RETURN vector('[1e]', 1, FLOAT)",
        "RETURN vector('[--1]', 1, FLOAT)",
        "RETURN vector('[1-2]', 1, FLOAT)",
        "RETURN vector('[.]', 1, FLOAT)",
        "RETURN vector('[0x10]', 1, INTEGER)",
        "RETURN vector('[-9223372036854775809]', 1, INTEGER)",
        "RETURN vector('[9223372036854775808]', 1, INTEGER)",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::InvalidArgumentValue,
            "{query}"
        );
    }
    assert_eq!(
        error_kind(&db, "RETURN vector(1, 1, INTEGER)"),
        ErrorKind::InvalidArgumentType
    );
    assert_eq!(
        error_kind(&db, "RETURN vector([1], 1)"),
        ErrorKind::InvalidNumberOfArguments
    );
    assert_eq!(
        shown(
            &db,
            "RETURN vector('[+.5, 5., -9223372036854775808, 1e2]', 4, FLOAT), \
             vector('[-9223372036854775808, 1e2, 2.9]', 3, INTEGER)"
        ),
        [
            "vector([0.5, 5.0, -9.223372036854776E18, 100.0], 4, FLOAT NOT NULL)",
            "vector([-9223372036854775808, 100, 2], 3, INTEGER NOT NULL)",
        ]
    );
    for query in [
        "RETURN 1 IS :: VECTOR<UINT8>",
        "RETURN 1 IS :: VECTOR(0)",
        "RETURN 1 IS :: VECTOR(4097)",
        "RETURN 1 IS :: VECTOR(x)",
        "RETURN vector_norm(vector([1], 1, INT8), 'EUCLIDEAN')",
        "RETURN vector([1], 1, INTEGER64X)",
        "RETURN vector([1], 1, 'INTEGER')",
        "RETURN vector([1], 1, UNSIGNED INTEGER)",
    ] {
        assert!(
            matches!(error_kind(&db, query), ErrorKind::Syntax(_)),
            "{query}"
        );
    }
}

#[test]
fn vectors_compare_sort_convert_and_measure() {
    let db = db();
    assert_eq!(
        run(
            &db,
            "WITH vector([1, 2], 2, INTEGER8) AS v RETURN v = vector([1, 2], 2, INTEGER8), \
             v = vector([1, 2], 2, INTEGER16), v = [1, 2], v <> vector([2, 1], 2, INTEGER8), \
             v < vector([2, 1], 2, INTEGER8), vector([-0.0], 1, FLOAT) = vector([0.0], 1, FLOAT), \
             v IS :: VECTOR, [1, 2] IS :: VECTOR, size(v), toIntegerList(v), \
             toFloatList(vector([1.5, -2], 2, FLOAT32)), toIntegerList(vector([1.5], 1, FLOAT)), \
             vector.similarity.euclidean(v, [1, 2]), \
             round(vector.similarity.cosine(v, vector([2, 4], 2, FLOAT)), 6), valueType(v), \
             valueType([v, null])"
        )[0],
        [
            boolean(true),
            boolean(false),
            boolean(false),
            boolean(true),
            Value::Null,
            boolean(true),
            boolean(true),
            boolean(false),
            int(2),
            list([int(1), int(2)]),
            list([float(1.5), float(-2.0)]),
            list([int(1)]),
            float(1.0),
            float(1.0),
            string("VECTOR<INTEGER8 NOT NULL>(2) NOT NULL"),
            string("LIST<VECTOR<INTEGER8 NOT NULL>(2)> NOT NULL"),
        ]
    );
    run(&db, "CREATE ()-[:R]->()");
    assert_eq!(
        single(
            &db,
            "MATCH (n)-[r]->() RETURN valueType([vector([1], 1, INT8), r, n, point({x: 1, y: 2})])"
        ),
        string(
            "LIST<POINT NOT NULL | NODE NOT NULL | RELATIONSHIP NOT NULL | VECTOR<INTEGER8 NOT NULL>(1) NOT NULL> NOT NULL"
        ),
        "Neo4j orders a union's types with VECTOR after RELATIONSHIP"
    );
    let sorted: Vec<String> = run(
        &db,
        "UNWIND [point({x: 1, y: 2}), vector([3], 1, FLOAT), [1], vector([2, 1], 2, INTEGER8), \
         vector([9], 1, INTEGER8), vector([1, 2], 2, INTEGER8)] AS v RETURN v ORDER BY v",
    )
    .into_iter()
    .map(|row| row[0].to_string())
    .collect();
    assert_eq!(
        sorted,
        [
            "[1]",
            "vector([9], 1, INTEGER8 NOT NULL)",
            "vector([1, 2], 2, INTEGER8 NOT NULL)",
            "vector([2, 1], 2, INTEGER8 NOT NULL)",
            "vector([3.0], 1, FLOAT NOT NULL)",
            "point({x: 1.0, y: 2.0, crs: 'cartesian'})",
        ]
    );
    assert_eq!(
        single(
            &db,
            "UNWIND [vector([1], 1, INT8), vector([1], 1, INT8), vector([1], 1, INT16)] AS v \
             RETURN count(DISTINCT v)"
        ),
        int(2)
    );
    assert_eq!(
        error_kind(&db, "RETURN toIntegerList('x')"),
        ErrorKind::InvalidArgumentType
    );
}

#[test]
fn vectors_are_stored_indexed_and_passed_as_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vectors.rhizo");
    {
        let db = options().open(&path).unwrap();
        run(&db, "CREATE INDEX by_v FOR (n:Item) ON (n.v)");
        run(
            &db,
            "CREATE VECTOR INDEX near FOR (n:Item) ON (n.e) \
             OPTIONS {indexConfig: {`vector.dimensions`: 2, `vector.similarity_function`: 'euclidean'}}",
        );
        run(
            &db,
            "UNWIND range(1, 20) AS i CREATE (:Item {n: i, v: vector([i, -i], 2, INTEGER16), \
             e: vector([i, 0], 2, FLOAT32)})",
        );
    }
    let db = options().open(&path).unwrap();
    assert_eq!(
        run(
            &db,
            "MATCH (n:Item {v: vector([7, -7], 2, INTEGER16)}) RETURN n.n"
        ),
        [[int(7)]]
    );
    assert_eq!(
        run(
            &db,
            "MATCH (n:Item {v: vector([7, -7], 2, INTEGER32)}) RETURN n.n"
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        run(
            &db,
            "MATCH (n:Item) WHERE n.v < vector([3, -3], 2, INTEGER16) RETURN n.n"
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        run(
            &db,
            "CALL db.index.vector.queryNodes('near', [4.2, 0], 2) YIELD node RETURN node.n"
        ),
        [[int(4)], [int(5)]]
    );
    let embedding = Vector::from_floats(&[3.0, -3.0], CoordinateType::Float64).unwrap();
    let result = db
        .execute(
            "MATCH (n:Item) WHERE toFloatList(n.v) = toFloatList($v) RETURN n.n, $v",
            &Parameters::from([("v".to_owned(), Value::from(embedding.clone()))]),
        )
        .unwrap();
    assert_eq!(result.rows(), [[int(3), Value::Vector(embedding)]]);
    run(
        &db,
        "CREATE CONSTRAINT one_z FOR (n:Zero) REQUIRE n.z IS UNIQUE",
    );
    run(&db, "CREATE (:Zero {z: vector([-0.0], 1, FLOAT)})");
    assert_eq!(
        error_kind(&db, "CREATE (:Zero {z: vector([0.0], 1, FLOAT)})"),
        ErrorKind::UniqueViolation
    );
    assert_eq!(
        run(
            &db,
            "MATCH (n:Zero {z: vector([0.0], 1, FLOAT)}) RETURN count(n)"
        ),
        [[int(1)]]
    );
    for query in [
        "CREATE (:Item {vs: [vector([1], 1, INT8)]})",
        "CREATE (:Item {vs: [[vector([1], 1, INT8)]]})",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::InvalidPropertyType,
            "{query}"
        );
    }
    let listed = Value::List(vec![Value::Vector(
        Vector::from_integers(&[1], CoordinateType::Integer8).unwrap(),
    )]);
    assert_eq!(
        db.execute(
            "CREATE (:Item {vs: $vs})",
            &Parameters::from([("vs".to_owned(), listed)]),
        )
        .unwrap_err()
        .kind(),
        ErrorKind::InvalidPropertyType
    );
    let Value::Vector(stored) = single(&db, "MATCH (n:Item {n: 2}) RETURN n.e") else {
        panic!("not a vector")
    };
    assert_eq!(stored.coordinate_type(), CoordinateType::Float32);
    assert_eq!(stored.to_floats(), [2.0, 0.0]);
}

#[test]
fn vectors_survive_a_dump_in_version_five() {
    let db = db();
    run(
        &db,
        "CREATE ({a: vector([1, -2], 2, INTEGER8), b: vector([0.1, 2], 2, FLOAT32), \
         c: vector([0.1], 1, FLOAT), d: vector([9007199254740993], 1, INTEGER), \
         id: uuid(1, 2)})",
    );
    let mut dump = Vec::new();
    db.export(&mut dump).unwrap();
    let text = String::from_utf8(dump.clone()).unwrap();
    assert!(text.starts_with(r#"{"type":"header","format":"rhizodb-dump","version":5,"#));
    assert!(
        text.contains(r#""a":{"$vector":{"type":"INTEGER8","coordinates":[1,-2]}}"#),
        "{text}"
    );
    assert!(
        text.contains(r#""d":{"$vector":{"type":"INTEGER","coordinates":[9007199254740993]}}"#),
        "{text}"
    );
    let copy = Database::in_memory().unwrap();
    copy.import(&dump[..]).unwrap();
    let mut again = Vec::new();
    copy.export(&mut again).unwrap();
    assert_eq!(again, dump);
    for (from, to) in [
        (r#""coordinates":[1,-2]"#, r#""coordinates":[1,-200]"#),
        (r#""coordinates":[1,-2]"#, r#""coordinates":[1,-2.5]"#),
        (r#""coordinates":[1,-2]"#, r#""coordinates":[]"#),
        (r#""type":"INTEGER8""#, r#""type":"INT8""#),
        (r#""coordinates":[0.1]"#, r#""coordinates":["0.1"]"#),
        (r#""coordinates":[0.1]"#, r#""coordinates":[0.1],"x":1"#),
        (
            r#""coordinates":[0.1]"#,
            r#""coordinates":[9007199254740993]"#,
        ),
        (r#""coordinates":[0.1]"#, r#""coordinates":[1]"#),
        (
            r#""a":{"$vector""#,
            r#""0":[{"$vector":{"type":"INTEGER8","coordinates":[1]}}],"a":{"$vector""#,
        ),
    ] {
        assert!(text.contains(from), "{from}");
        let changed = text.replacen(from, to, 1);
        let error = Database::in_memory()
            .unwrap()
            .import(changed.as_bytes())
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidDump, "{to}");
    }
    let float32 = text
        .split(r#""b":"#)
        .nth(1)
        .and_then(|rest| rest.split('}').next())
        .unwrap()
        .to_owned();
    let widened = text.replace(
        &float32,
        r#"{"$vector":{"type":"FLOAT32","coordinates":[0.1,2.0]"#,
    );
    assert_ne!(widened, text);
    assert_eq!(
        Database::in_memory()
            .unwrap()
            .import(widened.as_bytes())
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidDump
    );
    run(&db, "MATCH (n) REMOVE n.a, n.b, n.c, n.d");
    let mut uuids_only = Vec::new();
    db.export(&mut uuids_only).unwrap();
    assert!(
        uuids_only.starts_with(br#"{"type":"header","format":"rhizodb-dump","version":5,"#),
        "the database once stored a vector"
    );
}

#[test]
fn vector_types_narrow_by_coordinate_type_and_dimension() {
    let db = db();
    assert_eq!(
        run(
            &db,
            "WITH vector([1, 2, 3], 3, INTEGER8) AS v RETURN v IS :: VECTOR<INTEGER8>(3), \
             v IS :: VECTOR<INT8>, v IS :: VECTOR(3), v IS :: VECTOR(3, INT8), \
             v IS :: VECTOR<INTEGER8 NOT NULL>(3), v IS :: VECTOR<INTEGER16>, v IS :: VECTOR(5), \
             v IS :: VECTOR(3, FLOAT32), v IS :: VECTOR<INT8>(3) NOT NULL, \
             null IS :: VECTOR(3), null IS :: VECTOR(3) NOT NULL, [v] IS :: LIST<VECTOR(3)>, \
             [1, 2, 3] IS :: VECTOR(3), v IS :: VECTOR(3) | STRING"
        )[0],
        [
            boolean(true),
            boolean(true),
            boolean(true),
            boolean(true),
            boolean(true),
            boolean(false),
            boolean(false),
            boolean(false),
            boolean(true),
            boolean(true),
            boolean(false),
            boolean(true),
            boolean(false),
            boolean(true),
        ]
    );
    let shown = single(
        &db,
        "RETURN valueType([vector([1.5], 1, FLOAT), vector([1], 1, INT8), vector([1, 2], 2, INT8), \
         vector(range(1, 10), 10, INT8), 'x'])",
    );
    assert_eq!(
        shown,
        string(
            "LIST<STRING NOT NULL | VECTOR<INTEGER8 NOT NULL>(1) NOT NULL | \
             VECTOR<INTEGER8 NOT NULL>(2) NOT NULL | VECTOR<INTEGER8 NOT NULL>(10) NOT NULL | \
             VECTOR<FLOAT NOT NULL>(1) NOT NULL> NOT NULL"
        )
    );
    assert_eq!(
        single(
            &db,
            "WITH vector([1], 1, INT8) AS v RETURN v IS :: VECTOR<INTEGER8 NOT NULL>(1) NOT NULL"
        ),
        boolean(true)
    );
    assert_eq!(
        error_kind(&db, "RETURN CAST(vector([1], 1, INT8) AS VECTOR<FLOAT>)"),
        ErrorKind::InvalidCast
    );
    assert_eq!(
        shown_one(&db, "RETURN CAST(vector([1], 1, INT8) AS VECTOR(1))"),
        "vector([1], 1, INTEGER8 NOT NULL)"
    );
}

fn shown_one(db: &Database, query: &str) -> String {
    single(db, query).to_string()
}

#[test]
fn vector_functions_measure_as_neo4j_does() {
    let db = db();
    assert_eq!(
        run(
            &db,
            "RETURN vector_dimension_count(vector([1, 2, 3], 3, INTEGER8)), \
             vector_distance(vector([1, 2, 3], 3, INTEGER8), vector([1, 2, 4], 3, INTEGER8), COSINE), \
             vector_distance(vector([1.0, 5.0, 3.0, 6.7], 4, FLOAT32), \
                             vector([5.0, 2.5, 3.1, 9.0], 4, FLOAT32), EUCLIDEAN), \
             vector_norm(vector([1.0, 5.0, 3.0, 6.7], 4, FLOAT32), EUCLIDEAN), \
             vector_norm(vector([1.0, 5.0, 3.0, 6.7], 4, FLOAT32), manhattan)"
        )[0],
        [
            int(3),
            float(0.008539855480194092),
            float(5.248809337615967),
            float(8.93812084197998),
            float(15.699999809265137),
        ]
    );
    assert_eq!(
        run(
            &db,
            "WITH vector([1, 2, 3], 3, INT8) AS a, vector([1.0, 0, 5], 3, FLOAT) AS b \
             RETURN vector_distance(a, b, EUCLIDEAN_SQUARED), vector_distance(a, b, MANHATTAN), \
             vector_distance(a, b, DOT), vector_distance(a, b, HAMMING), \
             vector_distance(a, vector([0, 0, 0], 3, INT8), COSINE), \
             vector_distance(null, b, DOT), vector_norm(null, EUCLIDEAN), \
             vector_dimension_count(null)"
        )[0],
        [
            float(8.0),
            float(4.0),
            float(-16.0),
            float(2.0),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ]
    );
    assert_eq!(
        error_kind(
            &db,
            "RETURN vector_distance(vector([1], 1, INT8), vector([1, 2], 2, INT8), DOT)"
        ),
        ErrorKind::InvalidArgumentValue
    );
    for query in [
        "RETURN vector_distance(vector([1], 1, INT8), null, CHEBYSHEV)",
        "RETURN vector_norm(vector([1], 1, INT8), COSINE)",
        "RETURN vector_norm(vector([1], 1, INT8), null)",
        "RETURN vector_norm(vector([1], 1, INT8), $metric)",
        "WITH 'COSINE' AS m RETURN vector_distance(vector([1], 1, INT8), vector([1], 1, INT8), m)",
    ] {
        assert!(
            matches!(error_kind(&db, query), ErrorKind::Syntax(_)),
            "{query}"
        );
    }
    assert_eq!(
        run(
            &db,
            "WITH vector([1, 2], 2, INT8) AS a, vector([1, 4], 2, INT16) AS b \
             RETURN vector_distance(a, b, euclidean_squared), vector_distance(a, b, Hamming), \
             b IS :: VECTOR(2) NOT NULL, a IS :: VECTOR(2, INT16)"
        )[0],
        [float(4.0), float(1.0), boolean(true), boolean(false)]
    );
    let listed = run(
        &db,
        "SHOW PROCEDURES YIELD name, signature WHERE name STARTS WITH 'db.index.vector' \
         RETURN signature ORDER BY name",
    );
    assert_eq!(
        listed,
        [
            [string(
                "db.index.vector.queryNodes(index :: STRING, vector :: VECTOR | LIST<INTEGER | FLOAT>, limit :: INTEGER) :: (node :: NODE, score :: FLOAT)"
            )],
            [string(
                "db.index.vector.queryRelationships(index :: STRING, vector :: VECTOR | LIST<INTEGER | FLOAT>, limit :: INTEGER) :: (relationship :: RELATIONSHIP, score :: FLOAT)"
            )],
        ]
    );
    for query in [
        "RETURN vector_dimension_count([1, 2])",
        "RETURN vector_norm([1, 2], EUCLIDEAN)",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::InvalidArgumentType,
            "{query}"
        );
    }
}

#[test]
fn vector_indexes_take_a_vector_to_search_for() {
    let db = db();
    run(
        &db,
        "CREATE VECTOR INDEX near FOR (n:Item) ON (n.e) \
         OPTIONS {indexConfig: {`vector.dimensions`: 2, `vector.similarity_function`: 'euclidean'}}",
    );
    run(
        &db,
        "UNWIND range(1, 10) AS i CREATE (:Item {n: i, e: vector([i, 0], 2, INT8)})",
    );
    assert_eq!(
        run(
            &db,
            "CALL db.index.vector.queryNodes('near', vector([4.2, 0], 2, FLOAT32), 2) \
             YIELD node RETURN node.n"
        ),
        [[int(4)], [int(5)]]
    );
    assert_eq!(
        run(
            &db,
            "MATCH (n:Item) SEARCH n IN (VECTOR INDEX near FOR vector([7, 0], 2, INT8) LIMIT 1) \
             RETURN n.n"
        ),
        [[int(7)]]
    );
    assert_eq!(
        error_kind(
            &db,
            "CALL db.index.vector.queryNodes('near', 'x', 2) YIELD node RETURN node"
        ),
        ErrorKind::InvalidArgumentType
    );
}

fn measured(db: &Database, call: &str) -> Value {
    single(db, &format!("RETURN {call}"))
}

#[test]
fn a_vector_measure_that_fits_single_precision_does_not_depend_on_its_squares_fitting() {
    let db = db();
    let huge = f64::from(1e30_f32);
    let tiny = f64::from(1e-30_f32);
    for (call, expected) in [
        (
            "vector_norm(vector([1e30, 0], 2, FLOAT32), EUCLIDEAN)",
            huge,
        ),
        (
            "vector_norm(vector([1e-30, 0], 2, FLOAT32), EUCLIDEAN)",
            tiny,
        ),
        (
            "vector_distance(vector([1e30, 0], 2, FLOAT32), vector([0, 0], 2, FLOAT32), EUCLIDEAN)",
            huge,
        ),
        (
            "vector_distance(vector([1e-30, 0], 2, FLOAT32), vector([0, 0], 2, FLOAT32), \
             EUCLIDEAN)",
            tiny,
        ),
        (
            "vector_distance(vector([1e30, 0], 2, FLOAT32), vector([1e30, 0], 2, FLOAT32), COSINE)",
            0.0,
        ),
        (
            "vector_distance(vector([1e-30, 0], 2, FLOAT32), vector([1e-30, 0], 2, FLOAT32), \
             COSINE)",
            0.0,
        ),
        (
            "vector_distance(vector([1e30, 0], 2, FLOAT32), vector([0, 1e-30], 2, FLOAT32), COSINE)",
            1.0,
        ),
        (
            "vector_distance(vector([1e30, 0], 2, FLOAT32), vector([-1e-30, 0], 2, FLOAT32), \
             COSINE)",
            2.0,
        ),
        (
            "vector_distance(vector([1e30, 1e30, 1], 3, FLOAT32), \
             vector([1e30, -1e30, 1], 3, FLOAT32), DOT)",
            -1.0,
        ),
        (
            "vector_distance(vector([1e-30, 1e-30, 1], 3, FLOAT32), \
             vector([1e-30, -1e-30, 1], 3, FLOAT32), DOT)",
            -1.0,
        ),
        (
            "vector_distance(vector([1e-20, 0], 2, FLOAT32), vector([3e-20, 0], 2, FLOAT32), \
             EUCLIDEAN_SQUARED)",
            f64::from(
                ((f64::from(1e-20_f32) - f64::from(3e-20_f32))
                    * (f64::from(1e-20_f32) - f64::from(3e-20_f32))) as f32,
            ),
        ),
    ] {
        assert_eq!(measured(&db, call), float(expected), "{call}");
    }
    for (call, expected) in [
        (
            "vector_distance(vector([3e38, 0], 2, FLOAT32), vector([-3e38, 0], 2, FLOAT32), \
             EUCLIDEAN)",
            float(f64::INFINITY),
        ),
        (
            "vector_distance(vector([1e20, 0], 2, FLOAT32), vector([1e20, 0], 2, FLOAT32), DOT)",
            float(f64::NEG_INFINITY),
        ),
        (
            "vector_distance(vector([0, 0], 2, FLOAT32), vector([1e-30, 0], 2, FLOAT32), COSINE)",
            Value::Null,
        ),
    ] {
        assert_eq!(measured(&db, call), expected, "{call}");
    }
}

#[test]
fn a_vector_measure_whose_sums_fit_single_precision_keeps_its_bits() {
    let db = db();
    let a = "vector([1.1, 2.2, 3.3], 3, FLOAT32)";
    let b = "vector([0.4, 0.5, 0.6], 3, FLOAT32)";
    let c = "vector([0.1, 0.7, 0.3, 0.9, 0.11, 0.13, 0.17], 7, FLOAT32)";
    let d = "vector([0.9, 0.2, 0.33, 0.5, 0.7, 0.19, 0.23], 7, FLOAT32)";
    for (call, expected) in [
        (
            format!("vector_norm({a}, EUCLIDEAN)"),
            4.115_822_792_053_223,
        ),
        (
            "vector_norm(vector([1.1, -2.2, 3.3], 3, FLOAT32), MANHATTAN)".to_owned(),
            6.600_000_381_469_727,
        ),
        (
            format!("vector_distance({a}, {b}, EUCLIDEAN)"),
            3.266_496_419_906_616,
        ),
        (
            format!("vector_distance({a}, {b}, EUCLIDEAN_SQUARED)"),
            10.669_999_122_619_629,
        ),
        (
            format!("vector_distance({a}, {b}, MANHATTAN)"),
            5.099_999_904_632_568,
        ),
        (
            format!("vector_distance({a}, {b}, COSINE)"),
            0.025_368_154_048_919_678,
        ),
        (
            format!("vector_distance({a}, {b}, DOT)"),
            -3.519_999_980_926_513_7,
        ),
        (
            format!("vector_distance({c}, {d}, COSINE)"),
            0.430_284_619_331_359_86,
        ),
        (
            format!("vector_distance({c}, {d}, DOT)"),
            -0.919_799_983_501_434_3,
        ),
        (
            format!("vector_distance({c}, {d}, EUCLIDEAN)"),
            1.185_832_977_294_921_9,
        ),
        (
            "vector_norm(vector([0.1, 0.7, 0.3, 0.9, 0.11, 0.13, 0.17], 7, FLOAT64), EUCLIDEAN)"
                .to_owned(),
            1.207_435_250_282_287_6,
        ),
        (
            "vector_distance(vector([1, 2, 3], 3, INTEGER8), vector([4, 6, 8], 3, INTEGER8), \
             COSINE)"
                .to_owned(),
            0.007_416_665_554_046_631,
        ),
    ] {
        assert_eq!(measured(&db, &call), float(expected), "{call}");
    }
}

#[test]
fn a_cosine_similarity_of_lists_does_not_depend_on_their_squares_fitting() {
    let db = db();
    for (call, expected) in [
        (
            "vector.similarity.cosine([1e200, 0], [1e200, 0])",
            float(1.0),
        ),
        (
            "vector.similarity.cosine([1e-200, 0], [1e-200, 0])",
            float(1.0),
        ),
        (
            "vector.similarity.cosine([1e200, 0], [1e-200, 0])",
            float(1.0),
        ),
        (
            "vector.similarity.cosine([1e200, 0], [-1e-200, 0])",
            float(0.0),
        ),
        (
            "vector.similarity.cosine([1e200, 0], [0, 1e200])",
            float(0.5),
        ),
        (
            "vector.similarity.cosine([1.1, 2.2, 3.3], [0.4, 0.5, 0.6])",
            float(0.987_315_923_098_538_1),
        ),
        (
            "vector.similarity.cosine([0.1, 0.7, 0.3, 0.9, 0.11], [0.9, 0.2, 0.33, 0.5, 0.7])",
            float(0.776_329_425_638_783_4),
        ),
        (
            "vector.similarity.cosine(vector([1.1, 2.2, 3.3], 3, FLOAT32), \
             vector([0.4, 0.5, 0.6], 3, FLOAT32))",
            float(0.987_315_925_750_898_1),
        ),
        (
            "vector.similarity.euclidean([1.1, 2.2, 3.3], [0.4, 0.5, 0.6])",
            float(0.085_689_802_913_453_31),
        ),
        ("vector.similarity.cosine([0, 0], [1e200, 0])", Value::Null),
        (
            "vector.similarity.cosine([1.0 / 0.0, 1], [1, 1])",
            Value::Null,
        ),
    ] {
        assert_eq!(measured(&db, call), expected, "{call}");
    }
    let Value::Float(diagonal) =
        measured(&db, "vector.similarity.cosine([1e200, 1e200], [1e200, 0])")
    else {
        panic!("the similarity is not a float");
    };
    assert!((diagonal - (1.0 + 0.5_f64.sqrt()) / 2.0).abs() < 1e-15);
}
