//! Reads temporal values from text by the pattern letters of Java's `DateTimeFormatter`, as the
//! temporal constructors do when they are given a pattern, and resolves the fields that were read
//! the way Java's smart resolver does, with English names and weeks that start on Sunday.

use super::Zone;
use super::calendar::MAX_DAYS;
use super::calendar::MAX_YEAR;
use super::calendar::MIN_DAYS;
use super::calendar::MIN_YEAR;
use super::calendar::NANOS_PER_DAY;
use super::calendar::NANOS_PER_SECOND;
use super::calendar::day_of_week;
use super::calendar::days_from_civil;
use super::calendar::days_in_month;
use super::calendar::days_in_year;
use super::pattern::Element;
use super::pattern::Field;
use super::pattern::MODIFIED_JULIAN_EPOCH;
use super::pattern::Minutes;
use super::pattern::PatternError;
use super::pattern::Sign;
use super::pattern::Width;
use super::pattern::compile;
use super::pattern::instant_element;
use super::pattern::instant_field;
use super::pattern::mistake;
use super::pattern::name;
use super::pattern::sunday_index;
use super::pattern::tokens;
use super::zone::MAX_OFFSET_SECONDS;
use super::zone::NamedZone;

/// What a text holds when it is read by a pattern: a date as days from the epoch, a time of day
/// in nanoseconds, a UTC offset in seconds, and a zone, where the text gave each.
#[derive(Debug)]
pub(crate) struct Reading {
    pub(crate) days: Option<i64>,
    pub(crate) nanos: Option<i64>,
    pub(crate) offset: Option<i32>,
    pub(crate) zone: Option<Zone>,
}

/// A pattern ready to read text by.
pub(crate) struct ReadPattern<'a> {
    text: &'a str,
    elements: Vec<Element>,
}

impl<'a> ReadPattern<'a> {
    /// The pattern `text` is, or why no text can be read by it.
    pub(crate) fn new(text: &'a str) -> Result<Self, PatternError> {
        Ok(Self {
            text,
            elements: compile(&tokens(text)?, &instant_element)?,
        })
    }

    /// The pattern as it was written.
    pub(crate) fn text(&self) -> &'a str {
        self.text
    }
}

/// Reads `text` by `pattern`.
pub(crate) fn read(text: &str, pattern: &ReadPattern<'_>) -> Result<Reading, PatternError> {
    let elements = &pattern.elements;
    let chars: Vec<char> = text.chars().collect();
    let scanned = |offsets: OffsetReading| {
        let mut state = State {
            offsets,
            ..State::default()
        };
        let end = scan(elements, &chars, 0, &mut state).ok()?;
        (end == chars.len()).then_some(state)
    };
    let mut state = scanned(OffsetReading::ZeroTextFirst)
        .or_else(|| scanned(OffsetReading::DigitsFirst))
        .ok_or_else(|| mistake("the text does not match the pattern"))?;
    let offset = match state.offset {
        Some(offset) if offset.abs() <= i64::from(MAX_OFFSET_SECONDS) => i32::try_from(offset).ok(),
        Some(offset) => {
            return Err(mistake(format!(
                "read the offset of {offset} seconds, more than 18 hours"
            )));
        }
        None => None,
    };
    let zone = state.zone.take();
    let mut resolver = Resolver {
        fields: state.fields,
        date: None,
        time: None,
        excess_day: false,
        epoch_day: None,
        milli_of_second: None,
    };
    resolver.resolve()?;
    Ok(Reading {
        days: resolver.date,
        nanos: resolver.time,
        offset,
        zone,
    })
}

#[derive(Clone, Debug, Default)]
struct State {
    fields: Vec<(Field, i64)>,
    offset: Option<i64>,
    zone: Option<Zone>,
    offsets: OffsetReading,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum OffsetReading {
    #[default]
    ZeroTextFirst,
    DigitsFirst,
}

impl State {
    fn set(&mut self, field: Field, value: i64) -> Result<(), Miss> {
        match self.fields.iter().find(|(present, _)| *present == field) {
            Some((_, old)) if *old != value => Err(Miss::Soft),
            Some(_) => Ok(()),
            None => {
                self.fields.push((field, value));
                Ok(())
            }
        }
    }

    fn set_offset(&mut self, value: i64) -> Result<(), Miss> {
        match self.offset {
            Some(old) if old != value => Err(Miss::Soft),
            _ => {
                self.offset = Some(value);
                Ok(())
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Miss {
    Soft,
    Hard,
}

fn scan(elements: &[Element], text: &[char], at: usize, state: &mut State) -> Result<usize, Miss> {
    let following = subsequent_widths(elements);
    let mut at = at;
    for (element, following) in elements.iter().zip(following) {
        at = scan_one(element, following, text, at, state)?;
    }
    Ok(at)
}

fn fixed_width(element: &Element) -> Option<Option<usize>> {
    match element {
        Element::Number { min, max, sign, .. } => {
            Some((min == max && *sign == Sign::NotNegative).then_some(*max))
        }
        Element::TwoDigits(_) => Some(Some(2)),
        Element::Fraction(digits) => Some(Some(*digits)),
        _ => None,
    }
}

fn subsequent_widths(elements: &[Element]) -> Vec<usize> {
    let mut widths = vec![0; elements.len()];
    let mut base = None;
    for (index, element) in elements.iter().enumerate() {
        let Some(fixed) = fixed_width(element) else {
            base = None;
            continue;
        };
        match (base, fixed) {
            (Some(first), Some(width)) => {
                if let Some(slot) = widths.get_mut(first) {
                    *slot += width;
                }
            }
            (Some(first), None) => {
                if let Some(slot) = widths.get_mut(first) {
                    *slot = 0;
                }
                base = Some(index);
            }
            (None, _) => base = Some(index),
        }
    }
    widths
}

fn scan_one(
    element: &Element,
    following: usize,
    text: &[char],
    at: usize,
    state: &mut State,
) -> Result<usize, Miss> {
    match element {
        Element::Text(literal) => {
            let literal: Vec<char> = literal.chars().collect();
            if text
                .get(at..)
                .is_some_and(|rest| rest.starts_with(&literal))
            {
                Ok(at + literal.len())
            } else {
                Err(Miss::Soft)
            }
        }
        Element::Number {
            field,
            min,
            max,
            sign,
        } => {
            let (value, end) = number(text, at, *min, *max, *sign, following)?;
            state.set(*field, value)?;
            Ok(end)
        }
        Element::TwoDigits(field) => {
            let (value, end) = number(text, at, 2, 2, Sign::NotNegative, following)?;
            let value = if end - at == 2 && value >= 0 {
                2000 + value
            } else {
                value
            };
            state.set(*field, value)?;
            Ok(end)
        }
        Element::Fraction(digits) => {
            let end = at + digits;
            let read = text.get(at..end).ok_or(Miss::Soft)?;
            let mut value = 0_i64;
            for digit in read {
                value = value * 10 + i64::from(digit.to_digit(10).ok_or(Miss::Soft)?);
            }
            for _ in *digits..9 {
                value *= 10;
            }
            state.set(Field::NanoOfSecond, value)?;
            Ok(end)
        }
        Element::Name(field, width) => {
            let (field, value, end) = named(text, at, *field, *width)?;
            state.set(field, value)?;
            Ok(end)
        }
        Element::Offset {
            colon,
            minutes,
            seconds,
            zero,
        } => {
            let shape = OffsetShape {
                colon: *colon,
                minutes: *minutes == Minutes::Always,
                seconds: *seconds,
            };
            let (value, end) = offset(text, at, shape, zero, state.offsets)?;
            state.set_offset(value)?;
            Ok(end)
        }
        Element::Gmt { full } => {
            let (value, end) = gmt(text, at, *full)?;
            state.set_offset(value)?;
            Ok(end)
        }
        Element::ZoneId => {
            let (zone, end) = zone_id(text, at)?;
            state.zone = Some(zone);
            Ok(end)
        }
        Element::Padded(width, inner) => {
            if at >= text.len() {
                return Err(Miss::Soft);
            }
            let end = at + width;
            let window = text.get(..end).ok_or(Miss::Soft)?;
            let mut start = at;
            while start < end && window.get(start) == Some(&' ') {
                start += 1;
            }
            let reached = scan_one(inner, 0, window, start, state)?;
            if reached == end {
                Ok(end)
            } else {
                Err(Miss::Soft)
            }
        }
        Element::Optional(section) => {
            let mut trial = state.clone();
            match scan(section, text, at, &mut trial) {
                Ok(end) => {
                    *state = trial;
                    Ok(end)
                }
                Err(Miss::Soft) => Ok(at),
                Err(Miss::Hard) => Err(Miss::Hard),
            }
        }
    }
}

fn digit_at(text: &[char], at: usize) -> Option<i64> {
    text.get(at)
        .and_then(|digit| digit.to_digit(10))
        .map(i64::from)
}

fn number(
    text: &[char],
    at: usize,
    min: usize,
    max: usize,
    sign: Sign,
    following: usize,
) -> Result<(i64, usize), Miss> {
    let mut start = at;
    let (mut negative, mut positive) = (false, false);
    match text.get(start) {
        None => return Err(Miss::Soft),
        Some('+') => {
            if sign != Sign::ExceedsPad {
                return Err(Miss::Soft);
            }
            positive = true;
            start += 1;
        }
        Some('-') => {
            if sign == Sign::NotNegative {
                return Err(Miss::Soft);
            }
            negative = true;
            start += 1;
        }
        Some(_) => {}
    }
    let min_end = start + min;
    if min_end > text.len() {
        return Err(Miss::Soft);
    }
    let mut most = max.saturating_add(following);
    let mut end;
    let mut total: i128;
    let mut pass = 0;
    loop {
        end = start;
        total = 0;
        let last = start.saturating_add(most).min(text.len());
        while end < last {
            let Some(digit) = digit_at(text, end) else {
                if end < min_end {
                    return Err(Miss::Soft);
                }
                break;
            };
            end += 1;
            total = total.saturating_mul(10).saturating_add(i128::from(digit));
        }
        if following > 0 && pass == 0 {
            most = min.max((end - start).saturating_sub(following));
            pass = 1;
        } else {
            break;
        }
    }
    if total > i128::from(i64::MAX) {
        total /= 10;
        end -= 1;
    }
    let mut value = i64::try_from(total).map_err(|_| Miss::Soft)?;
    if negative {
        if value == 0 {
            return Err(Miss::Soft);
        }
        value = -value;
    } else if sign == Sign::ExceedsPad {
        let read = end - start;
        if positive == (read <= min) {
            return Err(Miss::Soft);
        }
    }
    Ok((value, end))
}

fn named(
    text: &[char],
    at: usize,
    field: Field,
    width: Width,
) -> Result<(Field, i64, usize), Miss> {
    let (field, values) = match field {
        Field::Era => (Field::Era, 0..=1),
        Field::Month => (Field::Month, 1..=12),
        Field::DayOfWeek | Field::LocalDayOfWeek => (Field::DayOfWeek, 1..=7),
        Field::Quarter => (Field::Quarter, 1..=4),
        Field::AmPm => (Field::AmPm, 0..=1),
        _ => return Err(Miss::Soft),
    };
    let mut names: Vec<(Vec<char>, i64)> = Vec::new();
    for value in values {
        let spelled: Vec<char> = name(field, i128::from(value), width).chars().collect();
        match names.iter_mut().find(|(known, _)| *known == spelled) {
            Some(entry) => entry.1 = value,
            None => names.push((spelled, value)),
        }
    }
    names.sort_by_key(|(spelled, _)| std::cmp::Reverse(spelled.len()));
    let rest = text.get(at..).ok_or(Miss::Soft)?;
    names
        .into_iter()
        .find(|(spelled, _)| rest.starts_with(spelled))
        .map(|(spelled, value)| (field, value, at + spelled.len()))
        .ok_or(Miss::Soft)
}

#[derive(Clone, Copy)]
struct OffsetShape {
    colon: bool,
    minutes: bool,
    seconds: bool,
}

fn two_digits(text: &[char], at: usize, colon: bool) -> Option<(i64, usize)> {
    let mut at = at;
    if colon {
        if text.get(at) != Some(&':') {
            return None;
        }
        at += 1;
    }
    let value = digit_at(text, at)? * 10 + digit_at(text, at + 1)?;
    (value <= 59).then_some((value, at + 2))
}

fn offset(
    text: &[char],
    at: usize,
    shape: OffsetShape,
    zero: &str,
    reading: OffsetReading,
) -> Result<(i64, usize), Miss> {
    let zero: Vec<char> = zero.chars().collect();
    let zero_text = text
        .get(at..)
        .is_some_and(|rest| rest.starts_with(&zero))
        .then_some((0, at + zero.len()));
    match (zero_text, reading) {
        (Some(read), OffsetReading::ZeroTextFirst) => Ok(read),
        (Some(read), OffsetReading::DigitsFirst) => {
            Ok(signed_offset(text, at, shape).unwrap_or(read))
        }
        (None, _) => signed_offset(text, at, shape),
    }
}

fn signed_offset(text: &[char], at: usize, shape: OffsetShape) -> Result<(i64, usize), Miss> {
    let negative = match text.get(at) {
        Some('+') => false,
        Some('-') => true,
        _ => return Err(Miss::Soft),
    };
    let (hour, mut end) = two_digits(text, at + 1, false).ok_or(Miss::Soft)?;
    let (mut minute, mut second) = (0, 0);
    match two_digits(text, end, shape.colon) {
        Some((read, next)) => {
            minute = read;
            end = next;
            if shape.seconds
                && let Some((read, next)) = two_digits(text, end, shape.colon)
            {
                second = read;
                end = next;
            }
        }
        None if shape.minutes => return Err(Miss::Soft),
        None => {}
    }
    if hour > 23 || minute > 59 || second > 59 {
        return Err(Miss::Hard);
    }
    let total = hour * 3600 + minute * 60 + second;
    Ok((if negative { -total } else { total }, end))
}

fn gmt(text: &[char], at: usize, full: bool) -> Result<(i64, usize), Miss> {
    let prefix = ['G', 'M', 'T'];
    if !text.get(at..).is_some_and(|rest| rest.starts_with(&prefix)) {
        return Err(Miss::Soft);
    }
    let mut end = at + prefix.len();
    let negative = match text.get(end) {
        Some('+') => false,
        Some('-') => true,
        _ => return Ok((0, end)),
    };
    end += 1;
    let (mut minute, mut second) = (0, 0);
    let pair = |at: usize| Some(digit_at(text, at)? * 10 + digit_at(text, at + 1)?);
    let hour;
    if full {
        hour = pair(end).ok_or(Miss::Soft)?;
        if text.get(end + 2) != Some(&':') {
            return Err(Miss::Soft);
        }
        minute = pair(end + 3).ok_or(Miss::Soft)?;
        end += 5;
        if end + 2 < text.len()
            && text.get(end) == Some(&':')
            && let Some(read) = pair(end + 1)
        {
            second = read;
            end += 3;
        }
    } else {
        let mut read = digit_at(text, end).ok_or(Miss::Soft)?;
        end += 1;
        if let Some(digit) = digit_at(text, end) {
            read = read * 10 + digit;
            end += 1;
        }
        hour = read;
        if end + 2 < text.len()
            && text.get(end) == Some(&':')
            && let Some(read) = pair(end + 1)
        {
            minute = read;
            end += 3;
            if end + 2 < text.len()
                && text.get(end) == Some(&':')
                && let Some(read) = pair(end + 1)
            {
                second = read;
                end += 3;
            }
        }
    }
    let total = hour * 3600 + minute * 60 + second;
    Ok((if negative { -total } else { total }, end))
}

fn region(name: &str) -> Zone {
    NamedZone::find(name).map_or(Zone::UTC, Zone::Named)
}

fn zone_id(text: &[char], at: usize) -> Result<(Zone, usize), Miss> {
    let Some(&first) = text.get(at) else {
        return Err(Miss::Soft);
    };
    if first == '+' || first == '-' {
        return prefixed(text, at, None);
    }
    let rest = text.get(at..).unwrap_or_default();
    if rest.starts_with(&['U', 'T', 'C']) {
        return prefixed(text, at + 3, Some("UTC"));
    }
    if rest.starts_with(&['U', 'T']) {
        return prefixed(text, at + 2, Some("UT"));
    }
    if rest.starts_with(&['G', 'M', 'T', '0']) {
        return Ok((region("GMT0"), at + 4));
    }
    if rest.starts_with(&['G', 'M', 'T']) {
        return prefixed(text, at + 3, Some("GMT"));
    }
    let longest_name = jiff::tz::db()
        .available()
        .map(|known| known.as_str().chars().count())
        .max()
        .unwrap_or(0);
    let spelled: String = rest.iter().take(longest_name).collect();
    let longest = jiff::tz::db()
        .available()
        .filter(|known| spelled.starts_with(known.as_str()))
        .max_by_key(|known| known.as_str().len());
    match longest {
        Some(known) => {
            let name = known.as_str();
            Ok((region(name), at + name.chars().count()))
        }
        None if first == 'Z' => Ok((Zone::UTC, at + 1)),
        None => Err(Miss::Soft),
    }
}

fn prefixed(text: &[char], at: usize, prefix: Option<&str>) -> Result<(Zone, usize), Miss> {
    let bare = || prefix.map_or(Zone::UTC, region);
    match text.get(at) {
        None | Some('0' | 'Z') => return Ok((bare(), at)),
        Some(_) => {}
    }
    let shape = OffsetShape {
        colon: true,
        minutes: true,
        seconds: true,
    };
    match offset(text, at, shape, "Z", OffsetReading::ZeroTextFirst) {
        Ok((0, end)) => Ok((bare(), end)),
        Ok((seconds, end)) => match i32::try_from(seconds) {
            Ok(seconds) if seconds.abs() <= MAX_OFFSET_SECONDS => Ok((Zone::Offset(seconds), end)),
            _ => Err(Miss::Soft),
        },
        Err(_) if prefix.is_none() => Err(Miss::Soft),
        Err(_) => Ok((bare(), at)),
    }
}

struct Resolver {
    fields: Vec<(Field, i64)>,
    date: Option<i64>,
    time: Option<i64>,
    excess_day: bool,
    epoch_day: Option<i64>,
    milli_of_second: Option<i64>,
}

fn range(field: Field) -> (i64, i64) {
    match field {
        Field::Era | Field::AmPm => (0, 1),
        Field::YearOfEra => (1, MAX_YEAR + 1),
        Field::Year | Field::WeekYear => (MIN_YEAR, MAX_YEAR),
        Field::DayOfYear => (1, 366),
        Field::Month => (1, 12),
        Field::Day => (1, 31),
        Field::ModifiedJulianDay => (
            MIN_DAYS + MODIFIED_JULIAN_EPOCH,
            MAX_DAYS + MODIFIED_JULIAN_EPOCH,
        ),
        Field::Quarter => (1, 4),
        Field::Week => (1, 53),
        Field::WeekOfMonth => (0, 6),
        Field::DayOfWeek | Field::LocalDayOfWeek => (1, 7),
        Field::AlignedWeekOfMonth => (1, 5),
        Field::ClockHourOfAmPm => (1, 12),
        Field::HourOfAmPm => (0, 11),
        Field::ClockHourOfDay => (1, 24),
        Field::Hour => (0, 23),
        Field::Minute | Field::Second => (0, 59),
        Field::NanoOfSecond => (0, NANOS_PER_SECOND - 1),
        Field::MilliOfDay => (0, NANOS_PER_DAY / 1_000_000 - 1),
        Field::NanoOfDay => (0, NANOS_PER_DAY - 1),
        Field::Amount(_) => (i64::MIN, i64::MAX),
    }
}

fn valid(field: Field, value: i64) -> Result<i64, PatternError> {
    let (low, high) = range(field);
    if (low..=high).contains(&value) {
        Ok(value)
    } else {
        Err(mistake(format!(
            "read {value} for the {}, which is not between {low} and {high}",
            field.name()
        )))
    }
}

fn conflict(field: Field, old: i64, new: i64) -> PatternError {
    mistake(format!(
        "read the {} {old}, which does not match the {new} the rest gives",
        field.name()
    ))
}

fn is_time_field(field: Field) -> bool {
    matches!(
        field,
        Field::AmPm
            | Field::ClockHourOfAmPm
            | Field::HourOfAmPm
            | Field::ClockHourOfDay
            | Field::Hour
            | Field::Minute
            | Field::Second
            | Field::NanoOfSecond
            | Field::MilliOfDay
            | Field::NanoOfDay
    )
}

fn local_day_of_week(iso: i64) -> i64 {
    iso % 7 + 1
}

fn week_start_offset(day: i64, local_day_of_week: i64) -> i64 {
    let week_start = (day - local_day_of_week).rem_euclid(7);
    if week_start + 1 > 1 {
        7 - week_start
    } else {
        -week_start
    }
}

fn week_number(offset: i64, day: i64) -> i64 {
    (7 + offset + (day - 1)).div_euclid(7)
}

impl Resolver {
    fn get(&self, field: Field) -> Option<i64> {
        self.fields
            .iter()
            .find(|(present, _)| *present == field)
            .map(|(_, value)| *value)
    }

    fn has(&self, field: Field) -> bool {
        self.get(field).is_some()
    }

    fn take(&mut self, field: Field) -> Option<i64> {
        let index = self
            .fields
            .iter()
            .position(|(present, _)| *present == field)?;
        Some(self.fields.remove(index).1)
    }

    fn take_valid(&mut self, field: Field) -> Result<i64, PatternError> {
        let value = self.take(field).unwrap_or(0);
        valid(field, value)
    }

    fn put(&mut self, field: Field, value: i64) -> Result<(), PatternError> {
        match self
            .fields
            .iter_mut()
            .find(|(present, _)| *present == field)
        {
            Some((_, old)) if *old != value => Err(conflict(field, *old, value)),
            Some(_) => Ok(()),
            None => {
                self.fields.push((field, value));
                Ok(())
            }
        }
    }

    fn set_date(&mut self, days: i64) -> Result<(), PatternError> {
        if !(MIN_DAYS..=MAX_DAYS).contains(&days) {
            return Err(mistake("read a date out of the supported range"));
        }
        match self.date {
            Some(old) if old != days => Err(mistake("read two dates that do not match")),
            _ => {
                self.date = Some(days);
                Ok(())
            }
        }
    }

    fn resolve(&mut self) -> Result<(), PatternError> {
        self.date_fields()?;
        self.time_fields()?;
        let mut changed = false;
        'outer: for _ in 0..50 {
            for field in [
                Field::ModifiedJulianDay,
                Field::LocalDayOfWeek,
                Field::WeekOfMonth,
                Field::Week,
                Field::WeekYear,
            ] {
                if !self.has(field) {
                    continue;
                }
                if let Some(days) = self.other_field(field)? {
                    match self.epoch_day {
                        Some(old) if old != days => {
                            return Err(mistake("read two dates that do not match"));
                        }
                        _ => self.epoch_day = Some(days),
                    }
                    changed = true;
                    continue 'outer;
                }
                if !self.has(field) {
                    changed = true;
                    continue 'outer;
                }
            }
            break;
        }
        if changed {
            self.date_fields()?;
            self.time_fields()?;
        }
        self.time_lenient()?;
        self.cross_check()?;
        if self.excess_day
            && let (Some(date), Some(_)) = (self.date, self.time)
        {
            self.date = None;
            self.set_date(date + 1)?;
        }
        Ok(())
    }

    fn date_fields(&mut self) -> Result<(), PatternError> {
        if let Some(days) = self.epoch_day.take() {
            return self.set_date(days);
        }
        if let Some(year_of_era) = self.take(Field::YearOfEra) {
            valid(Field::YearOfEra, year_of_era)?;
            let year = match self.take(Field::Era) {
                None => match self.get(Field::Year) {
                    Some(year) if year <= 0 => 1 - year_of_era,
                    _ => year_of_era,
                },
                Some(1) => year_of_era,
                Some(0) => 1 - year_of_era,
                Some(era) => return Err(mistake(format!("read the era {era}"))),
            };
            self.put(Field::Year, year)?;
        } else if let Some(era) = self.get(Field::Era) {
            valid(Field::Era, era)?;
        }
        if !self.has(Field::Year) {
            return Ok(());
        }
        if self.has(Field::Month) {
            if self.has(Field::Day) {
                let year = self.take_valid(Field::Year)?;
                let month = self.take_valid(Field::Month)? as u32;
                let day = self.take_valid(Field::Day)? as u32;
                let day = day.min(days_in_month(year, month));
                return self.set_date(days_from_civil(year, month, day));
            }
            if self.has(Field::AlignedWeekOfMonth) && self.has(Field::DayOfWeek) {
                let year = self.take_valid(Field::Year)?;
                let month = self.take_valid(Field::Month)? as u32;
                let week = self.take_valid(Field::AlignedWeekOfMonth)?;
                let wanted = self.take_valid(Field::DayOfWeek)?;
                let start = days_from_civil(year, month, 1) + (week - 1) * 7;
                let ahead = (wanted - i64::from(day_of_week(start))).rem_euclid(7);
                return self.set_date(start + ahead);
            }
        }
        if self.has(Field::DayOfYear) {
            let year = self.take_valid(Field::Year)?;
            let day = self.take_valid(Field::DayOfYear)?;
            if day > i64::from(days_in_year(year)) {
                return Err(mistake(format!(
                    "read day {day} of the year {year}, which has fewer days"
                )));
            }
            return self.set_date(days_from_civil(year, 1, 1) + day - 1);
        }
        Ok(())
    }

    fn other_field(&mut self, field: Field) -> Result<Option<i64>, PatternError> {
        if field != Field::ModifiedJulianDay
            && let Some(value) = self.get(field)
            && i32::try_from(value).is_err()
        {
            return Err(mistake(format!(
                "read {value} for the {}, which is too large",
                field.name()
            )));
        }
        match field {
            Field::ModifiedJulianDay => {
                let value = self.take_valid(field)?;
                return Ok(Some(value - MODIFIED_JULIAN_EPOCH));
            }
            Field::LocalDayOfWeek => {
                let local = self.take_valid(field)?;
                let iso = (6 + local - 1).rem_euclid(7) + 1;
                self.fields
                    .retain(|(present, _)| *present != Field::DayOfWeek);
                self.fields.push((Field::DayOfWeek, iso));
                return Ok(None);
            }
            _ => {}
        }
        let Some(iso) = self.get(Field::DayOfWeek) else {
            return Ok(None);
        };
        let local = local_day_of_week(valid(Field::DayOfWeek, iso)?);
        if let Some(year) = self.get(Field::Year) {
            let year = valid(Field::Year, year)?;
            if field != Field::WeekOfMonth {
                return Ok(None);
            }
            let Some(month) = self.get(Field::Month) else {
                return Ok(None);
            };
            let month = valid(Field::Month, month)? as u32;
            let first = days_from_civil(year, month, 1);
            let week = valid(field, self.get(field).unwrap_or(0))?;
            let first_local = sunday_index(first) + 1;
            let first_week = week_number(week_start_offset(1, first_local), 1);
            let days = first + (week - first_week) * 7 + (local - first_local);
            for used in [field, Field::Year, Field::Month, Field::DayOfWeek] {
                self.take(used);
            }
            return Ok(Some(days));
        }
        if !matches!(field, Field::Week | Field::WeekYear)
            || !self.has(Field::Week)
            || !self.has(Field::WeekYear)
        {
            return Ok(None);
        }
        let year = valid(Field::WeekYear, self.get(Field::WeekYear).unwrap_or(0))?;
        let week = valid(Field::Week, self.get(Field::Week).unwrap_or(0))?;
        let first = days_from_civil(year, 1, 1);
        let offset = week_start_offset(1, sunday_index(first) + 1);
        let last_week = week_number(offset, i64::from(days_in_year(year)) + 1);
        if week >= last_week {
            return Err(mistake(format!(
                "read week {week} of the week-based year {year}, which has {} weeks",
                last_week - 1
            )));
        }
        let days = first - offset + (local - 1) + (week - 1) * 7;
        for used in [Field::WeekYear, Field::Week, Field::DayOfWeek] {
            self.take(used);
        }
        Ok(Some(days))
    }

    fn time_fields(&mut self) -> Result<(), PatternError> {
        if let Some(clock) = self.take(Field::ClockHourOfDay) {
            if clock != 0 {
                valid(Field::ClockHourOfDay, clock)?;
            }
            self.put(Field::Hour, if clock == 24 { 0 } else { clock })?;
        }
        if let Some(clock) = self.take(Field::ClockHourOfAmPm) {
            if clock != 0 {
                valid(Field::ClockHourOfAmPm, clock)?;
            }
            self.put(Field::HourOfAmPm, if clock == 12 { 0 } else { clock })?;
        }
        if self.has(Field::AmPm) && self.has(Field::HourOfAmPm) {
            let half = self.take_valid(Field::AmPm)?;
            let hour = self.take_valid(Field::HourOfAmPm)?;
            self.put(Field::Hour, half * 12 + hour)?;
        }
        if let Some(nanos) = self.take(Field::NanoOfDay) {
            let nanos = valid(Field::NanoOfDay, nanos)?;
            self.put(Field::Hour, nanos / (3600 * NANOS_PER_SECOND))?;
            self.put(Field::Minute, nanos / (60 * NANOS_PER_SECOND) % 60)?;
            self.put(Field::Second, nanos / NANOS_PER_SECOND % 60)?;
            self.put(Field::NanoOfSecond, nanos % NANOS_PER_SECOND)?;
        }
        if let Some(millis) = self.take(Field::MilliOfDay) {
            let millis = valid(Field::MilliOfDay, millis)?;
            let seconds = millis / 1000;
            self.put(Field::Hour, seconds / 3600)?;
            self.put(Field::Minute, seconds / 60 % 60)?;
            self.put(Field::Second, seconds % 60)?;
            match self.milli_of_second {
                Some(old) if old != millis % 1000 => {
                    return Err(mistake("read two milliseconds that do not match"));
                }
                _ => self.milli_of_second = Some(millis % 1000),
            }
        }
        if let Some(nanos) = self.get(Field::NanoOfSecond) {
            valid(Field::NanoOfSecond, nanos)?;
            if let Some(millis) = self.milli_of_second.take() {
                let merged = millis * 1_000_000 + nanos % 1_000_000;
                self.fields
                    .retain(|(present, _)| *present != Field::NanoOfSecond);
                if merged != nanos {
                    return Err(conflict(Field::NanoOfSecond, nanos, merged));
                }
                self.fields.push((Field::NanoOfSecond, merged));
            }
        }
        if self.has(Field::Hour)
            && self.has(Field::Minute)
            && self.has(Field::Second)
            && self.has(Field::NanoOfSecond)
        {
            let parts = [
                Field::Hour,
                Field::Minute,
                Field::Second,
                Field::NanoOfSecond,
            ]
            .map(|field| self.take(field).unwrap_or(0));
            self.set_time(parts)?;
        }
        Ok(())
    }

    fn set_time(&mut self, [hour, minute, second, nanos]: [i64; 4]) -> Result<(), PatternError> {
        let minute = valid(Field::Minute, minute)?;
        let nanos = valid(Field::NanoOfSecond, nanos)?;
        let (time, excess) = if hour == 24 && minute == 0 && second == 0 && nanos == 0 {
            (0, true)
        } else {
            let hour = valid(Field::Hour, hour)?;
            let second = valid(Field::Second, second)?;
            (
                ((hour * 60 + minute) * 60 + second) * NANOS_PER_SECOND + nanos,
                false,
            )
        };
        match self.time {
            Some(old) if old != time => Err(mistake("read two times that do not match")),
            _ => {
                self.time = Some(time);
                self.excess_day |= excess;
                Ok(())
            }
        }
    }

    fn time_lenient(&mut self) -> Result<(), PatternError> {
        if self.time.is_none() {
            if let Some(millis) = self.milli_of_second.take() {
                self.fields
                    .retain(|(present, _)| *present != Field::NanoOfSecond);
                self.fields.push((Field::NanoOfSecond, millis * 1_000_000));
            }
            if let Some(half) = self.get(Field::AmPm)
                && !self
                    .fields
                    .iter()
                    .any(|(field, _)| is_time_field(*field) && *field != Field::AmPm)
            {
                let half = valid(Field::AmPm, half)?;
                self.take(Field::AmPm);
                self.set_time([half * 12 + 6, 0, 0, 0])?;
            }
            if let Some(hour) = self.get(Field::Hour) {
                let minute = self.get(Field::Minute);
                let second = self.get(Field::Second);
                let nanos = self.get(Field::NanoOfSecond);
                if (minute.is_none() && (second.is_some() || nanos.is_some()))
                    || (minute.is_some() && second.is_none() && nanos.is_some())
                {
                    return Ok(());
                }
                for field in [
                    Field::Hour,
                    Field::Minute,
                    Field::Second,
                    Field::NanoOfSecond,
                ] {
                    self.take(field);
                }
                self.set_time([
                    hour,
                    minute.unwrap_or(0),
                    second.unwrap_or(0),
                    nanos.unwrap_or(0),
                ])?;
            }
        }
        for (field, value) in &self.fields {
            if is_time_field(*field) {
                valid(*field, *value)?;
            }
        }
        Ok(())
    }

    fn cross_check(&mut self) -> Result<(), PatternError> {
        let (date, time) = (self.date, self.time);
        let mut failure = None;
        self.fields.retain(|(field, value)| {
            let (days, nanos) = if is_time_field(*field) {
                (None, time)
            } else {
                (date, None)
            };
            if days.is_none() && nanos.is_none() {
                return true;
            }
            match instant_field(*field, days, nanos) {
                Some(derived) if derived != *value => {
                    failure.get_or_insert(conflict(*field, *value, derived));
                    true
                }
                Some(_) => false,
                None => true,
            }
        });
        if let (Some(millis), Some(time)) = (self.milli_of_second, time)
            && millis != time % NANOS_PER_SECOND / 1_000_000
        {
            failure.get_or_insert(mistake("read a millisecond that does not match the time"));
        }
        failure.map_or(Ok(()), Err)
    }
}
