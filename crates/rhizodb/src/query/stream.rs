use std::borrow::Cow;
use std::cell::Cell;
use std::cmp::Ordering;
use std::sync::Arc;

use crate::error::Error;
use crate::gql::ast::BinaryOp;
use crate::gql::ast::SortDirection;
use crate::gql::ast::UnionKind;
use crate::storage::ReadTransaction;

use super::aggregate::Groups;
use super::datum::Datum;
use super::datum::Measured;
use super::eval::Env;
use super::eval::Row;
use super::eval::set;
use super::exec::CallRows;
use super::exec::RowMatches;
use super::exec::branch_rows;
use super::exec::rank;
use super::functions::Function;
use super::functions::RangeItems;
use super::functions::range_items;
use super::keys::KeySet;
use super::packed::Packed;
use super::packed::sift_down;
use super::packed::sift_up;
use super::plan::AggregateFunction;
use super::plan::CallClause;
use super::plan::CallSubquery;
use super::plan::Clause;
use super::plan::Expr;
use super::plan::Holds;
use super::plan::Items;
use super::plan::Labels;
use super::plan::MatchClause;
use super::plan::NodePattern;
use super::plan::PatternPart;
use super::plan::Pipeline;
use super::plan::Projection;
use super::plan::ReadClause;
use super::plan::Slot;
use super::plan::UpdateClause;
use super::rows::Rows;
use super::scan::Input;
use super::scan::ScanRows;
use super::seek;
use super::stop::Stop;
use super::stop::stopped;

/// How a streamed run ended: with every row it gave passed on, or unfinished, so its clauses
/// must run in turn instead. A run ends unfinished when a stage cannot start, or with an error
/// that applying its clauses in turn might raise differently.
pub(crate) enum Streamed {
    Done,
    Redo,
}

/// One clause of a streamed run, with what it keeps between rows.
pub(crate) struct Stage<'c> {
    clause: &'c ReadClause,
    state: State<'c>,
    /// Whether an error it raises is the one applying the clauses in turn raises.
    pub(crate) exact: bool,
}

enum State<'c> {
    /// Passes on each row it gives as it gives it.
    Pass,
    /// A match, which reads its start nodes as a column scan while `scans` holds.
    Match { scans: bool },
    /// A projection without `ORDER BY` or aggregates.
    Plain(Plain),
    /// A projection with `ORDER BY`, holding the rows it may give until its input ends.
    Sorted(Sorted),
    /// An aggregating projection, holding its groups until its input ends.
    Grouped(Groups<'c>),
}

struct Plain {
    skip: usize,
    /// `SKIP` plus `LIMIT`, the rows it reads before it gives no more.
    pub(crate) kept: Option<usize>,
    seen: Option<KeySet>,
    /// The rows counted toward `SKIP` and `LIMIT` so far.
    pub(crate) passed: usize,
    /// Whether no item can fail on a row, so a row past the limit need not be evaluated once
    /// one row was.
    pub(crate) sure: bool,
    evaluated: bool,
    /// Whether it may stop the clauses before it once it has its rows.
    pub(crate) stops: bool,
}

/// What a projection with `ORDER BY` holds while its input lasts: with a `LIMIT`, only the
/// `SKIP` plus `LIMIT` rows that rank first so far, in a heap whose top ranks last.
pub(crate) struct Sorted {
    skip: usize,
    limit: Option<usize>,
    /// How many rows it holds at most.
    pub(crate) kept: usize,
    seen: Option<KeySet>,
    rows: Packed,
    slots: usize,
    ranks: Vec<Held>,
    /// The sort keys of the row it reads, reused from row to row, with a null for each key that
    /// only names a slot of the row, which ranks by the row's own slot instead of a copy of it.
    pub(crate) keys: Vec<Datum>,
    /// How many rows it ranked, which gives each the position that breaks ties.
    pub(crate) ranked: usize,
    /// The first error a sort key raised. Applying the clauses in turn evaluates the items of
    /// every row before any sort key, so it is raised only once the input ends.
    pub(crate) failed: Option<Error>,
}

#[derive(Clone, Copy, Debug)]
struct Held {
    position: usize,
    row: usize,
}

impl Sorted {
    fn new(skip: usize, limit: Option<usize>, distinct: bool) -> Self {
        Self {
            skip,
            limit,
            kept: limit.map_or(usize::MAX, |limit| skip.saturating_add(limit)),
            seen: distinct.then(KeySet::default),
            rows: Packed::default(),
            slots: 0,
            ranks: Vec::new(),
            keys: Vec::new(),
            ranked: 0,
            failed: None,
        }
    }

    /// How many rows it holds.
    pub(crate) fn len(&self) -> usize {
        self.ranks.len()
    }

    fn clear(&mut self) {
        self.rows = Packed::default();
        self.ranks = Vec::new();
    }

    /// Ranks `row`, whose sort keys are in [`Sorted::keys`], keeping it while it is among the
    /// first [`Sorted::kept`] rows.
    pub(crate) fn offer(&mut self, order_by: &[(Expr, SortDirection)], row: Row) {
        let position = self.ranked;
        self.ranked += 1;
        if self.ranks.len() < self.kept {
            self.slots = row.len();
            let row = self.rows.push(row.into_iter().chain(self.keys.drain(..)));
            self.ranks.push(Held { position, row });
            if self.limit.is_some() {
                let (rows, slots) = (&self.rows, self.slots);
                sift_up(&mut self.ranks, |a, b| compare(order_by, rows, slots, a, b));
            }
        } else if let Some(&last) = self.ranks.first() {
            let (last_row, last_keys) = self.rows.row(last.row).split_at(self.slots);
            if rank(
                order_by,
                (&self.keys, &row, position),
                (last_keys, last_row, last.position),
            ) == Ordering::Less
            {
                self.rows
                    .replace(last.row, row.into_iter().chain(self.keys.drain(..)));
                self.ranks[0].position = position;
                let (rows, slots) = (&self.rows, self.slots);
                sift_down(&mut self.ranks, |a, b| compare(order_by, rows, slots, a, b));
            }
        }
    }

    /// The rows it holds, in order, or the first error a sort key raised.
    pub(crate) fn finish(
        &mut self,
        order_by: &[(Expr, SortDirection)],
        stop: &Stop,
        left: &Cell<u32>,
    ) -> Result<Rows, Error> {
        if let Some(error) = self.failed.take() {
            return Err(error);
        }
        let mut ranks = std::mem::take(&mut self.ranks);
        let mut rows = std::mem::take(&mut self.rows);
        let slots = self.slots;
        stop.sort_by(
            left,
            &mut ranks,
            #[inline(always)]
            |a, b| compare(order_by, &rows, slots, *a, *b),
        )?;
        let mut sorted = Rows::with_capacity(ranks.len());
        for held in stop.walk(left, &ranks) {
            sorted.push(rows.take(held?.row).take(slots).collect());
        }
        Ok(sorted)
    }
}

fn compare(
    order_by: &[(Expr, SortDirection)],
    rows: &Packed,
    slots: usize,
    a: Held,
    b: Held,
) -> Ordering {
    let (a_row, a_keys) = rows.row(a.row).split_at(slots);
    let (b_row, b_keys) = rows.row(b.row).split_at(slots);
    rank(
        order_by,
        (a_keys, a_row, a.position),
        (b_keys, b_row, b.position),
    )
}

/// The stages of a streamed run and where it stands, which [`Stream::next`] moves on one row
/// past the last stage at a time.
pub(crate) struct Stream<'s, 'e> {
    stages: Vec<Stage<'s>>,
    /// Whether an error a reader of the rows past the last stage raises is the one applying the
    /// clauses in turn raises.
    pub(crate) exact: bool,
    /// The stage the first error came from.
    pub(crate) failed: Option<usize>,
    /// What gives the rows the stages read next, each with the stage that reads its rows, that
    /// stage rising from the bottom of the stack to the top. The top one gives the next row.
    pub(crate) cursors: Vec<(usize, Cursor<'s, 'e>)>,
    finished: usize,
}

/// What gives a stage its rows: the input of the run, the rows a holding stage held or a
/// subquery gave, or the rows a stage that may give many for one row gives for it.
pub(crate) enum Cursor<'s, 'e> {
    Input(std::slice::Iter<'s, Row>),
    Held(super::rows::Taken),
    Scan(ScanRows<'s, 'e>),
    Match(RowMatches<'s>),
    Unwind(Unwound),
    Call(CallRows<'s>),
    Subquery(Box<Subquery<'s, 'e>>),
}

/// The rows a `CALL` subquery gives for one row, read from each branch in turn as they come:
/// the row extended with each row a branch returns, or the row itself once for an `OPTIONAL
/// CALL` whose branches return none. A branch runs once the one before it has given its rows,
/// streamed when it can and otherwise whole.
pub(crate) struct Subquery<'s, 'e> {
    call: &'s CallSubquery<ReadClause>,
    row: Row,
    branches: std::slice::Iter<'s, Pipeline<ReadClause>>,
    run: Option<Branch<'s, 'e>>,
    gave: bool,
}

enum Branch<'s, 'e> {
    Streamed(&'s Pipeline<ReadClause>, Stream<'s, 'e>),
    Whole(super::rows::Taken),
}

impl<'s, 'e> Subquery<'s, 'e> {
    fn next<T: ReadTransaction>(&mut self, env: &Env<'e, T>) -> Result<Option<Row>, Error> {
        loop {
            let values = match &mut self.run {
                Some(Branch::Streamed(branch, run)) => run.next(env)?.map(|returned| {
                    branch
                        .output
                        .iter()
                        .map(|slot| returned.get(*slot).cloned().unwrap_or(Datum::Null))
                        .collect::<Row>()
                }),
                Some(Branch::Whole(rows)) => rows.next(),
                None => None,
            };
            if let Some(values) = values {
                self.gave = true;
                let mut next = self.row.clone();
                for (slot, value) in self.call.outputs.iter().zip(values) {
                    set(&mut next, *slot, value);
                }
                return Ok(Some(next));
            }
            let Some(branch) = self.branches.next() else {
                self.run = None;
                if self.gave || !self.call.optional {
                    return Ok(None);
                }
                self.gave = true;
                return Ok(Some(self.row.clone()));
            };
            self.run = Some(match env.branch_run(branch, &self.row) {
                Some(run) => Branch::Streamed(branch, run),
                None => Branch::Whole(env.whole_branch(branch, &self.row)?.into_iter()),
            });
        }
    }
}

/// The rows `UNWIND` gives for one row: the row with each item in `slot` in turn.
pub(crate) struct Unwound {
    row: Row,
    slot: Slot,
    items: Unwinding,
}

/// The items `UNWIND` gives for one row, one at a time.
pub(crate) enum Unwinding {
    Range(RangeItems),
    List(Arc<Measured<Vec<Datum>>>, usize),
}

impl Iterator for Unwinding {
    type Item = Datum;

    fn next(&mut self) -> Option<Datum> {
        match self {
            Self::Range(items) => items.next().map(Datum::Integer),
            Self::List(items, at) => {
                let item = items.get(*at).cloned();
                *at += 1;
                item
            }
        }
    }
}

impl<'s, 'e> Cursor<'s, 'e> {
    fn next<T: ReadTransaction>(
        &mut self,
        env: &Env<'e, T>,
    ) -> Result<Option<Cow<'s, Row>>, Error> {
        Ok(match self {
            Self::Input(rows) => rows.next().map(Cow::Borrowed),
            Self::Held(rows) => rows.next().map(Cow::Owned),
            Self::Scan(scanned) => scanned.next(env)?.map(Cow::Owned),
            Self::Match(matched) => matched.next(env)?.map(Cow::Owned),
            Self::Unwind(unwound) => unwound.next(env)?.map(Cow::Owned),
            Self::Call(called) => called.next(env)?.map(Cow::Owned),
            Self::Subquery(subquery) => subquery.next(env)?.map(Cow::Owned),
        })
    }
}

impl Unwound {
    fn next<T: ReadTransaction>(&mut self, env: &Env<'_, T>) -> Result<Option<Row>, Error> {
        let Some(item) = self.items.next() else {
            return Ok(None);
        };
        let mut next = self.row.clone();
        set(&mut next, self.slot, item);
        if env.stops(1) {
            return env.stopped();
        }
        Ok(Some(next))
    }
}

impl Stream<'_, '_> {
    /// What a streamed run that failed with `error` gives: the error when applying the clauses in
    /// turn raises it too or when the query was stopped, and otherwise a run that starts over in
    /// turn. Kept out of [`Env::each_row`], whose frame stays on the stack while a subquery runs.
    #[inline(never)]
    pub(crate) fn after_error(&self, error: Error) -> Result<Streamed, Error> {
        match self.redoes(&error) {
            true => Ok(Streamed::Redo),
            false => Err(error),
        }
    }

    /// Whether the run must start over after it failed with `error`, which applying its clauses
    /// in turn might raise differently, unless the query was stopped.
    pub(crate) fn redoes(&self, error: &Error) -> bool {
        !self.failed.is_some_and(|at| self.exact(at)) && !stopped(error)
    }

    /// Whether some error of the run might differ from the one applying its clauses in turn
    /// raises, so the run may start over.
    pub(crate) fn may_redo(&self) -> bool {
        !self.exact || self.stages.iter().any(|stage| !stage.exact)
    }
}

impl<T: ReadTransaction> Env<'_, T> {
    /// How many of `clauses`, the rest of a pipeline, a streamed run takes: up to the last
    /// projection that limits or aggregates its rows before a table call, which then never
    /// holds the rows the clauses before it give. `None` when no such projection comes first.
    pub(crate) fn streamed(&self, clauses: &[&ReadClause]) -> Option<usize> {
        if !self.streams() {
            return None;
        }
        let mut end = None;
        for (at, clause) in clauses.iter().enumerate() {
            match clause {
                ReadClause::CallSubquery(call) if call.table => break,
                ReadClause::Project(projection)
                    if projection.limit.is_some()
                        || matches!(projection.items, Items::Aggregate { .. }) =>
                {
                    end = Some(at + 1);
                }
                _ => {}
            }
        }
        end
    }

    /// Whether rows may stream through clauses, which they do unless evaluation only looks for
    /// type errors.
    pub(crate) fn streams(&self) -> bool {
        self.check.is_none() && !batch_only()
    }

    /// The items `UNWIND expr` gives for `row`, or `None` when `expr` is a `range()` that gives
    /// null. A `range()` gives its integers one at a time instead of building the list.
    pub(crate) fn unwinding(&self, expr: &Expr, row: &Row) -> Result<Option<Unwinding>, Error> {
        if let Expr::Call(Function::Range, args) = expr {
            let args = args
                .iter()
                .map(|arg| self.eval(arg, row))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(range_items(args, self.limits)?.map(Unwinding::Range));
        }
        let items = match self.eval(expr, row)? {
            Datum::Null => Arc::default(),
            Datum::List(items) => items,
            other => Arc::new(vec![other].into()),
        };
        Ok(Some(Unwinding::List(items, 0)))
    }

    /// Whether the streamed run of `clauses` from one row, which [`Env::streamed`] gave as
    /// `streamed`, stops reading its first clause once a `LIMIT` has its rows.
    pub(crate) fn stops_early(&self, clauses: &[&ReadClause], streamed: Option<usize>) -> bool {
        let Some(count) = streamed else {
            return false;
        };
        let sure = Sure::new(self);
        let mut stops = false;
        sure.exactly(&clauses[..count], true, |clause, exact| {
            stops |= exact
                && matches!(clause, ReadClause::Project(projection)
                    if projection.order_by.is_empty() && projection.limit.is_some()
                        && sure.plain(projection));
            Some(())
        });
        stops
    }

    /// Applies `clauses`, which [`Env::streamed`] took, passing each row from one clause to
    /// the next as it comes, and says how many it applied. A run that must start over applies
    /// only the first clause to every row, so the caller counts what that clause holds as it
    /// counts any clause applied in turn, and then streams the rest again.
    pub(crate) fn stream_clauses(
        &self,
        clauses: &[&ReadClause],
        rows: Rows,
    ) -> Result<(Rows, usize), Error> {
        let mut out = Rows::new();
        match self.each_row(clauses, &rows, &mut |row, _| {
            out.push(row);
            Ok(true)
        })? {
            Streamed::Done => Ok((out, clauses.len())),
            Streamed::Redo => match clauses.first() {
                Some(first) => Ok((self.apply_read(first, rows)?, 1)),
                None => Ok((rows, 0)),
            },
        }
    }

    /// Applies `clauses` one at a time, each to every row.
    pub(crate) fn in_turn(&self, clauses: &[&ReadClause], mut rows: Rows) -> Result<Rows, Error> {
        for clause in clauses {
            rows = self.read_clause(clause, rows)?;
        }
        Ok(rows)
    }

    /// Passes the rows that `clauses` give from `rows` to `sink` in the order applying them in
    /// turn gives them, without collecting the rows between clauses. `sink` also learns whether
    /// it may stop the run, which holds when no row it would leave unread could fail, and stops
    /// it by returning false.
    pub(crate) fn each_row(
        &self,
        clauses: &[&ReadClause],
        rows: &[Row],
        sink: &mut dyn FnMut(Row, bool) -> Result<bool, Error>,
    ) -> Result<Streamed, Error> {
        let Some((stages, exact)) = self.stages(clauses, rows.len() == 1) else {
            return Ok(Streamed::Redo);
        };
        let mut stream = Stream::new(stages, exact);
        let held = self.held.get();
        let ran = stream.start(self, rows).and_then(|()| {
            while let Some(row) = stream.next(self)? {
                let more = sink(row, exact).inspect_err(|_| stream.fail(stream.stages.len()))?;
                if !more {
                    stream.cursors.clear();
                }
            }
            Ok(())
        });
        self.held.set(held);
        match ran {
            Ok(()) => Ok(Streamed::Done),
            Err(error) => stream.after_error(error),
        }
    }

    /// The stages of a streamed run of `clauses` and whether an error the sink raises is exact.
    /// `None` when a stage cannot start, as when its `LIMIT` fails, so the clauses run in turn
    /// instead. Kept out of [`Env::each_row`], whose frame stays on the stack while a subquery
    /// nested in the run's expressions runs.
    #[inline(never)]
    pub(crate) fn stages<'c>(
        &self,
        clauses: &[&'c ReadClause],
        single: bool,
    ) -> Option<(Vec<Stage<'c>>, bool)> {
        let sure = Sure::new(self);
        let mut stages = Vec::with_capacity(clauses.len());
        let exact = sure.exactly(clauses, single, |clause, exact| {
            stages.push(self.stage(&sure, clause, exact).ok()?);
            Some(())
        })?;
        if stages
            .iter()
            .any(|stage| matches!(&stage.state, State::Plain(plain) if plain.stops))
        {
            self.stopping_at_limit();
        }
        Some((stages, exact))
    }

    fn stage<'c>(
        &self,
        sure: &Sure<'_, '_, T>,
        clause: &'c ReadClause,
        exact: bool,
    ) -> Result<Stage<'c>, Error> {
        let state = match clause {
            ReadClause::Project(projection) => match &projection.items {
                Items::Aggregate {
                    keys, aggregates, ..
                } => State::Grouped(Groups::new(keys, aggregates, self.limits)),
                Items::Plain(_) if !projection.order_by.is_empty() => {
                    let (skip, limit) = self.window(projection)?;
                    State::Sorted(Sorted::new(skip, limit, projection.distinct))
                }
                Items::Plain(_) => {
                    let (skip, limit) = self.window(projection)?;
                    let kept = limit.map(|limit| skip.saturating_add(limit));
                    let sure = sure.plain(projection);
                    State::Plain(Plain {
                        skip,
                        kept,
                        seen: projection.distinct.then(KeySet::default),
                        passed: 0,
                        sure,
                        evaluated: false,
                        stops: exact && sure,
                    })
                }
            },
            ReadClause::Match(found) => State::Match {
                scans: self.node_scan(found)?.is_some(),
            },
            _ => State::Pass,
        };
        Ok(Stage {
            clause,
            state,
            exact,
        })
    }
}

impl<'e, T: ReadTransaction> Env<'e, T> {
    /// A streamed run of `branch` given `row` as its input, or `None` when it cannot stream,
    /// as when a stage cannot start or an error of the run might differ from the one applying
    /// its clauses in turn raises.
    #[inline(never)]
    pub(crate) fn branch_run<'c>(
        &self,
        branch: &'c Pipeline<ReadClause>,
        row: &Row,
    ) -> Option<Stream<'c, 'e>> {
        let sure = Sure::new(self);
        let clauses: Vec<&ReadClause> = branch.clauses.iter().collect();
        let mut stages = Vec::with_capacity(clauses.len());
        let exact = sure.exactly(&clauses, true, |clause, exact| {
            stages.push(self.stage(&sure, clause, exact).ok()?);
            Some(())
        })?;
        let mut run = Stream::new(stages, exact);
        if run.may_redo() {
            return None;
        }
        run.start_owned(Rows::one(row.clone()));
        Some(run)
    }

    /// The output values of each row `branch` returns from `row`, with its clauses applied in
    /// turn.
    #[inline(never)]
    pub(crate) fn whole_branch(
        &self,
        branch: &Pipeline<ReadClause>,
        row: &Row,
    ) -> Result<Rows, Error> {
        let mut rows = Rows::one(row.clone());
        for clause in &branch.clauses {
            rows = self.read_clause(clause, rows)?;
        }
        branch_rows(branch, rows, &self.now.stop, self.ticks())
    }
}

/// Whether a clause holds every row it reads before it gives any.
pub(crate) fn breaks(clause: &ReadClause) -> bool {
    matches!(clause, ReadClause::Project(projection)
        if !projection.order_by.is_empty() || matches!(projection.items, Items::Aggregate { .. }))
}

/// Whether a streamed run reads the rows of `call` from each row as its branches give them,
/// rather than all of them at once: a call that extends each row with the rows of branches
/// that hold none of their own and that `UNION ALL` or a conditional query joins, if any.
pub(crate) fn lazy(call: &CallSubquery<ReadClause>) -> bool {
    !call.table
        && !call.outputs.is_empty()
        && call.combine == UnionKind::All
        && call.branches.iter().all(|branch| {
            branch.clauses.iter().all(|clause| match clause {
                ReadClause::Project(projection) => !breaks(clause) && !projection.distinct,
                ReadClause::CallSubquery(inner) => !inner.table,
                _ => true,
            })
        })
}

impl<'s, 'e> Stream<'s, 'e> {
    /// A run of `stages` that has yet to be given its input.
    pub(crate) fn new(stages: Vec<Stage<'s>>, exact: bool) -> Self {
        Self {
            stages,
            exact,
            failed: None,
            cursors: Vec::new(),
            finished: 0,
        }
    }

    /// Gives the run `rows` as its input, which its first stage reads as a column scan when
    /// it can.
    pub(crate) fn start<T: ReadTransaction>(
        &mut self,
        env: &Env<'e, T>,
        rows: &'s [Row],
    ) -> Result<(), Error> {
        let first = match self.scan_first(env, rows)? {
            Some(scanned) => (1, Cursor::Scan(scanned)),
            None => (0, Cursor::Input(rows.iter())),
        };
        self.cursors.push(first);
        Ok(())
    }

    /// Gives the run `rows` as its input, which it then owns.
    pub(crate) fn start_owned(&mut self, rows: Rows) {
        self.cursors.push((0, Cursor::Held(rows.into_iter())));
    }

    /// The next row past the last stage, in the order applying the clauses in turn gives it,
    /// or `None` once the run ends: the rows of the input first, and then, for each holding
    /// stage in order, the rows it held once its input ended.
    pub(crate) fn next<T: ReadTransaction>(
        &mut self,
        env: &Env<'e, T>,
    ) -> Result<Option<Row>, Error> {
        loop {
            if let Some(row) = self.drain(env)? {
                return Ok(Some(row));
            }
            let at = self.finished;
            if at == self.stages.len() {
                return Ok(None);
            }
            self.finished += 1;
            if let Some(rows) = self.held(env, at).inspect_err(|_| self.fail(at))? {
                self.cursors.push((at + 1, Cursor::Held(rows.into_iter())));
            }
        }
    }

    /// The scan that gives the first stage, a match that reads its start nodes as a column
    /// scan, its rows for every input row at once.
    #[inline(never)]
    pub(crate) fn scan_first<T: ReadTransaction>(
        &mut self,
        env: &Env<'e, T>,
        rows: &'s [Row],
    ) -> Result<Option<ScanRows<'s, 'e>>, Error> {
        let Some(Stage {
            clause: ReadClause::Match(found),
            state: State::Match { scans: true },
            ..
        }) = self.stages.first()
        else {
            return Ok(None);
        };
        let found: &'s MatchClause = found;
        let Some(scan) = env.node_scan(found).inspect_err(|_| self.fail(0))? else {
            return Ok(None);
        };
        let Some(plan) = env.scan_plan(scan, found).inspect_err(|_| self.fail(0))? else {
            self.stages[0].state = State::Match { scans: false };
            return Ok(None);
        };
        let scanned = env
            .scan_rows(plan, Input::Many(rows))
            .inspect_err(|_| self.fail(0))?;
        Ok(Some(scanned))
    }

    /// Reads the rows of the cursors, passing each through the stages after the cursor's, until
    /// one passes the last stage or no cursor is left.
    pub(crate) fn drain<T: ReadTransaction>(
        &mut self,
        env: &Env<'e, T>,
    ) -> Result<Option<Row>, Error> {
        while let Some((to, cursor)) = self.cursors.last_mut() {
            let to = *to;
            match cursor.next(env) {
                Ok(Some(row)) => {
                    if let Some(out) = self.feed(env, to, row)? {
                        return Ok(Some(out));
                    }
                }
                Ok(None) => {
                    self.cursors.pop();
                }
                Err(error) => {
                    self.fail(to - 1);
                    return Err(error);
                }
            }
        }
        Ok(None)
    }

    /// Records that stage `at`, or a reader of the rows past the last stage, raised an error,
    /// unless an earlier error was recorded.
    pub(crate) fn fail(&mut self, at: usize) {
        self.failed.get_or_insert(at);
    }

    /// Whether an error stage `at`, or the sink past the last stage, raises is exact.
    pub(crate) fn exact(&self, at: usize) -> bool {
        self.stages.get(at).map_or(self.exact, |stage| stage.exact)
    }

    /// The rows stage `at` gives once its input ends, when it holds them until then.
    #[inline(never)]
    pub(crate) fn held<T: ReadTransaction>(
        &mut self,
        env: &Env<'e, T>,
        at: usize,
    ) -> Result<Option<Rows>, Error> {
        let stage = &mut self.stages[at];
        let ReadClause::Project(projection) = stage.clause else {
            return Ok(None);
        };
        match &mut stage.state {
            State::Sorted(sorted) => {
                let rows = sorted.finish(&projection.order_by, &env.now.stop, env.ticks())?;
                env.page(projection, rows, sorted.skip, sorted.limit)
                    .map(Some)
            }
            State::Grouped(groups) => {
                let Items::Aggregate { finals, .. } = &projection.items else {
                    return Ok(None);
                };
                let groups = std::mem::replace(groups, Groups::new(&[], &[], env.limits));
                let rows = groups.finish(env, finals)?;
                env.arrange(projection, rows).map(Some)
            }
            State::Pass | State::Match { .. } | State::Plain(_) => Ok(None),
        }
    }

    /// Passes `row` through the stages from `at` on, as far as it goes, and counts a step for
    /// each stage it reaches. Each stage gives the row it passes on, or none when it holds or
    /// drops the row or opens a cursor whose rows go on instead. Gives the row that passed the
    /// last stage, if it did.
    pub(crate) fn feed<T: ReadTransaction>(
        &mut self,
        env: &Env<'e, T>,
        mut at: usize,
        mut row: Cow<'s, Row>,
    ) -> Result<Option<Row>, Error> {
        loop {
            let Some(stage) = self.stages.get(at) else {
                return Ok(Some(row.into_owned()));
            };
            if env.stops(1) {
                return env.stopped();
            }
            let passed = match stage.clause {
                ReadClause::Match(found) => self.found(env, at, found, row),
                ReadClause::Unwind { expr, slot } => self.unwind(env, at, expr, *slot, row),
                ReadClause::Filter(condition) => Self::filter(env, condition, row),
                ReadClause::Let(bindings) => Self::bind(env, bindings, row),
                ReadClause::Call(call) => self.call(env, at, call, row),
                ReadClause::CallSubquery(call) => self.call_subquery(env, at, call, row),
                ReadClause::Project(projection) => self.project(env, at, projection, row),
            };
            let Some(next) = passed.inspect_err(|_| self.fail(at))? else {
                return Ok(None);
            };
            row = next;
            at += 1;
        }
    }

    /// Puts `cursor`, which stage `at` opened, on top of the cursors.
    pub(crate) fn open(&mut self, at: usize, cursor: Cursor<'s, 'e>) -> Option<Cow<'s, Row>> {
        self.cursors.push((at + 1, cursor));
        None
    }

    #[inline(never)]
    fn found<T: ReadTransaction>(
        &mut self,
        env: &Env<'e, T>,
        at: usize,
        found: &'s MatchClause,
        row: Cow<'s, Row>,
    ) -> Result<Option<Cow<'s, Row>>, Error> {
        let row = row.into_owned();
        if matches!(self.stages[at].state, State::Match { scans: true }) && !env.joins(found)? {
            if let Some(scan) = env.node_scan(found)?
                && let Some(plan) = env.scan_plan(scan, found)?
            {
                let scanned = env.scan_rows(plan, Input::One(row))?;
                return Ok(self.open(at, Cursor::Scan(scanned)));
            }
            self.stages[at].state = State::Match { scans: false };
        }
        let matched = env.match_rows(found, row)?;
        Ok(self.open(at, Cursor::Match(matched)))
    }

    #[inline(never)]
    fn unwind<T: ReadTransaction>(
        &mut self,
        env: &Env<'e, T>,
        at: usize,
        expr: &Expr,
        slot: Slot,
        row: Cow<'s, Row>,
    ) -> Result<Option<Cow<'s, Row>>, Error> {
        let Some(items) = env.unwinding(expr, &row)? else {
            return Ok(None);
        };
        let unwound = Unwound {
            row: row.into_owned(),
            slot,
            items,
        };
        Ok(self.open(at, Cursor::Unwind(unwound)))
    }

    #[inline(never)]
    fn filter<T: ReadTransaction>(
        env: &Env<'e, T>,
        condition: &Expr,
        row: Cow<'s, Row>,
    ) -> Result<Option<Cow<'s, Row>>, Error> {
        if env.predicate(condition, &row)? {
            return Ok(Some(row));
        }
        Ok(None)
    }

    #[inline(never)]
    fn bind<T: ReadTransaction>(
        env: &Env<'e, T>,
        bindings: &[(Expr, Slot)],
        row: Cow<'s, Row>,
    ) -> Result<Option<Cow<'s, Row>>, Error> {
        let mut row = row.into_owned();
        for (expr, slot) in bindings {
            let value = env.eval(expr, &row)?;
            set(&mut row, *slot, value);
        }
        Ok(Some(Cow::Owned(row)))
    }

    #[inline(never)]
    fn call<T: ReadTransaction>(
        &mut self,
        env: &Env<'e, T>,
        at: usize,
        call: &'s CallClause,
        row: Cow<'s, Row>,
    ) -> Result<Option<Cow<'s, Row>>, Error> {
        let called = env.call_rows(call, row.into_owned())?;
        Ok(self.open(at, Cursor::Call(called)))
    }

    #[inline(never)]
    fn call_subquery<T: ReadTransaction>(
        &mut self,
        env: &Env<'e, T>,
        at: usize,
        call: &'s CallSubquery<ReadClause>,
        row: Cow<'s, Row>,
    ) -> Result<Option<Cow<'s, Row>>, Error> {
        let row = row.into_owned();
        if lazy(call) {
            let subquery = Subquery {
                call,
                branches: env.chosen(call, &row)?.iter(),
                row,
                run: None,
                gave: false,
            };
            return Ok(self.open(at, Cursor::Subquery(Box::new(subquery))));
        }
        let mut out = Rows::new();
        env.subquery_row(call, row, &mut out)?;
        Ok(self.open(at, Cursor::Held(out.into_iter())))
    }

    /// What a projection does with `row`. A plain projection that has its rows and may stop
    /// the stages before it drops every cursor, which all feed those stages. A cursor that a
    /// later stage opens for the last row still gives its rows.
    #[inline(never)]
    pub(crate) fn project<T: ReadTransaction>(
        &mut self,
        env: &Env<'e, T>,
        at: usize,
        projection: &'s Projection,
        row: Cow<'s, Row>,
    ) -> Result<Option<Cow<'s, Row>>, Error> {
        let state = &mut self.stages[at].state;
        if let State::Grouped(groups) = state {
            groups.add(env, &row)?;
            return Ok(None);
        }
        let Items::Plain(items) = &projection.items else {
            return Ok(None);
        };
        let evaluate = |row: &mut Row| -> Result<(), Error> {
            for (expr, slot) in items {
                let value = env.eval(expr, row)?;
                set(row, *slot, value);
            }
            Ok(())
        };
        let plain = match state {
            State::Sorted(sorted) => {
                let mut row = row.into_owned();
                evaluate(&mut row)?;
                sort_row(env, projection, sorted, row);
                return Ok(None);
            }
            State::Plain(plain) => plain,
            State::Pass | State::Match { .. } | State::Grouped(_) => return Ok(None),
        };
        if plain.kept.is_some_and(|kept| plain.passed >= kept) {
            if !plain.sure || !plain.evaluated {
                plain.evaluated = true;
                evaluate(&mut row.into_owned())?;
            }
            if plain.stops {
                self.cursors.clear();
            }
            return Ok(None);
        }
        let mut row = row.into_owned();
        plain.evaluated = true;
        evaluate(&mut row)?;
        if let Some(seen) = &mut plain.seen {
            match first_seen(env, seen, projection, &row) {
                Seen::First => {}
                Seen::Again => return Ok(None),
                Seen::Over => return env.exceeded(),
            }
        }
        let index = plain.passed;
        plain.passed += 1;
        if plain.stops && plain.kept.is_some_and(|kept| plain.passed >= kept) {
            self.cursors.clear();
        }
        if index < plain.skip {
            return Ok(None);
        }
        if let Some(filter) = &projection.filter
            && !env.predicate(filter, &row)?
        {
            return Ok(None);
        }
        Ok(Some(Cow::Owned(row)))
    }
}

/// Ranks a row whose items `projection` evaluated, unless `DISTINCT` drops it or a sort key
/// failed on an earlier row. The outputs `DISTINCT` keeps count toward what the query may hold
/// as [`first_seen`] counts them, since they stay however few rows the sort keeps.
#[inline(never)]
pub(crate) fn sort_row<T: ReadTransaction>(
    env: &Env<'_, T>,
    projection: &Projection,
    sorted: &mut Sorted,
    row: Row,
) {
    if sorted.failed.is_some() {
        return;
    }
    if let Some(seen) = &mut sorted.seen {
        let outputs: Vec<Datum> = projection
            .outputs
            .iter()
            .map(|slot| row.get(*slot).cloned().unwrap_or(Datum::Null))
            .collect();
        if !seen.insert(&outputs) {
            return;
        }
        if let Err(error) = env.hold(&outputs) {
            sorted.failed = Some(error);
            sorted.clear();
            return;
        }
    }
    sorted.keys.clear();
    for (expr, _) in &projection.order_by {
        let key = match expr {
            Expr::Slot(_) => Ok(Datum::Null),
            _ => env.eval(expr, &row),
        };
        match key {
            Ok(key) => sorted.keys.push(key),
            Err(error) => {
                sorted.failed = Some(error);
                sorted.clear();
                return;
            }
        }
    }
    if sorted.len() < sorted.kept && !held_to_sort(env, sorted, &row) {
        return;
    }
    sorted.offer(&projection.order_by, row);
}

/// Whether `row` is the first with its outputs that `seen` meets, counting the outputs it keeps
/// toward what the query may hold. Kept out of the streamed stages, whose frames stay on the stack
/// while a subquery runs.
#[inline(never)]
pub(crate) fn first_seen<T: ReadTransaction>(
    env: &Env<'_, T>,
    seen: &mut KeySet,
    projection: &Projection,
    row: &Row,
) -> Seen {
    let outputs: Vec<Datum> = projection
        .outputs
        .iter()
        .map(|slot| row.get(*slot).cloned().unwrap_or(Datum::Null))
        .collect();
    if !seen.insert(&outputs) {
        return Seen::Again;
    }
    match env.hold(&outputs) {
        Ok(()) => Seen::First,
        Err(_) => Seen::Over,
    }
}

/// What [`first_seen`] found.
pub(crate) enum Seen {
    First,
    Again,
    Over,
}

/// Counts `row` and its sort keys toward what the query may hold, or, when they pass it, keeps the
/// error for the end of the input as a sort key error is kept, and says whether it counted them.
#[inline(never)]
pub(crate) fn held_to_sort<T: ReadTransaction>(
    env: &Env<'_, T>,
    sorted: &mut Sorted,
    row: &Row,
) -> bool {
    match env.hold(row).and_then(|()| env.hold(&sorted.keys)) {
        Ok(()) => true,
        Err(error) => {
            sorted.failed = Some(error);
            sorted.clear();
            false
        }
    }
}

/// The kind of number an expression gives on every row, or null.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Number {
    Integer,
    /// A float, or null alone, since no arithmetic on either fails.
    Float,
}

impl Number {
    fn of(value: &Datum) -> Option<Self> {
        match value {
            Datum::Integer(_) => Some(Self::Integer),
            Datum::Float(_) | Datum::Null => Some(Self::Float),
            _ => None,
        }
    }
}

/// What the plan and the parameters prove about which expressions cannot fail.
pub(crate) struct Sure<'q, 'e, T: ReadTransaction> {
    env: &'q Env<'e, T>,
    /// Whether the query deleted a graph element, so reading one may fail.
    pub(crate) deleted: bool,
}

impl<'q, 'e, T: ReadTransaction> Sure<'q, 'e, T> {
    pub(crate) fn new(env: &'q Env<'e, T>) -> Self {
        let graveyard = env.graveyard;
        Self {
            env,
            deleted: !graveyard.deleted_nodes.is_empty()
                || !graveyard.nodes.is_empty()
                || !graveyard.relationships.is_empty(),
        }
    }

    /// Passes each of `clauses` to `each` with whether an error it raises is the first error
    /// applying the clauses in turn raises: every clause since the last one that holds its rows
    /// is settled, so none of them fails on a row it has not read yet. Gives the same for the
    /// rows the last clause passes on, or `None` once `each` does. `single` says the first
    /// clause reads a single row.
    pub(crate) fn exactly<'c>(
        &self,
        clauses: &[&'c ReadClause],
        single: bool,
        mut each: impl FnMut(&'c ReadClause, bool) -> Option<()>,
    ) -> Option<bool> {
        let mut clean = true;
        for (at, clause) in clauses.iter().enumerate() {
            each(clause, clean)?;
            clean = breaks(clause) || (clean && self.settled(clause, at == 0 && single));
        }
        Some(clean)
    }

    /// Whether the work of `clause` on the rows it has not read yet cannot fail, once one row
    /// has passed it. `only` says it reads a single row.
    pub(crate) fn settled(&self, clause: &ReadClause, only: bool) -> bool {
        match clause {
            ReadClause::Match(found) => self.matching(found),
            ReadClause::Call(call) if only => call
                .filter
                .as_ref()
                .is_none_or(|filter| self.condition(filter, true)),
            ReadClause::CallSubquery(call) if only && lazy(call) => {
                let [branch] = call.branches.as_slice() else {
                    return false;
                };
                let clauses: Vec<&ReadClause> = branch.clauses.iter().collect();
                self.exactly(&clauses, true, |_, _| Some(()))
                    .unwrap_or(false)
            }
            _ if only => true,
            ReadClause::Unwind { expr, .. } => self.value(expr, true),
            ReadClause::Filter(condition) => self.condition(condition, true),
            ReadClause::Let(bindings) => bindings.iter().all(|(expr, _)| self.value(expr, true)),
            ReadClause::Project(projection) => !breaks(clause) && self.plain(projection),
            ReadClause::Call(_) | ReadClause::CallSubquery(_) => false,
        }
    }

    /// Whether no item or filter of a projection without aggregates can fail on a row.
    pub(crate) fn plain(&self, projection: &Projection) -> bool {
        let Items::Plain(items) = &projection.items else {
            return false;
        };
        items.iter().all(|(expr, _)| self.value(expr, true))
            && projection
                .filter
                .as_ref()
                .is_none_or(|filter| self.condition(filter, true))
    }

    /// Whether the expression reads nothing that differs between rows, so it gives the same
    /// value or error on every row.
    pub(crate) fn fixed(&self, expr: &Expr) -> bool {
        seek::fixed(expr)
    }

    /// Whether evaluating `expr` cannot fail on any row. With `fixed_fails`, an expression that
    /// [`Sure::fixed`] holds for counts as unable to fail, which is right where it was
    /// evaluated at least once already without failing.
    pub(crate) fn value(&self, expr: &Expr, fixed_fails: bool) -> bool {
        if fixed_fails && self.fixed(expr) {
            return true;
        }
        match expr {
            Expr::Constant(_) | Expr::Parameter(_) | Expr::Slot(_) => true,
            Expr::Property(base, _) => self.element(base) || self.map_like(base),
            Expr::Call(Function::Id | Function::ElementId, args) => {
                matches!(args.as_slice(), [arg] if self.element(arg))
            }
            Expr::Binary(
                BinaryOp::Add
                | BinaryOp::Subtract
                | BinaryOp::Multiply
                | BinaryOp::Divide
                | BinaryOp::Modulo
                | BinaryOp::Power,
                _,
                _,
            )
            | Expr::Negate(_)
            | Expr::UnaryPlus(_) => self.number(expr).is_some(),
            Expr::Chain(_, rest) if rest.iter().all(|(op, _)| *op != BinaryOp::Concat) => {
                self.number(expr).is_some()
            }
            _ => self.condition(expr, fixed_fails),
        }
    }

    /// The kind of number `expr` gives on every row, when it cannot fail and gives a number of
    /// one kind or null. Integer arithmetic fails where it overflows or divides by zero, so it qualifies
    /// only where neither can happen whatever the integers.
    pub(crate) fn number(&self, expr: &Expr) -> Option<Number> {
        match expr {
            Expr::Constant(value) => Number::of(value),
            Expr::Parameter(index) => Number::of(self.env.parameters.get(*index)?),
            Expr::Slot(slot) => {
                (self.env.holds.get(*slot) == Some(&Holds::Integer)).then_some(Number::Integer)
            }
            Expr::Call(Function::Id, _) => self.value(expr, false).then_some(Number::Integer),
            Expr::UnaryPlus(operand) => self.number(operand),
            Expr::Negate(operand) => match self.number(operand)? {
                Number::Float => Some(Number::Float),
                Number::Integer => self.integer(expr).map(|_| Number::Integer),
            },
            Expr::Binary(op, lhs, rhs) => self.operated(*op, self.number(lhs)?, rhs),
            Expr::Chain(first, rest) => rest
                .iter()
                .try_fold(self.number(first)?, |left, (op, rhs)| {
                    self.operated(*op, left, rhs)
                }),
            _ => None,
        }
    }

    fn operated(&self, op: BinaryOp, left: Number, rhs: &Expr) -> Option<Number> {
        let right = self.number(rhs)?;
        let float = left == Number::Float || right == Number::Float;
        match op {
            BinaryOp::Power => Some(Number::Float),
            BinaryOp::Add | BinaryOp::Subtract | BinaryOp::Multiply if float => Some(Number::Float),
            BinaryOp::Divide | BinaryOp::Modulo if float => Some(Number::Float),
            BinaryOp::Divide | BinaryOp::Modulo => {
                let divisor = self.integer(rhs)?;
                let fails = divisor == 0 || (op == BinaryOp::Divide && divisor == -1);
                (!fails).then_some(left)
            }
            _ => None,
        }
    }

    /// The integer `expr` gives on every row, when it is a literal or a parameter, maybe
    /// negated, that is an integer.
    pub(crate) fn integer(&self, expr: &Expr) -> Option<i64> {
        match expr {
            Expr::Constant(Datum::Integer(value)) => Some(*value),
            Expr::Parameter(index) => match self.env.parameters.get(*index)? {
                Datum::Integer(value) => Some(*value),
                _ => None,
            },
            Expr::UnaryPlus(operand) => self.integer(operand),
            Expr::Negate(operand) => self.integer(operand)?.checked_neg(),
            _ => None,
        }
    }

    /// Whether `expr` gives a boolean or null on every row and cannot fail.
    pub(crate) fn condition(&self, expr: &Expr, fixed_fails: bool) -> bool {
        if fixed_fails && self.fixed(expr) {
            return true;
        }
        let value = |expr| self.value(expr, fixed_fails);
        let condition = |expr| self.condition(expr, fixed_fails);
        match expr {
            Expr::Constant(value) => matches!(value, Datum::Boolean(_) | Datum::Null),
            Expr::Parameter(index) => matches!(
                self.env.parameters.get(*index),
                Some(Datum::Boolean(_) | Datum::Null) | None
            ),
            Expr::Comparison(first, rest) => {
                value(first) && rest.iter().all(|(_, operand)| value(operand))
            }
            Expr::IsNull { operand, .. } => value(operand),
            Expr::Typed(operand, _) => value(operand),
            Expr::Distinct(a, b) => value(a) && value(b),
            Expr::Not(operand) => condition(operand),
            Expr::HasLabels(operand, labels) => !labels.is_dynamic() && self.element(operand),
            Expr::Binary(BinaryOp::And | BinaryOp::Or | BinaryOp::Xor, lhs, rhs) => {
                condition(lhs) && condition(rhs)
            }
            Expr::Binary(
                BinaryOp::StartsWith | BinaryOp::EndsWith | BinaryOp::Contains,
                lhs,
                rhs,
            ) => value(lhs) && value(rhs),
            Expr::Binary(BinaryOp::In, lhs, rhs) => value(lhs) && self.list_like(rhs),
            Expr::Exists(query) => {
                self.patterns(&query.patterns, false)
                    && query
                        .filter
                        .as_ref()
                        .is_none_or(|filter| self.condition(filter, false))
            }
            _ => false,
        }
    }

    /// Whether `expr` is a variable that holds a live graph element or null.
    pub(crate) fn element(&self, expr: &Expr) -> bool {
        matches!(expr, Expr::Slot(slot) if !self.deleted && self.env.holds.get(*slot) == Some(&Holds::Element))
    }

    fn map_like(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Constant(value) => matches!(value, Datum::Map(_) | Datum::Null),
            Expr::Parameter(index) => matches!(
                self.env.parameters.get(*index),
                Some(Datum::Map(_) | Datum::Null) | None
            ),
            _ => false,
        }
    }

    fn list_like(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Constant(value) => matches!(value, Datum::List(_) | Datum::Null),
            Expr::Parameter(index) => matches!(
                self.env.parameters.get(*index),
                Some(Datum::List(_) | Datum::Null) | None
            ),
            _ => false,
        }
    }

    /// Whether matching `found` cannot fail on any row. An optional match may give a row
    /// without testing its patterns, so only a match that is not optional takes expressions
    /// that [`Sure::fixed`] holds for as unable to fail.
    pub(crate) fn matching(&self, found: &MatchClause) -> bool {
        let once = !found.optional;
        let clause = |found: &MatchClause| {
            self.patterns(&found.patterns, once)
                && found
                    .filter
                    .as_ref()
                    .is_none_or(|filter| self.condition(filter, once))
        };
        clause(found)
            && found
                .by_id
                .as_deref()
                .is_none_or(|by_id| clause(&by_id.clause))
    }

    fn patterns(&self, parts: &[PatternPart], once: bool) -> bool {
        parts.iter().all(|part| {
            self.node(&part.start, once)
                && part.steps.iter().all(|step| {
                    let single = step.relationship.length.is_none();
                    self.node(&step.node, once)
                        && static_labels(step.relationship.labels.as_ref())
                        && step
                            .relationship
                            .properties
                            .as_ref()
                            .is_none_or(|properties| self.properties(properties, once && single))
                        && step.relationship.group.as_ref().is_none_or(|group| {
                            self.node(&group.near, false)
                                && self.node(&group.far, false)
                                && group
                                    .filter
                                    .as_ref()
                                    .is_none_or(|filter| self.condition(filter, false))
                        })
                })
                && self.patterns(&part.others, once)
        })
    }

    fn node(&self, pattern: &NodePattern, once: bool) -> bool {
        static_labels(pattern.labels.as_ref())
            && pattern
                .properties
                .as_ref()
                .is_none_or(|properties| self.properties(properties, once))
    }

    fn properties(&self, properties: &Expr, once: bool) -> bool {
        (once && self.fixed(properties)) || self.map_like(properties)
    }
}

fn static_labels(labels: Option<&Labels>) -> bool {
    labels.is_none_or(|labels| !labels.is_dynamic())
}

/// What the clauses of a plan bind slots to, which [`Bindings::holds`] turns into what each
/// slot holds.
#[derive(Default)]
pub(crate) struct Bindings {
    holds: Vec<(Slot, Holds)>,
    /// Pairs of a slot and the slot a projection or `LET` copies it to.
    pub(crate) copies: Vec<(Slot, Slot)>,
}

impl Bindings {
    pub(crate) fn read(&mut self, clause: &ReadClause) {
        match clause {
            ReadClause::Match(found) => {
                self.patterns(&found.patterns);
                if let Some(by_id) = &found.by_id {
                    self.patterns(&by_id.clause.patterns);
                }
            }
            ReadClause::Unwind { expr, slot } => {
                let integers = match expr {
                    Expr::Call(Function::Range, _) => true,
                    Expr::Constant(Datum::List(items)) => items
                        .iter()
                        .all(|item| matches!(item, Datum::Integer(_) | Datum::Null)),
                    Expr::List(items) => items.iter().all(|item| match item {
                        Expr::Negate(operand) => {
                            matches!(**operand, Expr::Constant(Datum::Integer(_)))
                        }
                        _ => matches!(item, Expr::Constant(Datum::Integer(_) | Datum::Null)),
                    }),
                    _ => false,
                };
                if integers {
                    self.holds.push((*slot, Holds::Integer));
                }
            }
            ReadClause::Project(projection) => match &projection.items {
                Items::Plain(items) => self.copies(items),
                Items::Aggregate {
                    keys,
                    aggregates,
                    finals,
                } => {
                    self.copies(keys);
                    self.copies(finals);
                    for (aggregate, slot) in aggregates {
                        if aggregate.function == AggregateFunction::Count {
                            self.holds.push((*slot, Holds::Integer));
                        }
                    }
                }
            },
            ReadClause::Let(bindings) => self.copies(bindings),
            ReadClause::CallSubquery(call) => {
                for branch in &call.branches {
                    for clause in &branch.clauses {
                        self.read(clause);
                    }
                }
            }
            ReadClause::Call(_) | ReadClause::Filter(_) => {}
        }
    }

    pub(crate) fn update(&mut self, clause: &UpdateClause) {
        match clause {
            UpdateClause::Create(parts) => self.patterns(parts),
            UpdateClause::Merge(merge) => self.patterns(std::slice::from_ref(&merge.pattern)),
            UpdateClause::CallSubquery(call) => {
                for branch in &call.branches {
                    for clause in &branch.clauses {
                        match clause {
                            Clause::Read(clause) => self.read(clause),
                            Clause::Update(clause) => self.update(clause),
                        }
                    }
                }
            }
            UpdateClause::Set(_)
            | UpdateClause::Remove(_)
            | UpdateClause::Delete { .. }
            | UpdateClause::Schema(_) => {}
        }
    }

    fn patterns(&mut self, parts: &[PatternPart]) {
        for part in parts {
            if !part.start.bound {
                self.holds.push((part.start.slot, Holds::Element));
            }
            for step in &part.steps {
                if !step.node.bound {
                    self.holds.push((step.node.slot, Holds::Element));
                }
                if !step.relationship.bound && step.relationship.length.is_none() {
                    self.holds.push((step.relationship.slot, Holds::Element));
                }
            }
        }
    }

    fn copies(&mut self, pairs: &[(Expr, Slot)]) {
        for (expr, slot) in pairs {
            if let Expr::Slot(from) = expr {
                self.copies.push((*from, *slot));
            }
        }
    }

    /// Per slot of `slots`, what it holds. A copy is bound after the slot it copies, which
    /// therefore has the lower number, so following the copies in order of their sources
    /// reaches the end of every chain of copies.
    pub(crate) fn holds(mut self, slots: usize) -> Vec<Holds> {
        let mut holds = vec![Holds::Any; slots];
        for (slot, held) in self.holds {
            if let Some(entry) = holds.get_mut(slot) {
                *entry = held;
            }
        }
        self.copies.sort_unstable();
        for (from, to) in self.copies {
            if let Some(&held) = holds.get(from)
                && let Some(entry) = holds.get_mut(to)
            {
                *entry = held;
            }
        }
        holds
    }
}

#[cfg(not(test))]
fn batch_only() -> bool {
    false
}

#[cfg(test)]
use tests::batch_only;
#[cfg(test)]
pub(crate) use tests::in_turn;
#[cfg(test)]
pub(crate) use tests::produced;
#[cfg(test)]
pub(crate) use tests::projected;

#[cfg(test)]
#[path = "stream.test.rs"]
mod tests;
