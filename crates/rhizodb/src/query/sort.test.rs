use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering as Atomic;

use proptest::prelude::*;

use super::*;
use crate::query::stop::first_steps;
use crate::test_scale;

fn stopping_after(steps: i64) -> (Stop, Arc<AtomicI64>) {
    let hook = Arc::new(AtomicI64::new(steps));
    let mut stop = Stop::default();
    stop.hook = Some(Arc::clone(&hook));
    (stop, hook)
}

fn by_key(a: &(u8, usize), b: &(u8, usize)) -> Ordering {
    a.0.cmp(&b.0)
}

#[test]
fn a_sort_stops_within_a_step_and_compares_nothing_after() {
    let items: Vec<(u8, usize)> = (0..10_000)
        .map(|at| ((at * 7919 % 251) as u8, at))
        .collect();
    for steps in [1, 100, 5000, 15_000, 25_000] {
        let (stop, hook) = stopping_after(steps);
        let mut sorted = items.clone();
        let mut compared_after = 0;
        let result = stop.sort_by(&first_steps(), &mut sorted, |a, b| {
            if hook.load(Atomic::Relaxed) <= 0 {
                compared_after += 1;
            }
            by_key(a, b)
        });
        assert!(result.is_err(), "a sort with {steps} steps ran to its end");
        assert!(
            hook.load(Atomic::Relaxed) >= -1,
            "the sort went past {steps} steps by {}",
            -hook.load(Atomic::Relaxed)
        );
        assert_eq!(compared_after, 0, "compares after the stop");
    }
}

#[test]
fn a_selection_stops_within_a_step() {
    let items: Vec<(u8, usize)> = (0..10_000)
        .map(|at| ((at * 7919 % 251) as u8, at))
        .collect();
    for steps in [1, 100, 5000] {
        let (stop, hook) = stopping_after(steps);
        let mut selected = items.clone();
        assert!(
            stop.select_by(&first_steps(), &mut selected, 10, by_key)
                .is_err()
        );
        assert!(hook.load(Atomic::Relaxed) >= -1);
    }
}

#[test]
fn a_sort_counts_a_step_for_each_item_of_each_pass_after_the_ones_that_see_it_is_unsorted() {
    let (stop, hook) = stopping_after(i64::MAX);
    let mut items: Vec<u32> = (0..4096).map(|at| at * 7919 % 4096).collect();
    stop.sort_by(&first_steps(), &mut items, Ord::cmp).unwrap();
    let passes = 1 + (4096 / RUN).ilog2();
    assert_eq!(
        i64::MAX - hook.load(Atomic::Relaxed),
        2 + i64::from(passes) * 4096
    );
    assert!(items.is_sorted());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(test_scale::cases(256)))]

    #[test]
    fn a_sort_orders_items_that_break_ties_by_position_as_a_stable_sort_does(keys in prop::collection::vec(0u8..8, 0..13_000)) {
        let items: Vec<(u8, usize)> = keys.into_iter().zip(0..).collect();
        let mut expected = items.clone();
        expected.sort_by(by_key);
        let mut sorted = items;
        Stop::default().sort_by(&first_steps(), &mut sorted, Ord::cmp).unwrap();
        prop_assert_eq!(sorted, expected);
    }

    #[test]
    fn a_selection_puts_the_least_items_first(keys in prop::collection::vec(0u16..4000, 0..5000), count in 0usize..5200) {
        let items: Vec<(u16, usize)> = keys.into_iter().zip(0..).collect();
        let mut expected = items.clone();
        expected.sort();
        let mut selected = items;
        Stop::default().select_by(&first_steps(), &mut selected, count, Ord::cmp).unwrap();
        let front = count.min(selected.len());
        let mut least = selected[..front].to_vec();
        least.sort();
        prop_assert_eq!(&least[..], &expected[..front]);
        if count < selected.len() {
            prop_assert_eq!(selected[count], expected[count]);
        }
    }

    #[test]
    fn a_selection_among_equal_keys_puts_the_least_keys_first(keys in prop::collection::vec(0u8..4, 0..5000), count in 0usize..5200) {
        let items: Vec<(u8, usize)> = keys.into_iter().zip(0..).collect();
        let mut expected: Vec<u8> = items.iter().map(|item| item.0).collect();
        expected.sort();
        let mut selected = items;
        Stop::default().select_by(&first_steps(), &mut selected, count, by_key).unwrap();
        let front = count.min(selected.len());
        let mut least: Vec<u8> = selected[..front].iter().map(|item| item.0).collect();
        least.sort();
        prop_assert_eq!(&least[..], &expected[..front]);
        if count < selected.len() {
            prop_assert_eq!(selected[count].0, expected[count]);
        }
    }
}

#[test]
fn a_selection_among_two_keys_ends_within_two_partitions() {
    let (stop, hook) = stopping_after(i64::MAX);
    let mut items: Vec<(u8, usize)> = (0..100_000).map(|at| ((at % 2) as u8, at)).collect();
    let selected = stop
        .select_by(&first_steps(), &mut items, 50_000, by_key)
        .unwrap();
    assert_eq!(selected, Selected::Through);
    assert!(i64::MAX - hook.load(Atomic::Relaxed) <= 2 + 150_000);
    assert!(items[..50_000].iter().all(|item| item.0 == 0));
}

#[test]
fn a_selection_says_when_its_items_were_already_sorted() {
    let mut items: Vec<u32> = (0..5000).collect();
    let selected = Stop::default()
        .select_by(&first_steps(), &mut items, 10, Ord::cmp)
        .unwrap();
    assert_eq!(selected, Selected::Sorted);
}

#[test]
fn a_sorted_or_reversed_input_takes_one_pass() {
    for items in [(0..4096).collect::<Vec<u32>>(), (0..4096).rev().collect()] {
        let (stop, hook) = stopping_after(i64::MAX);
        let mut sorted = items;
        stop.sort_by(&first_steps(), &mut sorted, Ord::cmp).unwrap();
        assert!(sorted.is_sorted());
        assert_eq!(i64::MAX - hook.load(Atomic::Relaxed), 4095);
    }
}
