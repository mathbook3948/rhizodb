mod support;

use rhizodb::Crs;
use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::Parameters;
use rhizodb::Point;
use rhizodb::Value;
use support::*;

fn shown(db: &Database, query: &str) -> Vec<String> {
    run(db, query)
        .into_iter()
        .map(|row| {
            row.iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join(" | ")
        })
        .collect()
}

fn point(crs: Crs, coordinates: &[f64]) -> Value {
    Value::Point(Point::new(crs, coordinates).unwrap())
}

#[test]
fn point_builds_each_coordinate_reference_system() {
    let db = db();
    assert_eq!(
        run(
            &db,
            "RETURN point({x: 3, y: 0}), point({x: 0, y: 4, z: 1}), \
             point({latitude: 12, longitude: 56}), \
             point({latitude: 12, longitude: 56, height: 1000})"
        )[0],
        [
            point(Crs::Cartesian, &[3.0, 0.0]),
            point(Crs::Cartesian3d, &[0.0, 4.0, 1.0]),
            point(Crs::Wgs84, &[56.0, 12.0]),
            point(Crs::Wgs84_3d, &[56.0, 12.0, 1000.0]),
        ]
    );
    assert_eq!(
        run(
            &db,
            "RETURN point({x: 2.3, y: 4.5, crs: 'WGS-84'}), point({x: 2.3, y: 4.5, srid: 4326}), \
             point({x: 1, y: 2, z: 3, crs: 'wgs-84-3d'}), point({x: 1, y: 2, srid: 7203, crs: 'cartesian'}), \
             point({x: 1, y: 2, crs: 'cartesian-2d'}), point({longitude: 1, latitude: 2, crs: 'WGS-84-2D'})"
        )[0],
        [
            point(Crs::Wgs84, &[2.3, 4.5]),
            point(Crs::Wgs84, &[2.3, 4.5]),
            point(Crs::Wgs84_3d, &[1.0, 2.0, 3.0]),
            point(Crs::Cartesian, &[1.0, 2.0]),
            point(Crs::Cartesian, &[1.0, 2.0]),
            point(Crs::Wgs84, &[1.0, 2.0]),
        ]
    );
    assert_eq!(
        single(&db, "RETURN point(null)"),
        Value::Null,
        "a null map gives null"
    );
    assert_eq!(single(&db, "RETURN point({x: 1, y: null})"), Value::Null);
    assert_eq!(
        single(&db, "RETURN point({x: 1, y: 2, crs: null})"),
        Value::Null
    );
}

#[test]
fn point_wraps_longitude_and_refuses_what_it_cannot_build() {
    let db = db();
    assert_eq!(
        run(
            &db,
            "RETURN point({longitude: 190, latitude: 0}), point({longitude: -540, latitude: 0}), \
             point({longitude: 180, latitude: 90}), point({x: 190, y: 95})"
        )[0],
        [
            point(Crs::Wgs84, &[-170.0, 0.0]),
            point(Crs::Wgs84, &[-180.0, 0.0]),
            point(Crs::Wgs84, &[180.0, 90.0]),
            point(Crs::Cartesian, &[190.0, 95.0]),
        ]
    );
    for query in [
        "RETURN point({longitude: 0, latitude: 90.5})",
        "RETURN point({x: 1, y: 2, w: 3})",
        "RETURN point({a: 1, x: null, y: 2})",
        "RETURN point({x: null, y: 2, zz: 1})",
        "RETURN point({X: 1, Y: 2})",
        "RETURN point({x: 1})",
        "RETURN point({x: 1, longitude: 1, y: 2})",
        "RETURN point({x: 1, y: 2, crs: 'mercator'})",
        "RETURN point({x: 1, y: 2, srid: 3857})",
        "RETURN point({x: 1, y: 2, srid: 4326, crs: 'cartesian'})",
        "RETURN point({x: 1, y: 2, crs: 'cartesian-3d'})",
        "RETURN point({x: 1, y: 2, z: 3, crs: 'cartesian'})",
        "RETURN point({longitude: 1, latitude: 2, crs: 'cartesian'})",
        "RETURN point({x: 1, y: 2, crs: 4326})",
        "RETURN point({x: 1, y: 2, srid: 4326.0})",
        "RETURN point({x: '1', y: 2})",
        "RETURN point({x: 1.0 / 0.0, y: 2})",
        "WITH 0.0 / 0.0 AS nan RETURN point({x: nan, y: 2})",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::InvalidArgumentValue,
            "{query}"
        );
    }
    assert_eq!(
        error_kind(&db, "RETURN point('x: 1')"),
        ErrorKind::InvalidArgumentType
    );
}

#[test]
fn points_display_as_the_call_that_builds_them() {
    let db = db();
    assert_eq!(
        shown(
            &db,
            "RETURN point({x: 3, y: 4}), point({longitude: 4, latitude: 3, height: 4321.5}), \
             toString(point({x: -0.0, y: 1e20})), CAST(point({x: 1, y: 2, z: 3}) AS STRING)"
        ),
        ["point({x: 3.0, y: 4.0, crs: 'cartesian'}) | \
             point({x: 4.0, y: 3.0, z: 4321.5, crs: 'wgs-84-3d'}) | \
             'point({x: -0.0, y: 1.0E20, crs: \\'cartesian\\'})' | \
             'point({x: 1.0, y: 2.0, z: 3.0, crs: \\'cartesian-3d\\'})'"]
    );
    let text = point(Crs::Wgs84, &[12.5, -45.25]).to_string();
    assert_eq!(
        single(&db, &format!("RETURN {text}")),
        point(Crs::Wgs84, &[12.5, -45.25])
    );
}

#[test]
fn point_components_read_as_properties() {
    let db = db();
    assert_eq!(
        run(
            &db,
            "WITH point({x: 3, y: 4}) AS p RETURN p.x, p.y, p.crs, p.srid"
        )[0],
        [float(3.0), float(4.0), Value::from("cartesian"), int(7203)]
    );
    assert_eq!(
        run(
            &db,
            "WITH point({latitude: 3, longitude: 4, height: 4321}) AS p \
             RETURN p.latitude, p.longitude, p.height, p.x, p.y, p.z, p.crs, p.srid"
        )[0],
        [
            float(3.0),
            float(4.0),
            float(4321.0),
            float(4.0),
            float(3.0),
            float(4321.0),
            Value::from("wgs-84-3d"),
            int(4979),
        ]
    );
    for query in [
        "WITH point({x: 3, y: 4}) AS p RETURN p.z",
        "WITH point({x: 3, y: 4}) AS p RETURN p.latitude",
        "WITH point({x: 3, y: 4, z: 5}) AS p RETURN p.height",
        "WITH point({longitude: 3, latitude: 4}) AS p RETURN p.height",
        "WITH point({x: 3, y: 4}) AS p RETURN p.X",
        "WITH point({x: 3, y: 4}) AS p RETURN p.name",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::InvalidArgumentValue,
            "{query}"
        );
    }
}

#[test]
fn points_compare_for_equality_only_and_sort_by_srid_then_coordinates() {
    let db = db();
    assert_eq!(
        run(
            &db,
            "WITH point({x: 1, y: 2}) AS a RETURN a = point({x: 1.0, y: 2}), \
             a = point({x: 1, y: 2, z: 0}), a = point({x: 1, y: 2, crs: 'wgs-84'}), \
             point({x: 0.0, y: 1}) = point({x: -0.0, y: 1}), a <> point({x: 2, y: 1}), \
             a < point({x: 2, y: 2}), a >= a, [a] = [point({x: 1, y: 2})]"
        )[0],
        [
            Value::Boolean(true),
            Value::Boolean(false),
            Value::Boolean(false),
            Value::Boolean(true),
            Value::Boolean(true),
            Value::Null,
            Value::Null,
            Value::Boolean(true),
        ]
    );
    assert_eq!(
        shown(
            &db,
            "UNWIND [date('2024-01-01'), point({x: 2, y: 1, z: 0}), point({x: 1, y: 5}), \
             point({latitude: 0, longitude: 1, height: 0}), [1], point({x: 1, y: 2}), \
             point({latitude: 9, longitude: 9}), 'a'] AS v RETURN v ORDER BY v"
        ),
        [
            "[1]",
            "point({x: 9.0, y: 9.0, crs: 'wgs-84'})",
            "point({x: 1.0, y: 0.0, z: 0.0, crs: 'wgs-84-3d'})",
            "point({x: 1.0, y: 2.0, crs: 'cartesian'})",
            "point({x: 1.0, y: 5.0, crs: 'cartesian'})",
            "point({x: 2.0, y: 1.0, z: 0.0, crs: 'cartesian-3d'})",
            "date('2024-01-01')",
            "'a'",
        ]
    );
    assert_eq!(
        single(
            &db,
            "UNWIND [point({x: 0.0, y: 1}), point({x: -0.0, y: 1}), point({x: 0, y: 1, crs: 'wgs-84'})] \
             AS p RETURN count(DISTINCT p)"
        ),
        int(2)
    );
}

#[test]
fn points_have_their_own_type() {
    let db = db();
    assert_eq!(
        run(
            &db,
            "WITH point({x: 1, y: 2}) AS p RETURN p IS :: POINT, p IS :: POINT NOT NULL, \
             valueType(p), valueType([p, 1, null]), 1 IS :: POINT"
        )[0],
        [
            Value::Boolean(true),
            Value::Boolean(true),
            Value::from("POINT NOT NULL"),
            Value::from("LIST<INTEGER | POINT> NOT NULL"),
            Value::Boolean(false),
        ]
    );
    assert_eq!(
        error_kind(&db, "WITH point({x: 1, y: 2}) AS p RETURN p + 1"),
        ErrorKind::TypeMismatch
    );
}

#[test]
fn points_are_stored_listed_indexed_and_passed_as_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("points.rhizo");
    {
        let db = options().open(&path).unwrap();
        run(&db, "CREATE INDEX place FOR (n:Place) ON (n.at)");
        run(
            &db,
            "CREATE (:Place {name: 'a', at: point({x: 1, y: 2})}), \
             (:Place {name: 'b', at: point({x: 1, y: 2, crs: 'wgs-84'})}), \
             (:Place {name: 'c', at: point({x: 1, y: 2, z: 3})}), \
             (:Place {name: 'd', at: [point({longitude: 5, latitude: 6}), point({x: -0.0, y: 0})]})",
        );
    }
    let db = options().open(&path).unwrap();
    assert_eq!(
        run(
            &db,
            "MATCH (n:Place) WHERE n.at = point({x: 1.0, y: 2}) RETURN n.name"
        ),
        [[Value::from("a")]]
    );
    assert_eq!(
        run(
            &db,
            "MATCH (n:Place {at: point({x: 1, y: 2, crs: 'wgs-84'})}) RETURN n.name"
        ),
        [[Value::from("b")]]
    );
    assert_eq!(
        run(
            &db,
            "MATCH (n:Place) WHERE n.at > point({x: 0, y: 0}) RETURN n.name"
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        single(&db, "MATCH (n:Place {name: 'd'}) RETURN n.at"),
        Value::List(vec![
            point(Crs::Wgs84, &[5.0, 6.0]),
            point(Crs::Cartesian, &[-0.0, 0.0]),
        ])
    );
    assert_eq!(
        run(
            &db,
            "MATCH (n:Place {at: [point({longitude: 5, latitude: 6}), point({x: 0.0, y: 0})]}) RETURN n.name"
        ),
        [[Value::from("d")]]
    );
    let here = Point::new(Crs::Cartesian3d, &[1.0, 2.0, 3.0]).unwrap();
    let result = db
        .execute(
            "MATCH (n:Place) WHERE n.at = $here RETURN n.name, $here.z",
            &Parameters::from([("here".to_owned(), Value::from(here))]),
        )
        .unwrap();
    assert_eq!(result.rows(), [[Value::from("c"), float(3.0)]]);
}

#[test]
fn points_survive_a_dump() {
    let db = db();
    run(
        &db,
        "CREATE ({p: point({x: 1, y: -0.0}), q: [point({longitude: 1.5, latitude: 2, height: 3})], \
         r: point({x: 1e300, y: 2, z: -3})})",
    );
    let mut dump = Vec::new();
    db.export(&mut dump).unwrap();
    let text = String::from_utf8(dump.clone()).unwrap();
    assert!(
        text.contains(
            r#""properties":{"p":{"$point":{"srid":7203,"x":1.0,"y":-0.0}},"q":[{"$point":{"srid":4979,"x":1.5,"y":2.0,"z":3.0}}],"r":{"$point":{"srid":9157,"x":1e300,"y":2.0,"z":-3.0}}}"#
        ),
        "{text}"
    );
    let copy = rhizodb::Database::in_memory().unwrap();
    copy.import(&dump[..]).unwrap();
    let mut again = Vec::new();
    copy.export(&mut again).unwrap();
    assert_eq!(again, dump);
    for bad in [
        r#"{"$point":{"srid":7203,"x":1.0}}"#,
        r#"{"$point":{"srid":7203,"x":1.0,"y":2.0,"z":3.0}}"#,
        r#"{"$point":{"srid":1,"x":1.0,"y":2.0}}"#,
        r#"{"$point":{"srid":4326,"x":190.0,"y":2.0}}"#,
        r#"{"$point":{"srid":4326,"x":1.0,"y":91.0}}"#,
        r#"{"$point":{"srid":7203,"x":"1","y":2.0}}"#,
    ] {
        let line = text.replace(r#"{"$point":{"srid":7203,"x":1.0,"y":-0.0}}"#, bad);
        let error = Database::in_memory()
            .unwrap()
            .import(line.as_bytes())
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidDump, "{bad}");
    }
}
