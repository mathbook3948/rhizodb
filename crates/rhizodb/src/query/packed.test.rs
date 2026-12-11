use proptest::prelude::*;

use super::*;
use crate::test_scale;

fn integers(row: &[Datum]) -> Vec<i64> {
    row.iter()
        .map(|value| match value {
            Datum::Integer(value) => *value,
            _ => -1,
        })
        .collect()
}

#[test]
fn rows_come_back_as_pushed_replaced_and_taken() {
    let mut packed = Packed::default();
    for at in 0..4 {
        let pushed = packed.push([Datum::Integer(at), Datum::Integer(at * 10)]);
        assert_eq!(pushed, usize::try_from(at).unwrap());
    }
    packed.replace(2, [Datum::Integer(7), Datum::Integer(70)]);
    assert_eq!(packed.len(), 4);
    assert_eq!(integers(packed.row(1)), [1, 10]);
    assert_eq!(integers(packed.row(2)), [7, 70]);
    let taken: Vec<Datum> = packed.take(3).collect();
    assert_eq!(integers(&taken), [3, 30]);
    assert!(packed.row(3).iter().all(Datum::is_null));
    assert_eq!(
        integers(&packed.into_values().collect::<Vec<_>>()),
        [0, 0, 1, 10, 7, 70, -1, -1]
    );
}

#[test]
fn rows_without_values_are_still_counted() {
    let mut packed = Packed::default();
    assert_eq!(packed.push([]), 0);
    assert_eq!(packed.push([]), 1);
    assert_eq!(packed.len(), 2);
    assert!(packed.row(1).is_empty());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(test_scale::cases(512)))]

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn a_bounded_heap_keeps_the_least_values(values in prop::collection::vec(0u8..16, 0..64), kept in 1usize..8) {
        let mut heap: Vec<u8> = Vec::new();
        for value in &values {
            if heap.len() < kept {
                heap.push(*value);
                sift_up(&mut heap, |a, b| a.cmp(&b));
            } else if heap.first().is_some_and(|top| value < top) {
                heap[0] = *value;
                sift_down(&mut heap, |a, b| a.cmp(&b));
            }
            prop_assert_eq!(heap.iter().max(), heap.first());
        }
        let mut expected = values.clone();
        expected.sort_unstable();
        expected.truncate(kept);
        heap.sort_unstable();
        prop_assert_eq!(heap, expected);
    }
}
