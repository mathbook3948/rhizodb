//! The pattern letters of Java's `DateTimeFormatter`, which Cypher's `format()` prints by and the
//! temporal constructors read by, with English names and weeks that start on Sunday.

use std::fmt;

use super::calendar::NANOS_PER_SECOND;
use super::calendar::civil_from_days;
use super::calendar::day_of_week;
use super::calendar::days_from_civil;
use super::calendar::quarter_of_month;

/// Why a pattern cannot be used.
#[derive(Debug)]
pub(crate) struct PatternError {
    message: String,
}

impl fmt::Display for PatternError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

pub(super) fn mistake(message: impl Into<String>) -> PatternError {
    PatternError {
        message: message.into(),
    }
}

/// The most characters a pattern may have.
pub(crate) const MAX_PATTERN_CHARS: usize = 4096;

const MAX_DEPTH: usize = 64;

#[derive(Debug)]
pub(super) enum Token {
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

pub(super) fn tokens(pattern: &str) -> Result<Vec<Token>, PatternError> {
    if pattern.chars().nth(MAX_PATTERN_CHARS).is_some() {
        return Err(mistake(format!(
            "takes a pattern of at most {MAX_PATTERN_CHARS} characters"
        )));
    }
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
                        return Err(mistake("needs a pattern letter after the pad letter 'p'"));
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
                        return Err(mistake("got a pattern that ends inside a quoted text"));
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
                        "nests optional sections at most {MAX_DEPTH} deep"
                    )));
                }
                '[' => open.push(Vec::new()),
                ']' => {
                    if open.len() < 2 {
                        return Err(mistake(
                            "got a pattern that closes ']' without an opening '['",
                        ));
                    }
                    piece = open.pop().map(Token::Optional);
                }
                '{' | '}' | '#' => {
                    return Err(mistake(format!(
                        "reserves the pattern character '{current}'"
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
pub(super) enum Field {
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
pub(super) enum Unit {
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
    pub(super) fn name(self) -> &'static str {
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
pub(super) enum Sign {
    Normal,
    ExceedsPad,
    NotNegative,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Width {
    Short,
    Full,
    Narrow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Minutes {
    IfNonZero,
    Always,
}

#[derive(Debug)]
pub(super) enum Element {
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
    Padded(usize, Box<Element>),
    Optional(Vec<Element>),
}

pub(super) type Letters = dyn Fn(char, usize) -> Result<Element, PatternError>;

pub(super) fn compile(tokens: &[Token], letters: &Letters) -> Result<Vec<Element>, PatternError> {
    tokens
        .iter()
        .map(|token| match token {
            Token::Text(text) => Ok(Element::Text(text.clone())),
            Token::Letter { letter, count, pad } => {
                let element = letters(*letter, *count)?;
                Ok(if *pad > 0 {
                    Element::Padded(*pad, Box::new(element))
                } else {
                    element
                })
            }
            Token::Optional(section) => Ok(Element::Optional(compile(section, letters)?)),
        })
        .collect()
}

pub(super) fn too_many(letter: char) -> PatternError {
    mistake(format!("got too many pattern letters '{letter}'"))
}

fn number(field: Field, min: usize, max: usize, sign: Sign) -> Element {
    Element::Number {
        field,
        min,
        max,
        sign,
    }
}

fn value(field: Field, count: usize) -> Element {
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

fn year(letter: char, field: Field, count: usize) -> Result<Element, PatternError> {
    Ok(match count {
        2 => Element::TwoDigits(field),
        1..=3 => number(field, count, 19, Sign::Normal),
        4..=19 => number(field, count, 19, Sign::ExceedsPad),
        _ => return Err(too_many(letter)),
    })
}

fn offset(count: usize, zero: &'static str) -> Element {
    let (colon, minutes, seconds) = match count {
        1 => (false, Minutes::IfNonZero, false),
        2 => (false, Minutes::Always, false),
        3 => (true, Minutes::Always, false),
        4 => (false, Minutes::Always, true),
        _ => (true, Minutes::Always, true),
    };
    Element::Offset {
        colon,
        minutes,
        seconds,
        zero,
    }
}

fn unsupported(letter: char) -> PatternError {
    mistake(format!("does not support the pattern letter '{letter}'"))
}

pub(super) fn instant_element(letter: char, count: usize) -> Result<Element, PatternError> {
    let named = |field| match count {
        1 => Ok(value(field, 1)),
        2 => Ok(value(field, 2)),
        3..=5 => Ok(Element::Name(field, width(count))),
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
        'G' if count <= 5 => Ok(Element::Name(Field::Era, width(count))),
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
        'e' | 'c' if count <= 2 && (letter == 'e' || count == 1) => Ok(number(
            Field::LocalDayOfWeek,
            count,
            count,
            Sign::NotNegative,
        )),
        'e' | 'c' if (3..=5).contains(&count) => {
            Ok(Element::Name(Field::LocalDayOfWeek, width(count)))
        }
        'E' if count <= 5 => Ok(Element::Name(Field::DayOfWeek, width(count))),
        'd' => small(Field::Day),
        'w' if count <= 2 => Ok(number(Field::Week, count, 2, Sign::NotNegative)),
        'h' => small(Field::ClockHourOfAmPm),
        'K' => small(Field::HourOfAmPm),
        'k' => small(Field::ClockHourOfDay),
        'H' => small(Field::Hour),
        'm' => small(Field::Minute),
        's' => small(Field::Second),
        'W' if count == 1 => Ok(number(Field::WeekOfMonth, 1, 1, Sign::NotNegative)),
        'F' => single(Field::AlignedWeekOfMonth),
        'a' if count == 1 => Ok(Element::Name(Field::AmPm, Width::Short)),
        'g' => wide(Field::ModifiedJulianDay, Sign::Normal),
        'A' => wide(Field::MilliOfDay, Sign::NotNegative),
        'n' => wide(Field::NanoOfSecond, Sign::NotNegative),
        'N' => wide(Field::NanoOfDay, Sign::NotNegative),
        'S' if count <= 9 => Ok(Element::Fraction(count)),
        'V' if count == 2 => Ok(Element::ZoneId),
        'O' if count == 1 || count == 4 => Ok(Element::Gmt { full: count == 4 }),
        'X' if count <= 5 => Ok(offset(count, "Z")),
        'x' if count <= 5 => Ok(offset(
            count,
            ["+00", "+0000", "+00:00", "+0000", "+00:00"][count - 1],
        )),
        'Z' => match count {
            1..=3 => Ok(offset(2, "+0000")),
            4 => Ok(Element::Gmt { full: true }),
            5 => Ok(offset(5, "Z")),
            _ => Err(too_many(letter)),
        },
        'B' | 'v' | 'z' => Err(unsupported(letter)),
        'G' | 'e' | 'c' | 'w' | 'W' | 'E' | 'a' | 'S' | 'V' | 'O' | 'X' | 'x' => {
            if letter == 'c' && count == 2 {
                Err(mistake("cannot use the pattern letters 'cc'"))
            } else {
                Err(too_many(letter))
            }
        }
        other => Err(mistake(format!(
            "does not know the pattern letter '{other}'"
        ))),
    }
}

pub(super) fn duration_element(letter: char, count: usize) -> Result<Element, PatternError> {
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
        'S' if count <= 9 => return Ok(Element::Fraction(count)),
        'n' if count <= 19 => {
            return Ok(number(Field::NanoOfSecond, count, usize::MAX, Sign::Normal));
        }
        'S' | 'n' => return Err(too_many(letter)),
        other => {
            return Err(mistake(format!(
                "cannot use the pattern letter '{other}' for a duration"
            )));
        }
    };
    if count > 19 {
        return Err(too_many(letter));
    }
    Ok(number(Field::Amount(unit), count, usize::MAX, Sign::Normal))
}

pub(super) fn sunday_index(days: i64) -> i64 {
    i64::from(day_of_week(days) % 7)
}

pub(super) fn us_week(days: i64) -> (i64, i64) {
    let sunday = days - sunday_index(days);
    let (year, ..) = civil_from_days(sunday + 6);
    let first_of_year = days_from_civil(year, 1, 1);
    let first_week = first_of_year - sunday_index(first_of_year);
    (year, (sunday - first_week) / 7 + 1)
}

pub(super) const MONTHS: [&str; 12] = [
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

pub(super) const DAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

pub(super) fn name(field: Field, value: i128, width: Width) -> String {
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

pub(super) fn instant_field(field: Field, days: Option<i64>, nanos: Option<i64>) -> Option<i64> {
    let date = || {
        let days = days?;
        let (year, month, day) = civil_from_days(days);
        Some((days, year, month, day))
    };
    let hour = || nanos.map(|nanos| nanos / (3600 * NANOS_PER_SECOND));
    Some(match field {
        Field::Amount(_) => return None,
        Field::NanoOfSecond => nanos? % NANOS_PER_SECOND,
        Field::Era => i64::from(date()?.1 > 0),
        Field::YearOfEra => {
            let year = date()?.1;
            if year > 0 { year } else { 1 - year }
        }
        Field::Year => date()?.1,
        Field::DayOfYear => {
            let (days, year, ..) = date()?;
            days - days_from_civil(year, 1, 1) + 1
        }
        Field::Month => i64::from(date()?.2),
        Field::Day => i64::from(date()?.3),
        Field::ModifiedJulianDay => days? + MODIFIED_JULIAN_EPOCH,
        Field::Quarter => i64::from(quarter_of_month(date()?.2)),
        Field::WeekYear => us_week(days?).0,
        Field::Week => us_week(days?).1,
        Field::WeekOfMonth => {
            let (days, _, _, day) = date()?;
            let first = days - i64::from(day) + 1;
            (i64::from(day) - 1 + sunday_index(first)) / 7 + 1
        }
        Field::DayOfWeek => i64::from(day_of_week(days?)),
        Field::LocalDayOfWeek => sunday_index(days?) + 1,
        Field::AlignedWeekOfMonth => (i64::from(date()?.3) - 1) / 7 + 1,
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
        Field::Minute => nanos? / (60 * NANOS_PER_SECOND) % 60,
        Field::Second => nanos? / NANOS_PER_SECOND % 60,
        Field::MilliOfDay => nanos? / 1_000_000,
        Field::NanoOfDay => nanos?,
    })
}

pub(super) const MODIFIED_JULIAN_EPOCH: i64 = 40_587;
