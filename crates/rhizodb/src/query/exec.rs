use std::cell::Cell;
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
use super::datum::Holder;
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
use super::lookup::IdLookup;
use super::lookup::id_lookups;
use super::matcher::EachMatch;
use super::matcher::Matches;
use super::matcher::counted_nodes;
use super::packed::Packed;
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
use super::reap::Reaped;
use super::regex::Patterns;
use super::relationship_scan::Partial;
use super::relationship_scan::Prepared;
use super::relationship_scan::RelationshipScan;
use super::rows::Rows;
use super::scan::GroupScan;
use super::scan::HopGroupScan;
use super::scan::PlainScan;
use super::scan::ScanPlan;
use super::seek;
use super::shape::Shape;
use super::shape::admits;
use super::shape::procedure_parameter;
use super::stop;
use super::stop::Stop;
use super::stream::Sure;
use super::string::Counted;
use super::string::Ledger;
use super::string::StringValue;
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
    let rows = run(
        program,
        &now.stop,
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
    let _ledger = now.ledger.enter();
    Ledger::exempt(parameters);
    let slots = program.slot_count;
    let mut graveyard = Graveyard::default();
    let patterns = Patterns::default();
    Env::new(
        &*tx,
        slots,
        parameters,
        now,
        &graveyard,
        &patterns,
        &program.tokens,
        limits,
    )
    .check_closed(&program.closed)?;
    let mut writer = Writer {
        tx,
        slots,
        parameters,
        now,
        patterns: &patterns,
        program_tokens: &program.tokens,
        graveyard: &mut graveyard,
        limits,
        tokens: Default::default(),
        recent: Default::default(),
        holds: &program.holds,
        caches: Caches::default(),
        literal_values: Vec::new(),
    };
    let rows = run(
        program,
        &now.stop,
        |clauses, rows| writer.step(clauses, rows),
        |_, rows, _| Ok(Err(rows)),
    )?;
    let left = stop::first_steps();
    for node in now.stop.walk(&left, &graveyard.deleted_nodes) {
        tx.ensure_detached(*node?)?;
    }
    tx.check_unique()?;
    now.stop.check()?;
    let env = Env::new(
        &*tx,
        slots,
        parameters,
        now,
        &graveyard,
        &patterns,
        &program.tokens,
        limits,
    );
    materialize(&env, &graveyard, &program.columns, rows)
}

pub(crate) type Outputs = Result<Rows, Rows>;

pub(crate) fn run<C>(
    program: &Program<C>,
    stop: &Stop,
    mut apply: impl FnMut(&[C], Rows) -> Result<(Rows, usize), Error>,
    mut finish: impl FnMut(&[C], Rows, &[Slot]) -> Result<Outputs, Error>,
) -> Result<Rows, Error> {
    let left = stop::first_steps();
    let mut results = Vec::new();
    'parts: for part in &program.parts {
        let mut part_rows = Rows::new();
        let mut rows = Rows::one(vec![Datum::Null; program.slot_count]);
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
        let mut output = Output::new(&part.output);
        for row in stop.walk(&left, rows) {
            part_rows.push(output.take(row?));
        }
        results.push(part_rows);
    }
    combine(program.combine, results, stop, &left)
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

/// How [`Env::read_clauses_at`] applies the clauses at a point of a pipeline. Every way but
/// the last applies more than the first clause or reads it in a way of its own form.
pub(crate) enum ReadRoute<'q> {
    /// A match and the aggregating projection after it, which gathers its groups as
    /// [`Env::group_route`] says.
    Groups {
        found: &'q MatchClause,
        projection: &'q Projection,
        keys: &'q [(Expr, Slot)],
        aggregates: &'q [(Aggregate, Slot)],
        finals: &'q [(Expr, Slot)],
    },
    /// A node scan of a match fed straight into the plain projection after it.
    ScanProject(Box<PlainScan<'q>>),
    /// A node scan of a match that tests the columns its filter reads.
    ScanMatch(Box<ScanPlan<'q>>),
    /// The first this many clauses, which pass on rows one at a time.
    Stream(usize),
    /// `UNWIND` and the ID lookups after it, read for every item at once. When a value met is
    /// not of a form a lookup reads, `UNWIND` runs on its own.
    UnwindLookups {
        expr: &'q Expr,
        slot: Slot,
        lookups: Vec<IdLookup<'q>>,
    },
    /// The first clause on its own.
    Apply,
}

impl ReadRoute<'_> {
    /// The name `EXPLAIN` gives this way of applying clauses.
    pub(crate) fn operator(&self) -> &'static str {
        match self {
            Self::Groups { .. } => "Aggregate",
            Self::ScanProject(_) => "NodeScanProject",
            Self::ScanMatch(_) => "NodeScan",
            Self::Stream(_) => "Stream",
            Self::UnwindLookups { .. } => "UnwindLookup",
            Self::Apply => "Apply",
        }
    }
}

/// How the groups of an aggregating projection over a match are gathered, each way but the last
/// answering only matches of its own form.
pub(crate) enum GroupRoute<'p, 'q> {
    /// Counting the nodes with a label, or every node, from what commits keep.
    CountedNodes(Option<&'q str>),
    /// Folding relationship chunks in ID order, or matching from each start node when a value
    /// met could make the result depend on order.
    RelationshipChunks(RelationshipScan<'q>),
    /// Scanning the start nodes' columns.
    NodeScan(GroupScan<'p, 'q>),
    /// Scanning the start nodes' columns and reading the one hop from each.
    HopScan(HopGroupScan<'p, 'q>),
    /// Matching from each input row and adding each match.
    EachMatch,
}

impl GroupRoute<'_, '_> {
    /// The name `EXPLAIN` gives this way of gathering groups.
    pub(crate) fn operator(&self) -> &'static str {
        match self {
            Self::CountedNodes(_) => "NodeCount",
            Self::RelationshipChunks(_) => "RelationshipChunkAggregate",
            Self::NodeScan(_) => "NodeScanAggregate",
            Self::HopScan(_) => "HopScanAggregate",
            Self::EachMatch => "MatchAggregate",
        }
    }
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
        .map(|value| env.value(value, graveyard))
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
        run(
            program,
            &self.now.stop,
            |clauses, rows| {
                self.read_run(
                    &clauses.iter().collect::<Vec<_>>(),
                    rows,
                    |clauses, streamed, rows| self.read_clauses_at(clauses, streamed, rows),
                )
            },
            |clauses, rows, output| self.finish_match(clauses, rows, output),
        )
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
                        return Ok((self.in_turn(&clauses[..2], rows)?, 2));
                    }
                    groups => groups?,
                };
                let rows = groups.finish(self, finals)?;
                Ok((self.arrange(projection, rows)?, 2))
            }
            ReadRoute::ScanProject(plan) => Ok((self.scan_plain(*plan, &rows)?, 2)),
            ReadRoute::ScanMatch(plan) => Ok((self.scan_match(*plan, &rows)?, 1)),
            ReadRoute::Stream(count) => Ok((self.stream_clauses(&clauses[..count], rows)?, count)),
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

    /// How [`Env::read_clauses_at`] applies the first of `clauses` and the clauses after it
    /// that it feeds without collecting rows, given what [`Env::streamed`] gives for `clauses`.
    /// `clauses` holds at least one clause.
    #[inline(always)]
    pub(crate) fn read_route<'q>(
        &self,
        clauses: &[&'q ReadClause],
        streamed: Option<usize>,
    ) -> Result<ReadRoute<'q>, Error> {
        match clauses.first() {
            Some(ReadClause::Match(_) | ReadClause::Unwind { .. }) => {
                self.fused_route(clauses, streamed)
            }
            _ => Ok(match streamed.filter(|count| *count > 1) {
                Some(count) => ReadRoute::Stream(count),
                None => ReadRoute::Apply,
            }),
        }
    }

    /// [`Env::read_route`] when `clauses` begins with a match or an `UNWIND`, the only clauses
    /// that begin a way of their own.
    pub(crate) fn fused_route<'q>(
        &self,
        clauses: &[&'q ReadClause],
        streamed: Option<usize>,
    ) -> Result<ReadRoute<'q>, Error> {
        let (Some(&clause), next) = (clauses.first(), clauses.get(1).copied()) else {
            return Ok(ReadRoute::Apply);
        };
        if let (ReadClause::Match(found), Some(ReadClause::Project(projection))) = (clause, next)
            && !found.optional
            && let Items::Aggregate {
                keys,
                aggregates,
                finals,
            } = &projection.items
        {
            return Ok(ReadRoute::Groups {
                found,
                projection,
                keys,
                aggregates,
                finals,
            });
        }
        if let ReadClause::Match(found) = clause
            && let Some(scan) = self.node_scan(found)?
        {
            if let Some(ReadClause::Project(projection)) = next
                && streamed.is_none_or(|count| count <= 2)
                && let Some(plan) = self.plain_scan(scan, found, projection)?
            {
                return Ok(ReadRoute::ScanProject(Box::new(plan)));
            }
            if streamed.is_none()
                && let Some(plan) = self.scan_plan(scan, found)?
            {
                return Ok(ReadRoute::ScanMatch(Box::new(plan)));
            }
        }
        if let Some(count) = streamed.filter(|count| *count > 1) {
            return Ok(ReadRoute::Stream(count));
        }
        if let ReadClause::Unwind { expr, slot } = clause
            && self.streams()
        {
            let lookups = id_lookups(clauses[1..].iter().copied());
            if !lookups.is_empty() {
                return Ok(ReadRoute::UnwindLookups {
                    expr,
                    slot: *slot,
                    lookups,
                });
            }
        }
        Ok(ReadRoute::Apply)
    }

    /// What [`Env::read_clauses_at`] gives for a match and the aggregating projection after it
    /// when a scan of relationship chunks answers them, or `None` when it does not.
    /// `run` folds the relationship chunks, as [`Prepared::fold_all`] does.
    pub(crate) fn relationship_clauses(
        &self,
        clauses: &[&ReadClause],
        rows: &[Row],
        run: impl FnOnce(&Prepared) -> Result<Option<Partial>, Error>,
    ) -> Result<Option<(Rows, usize)>, Error> {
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
        let Some(scan) = self.relationship_scan(found, keys, aggregates, rows.len()) else {
            return Ok(None);
        };
        let Some(groups) = self.relationship_groups(scan, keys, aggregates, run)? else {
            return Ok(None);
        };
        let rows = groups.finish(self, finals)?;
        Ok(Some((self.arrange(projection, rows)?, 2)))
    }

    /// How [`Env::match_groups`] gathers the groups of the aggregating projection with `keys`
    /// and `aggregates` over the matches of `found` from `inputs` rows.
    pub(crate) fn group_route<'p, 'q>(
        &self,
        found: &'q MatchClause,
        keys: &'p [(Expr, Slot)],
        aggregates: &'p [(Aggregate, Slot)],
        inputs: usize,
    ) -> Result<GroupRoute<'p, 'q>, Error>
    where
        'p: 'q,
    {
        if let Some(label) = counted_label(found, keys, aggregates) {
            return Ok(GroupRoute::CountedNodes(label));
        }
        if let Some(scan) = self.relationship_scan(found, keys, aggregates, inputs) {
            return Ok(GroupRoute::RelationshipChunks(scan));
        }
        self.scanned_group_route(found, keys, aggregates)
    }

    /// [`Env::group_route`] past the ways that answer the groups without matching: a scan of
    /// the start nodes, or of them and one hop, else each match. A fold of relationship chunks
    /// that meets a value it cannot fold in any order goes on this way.
    pub(crate) fn scanned_group_route<'p, 'q>(
        &self,
        found: &'q MatchClause,
        keys: &'p [(Expr, Slot)],
        aggregates: &'p [(Aggregate, Slot)],
    ) -> Result<GroupRoute<'p, 'q>, Error>
    where
        'p: 'q,
    {
        if let Some(scan) = self.node_scan(found)?
            && let Some(plan) = self.group_scan(scan, found, keys, aggregates)?
        {
            return Ok(GroupRoute::NodeScan(plan));
        }
        if let Some(plan) = self.hop_group_scan(found, keys, aggregates)? {
            return Ok(GroupRoute::HopScan(plan));
        }
        Ok(GroupRoute::EachMatch)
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
        let mut route = self.group_route(found, keys, aggregates, rows.len())?;
        #[cfg(test)]
        let chosen = route.operator();
        if let GroupRoute::RelationshipChunks(scan) = route {
            if let Some(groups) = self.relationship_groups(scan, keys, aggregates, |prepared| {
                prepared.fold_all(self.tx, &self.now.stop)
            })? {
                #[cfg(test)]
                super::explain::taken(chosen);
                return Ok(groups);
            }
            route = self.scanned_group_route(found, keys, aggregates)?;
        }
        #[cfg(test)]
        super::explain::taken(route.operator());
        match route {
            GroupRoute::CountedNodes(label) => {
                let mut groups = self.groups(keys, aggregates);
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
            GroupRoute::NodeScan(plan) => return self.scan_groups(plan, rows),
            GroupRoute::HopScan(plan) => return self.hop_groups(plan, rows),
            GroupRoute::RelationshipChunks(_) | GroupRoute::EachMatch => {}
        }
        let mut groups = self.groups(keys, aggregates);
        let mut each = EachMatch::new(|matched: &Row| {
            let keep = match &found.filter {
                Some(filter) => self.predicate(filter, matched)?,
                None => true,
            };
            if keep {
                groups.add(self, matched)?;
            }
            Ok(())
        });
        for row in self.walk(rows) {
            self.match_patterns(&found.patterns, row?, &mut each)?;
        }
        Ok(groups)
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

    fn apply_read(&self, clause: &ReadClause, rows: Rows) -> Result<Rows, Error> {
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

    fn call_subquery(&self, call: &CallSubquery<ReadClause>, rows: Rows) -> Result<Rows, Error> {
        if call.table {
            let mut parts = Vec::new();
            for branch in &call.branches {
                let mut inner = rows.clone();
                for clause in &branch.clauses {
                    inner = self.read_clause(clause, inner)?;
                }
                parts.push(branch_rows(branch, inner, &self.now.stop, self.ticks())?);
            }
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
        let mut parts = Vec::new();
        for branch in &call.branches {
            let mut inner = Rows::one(row.clone());
            for clause in &branch.clauses {
                inner = self.read_clause(clause, inner)?;
            }
            parts.push(branch_rows(branch, inner, &self.now.stop, self.ticks())?);
        }
        extend_row(call, row, parts, out, &self.now.stop, self.ticks())
    }

    fn call_procedure(&self, call: &CallClause, rows: Rows) -> Result<Rows, Error> {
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

    fn project(&self, projection: &Projection, rows: Rows) -> Result<Rows, Error> {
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

    /// Turns a runtime value into a public value, reading graph elements as they are now and
    /// deleted ones as they were when deleted.
    pub(crate) fn value(&self, value: Datum, graveyard: &Graveyard) -> Result<Value, Error> {
        Ok(match value {
            Datum::Null => Value::Null,
            Datum::Boolean(value) => Value::Boolean(value),
            Datum::Integer(value) => Value::Integer(value),
            Datum::Float(value) => Value::Float(value),
            Datum::String(value) => Value::String(value),
            Datum::LongString(value) => Value::String(StringValue::Shared(value).into_string()),
            Datum::Bytes(value) => Value::Bytes(
                Arc::try_unwrap(value).map_or_else(|value| Vec::clone(&value), Counted::into_inner),
            ),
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
pub(crate) struct CallRows<'s> {
    call: &'s CallClause,
    /// Whether the procedure has no outputs, so the call gives the row itself once.
    pub(crate) whole: bool,
    /// The row the call extends, until the call gives no more rows.
    pub(crate) row: Option<Row>,
    results: super::rows::Taken,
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
