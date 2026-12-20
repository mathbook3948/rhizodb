//! Formats temporal values by the pattern letters of Java's `DateTimeFormatter`, as Cypher's
//! `format()` does, with English names and weeks that start on Sunday.

use std::fmt;

use super::Duration;
use super::Temporal;
use super::calendar::NANOS_PER_SECOND;
use super::calendar::civil_from_days;
use super::calendar::day_of_week;
use super::calendar::days_from_civil;
use super::calendar::quarter_of_month;
use super::write_offset;

/// Why a value cannot be formatted by a pattern.
#[derive(Debug)]
pub(crate) struct FormatError {
    message: String,
}

impl fmt::Display for FormatError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

fn mistake(message: impl Into<String>) -> FormatError {
    FormatError {
        message: message.into(),
    }
}

/// The most characters a pattern may have.
pub(crate) const MAX_PATTERN_CHARS: usize = 4096;

const MAX_DEPTH: usize = 64;

/// Formats `value` by `pattern`.
pub(crate) fn format(value: &Temporal, pattern: &str) -> Result<String, FormatError> {
    if pattern.chars().nth(MAX_PATTERN_CHARS).is_some() {
        return Err(mistake(format!(
            "format() takes a pattern of at most {MAX_PATTERN_CHARS} characters"
        )));
    }
    let tokens = tokens(pattern)?;
    let (prints, context) = match value {
        Temporal::Duration(duration) => {
            let prints = compile(&tokens, &duration_print)?;
            let context = Context::of_duration(*duration, &prints);
            (prints, context)
        }
        instant => (
            compile(&tokens, &instant_print)?,
            Context::of_instant(instant),
        ),
    };
    let mut out = String::new();
    for print in &prints {
        print_one(print, &context, &mut out, false)?;
    }
    Ok(out)
}

#[derive(Debug)]
enum Token {
    Text(String),
    Letter {
        letter: char,
        count: usize,
        pad: usize,
    },
    Optional(Vec<Token>),
}

fn run_of(chars: &[char], at: usize) -> usize {
    chars[at..]
        .iter()
        .take_while(|&&next| next == chars[at])
        .count()
}

fn push_text(tokens: &mut Vec<Token>, text: &str) {
    if let Some(Token::Text(last)) = tokens.last_mut() {
        last.push_str(text);
    } else {
        tokens.push(Token::Text(text.to_owned()));
    }
}

fn tokens(pattern: &str) -> Result<Vec<Token>, FormatError> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut open: Vec<Vec<Token>> = vec![Vec::new()];
    let mut at = 0;
    while let Some(&current) = chars.get(at) {
        let mut piece = None;
        if current.is_ascii_alphabetic() {
            let mut letter = current;
            let mut count = run_of(&chars, at);
            let mut pad = 0;
            at += count;
            if letter == 'p' {
                match chars.get(at) {
                    Some(&next) if next.is_ascii_alphabetic() => {
                        pad = count;
                        letter = next;
                        count = run_of(&chars, at);
                        at += count;
                    }
                    _ => {
                        return Err(mistake(
                            "format() needs a pattern letter after the pad letter 'p'",
                        ));
                    }
                }
            }
            piece = Some(Token::Letter { letter, count, pad });
        } else if current == '\'' {
            at += 1;
            let mut text = String::new();
            loop {
                match chars.get(at) {
                    None => {
                        return Err(mistake(
                            "format() got a pattern that ends inside a quoted text",
                        ));
                    }
                    Some('\'') if chars.get(at + 1) == Some(&'\'') => {
                        text.push('\'');
                        at += 2;
                    }
                    Some('\'') => {
                        at += 1;
                        break;
                    }
                    Some(&other) => {
                        text.push(other);
                        at += 1;
                    }
                }
            }
            if text.is_empty() {
                text.push('\'');
            }
            if let Some(tokens) = open.last_mut() {
                push_text(tokens, &text);
            }
        } else {
            at += 1;
            match current {
                '[' if open.len() > MAX_DEPTH => {
                    return Err(mistake(format!(
                        "format() nests optional sections at most {MAX_DEPTH} deep"
                    )));
                }
                '[' => open.push(Vec::new()),
                ']' => {
                    if open.len() < 2 {
                        return Err(mistake(
                            "format() got a pattern that closes ']' without an opening '['",
                        ));
                    }
                    piece = open.pop().map(Token::Optional);
                }
                '{' | '}' | '#' => {
                    return Err(mistake(format!(
                        "format() reserves the pattern character '{current}'"
                    )));
                }
                other => {
                    if let Some(tokens) = open.last_mut() {
                        push_text(tokens, other.encode_utf8(&mut [0; 4]));
                    }
                }
            }
        }
        if let (Some(piece), Some(tokens)) = (piece, open.last_mut()) {
            tokens.push(piece);
        }
    }
    while open.len() > 1 {
        if let Some(section) = open.pop()
            && let Some(tokens) = open.last_mut()
        {
            tokens.push(Token::Optional(section));
        }
    }
    Ok(open.pop().unwrap_or_default())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Era,
    YearOfEra,
    Year,
    DayOfYear,
    Month,
    Day,
    ModifiedJulianDay,
    Quarter,
    WeekYear,
    Week,
    WeekOfMonth,
    DayOfWeek,
    LocalDayOfWeek,
    AlignedWeekOfMonth,
    AmPm,
    ClockHourOfAmPm,
    HourOfAmPm,
    ClockHourOfDay,
    Hour,
    Minute,
    Second,
    NanoOfSecond,
    MilliOfDay,
    NanoOfDay,
    Amount(Unit),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unit {
    Years,
    Quarters,
    Months,
    Weeks,
    Days,
    Hours,
    Minutes,
    Seconds,
    Millis,
    Nanos,
}

impl Field {
    fn name(self) -> &'static str {
        match self {
            Field::Era => "era",
            Field::YearOfEra => "year-of-era",
            Field::Year => "year",
            Field::DayOfYear => "day-of-year",
            Field::Month => "month-of-year",
            Field::Day => "day-of-month",
            Field::ModifiedJulianDay => "modified-julian-day",
            Field::Quarter => "quarter-of-year",
            Field::WeekYear => "week-based-year",
            Field::Week => "week-of-week-based-year",
            Field::WeekOfMonth => "week-of-month",
            Field::DayOfWeek | Field::LocalDayOfWeek => "day-of-week",
            Field::AlignedWeekOfMonth => "aligned-week-of-month",
            Field::AmPm => "am-pm-of-day",
            Field::ClockHourOfAmPm => "clock-hour-of-am-pm",
            Field::HourOfAmPm => "hour-of-am-pm",
            Field::ClockHourOfDay => "clock-hour-of-day",
            Field::Hour => "hour-of-day",
            Field::Minute => "minute-of-hour",
            Field::Second => "second-of-minute",
            Field::NanoOfSecond => "nano-of-second",
            Field::MilliOfDay => "milli-of-day",
            Field::NanoOfDay => "nano-of-day",
            Field::Amount(_) => "duration",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sign {
    Normal,
    ExceedsPad,
    NotNegative,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Width {
    Short,
    Full,
    Narrow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Minutes {
    IfNonZero,
    Always,
}

#[derive(Debug)]
enum Print {
    Text(String),
    Number {
        field: Field,
        min: usize,
        max: usize,
        sign: Sign,
    },
    TwoDigits(Field),
    Name(Field, Width),
    Fraction(usize),
    Offset {
        colon: bool,
        minutes: Minutes,
        seconds: bool,
        zero: &'static str,
    },
    Gmt {
        full: bool,
    },
    ZoneId,
    Padded(usize, Box<Print>),
    Optional(Vec<Print>),
}

type Letters = dyn Fn(char, usize) -> Result<Print, FormatError>;

fn compile(tokens: &[Token], letters: &Letters) -> Result<Vec<Print>, FormatError> {
    tokens
        .iter()
        .map(|token| match token {
            Token::Text(text) => Ok(Print::Text(text.clone())),
            Token::Letter { letter, count, pad } => {
                let print = letters(*letter, *count)?;
                Ok(if *pad > 0 {
                    Print::Padded(*pad, Box::new(print))
                } else {
                    print
                })
            }
            Token::Optional(section) => Ok(Print::Optional(compile(section, letters)?)),
        })
        .collect()
}

fn too_many(letter: char) -> FormatError {
    mistake(format!("format() got too many pattern letters '{letter}'"))
}

fn number(field: Field, min: usize, max: usize, sign: Sign) -> Print {
    Print::Number {
        field,
        min,
        max,
        sign,
    }
}

fn value(field: Field, count: usize) -> Print {
    if count == 1 {
        number(field, 1, 19, Sign::Normal)
    } else {
        number(field, count, count, Sign::NotNegative)
    }
}

fn width(count: usize) -> Width {
    match count {
        4 => Width::Full,
        5 => Width::Narrow,
        _ => Width::Short,
    }
}

fn year(letter: char, field: Field, count: usize) -> Result<Print, FormatError> {
    Ok(match count {
        2 => Print::TwoDigits(field),
        1..=3 => number(field, count, 19, Sign::Normal),
        4..=19 => number(field, count, 19, Sign::ExceedsPad),
        _ => return Err(too_many(letter)),
    })
}

fn offset(count: usize, zero: &'static str) -> Print {
    let (colon, minutes, seconds) = match count {
        1 => (false, Minutes::IfNonZero, false),
        2 => (false, Minutes::Always, false),
        3 => (true, Minutes::Always, false),
        4 => (false, Minutes::Always, true),
        _ => (true, Minutes::Always, true),
    };
    Print::Offset {
        colon,
        minutes,
        seconds,
        zero,
    }
}

fn unsupported(letter: char) -> FormatError {
    mistake(format!(
        "format() does not support the pattern letter '{letter}'"
    ))
}

fn instant_print(letter: char, count: usize) -> Result<Print, FormatError> {
    let named = |field| match count {
        1 => Ok(value(field, 1)),
        2 => Ok(value(field, 2)),
        3..=5 => Ok(Print::Name(field, width(count))),
        _ => Err(too_many(letter)),
    };
    let small = |field| match count {
        1 | 2 => Ok(value(field, count)),
        _ => Err(too_many(letter)),
    };
    let single = |field| match count {
        1 => Ok(value(field, 1)),
        _ => Err(too_many(letter)),
    };
    let wide = |field, sign| match count {
        1..=19 => Ok(number(field, count, 19, sign)),
        _ => Err(too_many(letter)),
    };
    match letter {
        'G' if count <= 5 => Ok(Print::Name(Field::Era, width(count))),
        'u' => year(letter, Field::Year, count),
        'y' => year(letter, Field::YearOfEra, count),
        'Y' if count > 19 => Ok(number(Field::WeekYear, count, count, Sign::ExceedsPad)),
        'Y' => year(letter, Field::WeekYear, count),
        'D' => match count {
            1 => Ok(value(Field::DayOfYear, 1)),
            2 => Ok(number(Field::DayOfYear, 2, 3, Sign::NotNegative)),
            3 => Ok(value(Field::DayOfYear, 3)),
            _ => Err(too_many(letter)),
        },
        'M' | 'L' => named(Field::Month),
        'Q' | 'q' => named(Field::Quarter),
        'e' => named(Field::LocalDayOfWeek),
        'c' if count != 2 => named(Field::LocalDayOfWeek),
        'E' if count <= 5 => Ok(Print::Name(Field::DayOfWeek, width(count))),
        'd' => small(Field::Day),
        'w' => small(Field::Week),
        'h' => small(Field::ClockHourOfAmPm),
        'K' => small(Field::HourOfAmPm),
        'k' => small(Field::ClockHourOfDay),
        'H' => small(Field::Hour),
        'm' => small(Field::Minute),
        's' => small(Field::Second),
        'W' => single(Field::WeekOfMonth),
        'F' => single(Field::AlignedWeekOfMonth),
        'a' if count == 1 => Ok(Print::Name(Field::AmPm, Width::Short)),
        'g' => wide(Field::ModifiedJulianDay, Sign::Normal),
        'A' => wide(Field::MilliOfDay, Sign::NotNegative),
        'n' => wide(Field::NanoOfSecond, Sign::NotNegative),
        'N' => wide(Field::NanoOfDay, Sign::NotNegative),
        'S' if count <= 9 => Ok(Print::Fraction(count)),
        'V' if count == 2 => Ok(Print::ZoneId),
        'O' if count == 1 || count == 4 => Ok(Print::Gmt { full: count == 4 }),
        'X' if count <= 5 => Ok(offset(count, "Z")),
        'x' if count <= 5 => Ok(offset(
            count,
            ["+00", "+0000", "+00:00", "+0000", "+00:00"][count - 1],
        )),
        'Z' => match count {
            1..=3 => Ok(offset(2, "+0000")),
            4 => Ok(Print::Gmt { full: true }),
            5 => Ok(offset(5, "Z")),
            _ => Err(too_many(letter)),
        },
        'B' | 'v' | 'z' => Err(unsupported(letter)),
        'G' | 'c' | 'E' | 'a' | 'S' | 'V' | 'O' | 'X' | 'x' => {
            if letter == 'c' && count == 2 {
                Err(mistake("format() cannot use the pattern letters 'cc'"))
            } else {
                Err(too_many(letter))
            }
        }
        other => Err(mistake(format!(
            "format() does not know the pattern letter '{other}'"
        ))),
    }
}

fn duration_print(letter: char, count: usize) -> Result<Print, FormatError> {
    let unit = match letter {
        'y' | 'Y' | 'u' => Unit::Years,
        'q' | 'Q' => Unit::Quarters,
        'M' | 'L' => Unit::Months,
        'w' | 'W' => Unit::Weeks,
        'd' | 'D' => Unit::Days,
        'h' | 'H' | 'k' | 'K' => Unit::Hours,
        'm' => Unit::Minutes,
        's' => Unit::Seconds,
        'A' => Unit::Millis,
        'N' => Unit::Nanos,
        'S' if count <= 9 => return Ok(Print::Fraction(count)),
        'n' if count <= 19 => {
            return Ok(number(Field::NanoOfSecond, count, usize::MAX, Sign::Normal));
        }
        'S' | 'n' => return Err(too_many(letter)),
        other => {
            return Err(mistake(format!(
                "format() cannot use the pattern letter '{other}' for a duration"
            )));
        }
    };
    if count > 19 {
        return Err(too_many(letter));
    }
    Ok(number(Field::Amount(unit), count, usize::MAX, Sign::Normal))
}

struct Context {
    kind: &'static str,
    days: Option<i64>,
    nanos: Option<i64>,
    offset: Option<i32>,
    zone: Option<String>,
    amounts: Vec<(Unit, i128)>,
    nano_of_second: Option<i128>,
}

impl Context {
    fn of_instant(value: &Temporal) -> Context {
        let (days, nanos, offset, zone) = match value {
            Temporal::Date(date) => (Some(date.days()), None, None, None),
            Temporal::LocalTime(time) => (None, Some(time.nanos()), None, None),
            Temporal::Time(time) => (
                None,
                Some(time.local_time().nanos()),
                Some(time.offset_seconds()),
                None,
            ),
            Temporal::LocalDateTime(local) => (
                Some(local.date().days()),
                Some(local.time().nanos()),
                None,
                None,
            ),
            Temporal::DateTime(instant) => {
                let local = instant.local();
                let zone = match instant.zone_name() {
                    Some(name) => name.to_owned(),
                    None => {
                        let mut text = String::new();
                        let _ = write_offset(&mut text, instant.offset_seconds());
                        text
                    }
                };
                (
                    Some(local.date().days()),
                    Some(local.time().nanos()),
                    Some(instant.offset_seconds()),
                    Some(zone),
                )
            }
            Temporal::Duration(_) => (None, None, None, None),
        };
        Context {
            kind: value.type_name(),
            days,
            nanos,
            offset,
            zone,
            amounts: Vec::new(),
            nano_of_second: nanos.map(|nanos| i128::from(nanos % NANOS_PER_SECOND)),
        }
    }

    fn of_duration(duration: Duration, prints: &[Print]) -> Context {
        let mut present = Vec::new();
        units(prints, &mut present);
        let second = i128::from(NANOS_PER_SECOND);
        let groups: [(i128, &[(Unit, i128)]); 3] = [
            (
                i128::from(duration.months()),
                &[(Unit::Years, 12), (Unit::Quarters, 3), (Unit::Months, 1)],
            ),
            (
                i128::from(duration.days()),
                &[(Unit::Weeks, 7), (Unit::Days, 1)],
            ),
            (
                duration.total_nanos(),
                &[
                    (Unit::Hours, 3600 * second),
                    (Unit::Minutes, 60 * second),
                    (Unit::Seconds, second),
                    (Unit::Millis, 1_000_000),
                    (Unit::Nanos, 1),
                ],
            ),
        ];
        let mut amounts = Vec::new();
        for (total, sizes) in groups {
            let mut larger = None;
            for &(unit, size) in sizes {
                if !present.contains(&unit) {
                    continue;
                }
                let left = larger.map_or(total, |larger| total % larger);
                amounts.push((unit, left / size));
                larger = Some(size);
            }
        }
        Context {
            kind: "duration",
            days: None,
            nanos: None,
            offset: None,
            zone: None,
            amounts,
            nano_of_second: Some(duration.total_nanos() % second),
        }
    }

    fn date(&self) -> Option<(i64, i64, u32, u32)> {
        let days = self.days?;
        let (year, month, day) = civil_from_days(days);
        Some((days, year, month, day))
    }

    fn get(&self, field: Field) -> Option<i128> {
        let hour = || self.nanos.map(|nanos| nanos / (3600 * NANOS_PER_SECOND));
        let value = match field {
            Field::Amount(unit) => {
                return self
                    .amounts
                    .iter()
                    .find(|(present, _)| *present == unit)
                    .map(|(_, amount)| *amount);
            }
            Field::NanoOfSecond => return self.nano_of_second,
            Field::Era => i64::from(self.date()?.1 > 0),
            Field::YearOfEra => {
                let year = self.date()?.1;
                if year > 0 { year } else { 1 - year }
            }
            Field::Year => self.date()?.1,
            Field::DayOfYear => {
                let (days, year, ..) = self.date()?;
                days - days_from_civil(year, 1, 1) + 1
            }
            Field::Month => i64::from(self.date()?.2),
            Field::Day => i64::from(self.date()?.3),
            Field::ModifiedJulianDay => self.days? + 40_587,
            Field::Quarter => i64::from(quarter_of_month(self.date()?.2)),
            Field::WeekYear => us_week(self.days?).0,
            Field::Week => us_week(self.days?).1,
            Field::WeekOfMonth => {
                let (days, _, _, day) = self.date()?;
                let first = days - i64::from(day) + 1;
                (i64::from(day) - 1 + sunday_index(first)) / 7 + 1
            }
            Field::DayOfWeek => i64::from(day_of_week(self.days?)),
            Field::LocalDayOfWeek => sunday_index(self.days?) + 1,
            Field::AlignedWeekOfMonth => (i64::from(self.date()?.3) - 1) / 7 + 1,
            Field::AmPm => hour()? / 12,
            Field::ClockHourOfAmPm => match hour()? % 12 {
                0 => 12,
                hour => hour,
            },
            Field::HourOfAmPm => hour()? % 12,
            Field::ClockHourOfDay => match hour()? {
                0 => 24,
                hour => hour,
            },
            Field::Hour => hour()?,
            Field::Minute => self.nanos? / (60 * NANOS_PER_SECOND) % 60,
            Field::Second => self.nanos? / NANOS_PER_SECOND % 60,
            Field::MilliOfDay => self.nanos? / 1_000_000,
            Field::NanoOfDay => self.nanos?,
        };
        Some(i128::from(value))
    }
}

fn units(prints: &[Print], present: &mut Vec<Unit>) {
    for print in prints {
        match print {
            Print::Number {
                field: Field::Amount(unit),
                ..
            } => present.push(*unit),
            Print::Padded(_, inner) => units(std::slice::from_ref(inner.as_ref()), present),
            Print::Optional(section) => units(section, present),
            _ => {}
        }
    }
}

fn sunday_index(days: i64) -> i64 {
    i64::from(day_of_week(days) % 7)
}

fn us_week(days: i64) -> (i64, i64) {
    let sunday = days - sunday_index(days);
    let (year, ..) = civil_from_days(sunday + 6);
    let first_of_year = days_from_civil(year, 1, 1);
    let first_week = first_of_year - sunday_index(first_of_year);
    (year, (sunday - first_week) / 7 + 1)
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

const DAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

fn name(field: Field, value: i128, width: Width) -> String {
    let index = usize::try_from(value).unwrap_or(0);
    let pick = |full: &str| match width {
        Width::Full => full.to_owned(),
        Width::Short => full.chars().take(3).collect(),
        Width::Narrow => full.chars().take(1).collect(),
    };
    match field {
        Field::Era => {
            let (short, full) = if value == 1 {
                ("AD", "Anno Domini")
            } else {
                ("BC", "Before Christ")
            };
            match width {
                Width::Short => short.to_owned(),
                Width::Full => full.to_owned(),
                Width::Narrow => short[..1].to_owned(),
            }
        }
        Field::Month => pick(MONTHS.get(index.wrapping_sub(1)).copied().unwrap_or("")),
        Field::DayOfWeek => pick(DAYS.get(index.wrapping_sub(1)).copied().unwrap_or("")),
        Field::LocalDayOfWeek => {
            let iso = (index + 5) % 7;
            pick(DAYS.get(iso).copied().unwrap_or(""))
        }
        Field::Quarter => match width {
            Width::Short => format!("Q{value}"),
            Width::Full => {
                let suffix = ["st", "nd", "rd", "th"].get(index.wrapping_sub(1)).copied();
                format!("{value}{} quarter", suffix.unwrap_or("th"))
            }
            Width::Narrow => value.to_string(),
        },
        Field::AmPm => if value == 0 { "AM" } else { "PM" }.to_owned(),
        _ => value.to_string(),
    }
}

fn missing(field: Field, context: &Context, optional: bool) -> Result<bool, FormatError> {
    if optional {
        Ok(false)
    } else {
        Err(mistake(format!(
            "format() cannot read the {} of a {}",
            field.name(),
            context.kind
        )))
    }
}

fn print_one(
    print: &Print,
    context: &Context,
    out: &mut String,
    optional: bool,
) -> Result<bool, FormatError> {
    match print {
        Print::Text(text) => out.push_str(text),
        Print::Number {
            field,
            min,
            max,
            sign,
        } => {
            let Some(value) = context.get(*field) else {
                return missing(*field, context, optional);
            };
            let digits = value.unsigned_abs().to_string();
            if digits.len() > *max {
                return Err(mistake(format!(
                    "format() cannot print the {} {value} in at most {max} digits",
                    field.name()
                )));
            }
            if value < 0 {
                if *sign == Sign::NotNegative {
                    return Err(mistake(format!(
                        "format() cannot print the negative {} {value}",
                        field.name()
                    )));
                }
                out.push('-');
            } else if *sign == Sign::ExceedsPad && *min < 19 && value >= 10_i128.pow(*min as u32) {
                out.push('+');
            }
            out.extend(std::iter::repeat_n('0', min.saturating_sub(digits.len())));
            out.push_str(&digits);
        }
        Print::TwoDigits(field) => {
            let Some(value) = context.get(*field) else {
                return missing(*field, context, optional);
            };
            out.push_str(&format!("{:02}", value.unsigned_abs() % 100));
        }
        Print::Name(field, width) => {
            let Some(value) = context.get(*field) else {
                return missing(*field, context, optional);
            };
            out.push_str(&name(*field, value, *width));
        }
        Print::Fraction(digits) => {
            let Some(value) = context.nano_of_second else {
                return missing(Field::NanoOfSecond, context, optional);
            };
            let text = format!("{:09}", value.unsigned_abs());
            out.push_str(&text[..*digits]);
        }
        Print::Offset {
            colon,
            minutes,
            seconds,
            zero,
        } => {
            let Some(offset) = context.offset else {
                return missing_offset(context, optional);
            };
            write_iso_offset(out, offset, *colon, *minutes, *seconds, zero);
        }
        Print::Gmt { full } => {
            let Some(offset) = context.offset else {
                return missing_offset(context, optional);
            };
            write_gmt(out, offset, *full);
        }
        Print::ZoneId => {
            let Some(zone) = &context.zone else {
                if optional {
                    return Ok(false);
                }
                return Err(mistake(format!(
                    "format() cannot read a time-zone ID from a {}",
                    context.kind
                )));
            };
            out.push_str(zone);
        }
        Print::Padded(width, inner) => {
            let start = out.len();
            if !print_one(inner, context, out, optional)? {
                return Ok(false);
            }
            let printed = out[start..].chars().count();
            if printed > *width {
                return Err(mistake(format!(
                    "format() cannot pad {printed} characters to a width of {width}"
                )));
            }
            out.insert_str(start, &" ".repeat(width - printed));
        }
        Print::Optional(section) => {
            let start = out.len();
            for print in section {
                if !print_one(print, context, out, true)? {
                    out.truncate(start);
                    break;
                }
            }
        }
    }
    Ok(true)
}

fn missing_offset(context: &Context, optional: bool) -> Result<bool, FormatError> {
    if optional {
        return Ok(false);
    }
    Err(mistake(format!(
        "format() cannot read an offset from a {}",
        context.kind
    )))
}

fn two(out: &mut String, value: u32) {
    out.push(char::from(b'0' + (value / 10 % 10) as u8));
    out.push(char::from(b'0' + (value % 10) as u8));
}

fn write_iso_offset(
    out: &mut String,
    offset: i32,
    colon: bool,
    minutes: Minutes,
    seconds: bool,
    zero: &str,
) {
    if offset == 0 {
        out.push_str(zero);
        return;
    }
    let start = out.len();
    let total = offset.unsigned_abs();
    let (hour, minute, second) = (total / 3600, total / 60 % 60, total % 60);
    out.push(if offset < 0 { '-' } else { '+' });
    two(out, hour);
    let mut printed = hour;
    if minutes == Minutes::Always || minute > 0 {
        if colon {
            out.push(':');
        }
        two(out, minute);
        printed += minute;
        if seconds && second > 0 {
            if colon {
                out.push(':');
            }
            two(out, second);
            printed += second;
        }
    }
    if printed == 0 {
        out.truncate(start);
        out.push_str(zero);
    }
}

fn write_gmt(out: &mut String, offset: i32, full: bool) {
    out.push_str("GMT");
    if offset == 0 {
        return;
    }
    let total = offset.unsigned_abs();
    let (hour, minute, second) = (total / 3600, total / 60 % 60, total % 60);
    out.push(if offset < 0 { '-' } else { '+' });
    if full {
        two(out, hour);
        out.push(':');
        two(out, minute);
    } else {
        out.push_str(&hour.to_string());
        if minute == 0 && second == 0 {
            return;
        }
        out.push(':');
        two(out, minute);
    }
    if second != 0 {
        out.push(':');
        two(out, second);
    }
}
