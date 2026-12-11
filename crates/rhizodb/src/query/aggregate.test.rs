use std::mem::size_of;

use super::AggregateFunction::Avg;
use super::AggregateFunction::Collect;
use super::AggregateFunction::Count;
use super::AggregateFunction::Max;
use super::AggregateFunction::Min;
use super::AggregateFunction::StDev;
use super::AggregateFunction::Sum;
use super::*;

fn kept(function: AggregateFunction, distinct: bool, partial: bool, value: &Datum) -> Vec<usize> {
    let aggregates = [(
        Aggregate {
            function,
            distinct,
            argument: Some(Expr::Constant(Datum::Null)),
            extra: None,
        },
        0,
    )];
    let mut groups = Groups::new(&[], &aggregates, Limits::default());
    groups.partial = partial;
    [value.clone(), value.clone(), Datum::Null]
        .iter()
        .map(|row| {
            groups.add_with(|_, _| Ok(row.clone())).unwrap();
            groups.take_retained()
        })
        .collect()
}

#[test]
fn an_aggregate_reports_the_bytes_of_each_value_it_keeps_and_of_what_holds_them() {
    let text = Datum::string("some text".to_owned());
    let number = Datum::Integer(7);
    let both = |value: &Datum| size_of::<Datum>() + heap_bytes(value, Holder::Kept);
    let (t, n) = (both(&text), both(&number));
    let k = size_of::<Kept>();
    let cases = [
        (Count, false, false, &text, [0, 0, 0]),
        (Count, false, true, &text, [0, 0, 0]),
        (Count, true, false, &text, [t + k, 0, 0]),
        (Count, true, true, &text, [2 * t + k, 0, 0]),
        (Sum, false, false, &number, [0, 0, 0]),
        (Sum, false, true, &number, [n + k, n, 0]),
        (Sum, true, false, &number, [n + k, 0, 0]),
        (Sum, true, true, &number, [2 * n + k, 0, 0]),
        (Avg, false, false, &number, [0, 0, 0]),
        (Avg, true, true, &number, [2 * n + k, 0, 0]),
        (Collect, false, false, &text, [t + k, t, 0]),
        (Collect, true, false, &text, [2 * t + k, 0, 0]),
        (StDev, false, false, &number, [n + k, n, 0]),
        (StDev, true, true, &number, [2 * n + k, 0, 0]),
        (Min, false, false, &text, [0, 0, 0]),
        (Max, true, true, &text, [0, 0, 0]),
    ];
    for (function, distinct, partial, value, expected) in cases {
        assert_eq!(
            kept(function, distinct, partial, value),
            expected,
            "{function:?}, distinct {distinct}, partial {partial}"
        );
    }
}
