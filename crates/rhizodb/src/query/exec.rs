use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use crate::error::Error;
use crate::gql::ast::SortDirection;
use crate::gql::ast::UnionKind;
use crate::graph::GraphTx;
use crate::graph::NodeId;
use crate::result::QueryResult;
use crate::result::Value;
use crate::storage::ReadTransaction;
use crate::storage::WriteTransaction;
use crate::temporal::Clocks;

use super::budget::result_row_bytes;
use super::budget::row_bytes;
use super::budget::rows_bytes;
use super::compare::sort_order;
use super::datum::Datum;
use super::datum::Holder;
use super::datum::Limits;
use super::datum::heap_bytes;
use super::eval::Caches;
use super::eval::Env;
use super::eval::Row;
use super::eval::set;
use super::keys::KeyIndex;
use super::keys::KeySet;
use super::matcher::Matches;
use super::plan::CallSubquery;
use super::plan::Clause;
use super::plan::Expr;
use super::plan::MatchClause;
use super::plan::Pipeline;
use super::plan::Program;
use super::plan::ReadClause;
use super::plan::Slot;
use super::reap::Reaped;
use super::regex::Patterns;
use super::rows::Rows;
use super::seek;
use super::stop;
use super::stop::Stop;
use super::stream::Sure;
use super::string::Ledger;
use super::update::Graveyard;
use super::update::Writer;

pub(crate) use calls::CallRows;
pub(crate) use routes::GroupRoute;
pub(crate) use routes::ReadRoute;
pub(crate) use routes::counted_label;

mod calls;
mod projection;
mod routes;
mod values;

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
#[inline]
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
    read: impl Fn(&Env<'_, T>, &[&ReadClause], Rows) -> Result<(Rows, usize), Error>,
) -> Result<QueryResult, Error> {
    now.stop.check()?;
    let _ledger = now.ledger.enter();
    Ledger::exempt(parameters);
    let graveyard = Graveyard::default();
    let patterns = Patterns::default();
    let env = Env::new(
        tx,
        program.slot_count,
        parameters,
        now,
        &graveyard,
        &patterns,
        &program.tokens,
        limits,
    )
    .with_holds(&program.holds);
    env.check_closed(&program.closed)?;
    let held = env.held.get();
    let rows = run(
        program,
        env.program_parts(program)?,
        &now.stop,
        &mut (),
        |(), clauses, rows| read(&env, &clauses.iter().collect::<Vec<_>>(), rows),
        |(), clauses, rows, output| env.finish_match(clauses, rows, output),
        |(), rows| env.charge(rows_bytes(rows)),
    )?;
    env.held.set(held);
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
    let _ledger = now.ledger.enter();
    Ledger::exempt(parameters);
    let patterns = Patterns::default();
    let run_of = WriteRun {
        program,
        parameters,
        now,
        limits,
        patterns: &patterns,
    };
    let mut graveyard = Graveyard::default();
    run_of.check_closed(&*tx, &graveyard)?;
    let rows = run_of.rows(tx, &mut graveyard, 0, |writer| {
        let parts = match program.conditions {
            None => &program.parts,
            Some(_) => writer.env().program_parts(program)?,
        };
        let held = writer.held;
        let rows = run(
            program,
            parts,
            &now.stop,
            writer,
            |writer, clauses, rows| writer.step(clauses, rows),
            |_, _, rows, _| Ok(Err(rows)),
            |writer, rows| writer.hold_all(rows),
        )?;
        writer.held = held;
        Ok(rows)
    })?;
    run_of.results(&*tx, &graveyard, rows)
}

/// What every transaction of a query that updates the graph runs with.
#[derive(Clone, Copy)]
pub(crate) struct WriteRun<'r> {
    pub(crate) program: &'r Program<Clause>,
    pub(crate) parameters: &'r [Datum],
    pub(crate) now: &'r Clocks,
    pub(crate) limits: Limits,
    pub(crate) patterns: &'r Patterns,
}

impl WriteRun<'_> {
    /// Evaluates the expressions of the program that read nothing, so a type error in the query
    /// text is reported whatever the data.
    #[inline(always)]
    pub(crate) fn check_closed<T: ReadTransaction>(
        &self,
        tx: &GraphTx<T>,
        graveyard: &Graveyard,
    ) -> Result<(), Error> {
        Env::new(
            tx,
            self.program.slot_count,
            self.parameters,
            self.now,
            graveyard,
            self.patterns,
            &self.program.tokens,
            self.limits,
        )
        .check_closed(&self.program.closed)
    }

    /// Runs `body` with a writer over `tx`, adding what it deletes to `graveyard`, which may
    /// hold what earlier transactions of the query deleted and settled, and then checks what
    /// `tx` must hold to commit: no node it deleted keeps a relationship, and no unique index
    /// holds a value twice. `held` is how many bytes of rows the query holds outside `tx`, which
    /// count toward what it may hold along with the rows `body` holds.
    #[inline(always)]
    pub(crate) fn rows<W: WriteTransaction>(
        &self,
        tx: &mut GraphTx<W>,
        graveyard: &mut Graveyard,
        held: usize,
        body: impl FnOnce(&mut Writer<'_, W>) -> Result<Rows, Error>,
    ) -> Result<Rows, Error> {
        let mut writer = Writer {
            tx,
            slots: self.program.slot_count,
            parameters: self.parameters,
            now: self.now,
            patterns: self.patterns,
            program_tokens: &self.program.tokens,
            graveyard,
            limits: self.limits,
            tokens: Default::default(),
            recent: Default::default(),
            holds: &self.program.holds,
            caches: Caches::default(),
            literal_values: Vec::new(),
            merging: None,
            held,
        };
        let rows = body(&mut writer)?;
        drop(writer);
        graveyard.fresh_nodes.sort_unstable();
        let left = stop::first_steps();
        for node in self.now.stop.walk(&left, &graveyard.fresh_nodes) {
            tx.ensure_detached(*node?)?;
        }
        tx.check_unique()?;
        self.now.stop.check()?;
        Ok(rows)
    }

    /// The result of the program from the rows it outputs, with `graveyard` holding the
    /// elements it deleted.
    #[inline(always)]
    pub(crate) fn results<T: ReadTransaction>(
        &self,
        tx: &GraphTx<T>,
        graveyard: &Graveyard,
        rows: Rows,
    ) -> Result<QueryResult, Error> {
        let env = Env::new(
            tx,
            self.program.slot_count,
            self.parameters,
            self.now,
            graveyard,
            self.patterns,
            &self.program.tokens,
            self.limits,
        );
        env.held.set(graveyard.bytes);
        materialize(&env, graveyard, &self.program.columns, rows)
    }
}

pub(crate) type Outputs = Result<Rows, Rows>;

/// The output rows of `program`, whose `parts` run one after another and are then combined.
/// `by` runs them: `apply` applies the first of the clauses left in a part, `finish` gives the
/// outputs of a part from its last clauses where it can, and `hold` counts the outputs of a
/// part toward what the query may hold while a later part runs. The caller lets go of what
/// `hold` counted once it has the rows.
pub(crate) fn run<C, X>(
    program: &Program<C>,
    parts: &[Pipeline<C>],
    stop: &Stop,
    by: &mut X,
    mut apply: impl FnMut(&mut X, &[C], Rows) -> Result<(Rows, usize), Error>,
    mut finish: impl FnMut(&mut X, &[C], Rows, &[Slot]) -> Result<Outputs, Error>,
    mut hold: impl FnMut(&mut X, &[Row]) -> Result<(), Error>,
) -> Result<Rows, Error> {
    let left = stop::first_steps();
    let mut results = Vec::new();
    'parts: for (at, part) in parts.iter().enumerate() {
        let mut rows = Rows::one(vec![Datum::Null; program.slot_count]);
        let mut clauses = part.clauses.as_slice();
        let outputs = 'outputs: {
            while !clauses.is_empty() {
                if !part.output.is_empty() {
                    match finish(by, clauses, rows, &part.output)? {
                        Ok(outputs) => break 'outputs outputs,
                        Err(back) => rows = back,
                    }
                }
                let (next, applied) = apply(by, clauses, rows)?;
                rows = next;
                clauses = clauses.get(applied.max(1)..).unwrap_or_default();
            }
            if part.output.is_empty() {
                continue 'parts;
            }
            let mut outputs = Rows::new();
            let mut output = Output::new(&part.output);
            for row in stop.walk(&left, rows) {
                outputs.push(output.take(row?));
            }
            outputs
        };
        if at + 1 < parts.len() {
            hold(by, &outputs)?;
        }
        results.push(outputs);
    }
    combine(program.combine, results, stop, &left)
}

/// The rows that `part` outputs from `rows`, the rows its last clause gives, or none when it
/// outputs no columns.
pub(crate) fn part_outputs<C>(part: &Pipeline<C>, rows: Rows, stop: &Stop) -> Result<Rows, Error> {
    let mut outputs = Rows::new();
    if part.output.is_empty() {
        return Ok(outputs);
    }
    let left = stop::first_steps();
    let mut output = Output::new(&part.output);
    for row in stop.walk(&left, rows) {
        outputs.push(output.take(row?));
    }
    Ok(outputs)
}

/// What a part of a program outputs from each row it gives: the value of each output slot, in
/// the order of the columns.
pub(crate) struct Output<'p> {
    slots: &'p [Slot],
    earlier: Vec<Option<usize>>,
    taken: Vec<Datum>,
}

impl<'p> Output<'p> {
    pub(crate) fn new(slots: &'p [Slot]) -> Self {
        let mut first = HashMap::with_capacity(slots.len());
        let earlier = slots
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
        Self {
            slots,
            earlier,
            taken: Vec::with_capacity(slots.len()),
        }
    }

    /// The output values of `row`, kept in its own buffer cut down to them.
    pub(crate) fn take(&mut self, mut row: Row) -> Row {
        for (slot, earlier) in self.slots.iter().zip(&self.earlier) {
            let value = match earlier {
                Some(earlier) => self.taken[*earlier].clone(),
                None => row
                    .get_mut(*slot)
                    .map_or(Datum::Null, |value| std::mem::replace(value, Datum::Null)),
            };
            self.taken.push(value);
        }
        row.clear();
        row.append(&mut self.taken);
        row.shrink_to_fit();
        row
    }
}

fn combine(
    kind: UnionKind,
    parts: Vec<Rows>,
    stop: &Stop,
    left: &Cell<u32>,
) -> Result<Rows, Error> {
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
                for row in stop.walk(left, next) {
                    let row = row?;
                    match index.get(&row) {
                        Some(at) => counts[at] += 1,
                        None => {
                            index.insert(row);
                            counts.push(1);
                        }
                    }
                }
                let keep_found = matches!(kind, UnionKind::Intersect { .. });
                let multiset = matches!(
                    kind,
                    UnionKind::Except { all: true } | UnionKind::Intersect { all: true }
                );
                stop.retain(left, &mut rows, |row| {
                    let Some(at) = index.get(row) else {
                        return !keep_found;
                    };
                    if !multiset {
                        return keep_found;
                    }
                    match counts[at].checked_sub(1) {
                        Some(rest) => {
                            counts[at] = rest;
                            keep_found
                        }
                        None => !keep_found,
                    }
                })?;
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
        stop.retain(left, &mut rows, |row| seen.insert(row))?;
    }
    Ok(rows)
}

/// The values of a branch's output slots in each row it gave.
pub(crate) fn branch_rows<C>(
    branch: &Pipeline<C>,
    rows: Rows,
    stop: &Stop,
    left: &Cell<u32>,
) -> Result<Rows, Error> {
    let mut values = Rows::with_capacity(rows.len());
    for row in stop.walk(left, &rows) {
        let row = row?;
        values.push(
            branch
                .output
                .iter()
                .map(|slot| row.get(*slot).cloned().unwrap_or(Datum::Null))
                .collect(),
        );
    }
    Ok(values)
}

/// The rows a `table` call gives from the rows of each branch.
pub(crate) fn table_rows<C>(
    call: &CallSubquery<C>,
    parts: Vec<Rows>,
    slots: usize,
    stop: &Stop,
    left: &Cell<u32>,
) -> Result<Rows, Error> {
    if call.outputs.is_empty() {
        return Ok(Rows::one(vec![Datum::Null; slots]));
    }
    combine(call.combine, parts, stop, left)?
        .into_iter()
        .map(|values| {
            stop.tick(left, 1)?;
            let mut row = vec![Datum::Null; slots];
            for (slot, value) in call.outputs.iter().zip(values) {
                set(&mut row, *slot, value);
            }
            Ok(row)
        })
        .collect()
}

/// Adds to `out` the rows a `CALL` subquery gives for `row`, from the rows of each branch.
pub(crate) fn extend_row<C>(
    call: &CallSubquery<C>,
    row: Row,
    parts: Vec<Rows>,
    out: &mut Rows,
    stop: &Stop,
    left: &Cell<u32>,
) -> Result<(), Error> {
    if call.outputs.is_empty() {
        out.push(row);
        return Ok(());
    }
    let results = combine(call.combine, parts, stop, left)?;
    if results.is_empty() && call.optional {
        out.push(row);
        return Ok(());
    }
    for values in stop.walk(left, results) {
        let mut next = row.clone();
        for (slot, value) in call.outputs.iter().zip(values?) {
            set(&mut next, *slot, value);
        }
        out.push(next);
    }
    Ok(())
}

fn materialize<T: ReadTransaction>(
    env: &Env<'_, T>,
    graveyard: &Graveyard,
    columns: &[String],
    rows: Rows,
) -> Result<QueryResult, Error> {
    env.charge(rows.iter().fold(0, |bytes: usize, row| {
        bytes.saturating_add(result_row_bytes(row))
    }))?;
    let mut results = Reaped(Vec::with_capacity(rows.len()));
    rows.into_iter().try_for_each(|row| {
        env.step()?;
        results.0.push(result_row(env, graveyard, row)?);
        Ok::<_, Error>(())
    })?;
    let rows = results.into_inner();
    Ok(QueryResult::new(columns.to_vec(), rows))
}

fn result_row<T: ReadTransaction>(
    env: &Env<'_, T>,
    graveyard: &Graveyard,
    row: Row,
) -> Result<Vec<Value>, Error> {
    let moving = row.iter().fold(0, |bytes: usize, value| match value {
        Datum::LongString(text) => bytes.saturating_add(text.moving()),
        _ => bytes,
    });
    env.charge(
        row_bytes(&row, Holder::Result)
            .saturating_sub(row_bytes(&row, Holder::Row))
            .saturating_sub(moving),
    )?;
    let values = row
        .into_iter()
        .map(|value| env.value::<true>(value, graveyard))
        .collect::<Result<Vec<_>, Error>>()?;
    env.charge(moving)?;
    Ok(values)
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
        rows: Rows,
    ) -> Result<(Rows, usize), Error> {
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
        mut rows: Rows,
        mut step: impl FnMut(&[&ReadClause], Option<usize>, Rows) -> Result<(Rows, usize), Error>,
    ) -> Result<(Rows, usize), Error> {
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
            if self.stops(1) {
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

    /// Applies every one of `clauses`, the rest of a pipeline, as a run of the whole pipeline on
    /// one thread applies them.
    pub(crate) fn read_through(
        &self,
        clauses: &[&ReadClause],
        mut rows: Rows,
    ) -> Result<Rows, Error> {
        let mut at = 0;
        while at < clauses.len() {
            let (next, applied) =
                self.read_run(&clauses[at..], rows, |clauses, streamed, rows| {
                    self.read_clauses_at(clauses, streamed, rows)
                })?;
            rows = next;
            at += applied.max(1);
        }
        Ok(rows)
    }

    /// The output rows of `program` run whole on one thread, its parts combined.
    pub(crate) fn program_rows(&self, program: &Program<ReadClause>) -> Result<Rows, Error> {
        let held = self.held.get();
        let rows = run(
            program,
            self.program_parts(program)?,
            &self.now.stop,
            &mut (),
            |(), clauses, rows| {
                self.read_run(
                    &clauses.iter().collect::<Vec<_>>(),
                    rows,
                    |clauses, streamed, rows| self.read_clauses_at(clauses, streamed, rows),
                )
            },
            |(), clauses, rows, output| self.finish_match(clauses, rows, output),
            |(), rows| self.charge(rows_bytes(rows)),
        )?;
        self.held.set(held);
        Ok(rows)
    }

    /// [`Env::read_clauses`], given what [`Env::streamed`] gives for `clauses`.
    pub(crate) fn read_clauses_at(
        &self,
        clauses: &[&ReadClause],
        streamed: Option<usize>,
        rows: Rows,
    ) -> Result<(Rows, usize), Error> {
        let Some(&clause) = clauses.first() else {
            return Ok((rows, 0));
        };
        let route = self.read_route(clauses, streamed)?;
        #[cfg(test)]
        let operator = route.operator();
        #[cfg(test)]
        if matches!(
            route,
            ReadRoute::ScanProject(_) | ReadRoute::ScanMatch(_) | ReadRoute::Stream(_)
        ) {
            super::explain::taken(operator);
        }
        match route {
            ReadRoute::Groups {
                found,
                projection,
                keys,
                aggregates,
                finals,
            } => {
                let groups = match self.match_groups(found, keys, aggregates, &rows) {
                    Err(error) if !stop::stopped(&error) && !Sure::new(self).matching(found) => {
                        return Ok((self.apply_read(clause, rows)?, 1));
                    }
                    groups => groups?,
                };
                let rows = groups.finish(self, finals)?;
                Ok((self.arrange(projection, rows)?, 2))
            }
            ReadRoute::ScanProject(plan) => Ok((self.scan_plain(*plan, &rows)?, 2)),
            ReadRoute::ScanMatch(plan) => Ok((self.scan_match(*plan, &rows)?, 1)),
            ReadRoute::Stream(count) => self.stream_clauses(&clauses[..count], rows),
            ReadRoute::UnwindLookups {
                expr,
                slot,
                lookups,
            } => match self.unwind_lookups(expr, slot, &lookups, &rows)? {
                Some(found) => {
                    #[cfg(test)]
                    super::explain::taken(operator);
                    Ok((found.into_rows(self, &rows)?, 1 + lookups.len()))
                }
                None => Ok((self.apply_read(clause, rows)?, 1)),
            },
            ReadRoute::Apply => Ok((self.apply_read(clause, rows)?, 1)),
        }
    }

    /// Applies `clause` to `rows`, counting the rows it holds toward what the query may hold,
    /// and counting the clause as a step of work besides each row it walks.
    pub(crate) fn read_clause(&self, clause: &ReadClause, rows: Rows) -> Result<Rows, Error> {
        if self.stops(1) {
            return self.stopped();
        }
        let mark = self.enter(&rows);
        let mut applied = self.apply_read(clause, rows);
        self.settle_rows(mark, &mut applied);
        applied
    }

    pub(crate) fn apply_read(&self, clause: &ReadClause, rows: Rows) -> Result<Rows, Error> {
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
    fn unwind_rows(&self, expr: &Expr, slot: Slot, rows: Rows) -> Result<Rows, Error> {
        let mut out = Rows::new();
        for row in self.walk(rows) {
            let row = row?;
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
    fn filter_rows(&self, condition: &Expr, rows: Rows) -> Result<Rows, Error> {
        let mut kept = Rows::new();
        let mut dropped = 0usize;
        for row in self.walk(rows) {
            let row = row?;
            if self.predicate(condition, &row)? {
                kept.push(row);
            } else {
                dropped = dropped.saturating_add(row_bytes(&row, Holder::Row));
            }
        }
        self.changed
            .set(Some(0isize.saturating_sub_unsigned(dropped)));
        Ok(kept)
    }

    #[inline(never)]
    fn let_rows(&self, bindings: &[(Expr, Slot)], rows: Rows) -> Result<Rows, Error> {
        let mut changed = 0isize;
        let mut rows = rows;
        for row in self.walk(&mut rows) {
            let row = row?;
            for (expr, slot) in bindings {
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
        self.changed.set(Some(changed));
        Ok(rows)
    }

    fn match_clause(&self, found: &MatchClause, rows: Rows) -> Result<Rows, Error> {
        let mut out = Rows::new();
        for row in self.walk(rows) {
            let mut matched = self.match_rows(found, row?)?;
            while let Some(row) = matched.next(self)? {
                self.hold(&row)?;
                out.push(row);
            }
        }
        Ok(out)
    }

    /// The rows that `found` gives for `row`, read one at a time.
    pub(crate) fn match_rows<'s>(
        &self,
        found: &'s MatchClause,
        mut row: Row,
    ) -> Result<RowMatches<'s>, Error> {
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
        Ok(RowMatches { source, unmatched })
    }

    /// Where [`Env::match_rows`] finds its rows through the ID lookup of `found`, with the
    /// filter they pass, or `None` when it has none or its value fails, so the patterns of
    /// `found` match as written.
    #[inline(never)]
    pub(crate) fn match_by_id<'s>(
        &self,
        found: &'s MatchClause,
        row: &mut Row,
    ) -> Result<Option<Found<'s>>, Error> {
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
        if by_id.lone_node().is_some() {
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
}

/// The rows a match clause gives for one row, read one at a time.
pub(crate) struct RowMatches<'s> {
    source: Found<'s>,
    /// The row with the clause's variables null, which an optional match gives when it matches
    /// nothing.
    pub(crate) unmatched: Option<Row>,
}

/// Where the rows of a match clause come from.
pub(crate) enum Found<'s> {
    Done,
    /// The row of an ID lookup that needs no search, until it is read.
    One(Option<Row>),
    /// A search, whose matches must pass `filter`.
    Search {
        matches: Matches<'s>,
        filter: Option<&'s Expr>,
    },
}

impl RowMatches<'_> {
    /// The next row of the match, or `None` once there are no more.
    pub(crate) fn next<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
    ) -> Result<Option<Row>, Error> {
        let found = match &mut self.source {
            Found::Done => None,
            Found::One(row) => row.take(),
            Found::Search { matches, filter } => {
                let filter = *filter;
                matches
                    .next_kept(env, &mut |matched| match filter {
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
