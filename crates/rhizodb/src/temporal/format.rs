//! Formats temporal values by the pattern letters of Java's `DateTimeFormatter`, as Cypher's
//! `format()` does, with English names and weeks that start on Sunday.

use super::Duration;
use super::Temporal;
use super::calendar::NANOS_PER_SECOND;
use super::pattern::Element;
use super::pattern::Field;
use super::pattern::Minutes;
use super::pattern::PatternError;
use super::pattern::Sign;
use super::pattern::Unit;
use super::pattern::compile;
use super::pattern::duration_element;
use super::pattern::instant_element;
use super::pattern::instant_field;
use super::pattern::mistake;
use super::pattern::name;
use super::pattern::tokens;
use super::write_offset;

/// Formats `value` by `pattern`.
pub(crate) fn format(value: &Temporal, pattern: &str) -> Result<String, PatternError> {
    let tokens = tokens(pattern)?;
    let (prints, context) = match value {
        Temporal::Duration(duration) => {
            let prints = compile(&tokens, &duration_element)?;
            let context = Context::of_duration(*duration, &prints);
            (prints, context)
        }
        instant => (
            compile(&tokens, &instant_element)?,
            Context::of_instant(instant),
        ),
    };
    let mut out = String::new();
    for print in &prints {
        print_one(print, &context, &mut out, false)?;
    }
    Ok(out)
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

    fn of_duration(duration: Duration, prints: &[Element]) -> Context {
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

    fn get(&self, field: Field) -> Option<i128> {
        match field {
            Field::Amount(unit) => self
                .amounts
                .iter()
                .find(|(present, _)| *present == unit)
                .map(|(_, amount)| *amount),
            Field::NanoOfSecond => self.nano_of_second,
            field => instant_field(field, self.days, self.nanos).map(i128::from),
        }
    }
}

fn units(prints: &[Element], present: &mut Vec<Unit>) {
    for print in prints {
        match print {
            Element::Number {
                field: Field::Amount(unit),
                ..
            } => present.push(*unit),
            Element::Padded(_, inner) => units(std::slice::from_ref(inner.as_ref()), present),
            Element::Optional(section) => units(section, present),
            _ => {}
        }
    }
}

fn missing(field: Field, context: &Context, optional: bool) -> Result<bool, PatternError> {
    if optional {
        Ok(false)
    } else {
        Err(mistake(format!(
            "cannot read the {} of a {}",
            field.name(),
            context.kind
        )))
    }
}

fn print_one(
    print: &Element,
    context: &Context,
    out: &mut String,
    optional: bool,
) -> Result<bool, PatternError> {
    match print {
        Element::Text(text) => out.push_str(text),
        Element::Number {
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
                    "cannot print the {} {value} in at most {max} digits",
                    field.name()
                )));
            }
            if value < 0 {
                if *sign == Sign::NotNegative {
                    return Err(mistake(format!(
                        "cannot print the negative {} {value}",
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
        Element::TwoDigits(field) => {
            let Some(value) = context.get(*field) else {
                return missing(*field, context, optional);
            };
            out.push_str(&format!("{:02}", value.unsigned_abs() % 100));
        }
        Element::Name(field, width) => {
            let Some(value) = context.get(*field) else {
                return missing(*field, context, optional);
            };
            out.push_str(&name(*field, value, *width));
        }
        Element::Fraction(digits) => {
            let Some(value) = context.nano_of_second else {
                return missing(Field::NanoOfSecond, context, optional);
            };
            let text = format!("{:09}", value.unsigned_abs());
            out.push_str(&text[..*digits]);
        }
        Element::Offset {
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
        Element::Gmt { full } => {
            let Some(offset) = context.offset else {
                return missing_offset(context, optional);
            };
            write_gmt(out, offset, *full);
        }
        Element::ZoneId => {
            let Some(zone) = &context.zone else {
                if optional {
                    return Ok(false);
                }
                return Err(mistake(format!(
                    "cannot read a time-zone ID from a {}",
                    context.kind
                )));
            };
            out.push_str(zone);
        }
        Element::Padded(width, inner) => {
            let start = out.len();
            if !print_one(inner, context, out, optional)? {
                return Ok(false);
            }
            let printed = out[start..].chars().count();
            if printed > *width {
                return Err(mistake(format!(
                    "cannot pad {printed} characters to a width of {width}"
                )));
            }
            out.insert_str(start, &" ".repeat(width - printed));
        }
        Element::Optional(section) => {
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

fn missing_offset(context: &Context, optional: bool) -> Result<bool, PatternError> {
    if optional {
        return Ok(false);
    }
    Err(mistake(format!(
        "cannot read an offset from a {}",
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
