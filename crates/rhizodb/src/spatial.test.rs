use std::collections::hash_map::DefaultHasher;

use super::*;

fn hashed(point: &Point) -> u64 {
    let mut hasher = DefaultHasher::new();
    point.hash_order(&mut hasher);
    hasher.finish()
}

#[test]
fn systems_have_their_srids_names_and_codes() {
    for (crs, srid, name, dimensions) in [
        (Crs::Wgs84, 4326, "wgs-84", 2),
        (Crs::Wgs84_3d, 4979, "wgs-84-3d", 3),
        (Crs::Cartesian, 7203, "cartesian", 2),
        (Crs::Cartesian3d, 9157, "cartesian-3d", 3),
    ] {
        assert_eq!(crs.srid(), srid);
        assert_eq!(crs.name(), name);
        assert_eq!(crs.dimensions(), dimensions);
        assert_eq!(Crs::from_srid(i64::from(srid)), Some(crs));
        assert_eq!(Crs::from_name(&name.to_ascii_uppercase()), Some(crs));
        assert_eq!(Crs::from_code(crs.code()), Some(crs));
    }
    assert_eq!(Crs::from_srid(0), None);
    assert_eq!(Crs::from_name("wgs84"), None);
    assert_eq!(Crs::from_name("WGS-84-2D"), Some(Crs::Wgs84));
    assert_eq!(Crs::from_name("cartesian-2d"), Some(Crs::Cartesian));
    assert_eq!(Crs::from_name("cartesian-3d-2d"), None);
    assert_eq!(Crs::from_code(4), None);
}

#[test]
fn new_checks_dimensions_finiteness_and_latitude_and_wraps_longitude() {
    assert!(Point::new(Crs::Cartesian, &[1.0]).is_err());
    assert!(Point::new(Crs::Cartesian, &[1.0, 2.0, 3.0]).is_err());
    assert!(Point::new(Crs::Cartesian, &[f64::NAN, 2.0]).is_err());
    assert!(Point::new(Crs::Cartesian3d, &[1.0, 2.0, f64::NEG_INFINITY]).is_err());
    assert_eq!(
        Point::new(Crs::Wgs84, &[0.0, -90.5])
            .unwrap_err()
            .to_string(),
        "the latitude -90.5 lies outside -90 to 90 degrees"
    );
    assert_eq!(
        Point::new(Crs::Cartesian, &[1.0]).unwrap_err().to_string(),
        "a cartesian point has 2 coordinates, not 1"
    );
    assert_eq!(
        Point::new(Crs::Cartesian, &[500.0, -500.0])
            .unwrap()
            .coordinates(),
        [500.0, -500.0]
    );
    for (longitude, wrapped) in [
        (180.0, 180.0),
        (-180.0, -180.0),
        (180.5, -179.5),
        (-190.0, 170.0),
        (540.0, -180.0),
        (1e300, (1e300f64 + 180.0).rem_euclid(360.0) - 180.0),
    ] {
        let point = Point::new(Crs::Wgs84_3d, &[longitude, 45.0, -1.0]).unwrap();
        assert_eq!(point.x(), wrapped, "{longitude}");
        assert!((-180.0..=180.0).contains(&point.x()));
    }
    let point = Point::new(Crs::Wgs84_3d, &[1.0, 2.0, 3.0]).unwrap();
    assert_eq!((point.x(), point.y(), point.z()), (1.0, 2.0, Some(3.0)));
    assert_eq!(Point::new(Crs::Wgs84, &[1.0, 2.0]).unwrap().z(), None);
}

#[test]
fn order_goes_by_srid_then_coordinates_and_hash_follows_it() {
    let points = [
        Point::new(Crs::Wgs84, &[9.0, 9.0]).unwrap(),
        Point::new(Crs::Wgs84_3d, &[-9.0, 0.0, 0.0]).unwrap(),
        Point::new(Crs::Cartesian, &[-1.0, 5.0]).unwrap(),
        Point::new(Crs::Cartesian, &[0.0, -5.0]).unwrap(),
        Point::new(Crs::Cartesian, &[0.0, 5.0]).unwrap(),
        Point::new(Crs::Cartesian3d, &[0.0, 0.0, -1.0]).unwrap(),
    ];
    for (at, a) in points.iter().enumerate() {
        for (other, b) in points.iter().enumerate() {
            assert_eq!(a.order(b), at.cmp(&other), "{a} against {b}");
        }
    }
    let zero = Point::new(Crs::Cartesian, &[0.0, 1.0]).unwrap();
    let negative = Point::new(Crs::Cartesian, &[-0.0, 1.0]).unwrap();
    assert_eq!(zero.order(&negative), Ordering::Equal);
    assert_eq!(hashed(&zero), hashed(&negative));
    assert_ne!(
        hashed(&zero),
        hashed(&Point::new(Crs::Wgs84, &[0.0, 1.0]).unwrap())
    );
}

#[test]
fn display_is_the_point_call() {
    assert_eq!(
        Point::new(Crs::Cartesian, &[3.0, -0.0])
            .unwrap()
            .to_string(),
        "point({x: 3.0, y: -0.0, crs: 'cartesian'})"
    );
    assert_eq!(
        Point::new(Crs::Wgs84_3d, &[12.5, 0.001, 1e7])
            .unwrap()
            .to_string(),
        "point({x: 12.5, y: 0.001, z: 1.0E7, crs: 'wgs-84-3d'})"
    );
}
