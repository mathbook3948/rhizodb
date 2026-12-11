use std::mem::replace;
use std::mem::size_of;

use crate::error::Error;
use crate::graph::NodeId;
use crate::storage::ReadTransaction;

use super::datum::Datum;
use super::datum::Holder;
use super::datum::heap_bytes;
use super::eval::Env;
use super::eval::Row;
use super::eval::set;
use super::plan::Expr;
use super::plan::ReadClause;
use super::plan::Slot;
use super::rows::Rows;
use super::seek;
use super::stop::stopped;

/// The rows that an `UNWIND` and the ID lookups right after it give, kept as the slots they set
/// instead of as whole rows: per row given, the input row it extends, then the item and the node
/// each lookup found.
pub(crate) struct Lookups {
    slots: Vec<Slot>,
    sources: Vec<usize>,
    values: Vec<Datum>,
}

impl Lookups {
    pub(crate) fn len(&self) -> usize {
        self.sources.len()
    }

    /// The slots of the nodes the lookups found, each holding a node that was live when it was
    /// looked up.
    pub(crate) fn nodes(&self) -> &[Slot] {
        &self.slots[1..]
    }

    /// The index of the input row that the `at`th row given extends.
    pub(crate) fn source(&self, at: usize) -> usize {
        self.sources[at]
    }

    /// Moves into `row`, a copy of the `at`th row's input row, the values of the slots that row
    /// sets, leaving nulls in their place.
    pub(crate) fn fill(&mut self, at: usize, row: &mut Row) {
        let width = self.slots.len();
        for (slot, value) in self
            .slots
            .iter()
            .zip(&mut self.values[at * width..][..width])
        {
            set(row, *slot, replace(value, Datum::Null));
        }
    }

    /// The rows given, each a copy of its input row of `rows` with its slots set, counted as
    /// [`Env::hold`] counts each row a clause gives.
    pub(crate) fn into_rows<T: ReadTransaction>(
        mut self,
        env: &Env<'_, T>,
        rows: &[Row],
    ) -> Result<Rows, Error> {
        let mut out = Vec::with_capacity(self.len());
        for at in 0..self.len() {
            let mut row = rows[self.source(at)].clone();
            self.fill(at, &mut row);
            env.hold(&row)?;
            out.push(row);
        }
        Ok(out.into())
    }
}

/// A match that is an ID lookup alone: `value` gives the ID of the node it binds in `node`.
pub(crate) struct IdLookup<'c> {
    value: &'c Expr,
    node: Slot,
}

/// The matches at the start of `clauses` that are ID lookups alone: a match, not optional, of
/// one node pattern with no labels or properties, whose condition is only the equality of the
/// node's ID that the lookup serves.
pub(crate) fn id_lookups<'c>(
    clauses: impl IntoIterator<Item = &'c ReadClause>,
) -> Vec<IdLookup<'c>> {
    clauses
        .into_iter()
        .map_while(|clause| match clause {
            ReadClause::Match(found) if !found.optional => {
                let by_id = found.by_id.as_deref()?;
                let node = by_id.lone_node()?;
                by_id.clause.filter.is_none().then_some(IdLookup {
                    value: &by_id.value,
                    node,
                })
            }
            _ => None,
        })
        .collect()
}

impl<T: ReadTransaction> Env<'_, T> {
    /// What `UNWIND expr AS slot` and then `lookups`, which [`id_lookups`] gave, give from
    /// `rows`, with each item and each lookup counted as a step of work. `None` when a lookup
    /// must search after all, because its value fails, and on any error but a stop, so the
    /// clauses apply in turn instead and raise their errors in their own order.
    pub(crate) fn unwind_lookups(
        &self,
        expr: &Expr,
        slot: Slot,
        lookups: &[IdLookup<'_>],
        rows: &[Row],
    ) -> Result<Option<Lookups>, Error> {
        let held = self.held.get();
        let found = self.look_up(expr, slot, lookups, rows);
        self.held.set(held);
        match found {
            Ok(found) => Ok(found),
            Err(error) if stopped(&error) => Err(error),
            Err(_) => Ok(None),
        }
    }

    fn look_up(
        &self,
        expr: &Expr,
        slot: Slot,
        lookups: &[IdLookup<'_>],
        rows: &[Row],
    ) -> Result<Option<Lookups>, Error> {
        let mut slots = vec![slot];
        slots.extend(lookups.iter().map(|lookup| lookup.node));
        let steps = u32::try_from(slots.len()).unwrap_or(u32::MAX);
        let width_bytes = size_of::<usize>() + slots.len() * size_of::<Datum>();
        let mut found = Lookups {
            slots,
            sources: Vec::new(),
            values: Vec::new(),
        };
        for (source, row) in self.walk(rows).enumerate() {
            let row = row?;
            let Some(items) = self.unwinding(expr, row)? else {
                continue;
            };
            let mut scratch = row.clone();
            'items: for item in items {
                if self.stops(steps) {
                    return self.stopped();
                }
                set(&mut scratch, slot, item);
                for lookup in lookups {
                    let Ok(value) = self.eval(lookup.value, &scratch) else {
                        return Ok(None);
                    };
                    let Some(id) = seek::id(&value).map(NodeId) else {
                        continue 'items;
                    };
                    if self.with_labels(id, |_| ())?.is_none() {
                        continue 'items;
                    }
                    set(&mut scratch, lookup.node, Datum::Node(id));
                }
                let item = scratch.get(slot).unwrap_or(&Datum::Null);
                self.charge(width_bytes + heap_bytes(item, Holder::Row))?;
                found.sources.push(source);
                for slot in &found.slots {
                    let value = scratch
                        .get_mut(*slot)
                        .map(|value| replace(value, Datum::Null));
                    found.values.push(value.unwrap_or(Datum::Null));
                }
            }
        }
        Ok(Some(found))
    }
}

#[cfg(test)]
#[path = "lookup.test.rs"]
mod tests;
