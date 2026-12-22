mod support;

use rhizodb::Database;
use rhizodb::Date;
use rhizodb::ErrorKind;
use rhizodb::Parameters;
use rhizodb::Temporal;
use rhizodb::Value;
use support::*;

fn text(db: &Database, query: &str) -> String {
    match single(db, query) {
        Value::Temporal(value) => value.to_string(),
        other => panic!("{query} returned {other:?}"),
    }
}

#[test]
fn temporal_values_survive_being_stored_and_reopened() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph.rhizodb");
    let stored = "datetime('2015-07-21T21:40:32.142+02:00[Europe/Stockholm]')";
    {
        let db = Database::open(&path).unwrap();
        run(
            &db,
            &format!(
                "CREATE (:V {{at: {stored}, on: date('2015-07-21'), took: duration('PT1.5S'), \
                 times: [localtime('12:00'), localtime('13:00')]}})"
            ),
        );
    }
    let db = Database::open(&path).unwrap();
    assert_eq!(
        text(&db, "MATCH (v:V) RETURN v.at"),
        "2015-07-21T21:40:32.142+02:00[Europe/Stockholm]"
    );
    assert_eq!(text(&db, "MATCH (v:V) RETURN v.took"), "PT1.5S");
    assert_eq!(
        single(&db, &format!("MATCH (v:V) RETURN v.at = {stored}")),
        boolean(true)
    );
    assert_eq!(
        single(&db, "MATCH (v:V) RETURN [t IN v.times | toString(t)]"),
        list([string("12:00"), string("13:00")])
    );
}

#[test]
fn a_temporal_parameter_is_read_as_the_value_it_holds() {
    let db = db();
    let date = Date::from_ymd(1984, 10, 11).unwrap();
    let mut parameters = Parameters::new();
    parameters.insert("d".to_owned(), Value::Temporal(Temporal::Date(date)));
    let result = db
        .execute(
            "RETURN $d.year AS year, $d + duration('P1M') AS later",
            &parameters,
        )
        .unwrap();
    assert_eq!(result.rows()[0][0], int(1984));
    assert_eq!(
        result.rows()[0][1],
        Value::Temporal(Temporal::Date(Date::from_ymd(1984, 11, 11).unwrap()))
    );
}

#[test]
fn temporal_values_sort_between_paths_and_strings() {
    let db = db();
    let rows = run(
        &db,
        "UNWIND ['b', date('2015-01-02'), 1, date('2015-01-01'), duration('P1D')] AS v \
         RETURN v ORDER BY v",
    );
    let sorted: Vec<String> = rows
        .iter()
        .map(|row| match &row[0] {
            Value::Temporal(value) => value.to_string(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        sorted,
        [
            "2015-01-01",
            "2015-01-02",
            "P1D",
            "String(\"b\")",
            "Integer(1)"
        ]
    );
}

#[test]
fn values_of_different_temporal_types_do_not_compare() {
    let db = db();
    assert_eq!(
        single(
            &db,
            "RETURN date('2015-01-01') < localdatetime('2015-01-02')"
        ),
        Value::Null
    );
    assert_eq!(
        single(&db, "RETURN duration('P1D') < duration('P2D')"),
        Value::Null
    );
    assert_eq!(
        single(&db, "RETURN time('12:00+01:00') < time('12:00Z')"),
        boolean(true)
    );
}

#[test]
fn a_datetime_string_with_an_offset_and_a_zone_keeps_the_instant_its_offset_gives() {
    let db = db();
    assert_eq!(
        text(
            &db,
            "RETURN datetime('2024-07-01T12:00+05:00[Europe/Paris]')"
        ),
        "2024-07-01T09:00+02:00[Europe/Paris]"
    );
    assert_eq!(
        single(
            &db,
            "RETURN datetime('2024-07-01T12:00+05:00[Europe/Paris]').epochSeconds = \
             datetime('2024-07-01T07:00Z').epochSeconds"
        ),
        boolean(true)
    );
    assert_eq!(
        text(
            &db,
            "RETURN datetime('2024-10-27T02:30+01:00[Europe/Paris]')"
        ),
        "2024-10-27T02:30+01:00[Europe/Paris]"
    );
    assert_eq!(
        text(
            &db,
            "RETURN datetime('2024-10-27T02:30+02:00[Europe/Paris]')"
        ),
        "2024-10-27T02:30+02:00[Europe/Paris]"
    );
}

#[test]
fn sub_second_components_that_do_not_fit_an_integer_overflow() {
    let db = db();
    for query in [
        "RETURN duration.inSeconds(date('1700-01-01'), date('2024-01-01')).nanoseconds",
        "RETURN duration({seconds: 9223372036854775807}).milliseconds",
        "RETURN duration({seconds: -9223372036854775807}).microseconds",
        "RETURN datetime({year: 300000000}).epochMillis",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::IntegerOverflow,
            "{query}"
        );
    }
    assert_eq!(
        run(
            &db,
            "RETURN duration({seconds: 9223372036, nanoseconds: 854775807}).nanoseconds, \
             duration({seconds: 2}).milliseconds, datetime('1970-01-01T00:00:01.5Z').epochMillis"
        ),
        [vec![int(i64::MAX), int(2000), int(1500)]]
    );
}

#[test]
fn malformed_temporal_input_raises_its_own_error() {
    let db = db();
    for query in [
        "RETURN date('2015-13-01')",
        "RETURN datetime({year: 2015, timezone: 'Nowhere/City'})",
        "RETURN duration('P1H')",
        "RETURN date('2015-01-01').hour",
        "RETURN date.truncate('hour', date('2015-01-01'))",
        "RETURN date.truncate('millennium', date('-999999999-06-15'))",
        "RETURN date.truncate('decade', date('-999999999-06-15'))",
        "RETURN datetime.truncate('century', datetime('-999999999-06-15T10:00Z'))",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::InvalidTemporalValue,
            "{query}"
        );
    }
    assert_eq!(
        error_kind(&db, "RETURN duration('P1D') / 0"),
        ErrorKind::DivisionByZero
    );
}

#[test]
fn the_clock_functions_read_one_instant_per_query() {
    let db = db();
    assert_eq!(
        single(
            &db,
            "RETURN datetime() = datetime.transaction() AND date() = date.statement()"
        ),
        boolean(true)
    );
}

#[test]
fn a_duration_divided_by_a_float_is_exact() {
    let db = db();
    for (query, expected) in [
        ("RETURN duration('P1D') / 3.0", "PT8H"),
        ("RETURN duration('P1D') / 3", "PT8H"),
        ("RETURN duration('PT1S') / 0.3", "PT3.333333333S"),
        ("RETURN duration('P1M') / -0.5", "P-2M"),
        ("RETURN duration('PT1S') / 1e-9", "PT277777H46M40S"),
    ] {
        assert_eq!(text(&db, query), expected, "{query}");
    }
}

#[test]
fn dividing_by_a_tiny_float_gives_any_result_that_fits() {
    let db = db();
    for (query, expected) in [
        (
            "RETURN (duration('PT0.5S') / 1.2345678901234567e-15).seconds",
            "Integer(405000003645000)",
        ),
        ("RETURN duration('PT0S') / 1e-40", "PT0S"),
        ("RETURN duration('P1M') / 1e-300", "error"),
    ] {
        let result = db.execute(query, &Parameters::new());
        let actual = match result {
            Ok(result) => match &result.rows()[0][0] {
                Value::Temporal(value) => value.to_string(),
                other => format!("{other:?}"),
            },
            Err(error) => {
                assert_eq!(error.kind(), ErrorKind::InvalidTemporalValue, "{query}");
                "error".to_owned()
            }
        };
        assert_eq!(actual, expected, "{query}");
    }
}

#[test]
fn duration_amounts_with_many_digits_keep_the_ones_that_matter() {
    let db = db();
    for (query, expected) in [
        (
            "RETURN duration('PT0.12345678901234567890123456789012345678901S')",
            "PT0.123456789S",
        ),
        (
            "RETURN duration('PT0.12345678901234567890123456789012345678H')",
            "PT7M24.444440444S",
        ),
        (
            "RETURN duration('PT123456789.0123456789012345678901234567890123S')",
            "PT34293H33M9.012345678S",
        ),
        (
            "RETURN duration('P1000000000000000000.0000000000001D')",
            "P1000000000000000000DT0.000000008S",
        ),
        (
            "RETURN duration('P100000000000000000.0000000000001Y')",
            "P100000000000000000YT0.000003155S",
        ),
    ] {
        assert_eq!(text(&db, query), expected, "{query}");
    }
}

#[test]
fn a_duration_divided_by_an_infinite_float_is_zero() {
    let db = db();
    for query in [
        "RETURN duration('P1M2DT3.5S') / (1.0 / 0.0)",
        "RETURN duration('PT-1S') / -(1.0 / 0.0)",
    ] {
        assert_eq!(text(&db, query), "PT0S", "{query}");
    }
    for query in [
        "RETURN duration('PT1S') / ((1.0 / 0.0) - (1.0 / 0.0))",
        "RETURN duration('PT1S') * (1.0 / 0.0)",
        "RETURN duration('PT0S') * (1.0 / 0.0)",
        "RETURN duration('PT0S') * ((1.0 / 0.0) - (1.0 / 0.0))",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::InvalidTemporalValue,
            "{query}"
        );
    }
}

#[test]
fn a_zero_duration_times_a_huge_float_is_zero() {
    let db = db();
    for query in [
        "RETURN duration('PT0S') * 1e39",
        "RETURN duration('PT0S') * 1e300",
        "RETURN duration('P0D') * -1.5e100",
    ] {
        assert_eq!(text(&db, query), "PT0S", "{query}");
    }
}

#[test]
fn a_date_moves_by_the_whole_days_of_the_time_truncated_toward_zero() {
    let db = db();
    for (query, expected) in [
        (
            "RETURN date('2020-01-02') + duration({seconds: -86399.5})",
            "2020-01-02",
        ),
        (
            "RETURN date('2020-01-02') - duration({seconds: 86399.5})",
            "2020-01-02",
        ),
        (
            "RETURN date('2020-01-02') + duration({seconds: -86400.5})",
            "2020-01-01",
        ),
        (
            "RETURN date('2020-01-02') + duration({hours: 47, minutes: 59})",
            "2020-01-03",
        ),
    ] {
        assert_eq!(text(&db, query), expected, "{query}");
    }
}

#[test]
fn duration_strings_read_their_amounts_exactly() {
    let db = db();
    assert_eq!(
        single(&db, "RETURN duration('PT9007199254740993S').seconds"),
        int(9_007_199_254_740_993)
    );
    assert_eq!(
        text(&db, "RETURN duration('PT0.1000000019S')"),
        "PT0.100000001S"
    );
    assert_eq!(text(&db, "RETURN duration('P0,5D')"), "PT12H");
}

#[test]
fn the_same_instant_at_different_offsets_compares_equal_but_is_not_equal() {
    let db = db();
    for (query, expected) in [
        (
            "RETURN datetime('2015-07-21T12:00+01:00') > datetime('2015-07-21T11:00Z')",
            false,
        ),
        (
            "RETURN datetime('2015-07-21T12:00+01:00') <= datetime('2015-07-21T11:00Z')",
            true,
        ),
        (
            "RETURN datetime('2015-07-21T13:00+02:00[Europe/Stockholm]') >= \
             datetime('2015-07-21T11:00Z')",
            true,
        ),
        ("RETURN time('12:00+01:00') >= time('11:00Z')", true),
        ("RETURN time('12:00+01:00') < time('11:00Z')", false),
        (
            "RETURN datetime('2015-07-21T12:00+01:00') = datetime('2015-07-21T11:00Z')",
            false,
        ),
        ("RETURN time('12:00+01:00') = time('11:00Z')", false),
    ] {
        assert_eq!(single(&db, query), boolean(expected), "{query}");
    }
}

#[test]
fn a_named_zone_follows_its_rules_in_years_past_9999() {
    let db = db();
    for (written, read) in [
        (
            "+10000-07-01T12:00[Europe/Paris]",
            "+10000-07-01T12:00+02:00[Europe/Paris]",
        ),
        (
            "+10000-01-15T12:00[Europe/Paris]",
            "+10000-01-15T12:00+01:00[Europe/Paris]",
        ),
        (
            "+10000-07-15T12:00[Australia/Sydney]",
            "+10000-07-15T12:00+10:00[Australia/Sydney]",
        ),
        (
            "+10000-01-15T12:00[Australia/Sydney]",
            "+10000-01-15T12:00+11:00[Australia/Sydney]",
        ),
        (
            "+999999999-07-01T12:00[Europe/Paris]",
            "+999999999-07-01T12:00+02:00[Europe/Paris]",
        ),
        (
            "+10000-03-26T02:30[Europe/Paris]",
            "+10000-03-26T03:30+02:00[Europe/Paris]",
        ),
        (
            "+10000-10-29T02:30[Europe/Paris]",
            "+10000-10-29T02:30+02:00[Europe/Paris]",
        ),
        (
            "+10000-10-29T02:30+01:00[Europe/Paris]",
            "+10000-10-29T02:30+01:00[Europe/Paris]",
        ),
        (
            "-10000-07-01T12:00[Europe/Paris]",
            "-10000-07-01T12:00+00:09:21[Europe/Paris]",
        ),
        (
            "-999999999-07-01T12:00[Europe/Paris]",
            "-999999999-07-01T12:00+00:09:21[Europe/Paris]",
        ),
    ] {
        assert_eq!(text(&db, &format!("RETURN datetime('{written}')")), read);
    }
    assert_eq!(
        text(
            &db,
            "RETURN datetime({datetime: datetime('+10000-07-01T10:00Z'), timezone: 'Europe/Paris'})"
        ),
        "+10000-07-01T12:00+02:00[Europe/Paris]"
    );
    assert_eq!(
        text(
            &db,
            "RETURN datetime('9999-07-01T12:00[Europe/Paris]') + duration('P1Y')"
        ),
        "+10000-07-01T12:00+02:00[Europe/Paris]"
    );
    assert_eq!(
        text(
            &db,
            "RETURN datetime('+10000-03-26T01:30[Europe/Paris]') + duration('PT1H')"
        ),
        "+10000-03-26T03:30+02:00[Europe/Paris]"
    );
    assert_eq!(
        text(
            &db,
            "RETURN datetime.truncate('day', datetime('+10000-07-01T12:00[Europe/Paris]'))"
        ),
        "+10000-07-01T00:00+02:00[Europe/Paris]"
    );
    assert_eq!(
        single(
            &db,
            "WITH datetime('+10000-07-01T12:00[Europe/Paris]') AS paris \
             RETURN [paris.offset, paris.hour, paris.epochSeconds - \
             datetime('+10000-07-01T10:00Z').epochSeconds]"
        ),
        list([string("+02:00"), int(12), int(0)])
    );
    assert_eq!(
        single(
            &db,
            "RETURN datetime('+10000-07-01T12:00[Europe/Paris]') = \
             datetime({datetime: datetime('+10000-07-01T10:00Z'), timezone: 'Europe/Paris'})"
        ),
        boolean(true)
    );
}

#[test]
fn an_indexed_datetime_past_9999_in_a_named_zone_is_found_by_its_value() {
    let db = db();
    run(
        &db,
        "CREATE (:Launch {at: datetime('+10000-07-01T12:00[Europe/Paris]')})",
    );
    run(&db, "CREATE INDEX launch_at FOR (l:Launch) ON (l.at)");
    assert_eq!(
        single(
            &db,
            "MATCH (l:Launch) WHERE l.at = datetime({datetime: datetime('+10000-07-01T10:00Z'), \
             timezone: 'Europe/Paris'}) RETURN count(l)"
        ),
        int(1)
    );
    assert_eq!(
        single(
            &db,
            "MATCH (l:Launch) WHERE l.at >= datetime('+10000-07-01T10:00Z') \
             AND l.at <= datetime('+10000-07-01T10:00Z') RETURN count(l)"
        ),
        int(1)
    );
}

#[test]
fn the_time_between_two_datetimes_at_a_range_end_is_measured_when_it_fits() {
    let db = db();
    let last_day_far_east = "datetime('+999999999-12-31T00:00+18:00')";
    let last_day_far_west = "datetime('+999999999-12-31T23:59:59-18:00')";
    for (function, from, to, expected) in [
        (
            "between",
            last_day_far_east,
            last_day_far_west,
            "P2DT11H59M59S",
        ),
        ("inDays", last_day_far_east, last_day_far_west, "P2D"),
        ("inMonths", last_day_far_east, last_day_far_west, "PT0S"),
        (
            "inSeconds",
            last_day_far_east,
            last_day_far_west,
            "PT59H59M59S",
        ),
        (
            "between",
            last_day_far_west,
            last_day_far_east,
            "P-2DT-11H-59M-59S",
        ),
        (
            "between",
            "datetime('+999999999-12-01T00:00+18:00')",
            last_day_far_west,
            "P1M1DT11H59M59S",
        ),
        (
            "inMonths",
            "datetime('+999999999-12-01T00:00+18:00')",
            last_day_far_west,
            "P1M",
        ),
        (
            "between",
            "datetime('-999999999-01-01T23:59:59-18:00')",
            "datetime('-999999999-01-01T00:00+18:00')",
            "P-2DT-11H-59M-59S",
        ),
        (
            "inDays",
            "datetime('-999999999-01-01T23:59:59-18:00')",
            "datetime('-999999999-01-01T00:00+18:00')",
            "P-2D",
        ),
        (
            "between",
            "datetime('+999999999-12-31T00:00[Pacific/Kiritimati]')",
            last_day_far_west,
            "P2DT7H59M59S",
        ),
        (
            "between",
            "datetime('2024-01-31T10:00+01:00')",
            "datetime('2024-03-01T09:00-05:00')",
            "P1M1DT5H",
        ),
        (
            "between",
            "datetime('2024-03-30T12:00[Europe/Paris]')",
            "datetime('2024-03-31T12:00[Europe/Paris]')",
            "P1D",
        ),
    ] {
        assert_eq!(
            text(&db, &format!("RETURN duration.{function}({from}, {to})")),
            expected,
            "duration.{function}({from}, {to})"
        );
    }
}

#[test]
fn the_placeholder_for_an_unknown_zone_is_not_a_time_zone() {
    let db = db();
    for name in ["Etc/Unknown", "etc/unknown", "ETC/UNKNOWN"] {
        for query in [
            format!("RETURN datetime({{year: 2020, timezone: '{name}'}})"),
            format!("RETURN datetime('2020-01-01T00:00[{name}]')"),
            format!("RETURN time({{hour: 12, timezone: '{name}'}})"),
            format!("RETURN datetime('2020-01-01 00:00 {name}', 'uuuu-MM-dd HH:mm VV')"),
            format!("RETURN datetime.transaction('{name}')"),
        ] {
            assert_eq!(
                error_kind(&db, &query),
                ErrorKind::InvalidTemporalValue,
                "{query}"
            );
        }
        let midnight = rhizodb::LocalDateTime::new(
            Date::from_ymd(2020, 1, 1).unwrap(),
            rhizodb::LocalTime::MIDNIGHT,
        );
        assert_eq!(rhizodb::DateTime::in_zone(midnight, name), None);
    }
    assert_eq!(
        text(
            &db,
            "RETURN datetime({year: 2020, timezone: 'europe/paris'})"
        ),
        "2020-01-01T00:00+01:00[Europe/Paris]"
    );
    assert_eq!(
        text(&db, "RETURN datetime({year: 2020, timezone: 'utc'})"),
        "2020-01-01T00:00Z[UTC]"
    );
}

#[test]
fn a_datetime_an_earlier_release_stored_under_the_placeholder_zone_still_reads() {
    let source = db();
    run(
        &source,
        "CREATE (:Seen {at: datetime('2020-01-01T00:00[UTC]')})",
    );
    let mut dump = Vec::new();
    source.export(&mut dump).unwrap();
    let dump = String::from_utf8(dump).unwrap();
    assert!(dump.contains("[UTC]"));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph.rhizodb");
    {
        let db = Database::open(&path).unwrap();
        db.import(dump.replace("[UTC]", "[etc/unknown]").as_bytes())
            .unwrap();
    }
    let db = Database::open(&path).unwrap();
    assert_eq!(
        text(&db, "MATCH (s:Seen) RETURN s.at"),
        "2020-01-01T00:00Z[etc/unknown]"
    );
    assert_eq!(
        text(&db, "MATCH (s:Seen) RETURN s.at + duration('PT1H')"),
        "2020-01-01T01:00Z[etc/unknown]"
    );
    assert_eq!(
        single(
            &db,
            "MATCH (s:Seen) WHERE s.at = datetime('2020-01-01T00:00Z') RETURN count(s)"
        ),
        int(0)
    );
    assert_eq!(
        single(
            &db,
            "MATCH (s:Seen) WHERE s.at <= datetime('2020-01-01T00:00Z') RETURN count(s)"
        ),
        int(1)
    );
    let mut again = Vec::new();
    db.export(&mut again).unwrap();
    assert!(String::from_utf8(again).unwrap().contains("[etc/unknown]"));
    run(
        &db,
        "MATCH (s:Seen) SET s.at = datetime('2020-01-01T00:00Z')",
    );
    assert_eq!(text(&db, "MATCH (s:Seen) RETURN s.at"), "2020-01-01T00:00Z");
    db.check().unwrap();
}
