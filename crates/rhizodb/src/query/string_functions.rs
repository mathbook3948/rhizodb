//! The string functions of the `string` namespace, such as `string.join`.

use regex_automata::Input;
use regex_automata::meta::Regex;
use regex_automata::util::captures::Captures;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::storage::ReadTransaction;

use super::build::STEPPED_BYTES;
use super::build::STEPPED_ITEMS;
use super::datum::Datum;
use super::eval::Env;
use super::functions::Function;
use super::functions::invalid_value;
use super::regex::Reach;

/// A function of the `string` namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum StringFunction {
    IndexOf,
    Join,
    RegexReplace,
}

const STEP: u32 = STEPPED_ITEMS as u32;

#[derive(Debug)]
enum Piece {
    Text(String),
    Group(usize),
}

impl<T: ReadTransaction> Env<'_, T> {
    /// Applies `function` to `args`, whose types the call already admitted, the first not null.
    pub(crate) fn call_string(
        &self,
        function: StringFunction,
        args: Vec<Datum>,
    ) -> Result<Datum, Error> {
        if args.iter().any(Datum::is_null) {
            return Ok(Datum::Null);
        }
        let called = Function::String(function);
        let mut args = args.into_iter();
        let first = args.next().unwrap_or(Datum::Null);
        let second = args.next().unwrap_or(Datum::Null);
        let Some(other) = second.text() else {
            return Err(invalid_value(called, &second));
        };
        match function {
            StringFunction::IndexOf => {
                let Some(text) = first.text() else {
                    return Err(invalid_value(called, &first));
                };
                match text.find(other) {
                    Some(at) => Ok(integer(self.char_count(&text[..at])?)),
                    None => Ok(Datum::Integer(-1)),
                }
            }
            StringFunction::Join => match first {
                Datum::List(items) => self.joined_items(called, &items, other),
                other => Err(invalid_value(called, &other)),
            },
            StringFunction::RegexReplace => {
                let third = args.next().unwrap_or(Datum::Null);
                let (Some(text), Some(replacement)) = (first.text(), third.text()) else {
                    let wrong = if first.text().is_none() {
                        &first
                    } else {
                        &third
                    };
                    return Err(invalid_value(called, wrong));
                };
                let replaced = self.patterns.with(other, Reach::Anywhere, |regex| {
                    self.regex_replaced(text, regex, replacement)
                })?;
                Ok(replaced.map_or(first, Datum::string))
            }
        }
    }

    fn joined_items(
        &self,
        called: Function,
        items: &[Datum],
        delimiter: &str,
    ) -> Result<Datum, Error> {
        let mut out = String::new();
        for (count, item) in items.iter().enumerate() {
            let Some(text) = item.text() else {
                return Err(invalid_value(called, item));
            };
            if count > 0 {
                self.write(&mut out, delimiter)?;
            }
            self.write(&mut out, text)?;
            self.limits.check_bytes(out.len())?;
            if count % STEPPED_ITEMS == STEPPED_ITEMS - 1 && self.stops(STEP) {
                return self.stopped();
            }
        }
        Ok(Datum::string(out))
    }

    fn regex_replaced(
        &self,
        text: &str,
        regex: &Regex,
        replacement: &str,
    ) -> Result<Option<String>, Error> {
        let mut groups = regex.create_captures();
        let mut from = 0;
        let mut pieces = None;
        let mut out = String::new();
        let mut last = 0;
        while from <= text.len() {
            regex.search_captures(&Input::new(text).span(from..text.len()), &mut groups);
            let Some(whole) = groups.get_match() else {
                break;
            };
            let pieces = match &pieces {
                Some(pieces) => pieces,
                None => pieces.insert(parsed(replacement, regex)?),
            };
            self.write(&mut out, &text[last..whole.start()])?;
            self.expand(&mut out, pieces, &groups, text)?;
            last = whole.end();
            self.limits.check_bytes(out.len())?;
            let searched = (text.len() - from) / STEPPED_BYTES;
            from = match text[whole.end()..].chars().next() {
                _ if !whole.is_empty() => whole.end(),
                Some(next) => whole.end() + next.len_utf8(),
                None => text.len() + 1,
            };
            if self.stops(
                u32::try_from(searched)
                    .unwrap_or(u32::MAX)
                    .saturating_add(1),
            ) {
                return self.stopped();
            }
        }
        if pieces.is_none() {
            return Ok(None);
        }
        self.write(&mut out, &text[last..])?;
        self.limits.check_bytes(out.len())?;
        Ok(Some(out))
    }
    fn expand(
        &self,
        out: &mut String,
        pieces: &[Piece],
        groups: &Captures,
        text: &str,
    ) -> Result<(), Error> {
        for piece in pieces {
            match piece {
                Piece::Text(literal) => self.write(out, literal)?,
                Piece::Group(index) => {
                    if let Some(span) = groups.get_group(*index) {
                        self.write(out, &text[span.range()])?;
                    }
                }
            }
        }
        Ok(())
    }
}

fn integer(value: usize) -> Datum {
    Datum::Integer(i64::try_from(value).unwrap_or(i64::MAX))
}

fn parsed(replacement: &str, regex: &Regex) -> Result<Vec<Piece>, Error> {
    let info = regex.group_info();
    let groups = regex.captures_len();
    let mut pieces = Vec::new();
    let mut literal = String::new();
    let mut chars = replacement.chars().peekable();
    while let Some(char) = chars.next() {
        match char {
            '\\' => match chars.next() {
                Some(escaped) => literal.push(escaped),
                None => return Err(bad_replacement(replacement, "it ends in a lone `\\`")),
            },
            '$' => {
                let index = match chars.peek().copied() {
                    Some('{') => {
                        chars.next();
                        let mut name = String::new();
                        loop {
                            match chars.next() {
                                Some('}') => break,
                                Some(char) if char.is_ascii_alphanumeric() => name.push(char),
                                _ => {
                                    return Err(bad_replacement(
                                        replacement,
                                        "a `${` group name is not closed by `}`",
                                    ));
                                }
                            }
                        }
                        if !name.starts_with(|char: char| char.is_ascii_alphabetic()) {
                            return Err(bad_replacement(
                                replacement,
                                "a group name must start with a letter",
                            ));
                        }
                        info.to_index(regex_automata::PatternID::ZERO, &name)
                            .ok_or_else(|| {
                                bad_replacement(replacement, format!("no group is named {name}"))
                            })?
                    }
                    Some(digit) if digit.is_ascii_digit() => {
                        chars.next();
                        let mut index = digit as usize - '0' as usize;
                        if index >= groups {
                            return Err(bad_replacement(
                                replacement,
                                format!("the pattern has no group {index}"),
                            ));
                        }
                        while let Some(next) = chars.peek().and_then(|char| char.to_digit(10)) {
                            let longer = index * 10 + next as usize;
                            if longer >= groups {
                                break;
                            }
                            index = longer;
                            chars.next();
                        }
                        index
                    }
                    _ => {
                        return Err(bad_replacement(
                            replacement,
                            "a `$` must be followed by a group number or `{name}`",
                        ));
                    }
                };
                if !literal.is_empty() {
                    pieces.push(Piece::Text(std::mem::take(&mut literal)));
                }
                pieces.push(Piece::Group(index));
            }
            other => literal.push(other),
        }
    }
    if !literal.is_empty() {
        pieces.push(Piece::Text(literal));
    }
    Ok(pieces)
}

fn bad_replacement(replacement: &str, reason: impl std::fmt::Display) -> Error {
    Error::new(
        ErrorKind::InvalidArgumentValue,
        format!(
            "{}() cannot use the replacement {replacement:?}: {reason}",
            Function::String(StringFunction::RegexReplace).name()
        ),
    )
}
