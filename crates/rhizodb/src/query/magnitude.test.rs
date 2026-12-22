use super::*;

#[test]
fn a_length_whose_squares_leave_the_float_range_is_still_measured() {
    let (huge, tiny) = (2.0_f64.powi(700), 2.0_f64.powi(-700));
    assert_eq!(length(&[3.0 * huge, 4.0 * huge]), 5.0 * huge);
    assert_eq!(length(&[3.0 * tiny, 4.0 * tiny]), 5.0 * tiny);
    assert_eq!(length(&[1.0e200, 0.0]), 1.0e200);
    assert_eq!(length(&[1.0e-200, 0.0]), 1.0e-200);
    let smallest = f64::from_bits(1);
    assert_eq!(length(&[smallest * 3.0, smallest * 4.0]), smallest * 5.0);
    assert_eq!(length(&[f64::MAX, 0.0, 0.0]), f64::MAX);
    assert_eq!(length(&[f64::MAX, f64::MAX]), f64::INFINITY);
}

#[test]
fn a_length_within_the_float_range_has_the_bits_of_the_plain_sum_of_squares() {
    for numbers in [
        vec![3.0, 4.0],
        vec![0.1, 0.2, 0.3],
        vec![3.25, 2.35],
        vec![1.0e-7, 2.5e9, -7.125],
        vec![1.0e150, 1.0e150],
        vec![-1.0e-150, 3.0e-150],
        vec![0.0, 0.0],
        vec![],
    ] {
        let plain = numbers.iter().map(|number| number * number).sum::<f64>();
        assert_eq!(
            length(&numbers).to_bits(),
            plain.sqrt().to_bits(),
            "{numbers:?}"
        );
    }
}

#[test]
fn a_length_of_numbers_that_are_not_finite_is_what_the_plain_sum_gives() {
    assert_eq!(length(&[f64::INFINITY, 1.0]), f64::INFINITY);
    assert_eq!(length(&[f64::NEG_INFINITY, 1.0]), f64::INFINITY);
    assert!(length(&[f64::NAN, 1.0]).is_nan());
}
