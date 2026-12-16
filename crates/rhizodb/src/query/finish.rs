use std::cell::Cell;
use std::collections::VecDeque;

use crate::error::Error;
use crate::graph::PropertyKey;
use crate::graph::Token;
use crate::storage::ReadTransaction;

use super::datum::Datum;
use super::eval::Env;
use super::eval::Row;
use super::eval::set;
use super::exec::Found;
use super::exec::Outputs;
use super::matcher::EachMatch;
use super::matcher::LastHops;
use super::matcher::Matches;
use super::matcher::Sink;
use super::matcher::WholeHops;
use super::plan::Expr;
use super::plan::Items;
use super::plan::MatchClause;
use super::plan::ReadClause;
use super::plan::Slot;
use super::rows::Rows;
use super::stop::stopped;

pub(crate) type Finishing<'c> = (&'c MatchClause, &'c [(Expr, Slot)]);

enum Item<'p> {
    /// The value of a slot.
    Read(Slot),
    /// A property of the value of a slot, with the token of its key once looked up.
    Property {
        slot: Slot,
        key: &'p str,
        token: Cell<Option<Option<Token<PropertyKey>>>>,
    },
    /// Any other expression, evaluated in full.
    Evaluated(&'p Expr),
}

#[derive(Clone, Copy)]
enum Output {
    Item(usize),
    Row(Slot),
}

struct Projection<'p> {
    items: Vec<(Item<'p>, Slot)>,
    outputs: Vec<Output>,
    in_place: bool,
}

impl<'p> Projection<'p> {
    fn new(items: &'p [(Expr, Slot)], output: &[Slot]) -> Self {
        let written = |slot: Slot| items.iter().any(|(_, written)| *written == slot);
        let compiled: Vec<(Item<'p>, Slot)> = items
            .iter()
            .map(|(expr, slot)| {
                let item = match expr {
                    Expr::Slot(read) if !written(*read) => Item::Read(*read),
                    Expr::Property(base, key) => match base.as_ref() {
                        Expr::Slot(read) if !written(*read) => Item::Property {
                            slot: *read,
                            key,
                            token: Cell::new(None),
                        },
                        _ => Item::Evaluated(expr),
                    },
                    _ => Item::Evaluated(expr),
                };
                (item, *slot)
            })
            .collect();
        let in_place = compiled
            .iter()
            .any(|(item, _)| matches!(item, Item::Evaluated(_)));
        let outputs = output
            .iter()
            .map(
                |slot| match compiled.iter().rposition(|(_, written)| written == slot) {
                    Some(at) => Output::Item(at),
                    None => Output::Row(*slot),
                },
            )
            .collect();
        Self {
            items: compiled,
            outputs,
            in_place,
        }
    }
}

impl<'e, T: ReadTransaction> Env<'e, T> {
    /// The values of `output` in each row that `clauses` give from `rows`, when they are the
    /// last two of a pipeline: a match that seeks its start, and a plain projection without
    /// `DISTINCT`, `ORDER BY`, `SKIP`, `LIMIT`, or a filter. Each match is projected as it is
    /// found, without copying the matched row. Gives `rows` back when the clauses have another
    /// form, when a scan or a split across threads reads the match better, or when the run
    /// fails with an error that applying the clauses in turn might raise differently.
    pub(crate) fn finish_match(
        &self,
        clauses: &[ReadClause],
        rows: Rows,
        output: &[Slot],
    ) -> Result<Outputs, Error> {
        let Some((found, items)) = self.finished_by_match(clauses)? else {
            return Ok(Err(rows));
        };
        let held = self.held.get();
        let projection = Projection::new(items, output);
        let mut scratch = Row::new();
        let mut computed = Vec::with_capacity(items.len());
        let mut outputs = Rows::new();
        let filter = Cell::new(None);
        let mut each = EachMatch::new(|matched: &Row| {
            if let Some(filter) = filter.get()
                && !self.predicate(filter, matched)?
            {
                return Ok(());
            }
            let values = self.project_match(&projection, matched, &mut scratch, &mut computed)?;
            self.hold(&values)?;
            outputs.push(values);
            Ok(())
        });
        let ran = self.walk(&rows).try_for_each(|row| {
            let mut row = row?.clone();
            match self.search(found, &mut row)? {
                Found::Search {
                    mut matches,
                    filter: filtered,
                } => {
                    filter.set(filtered);
                    matches.each(self, &mut each)
                }
                Found::One(Some(row)) => each.row(&row).map(drop),
                Found::One(None) | Found::Done => Ok(()),
            }
        });
        match ran {
            Ok(()) => Ok(Ok(outputs)),
            Err(error) if stopped(&error) => Err(error),
            Err(_) => {
                self.held.set(held);
                Ok(Err(rows))
            }
        }
    }

    /// The match and the items of the plain projection that end `clauses`, when
    /// [`Env::finish_match`] projects each match of them as it is found.
    pub(crate) fn finished_by_match<'c>(
        &self,
        clauses: &'c [ReadClause],
    ) -> Result<Option<Finishing<'c>>, Error> {
        let [ReadClause::Match(found), ReadClause::Project(projection)] = clauses else {
            return Ok(None);
        };
        let Items::Plain(items) = &projection.items else {
            return Ok(None);
        };
        if found.optional
            || projection.distinct
            || !projection.order_by.is_empty()
            || projection.skip.is_some()
            || projection.limit.is_some()
            || projection.filter.is_some()
            || !self.streams()
            || self.morsel.is_some()
        {
            return Ok(None);
        }
        let seeks = match (&found.by_id, found.patterns.first()) {
            (Some(_), _) => true,
            (None, Some(part)) => self.seek_possible(part)?,
            (None, None) => false,
        };
        if !seeks || self.node_scan(found)?.is_some() {
            return Ok(None);
        }
        Ok(Some((found, items)))
    }

    #[inline(always)]
    fn search<'q>(&self, found: &'q MatchClause, row: &mut Row) -> Result<Found<'q>, Error> {
        Ok(match self.match_by_id(found, row)? {
            Some(found) => found,
            None => Found::Search {
                matches: self.matches(&found.patterns, std::mem::take(row)),
                filter: found.filter.as_ref(),
            },
        })
    }

    #[inline(always)]
    fn project_match(
        &self,
        projection: &Projection<'_>,
        matched: &Row,
        scratch: &mut Row,
        computed: &mut Vec<Datum>,
    ) -> Result<Vec<Datum>, Error> {
        #[cfg(test)]
        super::stream::projected();
        if projection.in_place {
            scratch.clone_from(matched);
            for (item, slot) in &projection.items {
                let value = self.item(item, scratch)?;
                set(scratch, *slot, value);
            }
            return Ok(projection
                .outputs
                .iter()
                .map(|output| {
                    let slot = match output {
                        Output::Item(at) => projection.items[*at].1,
                        Output::Row(slot) => *slot,
                    };
                    scratch.get(slot).cloned().unwrap_or(Datum::Null)
                })
                .collect());
        }
        computed.clear();
        for (item, _) in &projection.items {
            computed.push(self.item(item, matched)?);
        }
        let mut values = Vec::with_capacity(projection.outputs.len());
        for output in &projection.outputs {
            values.push(match output {
                Output::Item(at) => computed[*at].clone(),
                Output::Row(slot) => matched.get(*slot).cloned().unwrap_or(Datum::Null),
            });
        }
        Ok(values)
    }

    fn item(&self, item: &Item<'_>, row: &Row) -> Result<Datum, Error> {
        let value = |slot: &Slot| row.get(*slot).unwrap_or(&Datum::Null);
        match item {
            Item::Read(slot) => Ok(value(slot).clone()),
            Item::Property { slot, key, token } => match value(slot) {
                element @ (Datum::Node(_) | Datum::Relationship(_)) => {
                    let token = match token.get() {
                        Some(token) => token,
                        None => {
                            let looked_up = self.property_key(key)?;
                            token.set(Some(looked_up));
                            looked_up
                        }
                    };
                    Ok(self
                        .element_property_by(element, token)?
                        .unwrap_or(Datum::Null))
                }
                other => self.property(other, key),
            },
            Item::Evaluated(expr) => self.eval(expr, row),
        }
    }
}

/// The values of the outputs of a plain projection in each match of a match clause from each of
/// its input rows, which [`Finished::next`] gives one at a time. Each match is projected as it
/// is found, without copying the matched row, and the matches of a last hop are tested and
/// projected together. [`Env::finish_match`] passes matches straight to its outputs instead,
/// since it takes every one.
pub(crate) struct Finished<'q, I> {
    found: &'q MatchClause,
    projection: Projection<'q>,
    rows: I,
    matches: Option<(Matches<'q>, Option<&'q Expr>)>,
    ready: VecDeque<Row>,
    scratch: Row,
    hop: Row,
    computed: Vec<Datum>,
}

impl<'q, I: Iterator<Item = Row>> Finished<'q, I> {
    pub(crate) fn new(
        found: &'q MatchClause,
        items: &'q [(Expr, Slot)],
        output: &[Slot],
        rows: I,
    ) -> Self {
        Self {
            found,
            projection: Projection::new(items, output),
            rows,
            matches: None,
            ready: VecDeque::new(),
            scratch: Row::new(),
            hop: Row::new(),
            computed: Vec::with_capacity(items.len()),
        }
    }

    /// The output values of the next match, or `None` once every input row's matches are given.
    pub(crate) fn next<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
    ) -> Result<Option<Row>, Error> {
        loop {
            if let Some(values) = self.ready.pop_front() {
                return Ok(Some(values));
            }
            let mut collect = Collect {
                env,
                projection: &self.projection,
                ready: &mut self.ready,
                scratch: &mut self.scratch,
                computed: &mut self.computed,
                filter: None,
                hop: &mut self.hop,
            };
            if let Some((matches, filter)) = &mut self.matches {
                collect.filter = *filter;
                let more = matches.drive(env, &mut collect)?;
                if !more {
                    self.matches = None;
                }
                continue;
            }
            let Some(mut row) = self.rows.next() else {
                return Ok(None);
            };
            env.step()?;
            match env.search(self.found, &mut row)? {
                Found::Search { matches, filter } => self.matches = Some((matches, filter)),
                Found::One(Some(row)) => {
                    collect.row(&row)?;
                }
                Found::One(None) | Found::Done => {}
            }
        }
    }
}

struct Collect<'a, 'q, 'e, T: ReadTransaction> {
    env: &'a Env<'e, T>,
    projection: &'a Projection<'q>,
    ready: &'a mut VecDeque<Row>,
    scratch: &'a mut Row,
    computed: &'a mut Vec<Datum>,
    filter: Option<&'q Expr>,
    hop: &'a mut Row,
}

impl<T: ReadTransaction> Collect<'_, '_, '_, T> {
    fn keep(&mut self, matched: &Row) -> Result<(), Error> {
        if let Some(filter) = self.filter
            && !self.env.predicate(filter, matched)?
        {
            return Ok(());
        }
        let values =
            self.env
                .project_match(self.projection, matched, self.scratch, self.computed)?;
        self.ready.push_back(values);
        Ok(())
    }
}

impl<T: ReadTransaction> Sink for Collect<'_, '_, '_, T> {
    fn row(&mut self, row: &Row) -> Result<bool, Error> {
        self.keep(row)?;
        Ok(self.ready.is_empty())
    }

    fn whole(&mut self) -> Option<&mut dyn WholeHops> {
        Some(self)
    }
}

impl<T: ReadTransaction> WholeHops for Collect<'_, '_, '_, T> {
    fn take(&mut self, hops: LastHops<'_>) -> Result<bool, Error> {
        let mut hop = std::mem::take(self.hop);
        let kept = hops.each(&mut hop, |matched| self.keep(matched));
        *self.hop = hop;
        kept?;
        Ok(self.ready.is_empty())
    }
}
