use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::ast::SortDirection;
use crate::gql::ast::UnionKind;
use crate::graph::GraphTx;
use crate::graph::NodeId;
use crate::procedure::Procedure;
use crate::procedure::ValueType;
use crate::result;
use crate::result::QueryResult;
use crate::result::Value;
use crate::storage::ReadTransaction;
use crate::storage::WriteTransaction;
use crate::temporal::Clocks;

use super::aggregate::Groups;
use super::budget::result_row_bytes;
use super::budget::row_bytes;
use super::budget::rows_bytes;
use super::compare::sort_order;
use super::datum::Datum;
use super::datum::Limits;
use super::datum::Paced;
use super::datum::PathIds;
use super::datum::dismantle;
use super::datum::from_parameter_until;
use super::datum::heap_bytes;
use super::datum::owned;
use super::eval::Caches;
use super::eval::Check;
use super::eval::Env;
use super::eval::Row;
use super::eval::set;
use super::keys::KeyIndex;
use super::keys::KeySet;
use super::matcher::Matches;
use super::matcher::counted_nodes;
use super::plan::Aggregate;
use super::plan::CallClause;
use super::plan::CallSubquery;
use super::plan::Callee;
use super::plan::Clause;
use super::plan::Expr;
use super::plan::Items;
use super::plan::MatchClause;
use super::plan::Pipeline;
use super::plan::Program;
use super::plan::Projection;
use super::plan::ReadClause;
use super::plan::Slot;
use super::regex::Patterns;
use super::relationship_scan::Partial;
use super::relationship_scan::Prepared;
use super::seek;
use super::shape::Shape;
use super::shape::admits;
use super::shape::procedure_parameter;
use super::stop::stopped;
use super::update::Graveyard;
use super::update::Writer;

/// Runs a read-only program. It only needs a read transaction.
pub(crate) fn run_read<T: ReadTransaction>(
    tx: &GraphTx<T>,
    program: &Program<ReadClause>,
    parameters: &[Datum],
    now: &Clocks,
    limits: Limits,
) -> Result<QueryResult, Error> {
    read_program(
        tx,
        program,
        parameters,
        now,
        limits,
        |env, clauses, rows| {
            env.read_run(clauses, rows, |clauses, streamed, rows| {
                env.read_clauses_at(clauses, streamed, rows)
            })
        },
    )
}

/// How row `a` ranks against row `b`, each given by its sort keys and its position: by the keys
/// in the directions of `order_by`, then by position, so rows with equal keys keep their order.
pub(crate) fn rank(
    order_by: &[(Expr, SortDirection)],
    a: (&[Datum], &[Datum], usize),
    b: (&[Datum], &[Datum], usize),
) -> Ordering {
    for (at, (_, direction)) in order_by.iter().enumerate() {
        let ordering = sort_order(
            *direction,
            sort_key(order_by, at, a.0, a.1),
            sort_key(order_by, at, b.0, b.1),
        );
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    a.2.cmp(&b.2)
}

/// The key that the sort key at `at` of `order_by` gives a row: the row's own slot when the key
/// only names one, so the row holds that value once, or else the key evaluated for the row in
/// `keys`.
pub(crate) fn sort_key<'a>(
    order_by: &[(Expr, SortDirection)],
    at: usize,
    keys: &'a [Datum],
    row: &'a [Datum],
) -> &'a Datum {
    match order_by.get(at) {
        Some((Expr::Slot(slot), _)) => row.get(*slot).unwrap_or(&Datum::Null),
        _ => keys.get(at).unwrap_or(&Datum::Null),
    }
}

/// Runs a read-only program whose clauses `read` applies, as [`Env::read_clauses`] does, given
/// the clauses left in the pipeline.
pub(crate) fn read_program<T: ReadTransaction>(
    tx: &GraphTx<T>,
    program: &Program<ReadClause>,
    parameters: &[Datum],
    now: &Clocks,
    limits: Limits,
    read: impl Fn(&Env<'_, T>, &[&ReadClause], Vec<Row>) -> Result<(Vec<Row>, usize), Error>,
) -> Result<QueryResult, Error> {
    now.stop.check()?;
    let graveyard = Graveyard::default();
    let patterns = Patterns::default();
    let env = Env::new(
        tx,
        program.slot_count,
        parameters,
        now,
        &graveyard,
        &patterns,
        limits,
    )
    .with_holds(&program.holds);
    env.check_closed(&program.closed)?;
    let rows = run(
        program,
        |clauses, rows| read(&env, &clauses.iter().collect::<Vec<_>>(), rows),
        |clauses, rows, output| env.finish_match(clauses, rows, output),
    )?;
    now.stop.check()?;
    materialize(&env, &graveyard, &program.columns, rows)
}

/// Runs a program with updating clauses on a write transaction. The caller commits.
pub(crate) fn run_write<W: WriteTransaction>(
    tx: &mut GraphTx<W>,
    program: &Program<Clause>,
    parameters: &[Datum],
    now: &Clocks,
    limits: Limits,
) -> Result<QueryResult, Error> {
    now.stop.check()?;
    let slots = program.slot_count;
    let mut graveyard = Graveyard::default();
    let patterns = Patterns::default();
    Env::new(&*tx, slots, parameters, now, &graveyard, &patterns, limits)
        .check_closed(&program.closed)?;
    let mut writer = Writer {
        tx,
        slots,
        parameters,
        now,
        patterns: &patterns,
        graveyard: &mut graveyard,
        limits,
        tokens: Default::default(),
        recent: Default::default(),
        holds: &program.holds,
        caches: Caches::default(),
    };
    let rows = run(
        program,
        |clauses, rows| writer.step(clauses, rows),
        |_, rows, _| Ok(Err(rows)),
    )?;
    for node in &graveyard.deleted_nodes {
        tx.ensure_detached(*node)?;
    }
    now.stop.check()?;
    let env = Env::new(&*tx, slots, parameters, now, &graveyard, &patterns, limits);
    materialize(&env, &graveyard, &program.columns, rows)
}

type Outputs = Result<Vec<Vec<Datum>>, Vec<Row>>;

type Finishing<'c> = (&'c MatchClause, &'c [(Expr, Slot)]);

fn run<C>(
    program: &Program<C>,
    mut apply: impl FnMut(&[C], Vec<Row>) -> Result<(Vec<Row>, usize), Error>,
    mut finish: impl FnMut(&[C], Vec<Row>, &[Slot]) -> Result<Outputs, Error>,
) -> Result<Vec<Vec<Datum>>, Error> {
    let mut results = Vec::new();
    'parts: for part in &program.parts {
        let mut part_rows = Vec::new();
        let mut rows = vec![vec![Datum::Null; program.slot_count]];
        let mut clauses = part.clauses.as_slice();
        while !clauses.is_empty() {
            if !part.output.is_empty() {
                match finish(clauses, rows, &part.output)? {
                    Ok(outputs) => {
                        results.push(outputs);
                        continue 'parts;
                    }
                    Err(back) => rows = back,
                }
            }
            let (next, applied) = apply(clauses, rows)?;
            rows = next;
            clauses = clauses.get(applied.max(1)..).unwrap_or_default();
        }
        if part.output.is_empty() {
            continue;
        }
        let mut first = HashMap::with_capacity(part.output.len());
        let earlier: Vec<Option<usize>> = part
            .output
            .iter()
            .enumerate()
            .map(|(at, slot)| match first.entry(*slot) {
                Entry::Occupied(seen) => Some(*seen.get()),
                Entry::Vacant(free) => {
                    free.insert(at);
                    None
                }
            })
            .collect();
        let mut taken: Vec<Datum> = Vec::with_capacity(part.output.len());
        for mut row in rows {
            for (slot, earlier) in part.output.iter().zip(&earlier) {
                let value = match earlier {
                    Some(earlier) => taken[*earlier].clone(),
                    None => row
                        .get_mut(*slot)
                        .map_or(Datum::Null, |value| std::mem::replace(value, Datum::Null)),
                };
                taken.push(value);
            }
            row.clear();
            row.append(&mut taken);
            row.shrink_to_fit();
            part_rows.push(row);
        }
        results.push(part_rows);
    }
    Ok(combine(program.combine, results))
}

fn combine(kind: UnionKind, parts: Vec<Vec<Vec<Datum>>>) -> Vec<Vec<Datum>> {
    let mut parts = parts.into_iter();
    let mut rows = parts.next().unwrap_or_default();
    for next in parts {
        rows = match kind {
            UnionKind::All | UnionKind::Distinct => {
                rows.extend(next);
                rows
            }
            UnionKind::Otherwise if rows.is_empty() => next,
            UnionKind::Otherwise => rows,
            UnionKind::Except { .. } | UnionKind::Intersect { .. } => {
                let mut index = KeyIndex::default();
                let mut counts: Vec<usize> = Vec::new();
                for row in next {
                    match index.get(&row) {
                        Some(at) => counts[at] += 1,
                        None => {
                            index.insert(row, counts.len());
                            counts.push(1);
                        }
                    }
                }
                let keep_found = matches!(kind, UnionKind::Intersect { .. });
                let multiset = matches!(
                    kind,
                    UnionKind::Except { all: true } | UnionKind::Intersect { all: true }
                );
                rows.retain(|row| {
                    let Some(at) = index.get(row) else {
                        return !keep_found;
                    };
                    if !multiset {
                        return keep_found;
                    }
                    match counts[at].checked_sub(1) {
                        Some(left) => {
                            counts[at] = left;
                            keep_found
                        }
                        None => !keep_found,
                    }
                });
                rows
            }
        };
    }
    if matches!(
        kind,
        UnionKind::Distinct
            | UnionKind::Except { all: false }
            | UnionKind::Intersect { all: false }
    ) {
        let mut seen = KeySet::default();
        rows.retain(|row| seen.insert(row));
    }
    rows
}

/// The label whose nodes `found` counts, or none for every node, when the aggregates only count
/// the rows of a match that reads nothing but the count of those nodes.
pub(crate) fn counted_label<'q>(
    found: &'q MatchClause,
    keys: &[(Expr, Slot)],
    aggregates: &[(Aggregate, Slot)],
) -> Option<Option<&'q str>> {
    let (slot, label) = counted_nodes(found)?;
    (keys.is_empty()
        && aggregates
            .iter()
            .all(|(aggregate, _)| aggregate.counts_rows_binding(slot)))
    .then_some(label)
}

/// The values of a branch's output slots in each row it gave.
pub(crate) fn branch_rows<C>(branch: &Pipeline<C>, rows: Vec<Row>) -> Vec<Vec<Datum>> {
    rows.iter()
        .map(|row| {
            branch
                .output
                .iter()
                .map(|slot| row.get(*slot).cloned().unwrap_or(Datum::Null))
                .collect()
        })
        .collect()
}

/// The rows a `table` call gives from the rows of each branch.
pub(crate) fn table_rows<C>(
    call: &CallSubquery<C>,
    parts: Vec<Vec<Vec<Datum>>>,
    slots: usize,
) -> Vec<Row> {
    if call.outputs.is_empty() {
        return vec![vec![Datum::Null; slots]];
    }
    combine(call.combine, parts)
        .into_iter()
        .map(|values| {
            let mut row = vec![Datum::Null; slots];
            for (slot, value) in call.outputs.iter().zip(values) {
                set(&mut row, *slot, value);
            }
            row
        })
        .collect()
}

/// Adds to `out` the rows a `CALL` subquery gives for `row`, from the rows of each branch.
pub(crate) fn extend_row<C>(
    call: &CallSubquery<C>,
    row: Row,
    parts: Vec<Vec<Vec<Datum>>>,
    out: &mut Vec<Row>,
) {
    if call.outputs.is_empty() {
        out.push(row);
        return;
    }
    let results = combine(call.combine, parts);
    if results.is_empty() && call.optional {
        out.push(row);
        return;
    }
    for values in results {
        let mut next = row.clone();
        for (slot, value) in call.outputs.iter().zip(values) {
            set(&mut next, *slot, value);
        }
        out.push(next);
    }
}

fn materialize<T: ReadTransaction>(
    env: &Env<'_, T>,
    graveyard: &Graveyard,
    columns: &[String],
    rows: Vec<Vec<Datum>>,
) -> Result<QueryResult, Error> {
    env.charge(rows.iter().fold(0, |bytes: usize, row| {
        bytes.saturating_add(result_row_bytes(row))
    }))?;
    let rows = rows
        .into_iter()
        .map(|row| {
            env.charge(row_bytes(&row, true).saturating_sub(row_bytes(&row, false)))?;
            row.into_iter()
                .map(|value| env.value(value, graveyard))
                .collect()
        })
        .collect::<Result<_, _>>()?;
    Ok(QueryResult::new(columns.to_vec(), rows))
}

impl<'e, T: ReadTransaction> Env<'e, T> {
    /// Applies the first of `clauses`, the rest of the pipeline, and the clauses after it that
    /// it feeds without collecting rows between them: a projection that a match feeds, which
    /// aggregates each match or reads it from a scan, or the run that [`Env::streamed`] takes
    /// when it holds more than this clause, which gains nothing from passing on rows it already
    /// holds one at a time. Says how many clauses it applied.
    pub(crate) fn read_clauses(
        &self,
        clauses: &[&ReadClause],
        rows: Vec<Row>,
    ) -> Result<(Vec<Row>, usize), Error> {
        self.read_clauses_at(clauses, self.streamed(clauses), rows)
    }

    /// Applies `clauses`, the rest of a pipeline, up to the first table-wise `CALL` or through
    /// the run that [`Env::streamed`] takes, with `step` applying the clauses from each point on
    /// as [`Env::read_clauses_at`] does, given what [`Env::streamed`] gives there. It reads ahead
    /// once for the whole run, so a pipeline of many clauses takes time linear in its length.
    /// Says how many clauses it applied.
    pub(crate) fn read_run(
        &self,
        clauses: &[&ReadClause],
        mut rows: Vec<Row>,
        mut step: impl FnMut(
            &[&ReadClause],
            Option<usize>,
            Vec<Row>,
        ) -> Result<(Vec<Row>, usize), Error>,
    ) -> Result<(Vec<Row>, usize), Error> {
        let streamed = self.streamed(clauses);
        let end = streamed.unwrap_or_else(|| {
            clauses
                .iter()
                .position(|clause| matches!(clause, ReadClause::CallSubquery(call) if call.table))
                .unwrap_or(clauses.len())
        });
        let mut at = 0;
        let mut counted = None;
        loop {
            if self.stops(u32::try_from(rows.len()).unwrap_or(u32::MAX).max(1)) {
                return self.stopped();
            }
            let mark = match counted.take() {
                Some(bytes) => self.enter_counted(bytes),
                None => self.enter(&rows),
            };
            let window = match end {
                0 => None,
                _ => streamed.map(|count| count - at),
            };
            let in_place = matches!(
                clauses[at],
                ReadClause::Let(_) | ReadClause::Filter(_) | ReadClause::Project(_)
            );
            self.changed.set(None);
            let mut stepped = step(&clauses[at..], window, rows);
            let changed = self
                .changed
                .take()
                .filter(|_| in_place && matches!(&stepped, Ok((_, applied)) if *applied == 1));
            counted = self.settle(mark, &mut stepped, changed);
            if end == 0 {
                return stepped;
            }
            let (next, applied) = stepped?;
            rows = next;
            at += applied.max(1);
            if at >= end {
                return Ok((rows, at));
            }
        }
    }

    /// [`Env::read_clauses`], given what [`Env::streamed`] gives for `clauses`.
    pub(crate) fn read_clauses_at(
        &self,
        clauses: &[&ReadClause],
        streamed: Option<usize>,
        rows: Vec<Row>,
    ) -> Result<(Vec<Row>, usize), Error> {
        let Some(&clause) = clauses.first() else {
            return Ok((rows, 0));
        };
        let next = clauses.get(1).copied();
        if let (ReadClause::Match(found), Some(ReadClause::Project(projection))) = (clause, next)
            && !found.optional
            && let Items::Aggregate {
                keys,
                aggregates,
                finals,
            } = &projection.items
        {
            let groups = self.match_groups(found, keys, aggregates, &rows)?;
            let rows = groups.finish(self, finals)?;
            return Ok((self.arrange(projection, rows)?, 2));
        }
        if let ReadClause::Match(found) = clause
            && let Some(scan) = self.node_scan(found)?
        {
            if let Some(ReadClause::Project(projection)) = next
                && streamed.is_none_or(|count| count <= 2)
                && let Some(rows) = self.scan_project(scan, found, projection, &rows)?
            {
                return Ok((rows, 2));
            }
            if streamed.is_none()
                && let Some(rows) = self.scan_match(scan, found, &rows)?
            {
                return Ok((rows, 1));
            }
        }
        if let Some(count) = streamed.filter(|count| *count > 1) {
            return Ok((self.stream_clauses(&clauses[..count], rows)?, count));
        }
        Ok((self.apply_read(clause, rows)?, 1))
    }

    /// What [`Env::read_clauses_at`] gives for a match and the aggregating projection after it
    /// when a scan of relationship chunks answers them, or `None` when it does not.
    /// `run` folds the relationship chunks, as [`Prepared::fold_all`] does.
    pub(crate) fn relationship_clauses(
        &self,
        clauses: &[&ReadClause],
        rows: &[Row],
        run: impl FnOnce(&Prepared) -> Result<Option<Partial>, Error>,
    ) -> Result<Option<(Vec<Row>, usize)>, Error> {
        let (Some(ReadClause::Match(found)), Some(ReadClause::Project(projection))) =
            (clauses.first(), clauses.get(1))
        else {
            return Ok(None);
        };
        let Items::Aggregate {
            keys,
            aggregates,
            finals,
        } = &projection.items
        else {
            return Ok(None);
        };
        let Some(groups) = self.relationship_groups(found, keys, aggregates, rows, run)? else {
            return Ok(None);
        };
        let rows = groups.finish(self, finals)?;
        Ok(Some((self.arrange(projection, rows)?, 2)))
    }

    /// The groups of the aggregating projection with `keys` and `aggregates` over the matches of
    /// `found` from each of `rows`.
    pub(crate) fn match_groups<'p>(
        &self,
        found: &MatchClause,
        keys: &'p [(Expr, Slot)],
        aggregates: &'p [(Aggregate, Slot)],
        rows: &[Row],
    ) -> Result<Groups<'p>, Error> {
        let mut groups = self.groups(keys, aggregates);
        if let Some(label) = counted_label(found, keys, aggregates) {
            let count = match label {
                None => self.tx.count_nodes()?,
                Some(label) => match self.label_token(label)? {
                    Some(label) => self.tx.count_nodes_with_label(label)?,
                    None => 0,
                },
            };
            let count = usize::try_from(count).unwrap_or(usize::MAX);
            groups.count_rows(count.saturating_mul(rows.len()));
            return Ok(groups);
        }
        if let Some(groups) =
            self.relationship_groups(found, keys, aggregates, rows, |prepared| {
                prepared.fold_all(self.tx, &self.now.stop)
            })?
        {
            return Ok(groups);
        }
        if let Some(scan) = self.node_scan(found)?
            && let Some(groups) = self.scan_groups(scan, found, keys, aggregates, rows)?
        {
            return Ok(groups);
        }
        if let Some(groups) = self.hop_groups(found, keys, aggregates, rows)? {
            return Ok(groups);
        }
        for row in rows {
            self.match_patterns(&found.patterns, row, &mut |matched| {
                let keep = match &found.filter {
                    Some(filter) => self.predicate(filter, matched)?,
                    None => true,
                };
                if keep {
                    groups.add(self, matched)?;
                }
                Ok(true)
            })?;
        }
        Ok(groups)
    }

    /// Applies `clause` to `rows`, counting the rows it holds toward what the query may hold,
    /// and counting each row it reads, or the clause when there is none, as a step of work.
    pub(crate) fn read_clause(
        &self,
        clause: &ReadClause,
        rows: Vec<Row>,
    ) -> Result<Vec<Row>, Error> {
        if self.stops(u32::try_from(rows.len()).unwrap_or(u32::MAX).max(1)) {
            return self.stopped();
        }
        let mark = self.enter(&rows);
        let mut applied = self.apply_read(clause, rows);
        self.settle_rows(mark, &mut applied);
        applied
    }

    fn apply_read(&self, clause: &ReadClause, rows: Vec<Row>) -> Result<Vec<Row>, Error> {
        match clause {
            ReadClause::Match(found) => self.match_clause(found, rows),
            ReadClause::Unwind { expr, slot } => self.unwind_rows(expr, *slot, rows),
            ReadClause::Project(projection) => self.project(projection, rows),
            ReadClause::Call(call) => self.call_procedure(call, rows),
            ReadClause::Filter(condition) => self.filter_rows(condition, rows),
            ReadClause::CallSubquery(call) => self.call_subquery(call, rows),
            ReadClause::Let(bindings) => self.let_rows(bindings, rows),
        }
    }

    #[inline(never)]
    fn unwind_rows(&self, expr: &Expr, slot: Slot, rows: Vec<Row>) -> Result<Vec<Row>, Error> {
        let mut out = Vec::new();
        for row in rows {
            let items = match self.eval(expr, &row)? {
                Datum::Null => Arc::default(),
                Datum::List(items) => items,
                other => Arc::new(vec![other].into()),
            };
            for item in items.iter() {
                let mut next = row.clone();
                set(&mut next, slot, item.clone());
                if self.stops(1) {
                    return self.stopped();
                }
                self.hold(&next)?;
                out.push(next);
            }
        }
        Ok(out)
    }

    #[inline(never)]
    fn filter_rows(&self, condition: &Expr, rows: Vec<Row>) -> Result<Vec<Row>, Error> {
        let mut kept = Vec::new();
        let mut dropped = 0usize;
        for row in rows {
            if self.predicate(condition, &row)? {
                kept.push(row);
            } else {
                dropped = dropped.saturating_add(row_bytes(&row, false));
            }
        }
        self.changed
            .set(Some(0isize.saturating_sub_unsigned(dropped)));
        Ok(kept)
    }

    #[inline(never)]
    fn let_rows(&self, bindings: &[(Expr, Slot)], rows: Vec<Row>) -> Result<Vec<Row>, Error> {
        let mut changed = 0isize;
        let rows = rows
            .into_iter()
            .map(|mut row| {
                for (expr, slot) in bindings {
                    let value = self.eval(expr, &row)?;
                    let before = row.get(*slot).map_or(0, |held| heap_bytes(held, false));
                    changed = changed
                        .saturating_add_unsigned(heap_bytes(&value, false))
                        .saturating_sub_unsigned(before);
                    set(&mut row, *slot, value);
                }
                Ok(row)
            })
            .collect::<Result<Vec<Row>, Error>>()?;
        self.changed.set(Some(changed));
        Ok(rows)
    }

    fn call_subquery(
        &self,
        call: &CallSubquery<ReadClause>,
        rows: Vec<Row>,
    ) -> Result<Vec<Row>, Error> {
        if call.table {
            let mut parts = Vec::new();
            for branch in &call.branches {
                let mut inner = rows.clone();
                for clause in &branch.clauses {
                    inner = self.read_clause(clause, inner)?;
                }
                parts.push(branch_rows(branch, inner));
            }
            return Ok(table_rows(call, parts, self.slots));
        }
        let mut out = Vec::new();
        for row in rows {
            let from = out.len();
            self.subquery_row(call, row, &mut out)?;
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
        out: &mut Vec<Row>,
    ) -> Result<(), Error> {
        let mut parts = Vec::new();
        for branch in &call.branches {
            let mut inner = vec![row.clone()];
            for clause in &branch.clauses {
                inner = self.read_clause(clause, inner)?;
            }
            parts.push(branch_rows(branch, inner));
        }
        extend_row(call, row, parts, out);
        Ok(())
    }

    fn call_procedure(&self, call: &CallClause, rows: Vec<Row>) -> Result<Vec<Row>, Error> {
        let mut out = Vec::new();
        for row in rows {
            let mut called = self.call_rows(call, row)?;
            while let Some(next) = called.next()? {
                self.hold(&next)?;
                out.push(next);
            }
        }
        Ok(out)
    }

    /// The rows a procedure call gives for `row`, read one at a time. The procedure runs here,
    /// and its rows are checked and filtered as they are read.
    pub(crate) fn call_rows<'s>(
        &'s self,
        call: &'s CallClause,
        row: Row,
    ) -> Result<CallRows<'s, 'e, T>, Error> {
        let signature = call.callee.signature();
        let mut args = Vec::new();
        for (arg, (parameter, accepts)) in call.args.iter().zip(&signature.parameters) {
            let value = match self.eval(arg, &row)? {
                Datum::Integer(value) if *accepts == ValueType::Float => Datum::Float(value as f64),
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
        };
        Ok(CallRows {
            env: self,
            call,
            whole: signature.outputs.is_empty(),
            row: Some(row),
            results: results.into_iter(),
        })
    }

    fn call_host(&self, procedure: &Procedure, args: Vec<Datum>) -> Result<Vec<Vec<Datum>>, Error> {
        let args = args
            .into_iter()
            .map(|arg| self.value(arg, self.graveyard))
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
        let mut rows = Vec::with_capacity(results.len());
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

    /// The values of `output` in each row that `clauses` give from `rows`, when they are the
    /// last two of a pipeline: a match that seeks its start, and a plain projection without
    /// `DISTINCT`, `ORDER BY`, `SKIP`, `LIMIT`, or a filter. Each match is projected in one row
    /// reused for every match, so no matched row is copied whole and held until the projection
    /// reads it. Gives `rows` back when the clauses have another form, when a scan or a split
    /// across threads reads the match better, or when the run fails with an error that applying
    /// the clauses in turn might raise differently.
    pub(crate) fn finish_match(
        &self,
        clauses: &[ReadClause],
        rows: Vec<Row>,
        output: &[Slot],
    ) -> Result<Outputs, Error> {
        let Some((found, items)) = self.finished_by_match(clauses)? else {
            return Ok(Err(rows));
        };
        let held = self.held.get();
        let mut scratch = Row::new();
        let mut outputs = Vec::new();
        let mut each = |matched: &Row| {
            #[cfg(test)]
            super::stream::projected();
            scratch.clone_from(matched);
            for (expr, slot) in items {
                let value = self.eval(expr, &scratch)?;
                set(&mut scratch, *slot, value);
            }
            let values: Vec<Datum> = output
                .iter()
                .map(|slot| scratch.get(*slot).cloned().unwrap_or(Datum::Null))
                .collect();
            self.hold(&values)?;
            outputs.push(values);
            Ok(())
        };
        let ran = rows.iter().try_for_each(|row| {
            let mut matched = self.match_rows(found, row.clone())?;
            while matched.visit_next(&mut each)? {}
            Ok(())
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

    fn finished_by_match<'c>(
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

    fn match_clause(&self, found: &MatchClause, rows: Vec<Row>) -> Result<Vec<Row>, Error> {
        let mut out = Vec::new();
        for row in rows {
            let mut matched = self.match_rows(found, row)?;
            while let Some(row) = matched.next()? {
                self.hold(&row)?;
                out.push(row);
            }
        }
        Ok(out)
    }

    /// The rows that `found` gives for `row`, read one at a time.
    pub(crate) fn match_rows<'s>(
        &'s self,
        found: &'s MatchClause,
        mut row: Row,
    ) -> Result<RowMatches<'s, 'e, T>, Error> {
        let source = match self.match_by_id(found, &mut row)? {
            Some(source) => source,
            None => Found::Search {
                matches: self.matches(&found.patterns, kept_for(found, &mut row)),
                filter: found.filter.as_ref(),
            },
        };
        let unmatched = found.optional.then(|| {
            for slot in &found.introduced {
                set(&mut row, *slot, Datum::Null);
            }
            row
        });
        Ok(RowMatches {
            env: self,
            source,
            unmatched,
        })
    }

    /// Where [`Env::match_rows`] finds its rows through the ID lookup of `found`, with the
    /// filter they pass, or `None` when it has none or its value fails, so the patterns of
    /// `found` match as written.
    #[inline(never)]
    pub(crate) fn match_by_id<'s>(
        &'s self,
        found: &'s MatchClause,
        row: &mut Row,
    ) -> Result<Option<Found<'s, 'e, T>>, Error> {
        let Some(by_id) = found.by_id.as_deref() else {
            return Ok(None);
        };
        let Ok(value) = self.eval(&by_id.value, row) else {
            return Ok(None);
        };
        let (Some(id), [part]) = (seek::id(&value), by_id.clause.patterns.as_slice()) else {
            return Ok(Some(Found::Done));
        };
        let id = NodeId(id);
        set(row, part.start.slot, Datum::Node(id));
        if part.steps.is_empty()
            && part.path.is_none()
            && part.start.labels.is_none()
            && part.start.properties.is_none()
        {
            let kept = self.with_labels(id, |_| ())?.is_some()
                && match &by_id.clause.filter {
                    Some(filter) => self.predicate(filter, row)?,
                    None => true,
                };
            return Ok(Some(Found::One(kept.then(|| kept_for(found, row)))));
        }
        let matches = self.matches(&by_id.clause.patterns, kept_for(found, row));
        Ok(Some(Found::Search {
            matches,
            filter: by_id.clause.filter.as_ref(),
        }))
    }

    fn project(&self, projection: &Projection, rows: Vec<Row>) -> Result<Vec<Row>, Error> {
        let rows = match &projection.items {
            Items::Plain(items) if !projection.distinct && projection.order_by.is_empty() => {
                let mut rows = rows;
                let mut changed = 0isize;
                for row in &mut rows {
                    for (expr, slot) in items {
                        let value = self.eval(expr, row)?;
                        let before = row.get(*slot).map_or(0, |held| heap_bytes(held, false));
                        changed = changed
                            .saturating_add_unsigned(heap_bytes(&value, false))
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
                for row in &mut rows {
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

    pub(crate) fn arrange(
        &self,
        projection: &Projection,
        mut rows: Vec<Row>,
    ) -> Result<Vec<Row>, Error> {
        if projection.distinct {
            let mut seen = KeySet::default();
            let mut kept = Vec::new();
            for row in rows {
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
        rows: Vec<Row>,
        skip: usize,
        limit: Option<usize>,
    ) -> Result<Vec<Row>, Error> {
        self.page_counted(projection, rows, skip, limit)
            .map(|(rows, _)| rows)
    }

    fn page_counted(
        &self,
        projection: &Projection,
        mut rows: Vec<Row>,
        skip: usize,
        limit: Option<usize>,
    ) -> Result<(Vec<Row>, usize), Error> {
        let mut dropped = 0usize;
        if skip > 0 {
            let kept = rows.split_off(skip.min(rows.len()));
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
            let mut kept = Vec::new();
            for row in rows {
                if self.predicate(filter, &row)? {
                    kept.push(row);
                } else {
                    dropped = dropped.saturating_add(row_bytes(&row, false));
                }
            }
            rows = kept;
        }
        Ok((rows, dropped))
    }

    fn check_closed(&self, closed: &[Expr]) -> Result<(), Error> {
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
        rows: Vec<Row>,
        order_by: &[(Expr, SortDirection)],
        kept: Option<usize>,
    ) -> Result<Vec<Row>, Error> {
        let mut keyed = Vec::with_capacity(rows.len());
        for (position, row) in rows.into_iter().enumerate() {
            let keys = order_by
                .iter()
                .map(|(expr, _)| match expr {
                    Expr::Slot(_) => Ok(Datum::Null),
                    _ => self.eval(expr, &row),
                })
                .collect::<Result<Vec<_>, _>>()?;
            self.hold(&keys)?;
            keyed.push((keys, position, row));
        }
        let compare = |(a, a_position, a_row): &(Vec<Datum>, usize, Row),
                       (b, b_position, b_row): &(Vec<Datum>, usize, Row)| {
            rank(order_by, (a, a_row, *a_position), (b, b_row, *b_position))
        };
        if let Some(kept) = kept
            && kept < keyed.len()
        {
            match kept.checked_sub(1) {
                Some(last) => {
                    keyed.select_nth_unstable_by(last, compare);
                    keyed.truncate(kept);
                }
                None => keyed.clear(),
            }
        }
        keyed.sort_unstable_by(compare);
        Ok(keyed.into_iter().map(|(_, _, row)| row).collect())
    }

    /// Turns a runtime value into a public value, reading graph elements as they are now and
    /// deleted ones as they were when deleted.
    pub(crate) fn value(&self, value: Datum, graveyard: &Graveyard) -> Result<Value, Error> {
        Ok(match value {
            Datum::Null => Value::Null,
            Datum::Boolean(value) => Value::Boolean(value),
            Datum::Integer(value) => Value::Integer(value),
            Datum::Float(value) => Value::Float(value),
            Datum::String(value) => Value::String(value),
            Datum::Bytes(value) => Value::Bytes(value),
            Datum::Temporal(value) => Value::Temporal(value),
            Datum::List(items) => Value::List(self.list_value(owned(items), graveyard)?),
            Datum::Map(entries) => Value::Map(self.map_value(owned(entries), graveyard)?),
            Datum::Node(id) => Value::Node(self.node_value(id, graveyard)?),
            Datum::Relationship(id) => Value::Relationship(self.relationship_value(id, graveyard)?),
            Datum::Path(path) => Value::Path(self.path_value(path, graveyard)?),
        })
    }

    fn list_value(&self, items: Vec<Datum>, graveyard: &Graveyard) -> Result<Vec<Value>, Error> {
        let mut values = Vec::with_capacity(items.len());
        for item in items {
            values.push(self.value(item, graveyard)?);
        }
        Ok(values)
    }

    fn map_value(
        &self,
        entries: BTreeMap<Arc<str>, Datum>,
        graveyard: &Graveyard,
    ) -> Result<BTreeMap<String, Value>, Error> {
        let mut values = BTreeMap::new();
        for (key, value) in entries {
            values.insert(key.to_string(), self.value(value, graveyard)?);
        }
        Ok(values)
    }

    fn path_value(&self, path: PathIds, graveyard: &Graveyard) -> Result<result::Path, Error> {
        Ok(result::Path::new(
            path.nodes
                .into_iter()
                .map(|id| self.node_value(id, graveyard))
                .collect::<Result<_, _>>()?,
            path.relationships
                .into_iter()
                .map(|id| self.relationship_value(id, graveyard))
                .collect::<Result<_, _>>()?,
        ))
    }

    fn node_value(
        &self,
        id: crate::graph::NodeId,
        graveyard: &Graveyard,
    ) -> Result<result::Node, Error> {
        let record = match graveyard.nodes.get(&id) {
            Some(record) => record.clone(),
            None => self.node(id)?,
        };
        Ok(result::Node {
            id,
            labels: self
                .label_names(record.labels.iter().copied())?
                .into_iter()
                .collect(),
            properties: self.map_value(self.property_map(&record.properties)?, graveyard)?,
        })
    }

    fn relationship_value(
        &self,
        id: crate::graph::RelationshipId,
        graveyard: &Graveyard,
    ) -> Result<result::Relationship, Error> {
        let record = match graveyard.relationships.get(&id) {
            Some(record) => record.clone(),
            None => self.relationship(id)?,
        };
        Ok(result::Relationship {
            id,
            relationship_type: self.tx.token_name(record.rel_type)?.to_string(),
            start: record.source,
            end: record.target,
            properties: self.map_value(self.property_map(&record.properties)?, graveyard)?,
        })
    }
}

/// The rows a procedure call gives for one row, which [`CallRows::next`] reads one at a time.
pub(crate) struct CallRows<'s, 'e, T: ReadTransaction> {
    env: &'s Env<'e, T>,
    call: &'s CallClause,
    /// Whether the procedure has no outputs, so the call gives the row itself once.
    pub(crate) whole: bool,
    /// The row the call extends, until the call gives no more rows.
    pub(crate) row: Option<Row>,
    results: std::vec::IntoIter<Vec<Datum>>,
}

impl<T: ReadTransaction> CallRows<'_, '_, T> {
    /// The next row of the call, or `None` once there are no more.
    pub(crate) fn next(&mut self) -> Result<Option<Row>, Error> {
        if self.whole {
            return Ok(self.row.take());
        }
        let Some(row) = &self.row else {
            return Ok(None);
        };
        let env = self.env;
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

/// The rows a match clause gives for one row, read one at a time.
pub(crate) struct RowMatches<'s, 'e, T: ReadTransaction> {
    env: &'s Env<'e, T>,
    source: Found<'s, 'e, T>,
    /// The row with the clause's variables null, which an optional match gives when it matches
    /// nothing.
    pub(crate) unmatched: Option<Row>,
}

/// Where the rows of a match clause come from.
pub(crate) enum Found<'s, 'e, T: ReadTransaction> {
    Done,
    /// The row of an ID lookup that needs no search, until it is read.
    One(Option<Row>),
    /// A search, whose matches must pass `filter`.
    Search {
        matches: Matches<'s, 'e, T>,
        filter: Option<&'s Expr>,
    },
}

impl<T: ReadTransaction> RowMatches<'_, '_, T> {
    /// Calls `visit` with the next row of the match without copying the row a search holds,
    /// and says whether there was one.
    pub(crate) fn visit_next(
        &mut self,
        visit: &mut dyn FnMut(&Row) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        match &mut self.source {
            Found::Done => {}
            Found::One(row) => {
                if let Some(row) = row.take() {
                    self.unmatched = None;
                    visit(&row)?;
                    return Ok(true);
                }
            }
            Found::Search { matches, filter } => {
                let (env, filter) = (self.env, *filter);
                if let Some(matched) = matches.next_kept(&mut |matched| match filter {
                    Some(filter) => env.predicate(filter, matched),
                    None => Ok(true),
                })? {
                    visit(matched)?;
                    self.unmatched = None;
                    return Ok(true);
                }
            }
        }
        self.source = Found::Done;
        match self.unmatched.take() {
            Some(row) => {
                visit(&row)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// The next row of the match, or `None` once there are no more.
    pub(crate) fn next(&mut self) -> Result<Option<Row>, Error> {
        let found = match &mut self.source {
            Found::Done => None,
            Found::One(row) => row.take(),
            Found::Search { matches, filter } => {
                let (env, filter) = (self.env, *filter);
                matches
                    .next_kept(&mut |matched| match filter {
                        Some(filter) => env.predicate(filter, matched),
                        None => Ok(true),
                    })?
                    .cloned()
            }
        };
        if found.is_some() {
            self.unmatched = None;
            return Ok(found);
        }
        self.source = Found::Done;
        Ok(self.unmatched.take())
    }
}

/// The row a search for `found` extends: `row` itself, or a copy when an optional match keeps
/// `row` to give when it matches nothing.
pub(crate) fn kept_for(found: &MatchClause, row: &mut Row) -> Row {
    if found.optional {
        row.clone()
    } else {
        std::mem::take(row)
    }
}
