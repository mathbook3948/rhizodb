//! The list functions of the `coll` namespace, such as `coll.sort` and `coll.zip`.

use std::sync::Arc;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::storage::ReadTransaction;

use super::build::STEPPED_ITEMS;
use super::compare::equals;
use super::compare::order;
use super::datum::Datum;
use super::datum::ListBuilder;
use super::datum::Measured;
use super::eval::Env;
use super::functions::Function;
use super::keys::KeySet;

/// A function of the `coll` namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CollFunction {
    Distinct,
    Flatten,
    HasAllOf,
    HasAnyOf,
    HasNoneOf,
    IndexOf,
    Insert,
    Max,
    Min,
    Remove,
    Sort,
    Zip,
}

type List = Arc<Measured<Vec<Datum>>>;

const STEP: u32 = STEPPED_ITEMS as u32;

impl<T: ReadTransaction> Env<'_, T> {
    /// Applies `function` to `args`, whose types the call already admitted, the first a list
    /// that is not null.
    pub(crate) fn call_coll(
        &self,
        function: CollFunction,
        args: Vec<Datum>,
    ) -> Result<Datum, Error> {
        let mut args = args.into_iter();
        let Some(Datum::List(list)) = args.next() else {
            return Ok(Datum::Null);
        };
        let second = args.next();
        let third = args.next();
        if second.as_ref().is_some_and(Datum::is_null) {
            return Ok(Datum::Null);
        }
        match function {
            CollFunction::Distinct => self.distinct_items(&list),
            CollFunction::Flatten => match second {
                Some(Datum::Integer(depth)) if depth < 0 => Err(Error::new(
                    ErrorKind::InvalidArgumentValue,
                    format!("coll.flatten() needs a depth of zero or more, not {depth}"),
                )),
                Some(Datum::Integer(depth)) => self.flattened(&list, depth),
                _ => self.flattened(&list, 1),
            },
            CollFunction::HasAllOf | CollFunction::HasAnyOf | CollFunction::HasNoneOf => {
                let Some(Datum::List(wanted)) = second else {
                    return Ok(Datum::Null);
                };
                self.overlap(function, &list, &wanted)
            }
            CollFunction::IndexOf => {
                let wanted = second.unwrap_or(Datum::Null);
                for (chunk, items) in list.chunks(STEPPED_ITEMS).enumerate() {
                    if let Some(at) = items
                        .iter()
                        .position(|item| equals(item, &wanted) == Some(true))
                    {
                        return Ok(position(chunk * STEPPED_ITEMS + at));
                    }
                    if self.stops(STEP) {
                        return self.stopped();
                    }
                }
                Ok(Datum::Integer(-1))
            }
            CollFunction::Insert => {
                let Some(Datum::Integer(index)) = second else {
                    return Ok(Datum::Null);
                };
                let at = within(function, index, list.len() + 1)?;
                let mut items = Vec::with_capacity(list.len() + 1);
                self.pour(&mut items, list[..at].iter().cloned())?;
                items.push(third.unwrap_or(Datum::Null));
                self.pour(&mut items, list[at..].iter().cloned())?;
                self.limits.list(items)
            }
            CollFunction::Remove => {
                let Some(Datum::Integer(index)) = second else {
                    return Ok(Datum::Null);
                };
                let at = within(function, index, list.len())?;
                let mut items = Vec::with_capacity(list.len().saturating_sub(1));
                self.pour(
                    &mut items,
                    list.iter()
                        .enumerate()
                        .filter(|(position, _)| *position != at)
                        .map(|(_, item)| item.clone()),
                )?;
                Ok(Datum::list(items))
            }
            CollFunction::Max | CollFunction::Min => {
                let mut best: Option<&Datum> = None;
                for items in list.chunks(STEPPED_ITEMS) {
                    for item in items.iter().filter(|item| !item.is_null()) {
                        let beats = best.is_none_or(|best| {
                            let ordering = order(best, item);
                            match function {
                                CollFunction::Max => ordering.is_le(),
                                _ => ordering.is_gt(),
                            }
                        });
                        if beats {
                            best = Some(item);
                        }
                    }
                    if self.stops(STEP) {
                        return self.stopped();
                    }
                }
                Ok(best.cloned().unwrap_or(Datum::Null))
            }
            CollFunction::Sort => {
                let mut positions: Vec<usize> = (0..list.len()).collect();
                self.now
                    .stop
                    .sort_by(self.ticks(), &mut positions, |a, b| {
                        order(&list[*a], &list[*b]).then(a.cmp(b))
                    })?;
                let mut items = Vec::with_capacity(list.len());
                self.pour(&mut items, positions.into_iter().map(|at| list[at].clone()))?;
                Ok(Datum::list(items))
            }
            CollFunction::Zip => {
                let mut lists = vec![list];
                for value in second.into_iter().chain(third).chain(args) {
                    match value {
                        Datum::List(items) => lists.push(items),
                        _ => return Ok(Datum::Null),
                    }
                }
                self.zipped(&lists)
            }
        }
    }

    fn distinct_items(&self, list: &List) -> Result<Datum, Error> {
        let mut seen = KeySet::default();
        let mut items = Vec::new();
        for chunk in list.chunks(STEPPED_ITEMS) {
            items.extend(
                chunk
                    .iter()
                    .filter(|item| seen.insert(std::slice::from_ref(*item)))
                    .cloned(),
            );
            if self.stops(STEP) {
                return self.stopped();
            }
        }
        Ok(Datum::list(items))
    }

    fn flattened(&self, list: &List, depth: i64) -> Result<Datum, Error> {
        let mut items = Vec::new();
        let mut since = 0;
        self.flatten_into(&mut items, &mut since, list, depth)?;
        self.limits.list(items)
    }

    fn flatten_into(
        &self,
        out: &mut Vec<Datum>,
        since: &mut usize,
        list: &[Datum],
        depth: i64,
    ) -> Result<(), Error> {
        for item in list {
            match item {
                Datum::List(inner) if depth > 0 => {
                    self.flatten_into(out, since, inner, depth - 1)?;
                }
                other => out.push(other.clone()),
            }
            *since += 1;
            if *since >= STEPPED_ITEMS {
                *since = 0;
                if self.stops(STEP) {
                    return self.stopped();
                }
            }
        }
        Ok(())
    }

    fn overlap(
        &self,
        function: CollFunction,
        list: &[Datum],
        wanted: &[Datum],
    ) -> Result<Datum, Error> {
        let mut unknown = false;
        for item in wanted {
            let mut found = Some(false);
            for chunk in list.chunks(STEPPED_ITEMS) {
                for candidate in chunk {
                    match equals(item, candidate) {
                        Some(true) => found = Some(true),
                        None => found = None,
                        Some(false) => continue,
                    }
                    if found == Some(true) {
                        break;
                    }
                }
                if self.stops(u32::try_from(chunk.len()).unwrap_or(u32::MAX)) {
                    return self.stopped();
                }
                if found == Some(true) {
                    break;
                }
            }
            match (function, found) {
                (CollFunction::HasAllOf, Some(false)) => return Ok(Datum::Boolean(false)),
                (CollFunction::HasAnyOf, Some(true)) => return Ok(Datum::Boolean(true)),
                (CollFunction::HasNoneOf, Some(true)) => return Ok(Datum::Boolean(false)),
                (_, None) => unknown = true,
                _ => {}
            }
        }
        Ok(if unknown {
            Datum::Null
        } else {
            Datum::Boolean(function != CollFunction::HasAnyOf)
        })
    }

    fn zipped(&self, lists: &[List]) -> Result<Datum, Error> {
        let longest = lists.iter().map(|list| list.len()).max().unwrap_or(0);
        let mut rows = ListBuilder::new(self.limits);
        for start in (0..longest).step_by(STEPPED_ITEMS) {
            for at in start..(start + STEPPED_ITEMS).min(longest) {
                rows.push(Datum::list(
                    lists
                        .iter()
                        .map(|list| list.get(at).cloned().unwrap_or(Datum::Null))
                        .collect(),
                ))?;
            }
            if self.stops(STEP) {
                return self.stopped();
            }
        }
        Ok(rows.finish())
    }
}

fn position(at: usize) -> Datum {
    Datum::Integer(i64::try_from(at).unwrap_or(i64::MAX))
}

fn within(function: CollFunction, index: i64, bound: usize) -> Result<usize, Error> {
    let name = Function::Coll(function).name();
    usize::try_from(index)
        .ok()
        .filter(|at| *at < bound)
        .ok_or_else(|| {
            let message = match bound {
                0 => format!("{name}() cannot take an index of an empty list"),
                _ => format!(
                    "{name}() needs an index from 0 to {}, not {index}",
                    bound - 1
                ),
            };
            Error::new(ErrorKind::InvalidArgumentValue, message)
        })
}
