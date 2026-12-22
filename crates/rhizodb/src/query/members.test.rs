use crate::Database;
use crate::OpenOptions;
use crate::Parameters;
use crate::Value;
use crate::graph::NodeId;
use crate::query::compare::equals;
use crate::query::datum::Datum;
use crate::query::datum::Measured;
use crate::test_scale::Rng;
use crate::test_scale::cases;

use super::SOUGHT_ITEMS;
use super::Table;

fn item_by_item(needle: &Datum, items: &[Datum]) -> Datum {
    let mut unknown = false;
    for item in items {
        match equals(needle, item) {
            Some(true) => return Datum::Boolean(true),
            None => unknown = true,
            Some(false) => {}
        }
    }
    if unknown {
        Datum::Null
    } else {
        Datum::Boolean(false)
    }
}

fn table(items: &[Datum]) -> Table {
    let mut table = Table::new(Table::bytes(items.len()).unwrap());
    let half = items.len() / 2;
    table.add(items, 0..half);
    table.add(items, half..items.len());
    table
}

fn scalar(rng: &mut Rng, spread: u64) -> Datum {
    let number = rng.below(spread) as i64 - 2;
    match rng.below(9) {
        0 | 1 => Datum::Integer(number),
        2 => Datum::Float(number as f64),
        3 => Datum::Float(number as f64 + 0.5),
        4 => Datum::string(format!("s{number}")),
        5 => Datum::Boolean(number % 2 == 0),
        6 => Datum::Node(NodeId(number.unsigned_abs())),
        7 => Datum::Float(*rng.pick(&[f64::NAN, -0.0, f64::INFINITY, 9.3e18, -9.3e18])),
        _ => Datum::Integer(*rng.pick(&[i64::MAX, i64::MIN, (1 << 53) + 1, 0])),
    }
}

fn item(rng: &mut Rng, spread: u64, nulls: bool) -> Datum {
    match rng.below(24) {
        0 if nulls => Datum::Null,
        1 => Datum::list(vec![scalar(rng, spread)]),
        2 => Datum::list(vec![Datum::Null]),
        _ => scalar(rng, spread),
    }
}

#[test]
fn a_table_answers_as_a_search_item_by_item_does() {
    let mut rng = Rng(0x1d5);
    for round in 0..cases(300) {
        let spread = *rng.pick(&[4, 40, 4000]);
        let nulls = round % 3 == 0;
        let length = rng.below(400) as usize;
        let items: Vec<Datum> = (0..length).map(|_| item(&mut rng, spread, nulls)).collect();
        let table = table(&items);
        for _ in 0..200 {
            let needle = scalar(&mut rng, spread + 4);
            assert_eq!(
                table.holds(&needle, &items),
                item_by_item(&needle, &items),
                "{needle:?} IN {items:?}"
            );
        }
        for needle in &items {
            if !matches!(needle, Datum::Null | Datum::List(_)) {
                assert_eq!(
                    table.holds(needle, &items),
                    item_by_item(needle, &items),
                    "{needle:?} IN {items:?}"
                );
            }
        }
    }
}

#[test]
fn a_list_of_one_value_many_times_over_takes_one_slot() {
    let items = vec![Datum::Integer(7); 50_000];
    let table = table(&items);
    assert_eq!(table.slots.iter().filter(|slot| **slot != 0).count(), 1);
    assert_eq!(
        table.holds(&Datum::Float(7.0), &items),
        Datum::Boolean(true)
    );
    assert_eq!(
        table.holds(&Datum::Integer(8), &items),
        Datum::Boolean(false)
    );
    let items = vec![Datum::Float(f64::NAN); 50_000];
    let table = self::table(&items);
    assert!(table.slots.iter().all(|slot| *slot == 0));
}

#[test]
fn a_list_keeps_its_table_once_searches_tried_every_item_twice_until_it_changes() {
    let mut list = Measured::new(vec![Datum::Integer(1), Datum::Integer(2)]);
    assert!(!list.sought().due(2));
    list.sought().tried(3);
    assert!(!list.sought().due(2));
    list.sought().tried(1);
    assert!(list.sought().due(2));
    assert!(list.sought().table().is_none());
    list.sought().keep(table(&list));
    assert!(list.sought().table().is_some());
    assert!(list.clone().sought().table().is_none());
    assert!(!list.clone().sought().due(2));
    list.push(Datum::Integer(3));
    assert!(list.sought().table().is_none());
    assert!(!list.sought().due(1));
}

fn mixed(length: usize) -> Vec<Value> {
    (0..length as i64)
        .map(|at| match at % 5 {
            0 => Value::Integer(at),
            1 => Value::Float(at as f64),
            2 => Value::String(format!("s{at}")),
            3 => Value::Integer(at - 3),
            _ => Value::List(vec![Value::Integer(at)]),
        })
        .collect()
}

fn expected(needle: i64, length: usize, null: bool) -> Value {
    let held = |at: i64| (0..length as i64).contains(&at);
    let found = match needle.rem_euclid(5) {
        0 => held(needle) || held(needle + 3),
        1 => held(needle),
        _ => false,
    };
    if found {
        Value::Boolean(true)
    } else if null {
        Value::Null
    } else {
        Value::Boolean(false)
    }
}

#[test]
fn a_query_that_searches_one_list_again_and_again_answers_as_before() {
    let db = Database::in_memory().unwrap();
    for length in [SOUGHT_ITEMS - 1, SOUGHT_ITEMS, 3 * SOUGHT_ITEMS + 1, 9000] {
        for null in [false, true] {
            let mut list = mixed(length);
            if null {
                list.insert(length / 2, Value::Null);
            }
            let mut parameters = Parameters::new();
            parameters.insert("list", Value::List(list));
            parameters.insert("to", Value::Integer(length as i64 + 6));
            for query in [
                "UNWIND range(-6, $to) AS x RETURN x, x IN $list, toFloat(x) IN $list",
                "WITH $list + [] AS xs UNWIND range(-6, $to) AS x RETURN x, x IN xs, toFloat(x) IN xs",
                "UNWIND range(-6, $to) AS x WITH x, $list AS xs WHERE x % 3 = 0 OR x IN xs \
                 RETURN x, x IN xs, toFloat(x) IN xs",
            ] {
                let result = db.execute(query, &parameters).unwrap();
                assert!(result.rows().len() > length / 3, "{query}");
                for row in result.rows() {
                    let Value::Integer(needle) = row[0] else {
                        panic!("{row:?}");
                    };
                    let expected = expected(needle, length, null);
                    assert_eq!(row[1], expected, "{needle} of {length} by {query}");
                    assert_eq!(row[2], expected, "{needle}.0 of {length} by {query}");
                }
            }
            let result = db
                .execute(
                    "UNWIND [null, [0], [null], 's2', 's3'] AS x RETURN x IN $list",
                    &parameters,
                )
                .unwrap();
            let unknown = |certain: bool| {
                if null {
                    Value::Null
                } else {
                    Value::Boolean(certain)
                }
            };
            let answers: Vec<Value> = result.rows().iter().map(|row| row[0].clone()).collect();
            assert_eq!(
                answers,
                [
                    Value::Null,
                    unknown(false),
                    Value::Null,
                    Value::Boolean(true),
                    unknown(false),
                ],
                "{length} {null}"
            );
        }
    }
}

#[test]
fn a_list_that_grows_between_searches_is_searched_as_it_stands() {
    let db = Database::in_memory().unwrap();
    let result = db
        .execute(
            "UNWIND [300, 3000, 9000] AS n \
             RETURN size(reduce(acc = range(1, n), x IN range(1, 600) | \
             CASE WHEN x % 97 IN acc AND (n + x / 3) IN acc THEN acc ELSE acc + (n + x / 3) END))",
            &Parameters::new(),
        )
        .unwrap();
    let sizes: Vec<Value> = result.rows().iter().map(|row| row[0].clone()).collect();
    let grown = |n: i64| {
        let mut acc: Vec<i64> = (1..=n).collect();
        for x in 1..=600 {
            if !(acc.contains(&(x % 97)) && acc.contains(&(n + x / 3))) {
                acc.push(n + x / 3);
            }
        }
        Value::Integer(acc.len() as i64)
    };
    assert_eq!(sizes, [300, 3000, 9000].map(grown));
}

#[test]
fn a_table_that_does_not_fit_is_not_made() {
    let length = 200_000;
    let mut parameters = Parameters::new();
    parameters.insert("n", Value::Integer(length));
    let query = "WITH range(1, $n) AS xs UNWIND range(1, 40) AS x RETURN count(CASE WHEN x * 9000 IN xs THEN 1 END)";
    let roomy = Database::in_memory().unwrap();
    let rows = roomy.execute(query, &parameters).unwrap().rows().to_vec();
    assert_eq!(rows, [[Value::Integer(22)]]);
    let bytes = Table::bytes(length as usize).unwrap();
    let tight = OpenOptions::new()
        .max_query_bytes(bytes / 2)
        .in_memory()
        .unwrap();
    assert_eq!(tight.execute(query, &parameters).unwrap().rows(), rows);
}
