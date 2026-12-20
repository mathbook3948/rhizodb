use super::*;

#[test]
fn coordinates_take_their_type_or_fail() {
    let small = Vector::from_integers(&[-128, 127], CoordinateType::Integer8).unwrap();
    assert_eq!(small.to_integers(), [-128, 127]);
    assert_eq!(small.to_floats(), [-128.0, 127.0]);
    assert_eq!(small.byte_size(), 2);
    assert!(Vector::from_integers(&[128], CoordinateType::Integer8).is_err());
    assert!(Vector::from_integers(&[-32_769], CoordinateType::Integer16).is_err());
    assert!(Vector::from_integers(&[1 << 31], CoordinateType::Integer32).is_err());
    assert!(Vector::from_integers(&[], CoordinateType::Integer64).is_err());
    assert!(
        Vector::from_integers(&[0; MAX_VECTOR_DIMENSION + 1], CoordinateType::Integer8).is_err()
    );
    assert_eq!(
        Vector::from_floats(&[-1.9, 2.9], CoordinateType::Integer16)
            .unwrap()
            .to_integers(),
        [-1, 2]
    );
    assert_eq!(
        Vector::from_floats(&[0.1], CoordinateType::Float32)
            .unwrap()
            .to_floats(),
        [f64::from(0.1f32)]
    );
    for bad in [f64::NAN, f64::INFINITY, 1e300] {
        assert!(
            Vector::from_floats(&[bad], CoordinateType::Float32).is_err(),
            "{bad}"
        );
    }
    assert!(Vector::from_floats(&[9.3e18], CoordinateType::Integer64).is_err());
    assert!(Vector::from_numbers(&[Number::Float(f64::NAN)], CoordinateType::Integer8).is_err());
    assert_eq!(
        Vector::from_numbers(
            &[Number::Integer(i64::MAX), Number::Float(-2.5)],
            CoordinateType::Integer64
        )
        .unwrap()
        .to_integers(),
        [i64::MAX, -2]
    );
}

#[test]
fn bytes_read_back_and_refuse_what_no_vector_holds() {
    for kind in CoordinateType::ALL {
        let vector = Vector::from_floats(&[1.0, -2.0, 3.0], kind).unwrap();
        let bytes = vector.to_bytes();
        assert_eq!(bytes.len(), 3 * kind.width());
        assert_eq!(Vector::from_bytes(kind, &bytes), Some(vector));
        if kind.width() > 1 {
            assert_eq!(Vector::from_bytes(kind, &bytes[1..]), None, "{kind}");
        }
        assert_eq!(Vector::from_bytes(kind, &[]), None, "{kind}");
        assert_eq!(CoordinateType::from_code(kind.code()), Some(kind));
        assert_eq!(CoordinateType::from_name(kind.name()), Some(kind));
    }
    assert_eq!(
        Vector::from_bytes(CoordinateType::Float32, &f32::NAN.to_le_bytes()),
        None
    );
    assert_eq!(
        Vector::from_bytes(CoordinateType::Float64, &f64::INFINITY.to_le_bytes()),
        None
    );
    assert_eq!(CoordinateType::from_code(6), None);
    assert_eq!(
        CoordinateType::from_name("signed  integer"),
        Some(CoordinateType::Integer64)
    );
    assert_eq!(CoordinateType::from_name("UNSIGNED INTEGER"), None);
}

#[test]
fn vectors_order_by_type_then_dimension_then_coordinates() {
    let small = |values: &[i64]| Vector::from_integers(values, CoordinateType::Integer8).unwrap();
    let float = |values: &[f64]| Vector::from_floats(values, CoordinateType::Float64).unwrap();
    assert!(small(&[9]).order(&small(&[1, 2])).is_lt());
    assert!(small(&[1, 2]).order(&small(&[2, 1])).is_lt());
    assert!(small(&[100, 100]).order(&float(&[0.0])).is_lt());
    assert!(float(&[-0.0]).order(&float(&[0.0])).is_eq());
    assert_eq!(
        float(&[1.5, -0.0]).to_string(),
        "vector([1.5, -0.0], 2, FLOAT NOT NULL)"
    );
}
