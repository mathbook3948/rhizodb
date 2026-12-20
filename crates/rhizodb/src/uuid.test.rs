use super::*;

#[test]
fn text_reads_in_either_case_and_displays_in_lowercase() {
    let uuid: Uuid = "550E8400-e29b-41D4-a716-446655440000".parse().unwrap();
    assert_eq!(uuid.to_string(), "550e8400-e29b-41d4-a716-446655440000");
    assert_eq!(uuid.as_u128(), 0x550e8400_e29b_41d4_a716_446655440000);
    assert_eq!(uuid.most_significant_bits(), 6_128_981_282_234_515_924);
    assert_eq!(uuid.least_significant_bits(), -6_406_858_213_580_079_104);
    assert_eq!(
        Uuid::from_bits(42, 42).to_string(),
        "00000000-0000-002a-0000-00000000002a"
    );
    assert_eq!(Uuid::from_bytes(uuid.to_bytes()), uuid);
    for bad in [
        "",
        "550e8400e29b41d4a716446655440000",
        "550e8400-e29b-41d4-a716-44665544000",
        "550e8400-e29b-41d4-a716-4466554400000",
        "550e8400-e29b-41d4-a716-44665544000g",
        "550e8400-e29b-41d4a-716-446655440000",
        "{50e8400-e29b-41d4-a716-446655440000}",
        "550e8400-e29b-41d4-a716-44665544000\u{e9}",
        "+50e8400-e29b-41d4-a716-446655440000",
    ] {
        assert_eq!(bad.parse::<Uuid>(), Err(ParseUuidError), "{bad}");
    }
}

#[test]
fn order_is_unsigned_by_the_upper_then_the_lower_bits() {
    let ids = [
        Uuid::from_u128(0),
        Uuid::from_u128(1),
        Uuid::from_bits(0, -1),
        Uuid::from_u128(1 << 64),
        Uuid::from_bits(i64::MAX, 0),
        Uuid::from_bits(-1, 0),
        Uuid::from_u128(u128::MAX),
    ];
    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
}
