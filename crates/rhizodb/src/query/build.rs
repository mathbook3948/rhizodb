use std::convert::identity;
use std::sync::Arc;

use crate::error::Error;
use crate::gql::ast::BinaryOp;
use crate::storage::ReadTransaction;

use super::compare::equals;
use super::datum::Datum;
use super::datum::Measure;
use super::datum::Measured;
use super::eval::Env;
use super::members::SOUGHT_ITEMS;
use super::members::Table;
use super::operators::binary;
use super::operators::number_text;
use super::operators::slice_range;
use super::string::COPIED_BYTES;
use super::string::StringValue;

/// The items a list builder copies between two looks at whether the query must stop. A list
/// shorter than this is built in one go.
pub(crate) const STEPPED_ITEMS: usize = 4096;

/// The bytes a string builder copies or reads between two looks at whether the query must stop.
pub(crate) const STEPPED_BYTES: usize = 1 << 18;

const STEP: u32 = STEPPED_ITEMS as u32;

/// Whether `op` on `lhs` and `rhs` builds or reads a list or string long enough that
/// [`Env::built`] must look at whether the query must stop while it works.
#[inline]
pub(crate) fn built_in_steps(op: BinaryOp, lhs: &Datum, rhs: &Datum) -> bool {
    if !matches!(op, BinaryOp::Add | BinaryOp::Concat | BinaryOp::In) {
        return false;
    }
    match (op, lhs, rhs) {
        (BinaryOp::In, _, Datum::List(items)) => items.len() >= SOUGHT_ITEMS,
        (BinaryOp::Add | BinaryOp::Concat, Datum::List(a), Datum::List(b)) => {
            a.len().saturating_add(b.len()) >= STEPPED_ITEMS
        }
        (BinaryOp::Add, Datum::List(items), other) | (BinaryOp::Add, other, Datum::List(items)) => {
            !other.is_null() && items.len() >= STEPPED_ITEMS
        }
        (BinaryOp::Add | BinaryOp::Concat, Datum::LongString(text), other)
        | (BinaryOp::Add | BinaryOp::Concat, other, Datum::LongString(text)) => {
            let other = match other {
                Datum::Integer(_) | Datum::Float(_) if op == BinaryOp::Add => 0,
                other => match other.text() {
                    Some(other) => other.len(),
                    None => return false,
                },
            };
            text.len().saturating_add(other) >= STEPPED_BYTES
        }
        _ => false,
    }
}

type List = Arc<Measured<Vec<Datum>>>;

impl<T: ReadTransaction> Env<'_, T> {
    /// What [`binary`] gives for `op` on `lhs` and `rhs`, for the operands
    /// [`built_in_steps`] picks, looking at whether the query must stop as it goes.
    #[inline(never)]
    pub(crate) fn built(&self, op: BinaryOp, lhs: Datum, rhs: Datum) -> Result<Datum, Error> {
        match (op, lhs, rhs) {
            (BinaryOp::In, needle, Datum::List(items)) => self.membership(&needle, &items),
            (_, Datum::List(mut a), Datum::List(b)) => {
                self.measured(&a)?;
                self.measured(&b)?;
                let measure = self.limits.with_items(&a, &b)?;
                if let Some(items) = Arc::get_mut(&mut a) {
                    self.poured_list(items, b)?;
                    items.remember(measure);
                    return Ok(Datum::List(a));
                }
                let mut items = self.unshared(a, b.len())?;
                self.poured_list(&mut items, b)?;
                Ok(Datum::measured_list(items, measure))
            }
            (_, Datum::List(mut a), b) => {
                self.measured(&a)?;
                let measure = self.limits.with_item(&a, &b)?;
                if let Some(items) = Arc::get_mut(&mut a) {
                    items.push(b);
                    items.remember(measure);
                    return Ok(Datum::List(a));
                }
                let mut items = self.unshared(a, 1)?;
                items.push(b);
                Ok(Datum::measured_list(items, measure))
            }
            (_, a, Datum::List(b)) => {
                self.measured(&b)?;
                let measure = self.limits.with_item(&b, &a)?;
                let mut items = Vec::with_capacity(b.len().saturating_add(1));
                items.push(a);
                self.poured_list(&mut items, b)?;
                Ok(Datum::measured_list(items, measure))
            }
            (op, lhs, rhs) => match (lhs.into_text(), rhs.into_text()) {
                (Ok(a), Ok(b)) => self.joined(a, &b),
                (Ok(a), Err(b @ (Datum::Integer(_) | Datum::Float(_)))) => {
                    self.joined(a, &number_text(&b))
                }
                (Err(a @ (Datum::Integer(_) | Datum::Float(_))), Ok(b)) => {
                    self.joined(StringValue::from(number_text(&a)), &b)
                }
                (lhs, rhs) => binary(
                    self.limits,
                    op,
                    lhs.map_or_else(identity, Datum::from),
                    rhs.map_or_else(identity, Datum::from),
                ),
            },
        }
    }

    /// The items of `items` from `from` to `to`, as a slice gives them.
    #[inline(never)]
    pub(crate) fn sliced_list(
        &self,
        items: &[Datum],
        from: Option<&Datum>,
        to: Option<&Datum>,
    ) -> Result<Datum, Error> {
        let Some(range) = slice_range(items.len(), from, to)? else {
            return Ok(Datum::Null);
        };
        let mut kept = Vec::with_capacity(range.len());
        self.pour(&mut kept, items[range].iter().cloned())?;
        Ok(Datum::list(kept))
    }

    /// Appends `items` to `out`.
    pub(crate) fn pour(
        &self,
        out: &mut Vec<Datum>,
        mut items: impl Iterator<Item = Datum>,
    ) -> Result<(), Error> {
        loop {
            let before = out.len();
            out.extend(items.by_ref().take(STEPPED_ITEMS));
            if out.len() - before < STEPPED_ITEMS {
                return Ok(());
            }
            if self.stops(STEP) {
                return self.stopped();
            }
        }
    }

    fn joined(&self, a: StringValue, b: &str) -> Result<Datum, Error> {
        self.limits.check_bytes(a.len().saturating_add(b.len()))?;
        let joined = match a.into_growable() {
            Ok(mut a) => {
                self.write(&mut a, b)?;
                a
            }
            Err(a) => {
                let mut joined = String::with_capacity(a.len().saturating_add(b.len()));
                self.write(&mut joined, &a)?;
                self.write(&mut joined, b)?;
                joined
            }
        };
        Ok(Datum::string(joined))
    }

    /// The bytes `start..end` of `text`, which is `text` itself when that is all of it.
    pub(crate) fn part(&self, text: StringValue, start: usize, end: usize) -> Result<Datum, Error> {
        if start == 0 && end == text.len() {
            return Ok(Datum::from(text));
        }
        if end - start <= COPIED_BYTES {
            return Ok(Datum::String(text[start..end].to_owned()));
        }
        let mut part = String::new();
        self.write(&mut part, &text[start..end])?;
        Ok(Datum::string(part))
    }

    /// Appends `text` to `out`.
    pub(crate) fn write(&self, out: &mut String, text: &str) -> Result<(), Error> {
        if text.len() <= STEPPED_BYTES {
            out.push_str(text);
            return Ok(());
        }
        out.reserve(text.len());
        let mut at = 0;
        while text.len() - at > STEPPED_BYTES {
            let end = boundary_before(text, at + STEPPED_BYTES);
            out.push_str(&text[at..end]);
            at = end;
            if self.stops(STEP) {
                return self.stopped();
            }
        }
        out.push_str(&text[at..]);
        Ok(())
    }

    /// Where the character `chars` characters into `text` starts, or the end of `text` when it
    /// holds no more than `chars` characters.
    pub(crate) fn char_offset(&self, text: &str, chars: usize) -> Result<usize, Error> {
        let mut counted = 0;
        let mut at = 0;
        while at < text.len() {
            let end = boundary_before(text, at.saturating_add(STEPPED_BYTES).min(text.len()));
            let piece = &text[at..end];
            let left = chars - counted;
            if let Some((offset, _)) = piece.char_indices().nth(left) {
                return Ok(at + offset);
            }
            counted += piece.chars().count();
            at = end;
            if at < text.len() && self.stops(STEP) {
                return self.stopped();
            }
        }
        Ok(text.len())
    }

    /// How many characters `text` holds.
    pub(crate) fn char_count(&self, text: &str) -> Result<usize, Error> {
        let mut counted = 0;
        let mut at = 0;
        while at < text.len() {
            let end = boundary_before(text, at.saturating_add(STEPPED_BYTES).min(text.len()));
            counted += text[at..end].chars().count();
            at = end;
            if at < text.len() && self.stops(STEP) {
                return self.stopped();
            }
        }
        Ok(counted)
    }

    /// `items` in the opposite order.
    pub(crate) fn reversed_list(&self, mut items: List) -> Result<Datum, Error> {
        if items.len() <= STEPPED_ITEMS {
            Arc::make_mut(&mut items).reverse();
            return Ok(Datum::List(items));
        }
        let Some(list) = Arc::get_mut(&mut items) else {
            let mut reversed = Vec::with_capacity(items.len());
            self.pour(&mut reversed, items.iter().rev().cloned())?;
            return Ok(Datum::list(reversed));
        };
        let last = list.len().saturating_sub(1);
        for start in (0..list.len() / 2).step_by(STEPPED_ITEMS) {
            for at in start..(start + STEPPED_ITEMS).min(list.len() / 2) {
                list.swap(at, last - at);
            }
            if self.stops(STEP) {
                return self.stopped();
            }
        }
        Ok(Datum::List(items))
    }

    /// The characters of `text` in the opposite order.
    pub(crate) fn reversed_text(&self, text: &str) -> Result<String, Error> {
        let mut reversed = String::with_capacity(text.len());
        let mut end = text.len();
        while end > 0 {
            let start = boundary_before(text, end.saturating_sub(STEPPED_BYTES));
            reversed.extend(text[start..end].chars().rev());
            end = start;
            if end > 0 && self.stops(STEP) {
                return self.stopped();
            }
        }
        Ok(reversed)
    }

    /// `text` in upper case when `upper`, and otherwise in lower case.
    pub(crate) fn cased(&self, text: &str, upper: bool) -> Result<String, Error> {
        if text.len() <= STEPPED_BYTES {
            return Ok(if upper {
                text.to_uppercase()
            } else {
                text.to_lowercase()
            });
        }
        let mut cased = String::with_capacity(text.len());
        let mut sigma = None;
        let mut at = 0;
        while text.len() - at > STEPPED_BYTES {
            let mut end = boundary_before(text, at + STEPPED_BYTES);
            if !upper {
                let bytes = text.as_bytes();
                let has_sigma = *sigma.get_or_insert_with(|| text.contains('Σ'));
                while has_sigma && end < text.len() && !(firm(bytes[end - 1]) && firm(bytes[end])) {
                    end += 1;
                }
                end = boundary_before(text, end);
            }
            let piece = &text[at..end];
            cased.push_str(&if upper {
                piece.to_uppercase()
            } else {
                piece.to_lowercase()
            });
            at = end;
            if self.stops(STEP) {
                return self.stopped();
            }
        }
        let piece = &text[at..];
        cased.push_str(&if upper {
            piece.to_uppercase()
        } else {
            piece.to_lowercase()
        });
        Ok(cased)
    }

    /// Where `text` starts and ends once the characters `strip` picks are taken off its start
    /// when `start` and off its end when `end`.
    pub(crate) fn trimmed(
        &self,
        text: &str,
        start: bool,
        end: bool,
        strip: impl Fn(char) -> bool,
    ) -> Result<(usize, usize), Error> {
        if text.len() <= STEPPED_BYTES {
            let from = match start {
                true => text.len() - text.trim_start_matches(&strip).len(),
                false => 0,
            };
            let to = match end {
                true => from + text[from..].trim_end_matches(&strip).len(),
                false => text.len(),
            };
            return Ok((from, to));
        }
        let mut from = 0;
        if start {
            for (count, (at, char)) in text.char_indices().enumerate() {
                if !strip(char) {
                    break;
                }
                from = at + char.len_utf8();
                if count % STEPPED_ITEMS == STEPPED_ITEMS - 1 && self.stops(STEP) {
                    return self.stopped();
                }
            }
        }
        let mut to = text.len();
        if end {
            for (count, (at, char)) in text[from..].char_indices().rev().enumerate() {
                if !strip(char) {
                    break;
                }
                to = from + at;
                if count % STEPPED_ITEMS == STEPPED_ITEMS - 1 && self.stops(STEP) {
                    return self.stopped();
                }
            }
        }
        Ok((from, to))
    }

    /// How many times `from` occurs in `text`, as [`str::matches`] finds it.
    pub(crate) fn occurrences(&self, text: &str, from: &str) -> Result<usize, Error> {
        if text.len() <= STEPPED_BYTES {
            return Ok(text.matches(from).count());
        }
        let mut count = 0;
        for _ in text.matches(from) {
            count += 1;
            if count % STEPPED_ITEMS == 0 && self.stops(STEP) {
                return self.stopped();
            }
        }
        Ok(count)
    }

    /// `text` with each occurrence of `from` replaced by `to`, as [`str::replace`] gives it.
    pub(crate) fn replaced(&self, text: &str, from: &str, to: &str) -> Result<String, Error> {
        if text.len() <= STEPPED_BYTES {
            return Ok(text.replace(from, to));
        }
        let mut out = String::new();
        let mut last = 0;
        for (count, (at, _)) in text.match_indices(from).enumerate() {
            self.write(&mut out, &text[last..at])?;
            out.push_str(to);
            last = at + from.len();
            if count % STEPPED_ITEMS == STEPPED_ITEMS - 1 && self.stops(STEP) {
                return self.stopped();
            }
        }
        self.write(&mut out, &text[last..])?;
        Ok(out)
    }

    fn membership(&self, needle: &Datum, items: &Measured<Vec<Datum>>) -> Result<Datum, Error> {
        let keyed = !matches!(needle, Datum::Null | Datum::List(_) | Datum::Map(_));
        if keyed && let Some(table) = self.sought(items)? {
            return Ok(table.holds(needle, items));
        }
        let mut unknown = false;
        let mut tried = 0;
        for chunk in items.chunks(STEPPED_ITEMS) {
            tried += chunk.len();
            if chunk.iter().any(|item| match equals(needle, item) {
                Some(true) => true,
                None => {
                    unknown = true;
                    false
                }
                Some(false) => false,
            }) {
                if keyed {
                    items.sought().tried(tried);
                }
                return Ok(Datum::Boolean(true));
            }
            if self.stops(chunk.len() as u32) {
                return self.stopped();
            }
        }
        if keyed {
            items.sought().tried(tried);
        }
        Ok(if unknown {
            Datum::Null
        } else {
            Datum::Boolean(false)
        })
    }

    fn sought<'l>(&self, items: &'l Measured<Vec<Datum>>) -> Result<Option<&'l Table>, Error> {
        let sought = items.sought();
        if let Some(table) = sought.table() {
            return Ok(Some(table));
        }
        if !sought.due(items.len()) {
            return Ok(None);
        }
        let Some(bytes) = Table::bytes(items.len()) else {
            return Ok(None);
        };
        if self.fits(bytes).is_err() {
            return Ok(None);
        }
        let mut table = Table::new(bytes);
        for start in (0..items.len()).step_by(STEPPED_ITEMS) {
            let end = items.len().min(start + STEPPED_ITEMS);
            table.add(items, start..end);
            if self.stops((end - start) as u32) {
                return self.stopped();
            }
        }
        table.count();
        Ok(Some(sought.keep(table)))
    }

    fn measured(&self, list: &Measured<Vec<Datum>>) -> Result<(), Error> {
        if list.is_measured() {
            return Ok(());
        }
        let mut total = Measure::of_items(&[])?;
        for chunk in list.chunks(STEPPED_ITEMS) {
            total = total.then(Measure::of_items(chunk)?);
            if self.stops(STEP) {
                return self.stopped();
            }
        }
        list.learn(total);
        Ok(())
    }

    fn unshared(&self, list: List, more: usize) -> Result<Vec<Datum>, Error> {
        match Arc::try_unwrap(list) {
            Ok(list) => Ok(list.into_inner()),
            Err(list) => {
                let mut items = Vec::with_capacity(list.len().saturating_add(more));
                self.pour(&mut items, list.iter().cloned())?;
                Ok(items)
            }
        }
    }

    fn poured_list(&self, out: &mut Vec<Datum>, list: List) -> Result<(), Error> {
        out.reserve(list.len());
        match Arc::try_unwrap(list) {
            Ok(list) => self.pour(out, list.into_inner().into_iter()),
            Err(list) => self.pour(out, list.iter().cloned()),
        }
    }
}

// ast-grep-ignore
// Whether `byte` ends the context a final sigma looks at: an ASCII character that is not case-ignorable. Lowering the text on each side of a cut with such a byte on both sides gives what lowering them together does.
fn firm(byte: u8) -> bool {
    byte.is_ascii() && !matches!(byte, b'\'' | b'.' | b':' | b'^' | b'`')
}

/// The last character boundary of `text` at or before `at`.
pub(crate) fn boundary_before(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

#[cfg(test)]
#[path = "build.test.rs"]
mod tests;
