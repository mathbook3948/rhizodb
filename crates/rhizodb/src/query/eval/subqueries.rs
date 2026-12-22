use std::mem::size_of;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::ast::BinaryOp;
use crate::gql::ast::Quantifier;
use crate::query::budget::Tally;
use crate::query::build::built_in_steps;
use crate::query::datum::Datum;
use crate::query::datum::Holder;
use crate::query::datum::Limits;
use crate::query::datum::ListBuilder;
use crate::query::datum::heap_bytes;
use crate::query::operators::extended;
use crate::query::operators::list_operand;
use crate::query::operators::settle;
use crate::query::plan::Expr;
use crate::query::plan::ListComprehension;
use crate::query::plan::PatternQuery;
use crate::query::plan::Quantified;
use crate::query::plan::ReadClause;
use crate::query::plan::Reduce;
use crate::query::plan::SubqueryKind;
use crate::query::stream::Streamed;
use crate::query::taint::Taint;
use crate::storage::ReadTransaction;

use super::Env;
use super::Row;
use super::from_truth;
use super::set;

/// What a subquery keeps of the rows it gives: how many they are, the value of the one row a
/// `VALUE` subquery may give, and the list a `COLLECT` subquery builds, whose items count
/// toward what the query may hold while the subquery runs. A list that passes a limit is
/// dropped at that row, and its error waits for the rows to end, since a row still to come may
/// fail the subquery first.
pub(crate) struct Kept {
    count: usize,
    value: Datum,
    items: ListBuilder,
    tally: Tally,
    failed: Option<Error>,
}

impl Kept {
    fn new(limits: Limits) -> Self {
        Self {
            count: 0,
            value: Datum::Null,
            items: ListBuilder::new(limits),
            tally: Tally::default(),
            failed: None,
        }
    }

    fn keep<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        kind: SubqueryKind,
        mut row: Row,
    ) -> bool {
        self.count += 1;
        let slot = match kind {
            SubqueryKind::Collect(slot) if self.failed.is_none() => slot,
            SubqueryKind::Value(slot) if self.count == 1 => slot,
            _ => return self.failed.is_none(),
        };
        let value = row
            .get_mut(slot)
            .map_or(Datum::Null, |value| std::mem::replace(value, Datum::Null));
        if matches!(kind, SubqueryKind::Value(_)) {
            self.value = value;
            return true;
        }
        let bytes = size_of::<Datum>().saturating_add(heap_bytes(&value, Holder::Kept));
        let kept = self
            .items
            .push(value)
            .and_then(|()| self.tally.keep(env, bytes));
        if let Err(error) = kept {
            self.items = ListBuilder::new(env.limits);
            self.failed = Some(error);
        }
        self.failed.is_none()
    }
}

impl<T: ReadTransaction> Env<'_, T> {
    #[inline(never)]
    pub(super) fn comprehension(
        &self,
        comprehension: &ListComprehension,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (source, source_taint) = self.tracked(&comprehension.source, row)?;
        if source_taint.is_whole() {
            return Ok((Datum::Null, Taint::Whole));
        }
        let Some(items) = list_operand(source)? else {
            return Ok((Datum::Null, Taint::Clean));
        };
        let taints = source_taint.items();
        let mut local = row.clone();
        let mut values = ListBuilder::new(self.limits);
        let mut value_taints = Vec::new();
        let mut doubtful = false;
        for (item, taint) in items.into_iter().zip(taints) {
            if self.stops(1) {
                return self.stopped();
            }
            set(&mut local, comprehension.slot, item.clone());
            let kept = self.bound(comprehension.slot, taint, || {
                if let Some(filter) = &comprehension.filter {
                    let (keep, unsure) = self.condition(filter, &local)?;
                    doubtful |= unsure;
                    if unsure || keep != Some(true) {
                        return Ok(None);
                    }
                }
                match &comprehension.projection {
                    Some(projection) => self.tracked(projection, &local).map(Some),
                    None => Ok(Some((item, self.slot_taint(comprehension.slot)))),
                }
            })?;
            if let Some((value, taint)) = kept {
                values.push(value)?;
                if self.check.is_some() {
                    value_taints.push(taint);
                }
            }
        }
        let taint = if doubtful {
            Taint::Whole
        } else {
            Taint::list(value_taints)
        };
        Ok((values.finish(), taint))
    }

    #[inline(never)]
    pub(super) fn quantified(
        &self,
        quantified: &Quantified,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (source, source_taint) = self.tracked(&quantified.source, row)?;
        if source_taint.is_whole() {
            return Ok((Datum::Null, Taint::Whole));
        }
        let Some(items) = list_operand(source)? else {
            return Ok((Datum::Null, Taint::Clean));
        };
        let taints = source_taint.items();
        let mut local = row.clone();
        let mut trues = 0usize;
        let mut falses = 0usize;
        let mut nulls = 0usize;
        let mut doubtful = false;
        for (item, taint) in items.into_iter().zip(taints) {
            if self.stops(1) {
                return self.stopped();
            }
            set(&mut local, quantified.slot, item);
            let (truth, unsure) = self.bound(quantified.slot, taint, || {
                self.condition(&quantified.predicate, &local)
            })?;
            doubtful |= unsure;
            match truth {
                Some(true) => trues += 1,
                Some(false) => falses += 1,
                None => nulls += 1,
            }
        }
        let unknown = nulls > 0;
        let result = from_truth(match quantified.quantifier {
            Quantifier::All if falses > 0 => Some(false),
            Quantifier::All => (!unknown).then_some(true),
            Quantifier::Any if trues > 0 => Some(true),
            Quantifier::Any => (!unknown).then_some(false),
            Quantifier::None if trues > 0 => Some(false),
            Quantifier::None => (!unknown).then_some(true),
            Quantifier::Single if trues > 1 => Some(false),
            Quantifier::Single if unknown => None,
            Quantifier::Single => Some(trues == 1),
        });
        Ok((result, Taint::when(doubtful)))
    }

    #[inline(never)]
    pub(super) fn exists(&self, query: &PatternQuery, row: &Row) -> Result<(Datum, Taint), Error> {
        let mut found = false;
        self.match_query(query, row, &mut |_| {
            found = true;
            Ok(false)
        })?;
        Ok((Datum::Boolean(found), Taint::Clean))
    }

    #[inline(never)]
    pub(super) fn count_matches(
        &self,
        query: &PatternQuery,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let mut found = 0i64;
        self.match_query(query, row, &mut |_| {
            found += 1;
            Ok(true)
        })?;
        Ok((Datum::Integer(found), Taint::Clean))
    }

    #[inline(never)]
    pub(super) fn subquery(
        &self,
        kind: SubqueryKind,
        clauses: &[ReadClause],
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let mut kept = Kept::new(self.limits);
        self.subquery_rows(kind, clauses, row, &mut kept)?;
        Ok((self.subquery_value(kind, &mut kept)?, Taint::Clean))
    }

    /// Gives `kept` what the subquery `clauses` gives from `row`, as `kind` keeps it. It
    /// streams the rows where it can, and stops at the first row that settles the result when
    /// no later row could fail: any row of `EXISTS`, and the row that takes the list of
    /// `COLLECT` past a limit. Each nested subquery leaves this frame on the stack, so the work
    /// before and after the rows is kept out of it.
    #[inline(never)]
    pub(crate) fn subquery_rows(
        &self,
        kind: SubqueryKind,
        clauses: &[ReadClause],
        row: &Row,
        kept: &mut Kept,
    ) -> Result<(), Error> {
        let clauses: Vec<&ReadClause> = clauses.iter().collect();
        if self.streams()
            && !clauses
                .iter()
                .any(|clause| matches!(clause, ReadClause::CallSubquery(call) if call.table))
            && let Streamed::Done = self.each_row(
                &clauses,
                std::slice::from_ref(row),
                &mut |next, may_stop| {
                    let more = kept.keep(self, kind, next);
                    Ok(!(may_stop && (!more || matches!(kind, SubqueryKind::Exists))))
                },
            )?
        {
            return Ok(());
        }
        self.subquery_in_turn(kind, &clauses, row, kept)
    }

    /// [`Env::subquery_rows`] with each clause applied to every row in turn, which starts
    /// `kept` over.
    #[inline(never)]
    pub(crate) fn subquery_in_turn(
        &self,
        kind: SubqueryKind,
        clauses: &[&ReadClause],
        row: &Row,
        kept: &mut Kept,
    ) -> Result<(), Error> {
        *kept = Kept::new(self.limits);
        let rows = self.in_turn(clauses, crate::query::rows::Rows::one(row.clone()))?;
        let held = self.held.get();
        for next in rows {
            if !kept.keep(self, kind, next) {
                break;
            }
        }
        self.held.set(held);
        Ok(())
    }

    /// The value of a subquery of `kind` from what it `kept` of its rows, which it takes.
    #[inline(never)]
    pub(crate) fn subquery_value(
        &self,
        kind: SubqueryKind,
        kept: &mut Kept,
    ) -> Result<Datum, Error> {
        if let Some(error) = kept.failed.take() {
            return Err(error);
        }
        let count = kept.count;
        Ok(match kind {
            SubqueryKind::Exists => Datum::Boolean(count > 0),
            SubqueryKind::Count => Datum::Integer(i64::try_from(count).unwrap_or(i64::MAX)),
            SubqueryKind::Collect(_) => {
                std::mem::replace(&mut kept.items, ListBuilder::new(self.limits)).finish()
            }
            SubqueryKind::Value(_) if count > 1 => {
                return Err(Error::new(
                    ErrorKind::CardinalityViolation,
                    format!("a VALUE subquery returned {count} rows"),
                ));
            }
            SubqueryKind::Value(_) => std::mem::replace(&mut kept.value, Datum::Null),
        })
    }

    pub(super) fn reduce(&self, reduce: &Reduce, row: &Row) -> Result<(Datum, Taint), Error> {
        match &reduce.predicate {
            None => self.fold::<false>(reduce, None, row),
            Some(predicate) => self.fold::<true>(reduce, Some(predicate), row),
        }
    }

    #[inline(never)]
    fn fold<const CHECKS: bool>(
        &self,
        reduce: &Reduce,
        predicate: Option<&Expr>,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (mut accumulator, mut accumulator_taint) = self.tracked(&reduce.init, row)?;
        let (source, source_taint) = self.tracked(&reduce.source, row)?;
        if source_taint.is_whole() {
            return Ok((Datum::Null, Taint::Whole));
        }
        let Some(items) = list_operand(source)? else {
            return Ok((Datum::Null, Taint::Clean));
        };
        let extension = match &reduce.body {
            Expr::Binary(op @ (BinaryOp::Add | BinaryOp::Concat), lhs, rhs) => match **lhs {
                Expr::Slot(slot) if slot == reduce.accumulator => Some((*op, &**rhs)),
                _ => None,
            },
            _ => None,
        };
        let mut local = row.clone();
        let mut truths = Truths::default();
        for (item, taint) in items.into_iter().zip(source_taint.items()) {
            if self.stops(1) {
                return self.stopped();
            }
            set(&mut local, reduce.accumulator, accumulator);
            set(&mut local, reduce.slot, item);
            let item_taint = CHECKS.then(|| taint.clone());
            if let Some((op, rhs)) = extension {
                let (rhs, rhs_taint) =
                    self.bound(reduce.accumulator, accumulator_taint.clone(), || {
                        self.bound(reduce.slot, taint, || self.tracked(rhs, &local))
                    })?;
                let lhs = local
                    .get_mut(reduce.accumulator)
                    .map_or(Datum::Null, |value| std::mem::replace(value, Datum::Null));
                let result = self.extended_by(op, lhs, rhs);
                (accumulator, accumulator_taint) = self.tolerated(settle(
                    result,
                    accumulator_taint.is_whole() || rhs_taint.is_whole(),
                    Taint::when(accumulator_taint.is_tainted() || rhs_taint.is_tainted()),
                ))?;
            } else {
                (accumulator, accumulator_taint) =
                    self.bound(reduce.accumulator, accumulator_taint, || {
                        self.bound(reduce.slot, taint, || self.tracked(&reduce.body, &local))
                    })?;
            }
            if CHECKS && let Some(predicate) = predicate {
                set(&mut local, reduce.accumulator, accumulator);
                let (truth, unsure) =
                    self.bound(reduce.accumulator, accumulator_taint.clone(), || {
                        self.bound(reduce.slot, item_taint.unwrap_or_default(), || {
                            self.condition(predicate, &local)
                        })
                    })?;
                truths.count(truth, unsure);
                accumulator = local
                    .get_mut(reduce.accumulator)
                    .map_or(Datum::Null, |value| std::mem::replace(value, Datum::Null));
            }
        }
        if CHECKS {
            return Ok(truths.all());
        }
        Ok((accumulator, accumulator_taint))
    }

    #[inline(never)]
    fn extended_by(&self, op: BinaryOp, lhs: Datum, rhs: Datum) -> Result<Datum, Error> {
        if built_in_steps(op, &lhs, &rhs) {
            self.built(op, lhs, rhs)
        } else {
            extended(self.limits, op, lhs, rhs)
        }
    }

    #[inline(never)]
    pub(super) fn pattern_comprehension(
        &self,
        query: &PatternQuery,
        projection: &Expr,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let mut out = ListBuilder::new(self.limits);
        self.match_query(query, row, &mut |matched| {
            out.push(self.eval(projection, matched)?)?;
            Ok(true)
        })?;
        Ok((out.finish(), Taint::Clean))
    }
}

#[derive(Default)]
struct Truths {
    falses: bool,
    nulls: bool,
    doubtful: bool,
}

impl Truths {
    fn count(&mut self, truth: Option<bool>, unsure: bool) {
        self.doubtful |= unsure;
        match truth {
            Some(false) => self.falses = true,
            None => self.nulls = true,
            Some(true) => {}
        }
    }

    fn all(self) -> (Datum, Taint) {
        let truth = match self {
            Truths { falses: true, .. } => Some(false),
            Truths { nulls: true, .. } => None,
            _ => Some(true),
        };
        (from_truth(truth), Taint::when(self.doubtful))
    }
}
