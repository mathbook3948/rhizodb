use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::ast::SortDirection;
use crate::query::budget::row_bytes;
use crate::query::budget::rows_bytes;
use crate::query::datum::Datum;
use crate::query::datum::Holder;
use crate::query::datum::heap_bytes;
use crate::query::eval::Check;
use crate::query::eval::Env;
use crate::query::eval::Row;
use crate::query::eval::set;
use crate::query::keys::KeySet;
use crate::query::packed::Packed;
use crate::query::plan::Expr;
use crate::query::plan::Items;
use crate::query::plan::Projection;
use crate::query::rows::Rows;
use crate::storage::ReadTransaction;

use super::rank;

impl<'e, T: ReadTransaction> Env<'e, T> {
    pub(super) fn project(&self, projection: &Projection, rows: Rows) -> Result<Rows, Error> {
        let rows = match &projection.items {
            Items::Plain(items) if !projection.distinct && projection.order_by.is_empty() => {
                let mut rows = rows;
                let mut changed = 0isize;
                for row in self.walk(&mut rows) {
                    let row = row?;
                    for (expr, slot) in items {
                        let value = self.eval(expr, row)?;
                        let before = row
                            .get(*slot)
                            .map_or(0, |held| heap_bytes(held, Holder::Row));
                        changed = changed
                            .saturating_add_unsigned(heap_bytes(&value, Holder::Row))
                            .saturating_sub_unsigned(before);
                        set(row, *slot, value);
                    }
                }
                let (skip, limit) = self.window(projection)?;
                let (rows, dropped) = self.page_counted(projection, rows, skip, limit)?;
                self.changed
                    .set(Some(changed.saturating_sub_unsigned(dropped)));
                return Ok(rows);
            }
            Items::Plain(items) => {
                let mut rows = rows;
                for row in self.walk(&mut rows) {
                    let row = row?;
                    for (expr, slot) in items {
                        let value = self.eval(expr, row)?;
                        set(row, *slot, value);
                    }
                }
                rows
            }
            Items::Aggregate {
                keys,
                aggregates,
                finals,
            } => self.aggregate(rows, keys, aggregates, finals)?,
        };
        let rows = self.arrange(projection, rows);
        self.changed.set(None);
        rows
    }

    pub(crate) fn arrange(&self, projection: &Projection, mut rows: Rows) -> Result<Rows, Error> {
        if projection.distinct {
            let mut seen = KeySet::default();
            let mut kept = Rows::new();
            for row in self.walk(rows) {
                let row = row?;
                let outputs = projection
                    .outputs
                    .iter()
                    .map(|slot| row.get(*slot).cloned().unwrap_or(Datum::Null))
                    .collect::<Vec<_>>();
                if seen.insert(&outputs) {
                    self.hold(&outputs)?;
                    kept.push(row);
                }
            }
            rows = kept;
        }
        let (skip, limit) = self.window(projection)?;
        if !projection.order_by.is_empty() {
            let kept = limit.map(|limit| skip.saturating_add(limit));
            rows = self.sort(rows, &projection.order_by, kept)?;
        }
        self.page(projection, rows, skip, limit)
    }

    /// The rows of a projection from its sorted `rows`, past the first `skip` and up to
    /// `limit` of them, that its `WHERE` keeps.
    pub(crate) fn page(
        &self,
        projection: &Projection,
        rows: Rows,
        skip: usize,
        limit: Option<usize>,
    ) -> Result<Rows, Error> {
        self.page_counted(projection, rows, skip, limit)
            .map(|(rows, _)| rows)
    }

    fn page_counted(
        &self,
        projection: &Projection,
        mut rows: Rows,
        skip: usize,
        limit: Option<usize>,
    ) -> Result<(Rows, usize), Error> {
        let mut dropped = 0usize;
        if skip > 0 {
            let at = skip.min(rows.len());
            let kept = rows.split_off(at);
            dropped = rows_bytes(&rows);
            rows = kept;
        }
        if let Some(limit) = limit
            && limit < rows.len()
        {
            dropped = dropped.saturating_add(rows_bytes(&rows[limit..]));
            rows.truncate(limit);
        }
        if let Some(filter) = &projection.filter {
            let mut kept = Rows::new();
            for row in self.walk(rows) {
                let row = row?;
                if self.predicate(filter, &row)? {
                    kept.push(row);
                } else {
                    dropped = dropped.saturating_add(row_bytes(&row, Holder::Row));
                }
            }
            rows = kept;
        }
        Ok((rows, dropped))
    }

    pub(crate) fn check_closed(&self, closed: &[Expr]) -> Result<(), Error> {
        if closed.is_empty() {
            return Ok(());
        }
        let check = Check::default();
        let checker = Env {
            check: Some(&check),
            ..Env::new(
                self.tx,
                self.slots,
                self.parameters,
                self.now,
                self.graveyard,
                self.patterns,
                self.tokens,
                self.limits,
            )
        };
        let row = vec![Datum::Null; self.slots];
        for expr in closed {
            if let Err(error) = checker.discarded(expr, &row) {
                return Err(match error.kind() {
                    ErrorKind::TypeMismatch => error.with_kind(ErrorKind::InvalidArgumentType),
                    _ => error,
                });
            }
        }
        Ok(())
    }

    /// The `SKIP` and `LIMIT` of a projection, which read no row.
    pub(crate) fn window(&self, projection: &Projection) -> Result<(usize, Option<usize>), Error> {
        let count = |expr: &Expr, clause| match expr {
            Expr::Constant(_) | Expr::Parameter(_) => self.count(expr, &Vec::new(), clause),
            _ => self.count(expr, &vec![Datum::Null; self.slots], clause),
        };
        let skip = match &projection.skip {
            Some(skip) => count(skip, "SKIP")?,
            None => 0,
        };
        let limit = match &projection.limit {
            Some(limit) => Some(count(limit, "LIMIT")?),
            None => None,
        };
        Ok((skip, limit))
    }

    pub(crate) fn count(&self, expr: &Expr, row: &Row, clause: &str) -> Result<usize, Error> {
        match self.eval(expr, row)? {
            Datum::Integer(value) if value < 0 => Err(Error::new(
                ErrorKind::NegativeIntegerArgument,
                format!("{clause} cannot be negative"),
            )),
            Datum::Integer(value) => Ok(usize::try_from(value).unwrap_or(usize::MAX)),
            other => Err(Error::new(
                ErrorKind::InvalidArgumentType,
                format!("{clause} needs an integer, not {}", other.type_phrase()),
            )),
        }
    }

    fn sort(
        &self,
        rows: Rows,
        order_by: &[(Expr, SortDirection)],
        kept: Option<usize>,
    ) -> Result<Rows, Error> {
        let mut keys = Packed::default();
        let mut row_keys = Vec::with_capacity(order_by.len());
        for row in self.walk(&rows) {
            let row = row?;
            for (expr, _) in order_by {
                row_keys.push(match expr {
                    Expr::Slot(_) => Datum::Null,
                    _ => self.eval(expr, row)?,
                });
            }
            self.hold(&row_keys)?;
            keys.push(row_keys.drain(..));
        }
        let mut rows = rows;
        let mut order: Vec<usize> = (0..rows.len()).collect();
        let compare = |a: &usize, b: &usize| {
            rank(
                order_by,
                (keys.row(*a), &rows[*a], *a),
                (keys.row(*b), &rows[*b], *b),
            )
        };
        let stop = &self.now.stop;
        match kept {
            Some(0) => order.clear(),
            Some(kept) => {
                stop.select_by(self.ticks(), &mut order, kept, compare)?;
                order.truncate(kept);
            }
            None => {}
        }
        stop.sort_by(self.ticks(), &mut order, compare)?;
        let mut sorted = Rows::with_capacity(order.len());
        for at in self.walk(order) {
            sorted.push(std::mem::take(&mut rows[at?]));
        }
        Ok(sorted)
    }
}
