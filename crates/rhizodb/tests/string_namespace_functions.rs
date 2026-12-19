mod support;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::Value;
use support::*;

fn text(db: &Database, query: &str) -> String {
    match single(db, query) {
        Value::String(text) => text,
        other => panic!("{query} gave {other:?}"),
    }
}

#[test]
fn the_manual_examples_give_the_manual_results() {
    let db = db();
    assert_eq!(
        single(&db, "RETURN string.indexOf('hello', 'l') AS i"),
        int(2)
    );
    assert_eq!(
        text(&db, "RETURN string.join(['one', 'two'], ', ') AS s"),
        "one, two"
    );
    assert_eq!(
        text(&db, "RETURN string.regexReplace('hello', 'l.', 'w') AS s"),
        "hewo"
    );
}

#[test]
fn a_null_argument_gives_null() {
    let db = db();
    for query in [
        "RETURN string.indexOf(null, 'a') AS v",
        "RETURN string.indexOf('a', null) AS v",
        "RETURN string.join(null, ',') AS v",
        "RETURN string.join(['a'], null) AS v",
        "RETURN string.regexReplace(null, 'a', 'b') AS v",
        "RETURN string.regexReplace('a', null, 'b') AS v",
        "RETURN string.regexReplace('a', 'a', null) AS v",
        "RETURN string.regexReplace('a', '(', null) AS v",
    ] {
        assert_eq!(single(&db, query), Value::Null, "{query}");
    }
}

#[test]
fn index_of_counts_characters_and_finds_the_first_occurrence() {
    let db = db();
    assert_eq!(
        single(&db, "RETURN string.indexOf('añoaño', 'o') AS i"),
        int(2)
    );
    assert_eq!(
        single(&db, "RETURN string.indexOf('abc', 'd') AS i"),
        int(-1)
    );
    assert_eq!(single(&db, "RETURN string.indexOf('abc', '') AS i"), int(0));
    assert_eq!(single(&db, "RETURN string.indexOf('', '') AS i"), int(0));
    assert_eq!(
        single(&db, "RETURN STRING.INDEXOF('abcbc', 'bc') AS i"),
        int(1)
    );
}

#[test]
fn join_takes_strings_only() {
    let db = db();
    assert_eq!(text(&db, "RETURN string.join([], '-') AS s"), "");
    assert_eq!(text(&db, "RETURN string.join(['a'], '-') AS s"), "a");
    assert_eq!(
        text(&db, "RETURN string.join(['a', '', 'b'], '') AS s"),
        "ab"
    );
    assert_eq!(
        error_kind(&db, "WITH [1, 'a'] AS l RETURN string.join(l, ',') AS s"),
        ErrorKind::InvalidArgumentValue
    );
    assert_eq!(
        error_kind(&db, "WITH ['a', null] AS l RETURN string.join(l, ',') AS s"),
        ErrorKind::InvalidArgumentValue
    );
    assert_eq!(
        error_kind(&db, "WITH [['a']] AS l RETURN string.join(l, ',') AS s"),
        ErrorKind::InvalidArgumentValue
    );
    assert_eq!(
        error_kind(&db, "RETURN string.join('ab', ',') AS s"),
        ErrorKind::InvalidArgumentType
    );
}

#[test]
fn regex_replace_replaces_every_match_with_group_references() {
    let db = db();
    let cases = [
        ("'a1b22c333'", "'[0-9]+'", "'#'", "a#b#c#"),
        (
            "'2024-05-06'",
            "'(\\\\d+)-(\\\\d+)-(\\\\d+)'",
            "'$3/$2/$1'",
            "06/05/2024",
        ),
        (
            "'john smith'",
            "'(?<first>\\\\w+) (?<last>\\\\w+)'",
            "'${last}, ${first}'",
            "smith, john",
        ),
        ("'abc'", "'b'", "'\\\\$1'", "a$1c"),
        ("'abc'", "'b'", "'[\\\\\\\\]'", "a[\\]c"),
        ("'abc'", "'(b)'", "'$10'", "ab0c"),
        ("'abc'", "'(b)|(z)'", "'<$2>'", "a<>c"),
        ("'abc'", "'x*'", "'-'", "-a-b-c-"),
        ("'abc'", "'z'", "'$9'", "abc"),
        ("'héllo'", "'é'", "'e'", "hello"),
        ("'aaa'", "'a*'", "'X'", "XX"),
        ("'héllo'", "''", "'-'", "-h-é-l-l-o-"),
        ("'aaa'", "'^a'", "'X'", "Xaa"),
        ("'ab ab'", "'\\\\bb'", "'X'", "ab ab"),
        ("'abc'", "'b'", "'[$0]'", "a[b]c"),
        ("'abc'", "'(b)'", "'$01'", "abc"),
        ("'abcd'", "'(?<x>b)(c)'", "'$2${x}'", "acbd"),
        ("'baaac'", "'a*'", "'X'", "XbXXcX"),
    ];
    for (input, regex, replacement, expected) in cases {
        let query = format!("RETURN string.regexReplace({input}, {regex}, {replacement}) AS s");
        assert_eq!(text(&db, &query), expected, "{query}");
    }
}

#[test]
fn regex_replace_rejects_bad_patterns_and_replacements() {
    let db = db();
    assert_eq!(
        error_kind(&db, "RETURN string.regexReplace('a', '(', 'b') AS s"),
        ErrorKind::InvalidRegex
    );
    for replacement in ["'$2'", "'$'", "'$x'", "'\\\\'", "'${nope}'", "'${open'"] {
        let query = format!("RETURN string.regexReplace('abc', '(b)', {replacement}) AS s");
        assert_eq!(
            error_kind(&db, &query),
            ErrorKind::InvalidArgumentValue,
            "{query}"
        );
    }
    assert_eq!(
        error_kind(&db, "RETURN string.regexReplace(1, 'a', 'b') AS s"),
        ErrorKind::InvalidArgumentType
    );
}

#[test]
fn built_strings_stay_within_the_value_limits() {
    let db = rhizodb::OpenOptions::new()
        .max_value_bytes(1000)
        .in_memory()
        .unwrap();
    assert_eq!(
        error_kind(
            &db,
            "WITH [i IN range(1, 300) | 'abcd'] AS l RETURN string.join(l, ',') AS s"
        ),
        ErrorKind::NumberOutOfRange
    );
    assert_eq!(
        error_kind(
            &db,
            "WITH reduce(s = '', i IN range(1, 100) | s + 'a') AS s \
             RETURN string.regexReplace(s, 'a', 'aaaaaaaaaaaaaaaaaaaa') AS r"
        ),
        ErrorKind::NumberOutOfRange
    );
    assert_eq!(text(&db, "RETURN string.join(['a', 'b'], ',') AS s"), "a,b");
}

#[test]
fn a_pattern_matches_the_whole_string_for_the_operator_and_anywhere_for_replacing() {
    let db = db();
    assert_eq!(
        run(
            &db,
            "RETURN string.regexReplace('abc', 'b', 'x'), 'abc' =~ 'b'"
        ),
        [vec![string("axc"), boolean(false)]]
    );
    assert_eq!(
        run(
            &db,
            "RETURN 'abc' =~ 'b', string.regexReplace('abc', 'b', 'x')"
        ),
        [vec![boolean(false), string("axc")]]
    );
}

#[test]
fn long_strings_are_searched_joined_and_replaced_in_full() {
    let db = db();
    let mut parameters = rhizodb::Parameters::new();
    let long = "é".repeat(400_000) + "z";
    parameters.insert("long", long.clone());
    let one = |query: &str| db.execute(query, &parameters).unwrap().rows()[0][0].clone();
    assert_eq!(one("RETURN string.indexOf($long, 'z')"), int(400_000));
    assert_eq!(
        one("RETURN size(string.join([$long, $long], '-'))"),
        int(2 * 400_001 + 1)
    );
    assert_eq!(
        one("RETURN string.regexReplace($long, 'é+', 'e')"),
        string("ez")
    );
    assert_eq!(
        one("RETURN size(string.regexReplace($long, 'é', 'ab'))"),
        int(800_001)
    );
}
