use crate::error::Error;
use crate::error::ErrorKind;
use crate::procedure::Accepts;
use crate::procedure::Procedure;
use crate::procedure::ValueType;
use crate::query::budget::rows_bytes;
use crate::query::datum::Datum;
use crate::query::datum::Paced;
use crate::query::datum::dismantle;
use crate::query::datum::from_parameter_until;
use crate::query::eval::Env;
use crate::query::eval::Row;
use crate::query::eval::set;
use crate::query::plan::CallClause;
use crate::query::plan::CallSubquery;
use crate::query::plan::Callee;
use crate::query::plan::Expr;
use crate::query::plan::Pipeline;
use crate::query::plan::Program;
use crate::query::plan::ReadClause;
use crate::query::rows::Rows;
use crate::query::shape::Shape;
use crate::query::shape::admits;
use crate::query::shape::procedure_parameter;
use crate::storage::ReadTransaction;

use super::branch_rows;
use super::extend_row;
use super::table_rows;

/// The rows a procedure call gives for one row, which [`CallRows::next`] reads one at a time.
pub(crate) struct CallRows<'s> {
    call: &'s CallClause,
    /// Whether the procedure has no outputs, so the call gives the row itself once.
    pub(crate) whole: bool,
    /// The row the call extends, until the call gives no more rows.
    pub(crate) row: Option<Row>,
    results: crate::query::rows::Taken,
}

impl CallRows<'_> {
    /// The next row of the call, or `None` once there are no more.
    pub(crate) fn next<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
    ) -> Result<Option<Row>, Error> {
        if self.whole {
            return Ok(self.row.take());
        }
        let Some(row) = &self.row else {
            return Ok(None);
        };
        let call = self.call;
        let signature = call.callee.signature();
        for result in self.results.by_ref() {
            if env.stops(1) {
                return env.stopped();
            }
            if result.len() != signature.outputs.len() {
                return Err(Error::new(
                    ErrorKind::ProcedureFailed,
                    format!(
                        "procedure `{}` returned a row of {} values for {} outputs",
                        signature.name,
                        result.len(),
                        signature.outputs.len()
                    ),
                ));
            }
            let mut next = row.clone();
            for (index, slot) in &call.yields {
                if let Some(value) = result.get(*index) {
                    set(&mut next, *slot, value.clone());
                }
            }
            let keep = match &call.filter {
                Some(filter) => env.predicate(filter, &next)?,
                None => true,
            };
            if keep {
                return Ok(Some(next));
            }
        }
        self.row = None;
        Ok(None)
    }
}

impl<'e, T: ReadTransaction> Env<'e, T> {
    pub(super) fn call_subquery(
        &self,
        call: &CallSubquery<ReadClause>,
        rows: Rows,
    ) -> Result<Rows, Error> {
        if call.table {
            let parts = self.branch_parts(&call.branches, &rows)?;
            return table_rows(call, parts, self.slots, &self.now.stop, self.ticks());
        }
        let mut out = Rows::new();
        for row in self.walk(rows) {
            let from = out.len();
            self.subquery_row(call, row?, &mut out)?;
            if self.passes(&out[from..]) {
                return self.exceeded();
            }
        }
        Ok(out)
    }

    /// Adds to `out` the rows a `CALL` subquery that is not a table call gives for `row`.
    pub(crate) fn subquery_row(
        &self,
        call: &CallSubquery<ReadClause>,
        row: Row,
        out: &mut Rows,
    ) -> Result<(), Error> {
        let parts = self.branch_parts(self.chosen(call, &row)?, std::slice::from_ref(&row))?;
        extend_row(call, row, parts, out, &self.now.stop, self.ticks())
    }

    fn branch_parts(
        &self,
        branches: &[Pipeline<ReadClause>],
        rows: &[Row],
    ) -> Result<Vec<Rows>, Error> {
        let held = self.held.get();
        let mut parts = Vec::with_capacity(branches.len());
        for (at, branch) in branches.iter().enumerate() {
            let mut inner: Rows = rows.iter().cloned().collect();
            for clause in &branch.clauses {
                inner = self.read_clause(clause, inner)?;
            }
            let part = branch_rows(branch, inner, &self.now.stop, self.ticks())?;
            if at + 1 < branches.len() {
                self.charge(rows_bytes(&part))?;
            }
            parts.push(part);
        }
        self.held.set(held);
        Ok(parts)
    }

    /// The branches of `call` that run for `row`: every branch, or for a conditional query the
    /// one its conditions choose, or none.
    pub(crate) fn chosen<'c, C>(
        &self,
        call: &'c CallSubquery<C>,
        row: &Row,
    ) -> Result<&'c [Pipeline<C>], Error> {
        match &call.conditions {
            None => Ok(&call.branches),
            Some(conditions) => self.branch(conditions, &call.branches, row),
        }
    }

    /// The parts of `program` that run: every part, or for a conditional query the one its
    /// conditions choose, or none.
    #[inline(always)]
    pub(crate) fn program_parts<'p, C>(
        &self,
        program: &'p Program<C>,
    ) -> Result<&'p [Pipeline<C>], Error> {
        match &program.conditions {
            None => Ok(&program.parts),
            Some(conditions) => self.branch(
                conditions,
                &program.parts,
                &vec![Datum::Null; program.slot_count],
            ),
        }
    }

    #[inline(never)]
    fn branch<'c, C>(
        &self,
        conditions: &[Expr],
        branches: &'c [Pipeline<C>],
        row: &Row,
    ) -> Result<&'c [Pipeline<C>], Error> {
        debug_assert!((conditions.len()..=conditions.len() + 1).contains(&branches.len()));
        for (at, condition) in conditions.iter().enumerate() {
            if self.predicate(condition, row)? {
                return Ok(branches.get(at..=at).unwrap_or_default());
            }
        }
        Ok(branches.get(conditions.len()..).unwrap_or_default())
    }

    pub(super) fn call_procedure(&self, call: &CallClause, rows: Rows) -> Result<Rows, Error> {
        let mut out = Rows::new();
        for row in self.walk(rows) {
            let mut called = self.call_rows(call, row?)?;
            while let Some(next) = called.next(self)? {
                self.hold(&next)?;
                out.push(next);
            }
        }
        Ok(out)
    }

    /// The rows a procedure call gives for `row`, read one at a time. The procedure runs here,
    /// and its rows are checked and filtered as they are read.
    pub(crate) fn call_rows<'s>(
        &self,
        call: &'s CallClause,
        row: Row,
    ) -> Result<CallRows<'s>, Error> {
        let signature = call.callee.signature();
        let mut args = Vec::new();
        for (arg, (parameter, accepts)) in call.args.iter().zip(&signature.parameters) {
            let value = match self.eval(arg, &row)? {
                Datum::Integer(value) if *accepts == Accepts::Type(ValueType::Float) => {
                    Datum::Float(value as f64)
                }
                value => value,
            };
            if let Some(shape) = Shape::of(&value)
                && !admits(procedure_parameter(*accepts), shape)
            {
                return Err(Error::rejecting_type(
                    ErrorKind::InvalidArgumentValue,
                    format!(
                        "parameter `{parameter}` of `{}` cannot take {}",
                        signature.name,
                        value.type_phrase()
                    ),
                ));
            }
            args.push(value);
        }
        let results = match &call.callee {
            Callee::Host(procedure) => self.call_host(procedure, args)?,
            Callee::Builtin(builtin) => builtin.call(self.tx, &args)?,
            Callee::Listed(listed) => listed.rows.clone(),
            Callee::Filtered(filtered) => {
                let mut candidate = row.clone();
                filtered.search.filtered(self.tx, &args, |element| {
                    set(&mut candidate, filtered.slot, element.clone());
                    self.predicate(&filtered.filter, &candidate)
                })?
            }
        };
        Ok(CallRows {
            call,
            whole: signature.outputs.is_empty(),
            row: Some(row),
            results: results.into_iter(),
        })
    }

    fn call_host(&self, procedure: &Procedure, args: Vec<Datum>) -> Result<Rows, Error> {
        let args = args
            .into_iter()
            .map(|arg| self.value::<false>(arg, self.graveyard))
            .collect::<Result<Vec<_>, _>>()?;
        let results = (procedure.body)(&args)
            .map_err(|source| {
                Error::caused_by(
                    ErrorKind::ProcedureFailed,
                    format!("procedure `{}` failed", procedure.signature.name),
                    source,
                )
            })?
            .into_rows();
        let mut rows = Rows::with_capacity(results.len());
        let mut pace = Paced::new(|steps| self.stops(steps));
        for result in &results {
            let mut row = Vec::with_capacity(result.len());
            for value in result {
                match from_parameter_until(value, &mut pace) {
                    Ok(Some(value)) => row.push(value),
                    Ok(None) => {
                        results.into_iter().for_each(dismantle);
                        return self.stopped();
                    }
                    Err(error) => {
                        results.into_iter().for_each(dismantle);
                        return Err(error);
                    }
                }
            }
            rows.push(row);
        }
        if pace.finish() {
            return self.stopped();
        }
        Ok(rows)
    }
}
