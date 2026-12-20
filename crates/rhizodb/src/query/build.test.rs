use crate::Database;
use crate::ErrorKind;
use crate::Parameters;
use crate::Value;

use super::STEPPED_BYTES;
use super::STEPPED_ITEMS;

fn text_around_cuts() -> String {
    let mut text = String::new();
    let mut piece = 0;
    while text.len() < 3 * STEPPED_BYTES + 1000 {
        let cut = (text.len() / STEPPED_BYTES + 1) * STEPPED_BYTES;
        if cut - text.len() < 40 {
            text.push_str(["ΑΣ.", "Σ", "aΣ\u{301}b", "Σ'Σ", "a Σ", "xΣ:", "é", "日本"][piece % 8]);
            piece += 1;
        } else {
            text.push_str("Abc ΣΑΣ. ŉ ǅ, word'Σ 東京 ");
        }
    }
    text
}

fn one(db: &Database, query: &str, parameters: &Parameters) -> Value {
    let result = db.execute(query, parameters).unwrap();
    result.rows()[0][0].clone()
}

fn list(items: impl IntoIterator<Item = i64>) -> Value {
    Value::List(items.into_iter().map(Value::Integer).collect())
}

fn text(value: impl Into<String>) -> Value {
    Value::String(value.into())
}

#[test]
fn every_builder_gives_what_building_in_one_go_gives() {
    let db = Database::in_memory().unwrap();
    let long = text_around_cuts();
    let spaced = format!(
        "{}{long}{}",
        " \t".repeat(STEPPED_ITEMS * 3),
        "\n ".repeat(STEPPED_ITEMS * 3)
    );
    let count = 3 * STEPPED_ITEMS as i64 + 7;
    let mut parameters = Parameters::new();
    parameters.insert("long", text(long.clone()));
    parameters.insert("spaced", text(spaced.clone()));
    parameters.insert("list", list(0..count));
    let chars: Vec<char> = long.chars().collect();
    let cases: Vec<(&str, Value)> = vec![
        ("RETURN toLower($long)", text(long.to_lowercase())),
        ("RETURN toUpper($long)", text(long.to_uppercase())),
        (
            "RETURN reverse($long)",
            text(long.chars().rev().collect::<String>()),
        ),
        (
            "RETURN substring($long, 5)",
            text(chars[5..].iter().collect::<String>()),
        ),
        (
            "RETURN substring($long, 70000, 300000)",
            text(chars[70000..370000].iter().collect::<String>()),
        ),
        ("RETURN substring($long, 100000000)", text("")),
        (
            "RETURN left($long, 300001)",
            text(chars[..300001].iter().collect::<String>()),
        ),
        (
            "RETURN right($long, 300001)",
            text(chars[chars.len() - 300001..].iter().collect::<String>()),
        ),
        ("RETURN right($long, 100000000)", text(long.clone())),
        ("RETURN trim($spaced)", text(spaced.trim())),
        ("RETURN ltrim($spaced)", text(spaced.trim_start())),
        ("RETURN rtrim($spaced)", text(spaced.trim_end())),
        (
            "RETURN btrim($spaced, ' \t\n')",
            text(spaced.trim_matches([' ', '\t', '\n'])),
        ),
        (
            "RETURN replace($long, 'Σ', 'sigma')",
            text(long.replace('Σ', "sigma")),
        ),
        (
            "RETURN replace($long, 'Abc', '')",
            text(long.replace("Abc", "")),
        ),
        ("RETURN replace($long, 'zzz', 'y')", text(long.clone())),
        (
            "RETURN size(replace($long, '', '-'))",
            Value::Integer((long.chars().count() * 2 + 1) as i64),
        ),
        ("RETURN $long + $long", text(format!("{long}{long}"))),
        ("RETURN $long || $long", text(format!("{long}{long}"))),
        (
            "RETURN split($long, ' ')",
            Value::List(long.split(' ').map(text).collect()),
        ),
        (
            "RETURN size(split($long, ''))",
            Value::Integer(long.chars().count() as i64),
        ),
        ("RETURN range(1, $n)", list(1..=count)),
        (
            "RETURN range($n, 1, -3)",
            list((1..=count).rev().step_by(3)),
        ),
        ("RETURN tail($list)", list(1..count)),
        ("RETURN reverse($list)", list((0..count).rev())),
        ("RETURN reverse(range(0, $n - 1))", list((0..count).rev())),
        ("RETURN $list[5..-5]", list(5..count - 5)),
        ("RETURN $list[-3..]", list(count - 3..count)),
        ("RETURN $list[9..2]", list([])),
        ("RETURN $list[null..2]", Value::Null),
        ("RETURN $list + $list", list((0..count).chain(0..count))),
        ("RETURN $list || [1]", list((0..count).chain([1]))),
        ("RETURN $list + 1", list((0..count).chain([1]))),
        ("RETURN 1 + $list", list([1].into_iter().chain(0..count))),
        (
            "RETURN range(1, $n) + range(1, $n)",
            list((1..=count).chain(1..=count)),
        ),
        ("RETURN $list + null", Value::Null),
        ("RETURN $n - 1 IN $list", Value::Boolean(true)),
        ("RETURN -1 IN $list", Value::Boolean(false)),
        ("RETURN -1 IN $list + [null]", Value::Null),
        ("RETURN 0 IN [null] + $list", Value::Boolean(true)),
        (
            "RETURN size(reduce(acc = [], x IN range(1, 3) | acc + $list))",
            Value::Integer(3 * count),
        ),
    ];
    parameters.insert("n", Value::Integer(count));
    for (query, expected) in cases {
        assert_eq!(one(&db, query, &parameters), expected, "{query}");
    }
}

#[test]
fn builders_keep_their_limits() {
    let db = crate::OpenOptions::new().in_memory().unwrap();
    let mut parameters = Parameters::new();
    parameters.insert("list", list(0..9_000_000));
    for query in [
        "RETURN size($list + $list)",
        "RETURN size(range(1, 10000001))",
        "RETURN size(split($commas, ','))",
    ] {
        parameters.insert("commas", text(",".repeat(10_000_000)));
        let error = db.execute(query, &parameters).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NumberOutOfRange, "{query}");
    }
}

#[test]
fn a_stop_reaches_every_builder() {
    let db = Database::in_memory().unwrap();
    let long = text_around_cuts().repeat(8);
    let mut parameters = Parameters::new();
    parameters.insert("long", text(long));
    parameters.insert("list", list(0..40 * STEPPED_ITEMS as i64));
    for query in [
        "RETURN size(range(1, 1000000))",
        "RETURN size(tail($list))",
        "RETURN size(reverse($list))",
        "RETURN size(reverse(range(1, 1000000)))",
        "RETURN size($list[1..])",
        "RETURN size($list + $list)",
        "RETURN size($list + 1)",
        "RETURN size(1 + $list)",
        "RETURN -1 IN $list",
        "RETURN size(toLower($long))",
        "RETURN size(toUpper($long))",
        "RETURN size(reverse($long))",
        "RETURN size(substring($long, 1))",
        "RETURN size(left($long, 100000000))",
        "RETURN size(right($long, 1))",
        "RETURN size(trim($long))",
        "RETURN size(replace($long, 'Σ', 'x'))",
        "RETURN size($long + $long)",
        "RETURN size($long + 'x')",
        "RETURN size('x' + $long)",
        "RETURN size($long + 1)",
        "RETURN size(1.5 + $long)",
        "RETURN size(split($long, ''))",
        "RETURN size(string.regexReplace($long, '', '-'))",
        "RETURN size(string.regexReplace($long, 'Σ', 'x'))",
        "RETURN size(string.join([s IN split($long, '') | s], ''))",
    ] {
        db.interrupt_after(Some(STEPPED_ITEMS as i64 * 4));
        let error = db.execute(query, &parameters).unwrap_err();
        db.interrupt_after(None);
        assert_eq!(error.kind(), ErrorKind::QueryInterrupted, "{query}");
    }
}

#[test]
fn lower_casing_in_pieces_keeps_every_final_sigma() {
    let db = Database::in_memory().unwrap();
    let alphabet = [
        "Σ", "σ", "A", "a", " ", ".", "'", "\u{301}", "Ω", "日", ":", "1", "ǅ", "\u{345}",
    ];
    for seed in 1..=6u64 {
        let mut state = seed;
        let mut text = String::new();
        while text.len() < 2 * STEPPED_BYTES + 5000 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let runs = if seed % 2 == 0 { 3 } else { alphabet.len() };
            text.push_str(alphabet[(state >> 33) as usize % runs]);
        }
        let mut parameters = Parameters::new();
        parameters.insert("text", Value::String(text.clone()));
        assert_eq!(
            one(&db, "RETURN toLower($text)", &parameters),
            Value::String(text.to_lowercase()),
            "seed {seed}"
        );
        assert_eq!(
            one(&db, "RETURN toUpper($text)", &parameters),
            Value::String(text.to_uppercase()),
            "seed {seed}"
        );
    }
}
