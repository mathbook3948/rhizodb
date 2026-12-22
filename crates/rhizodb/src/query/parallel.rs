use std::cell::Cell;
use std::cell::Ref;
use std::cell::RefCell;
use std::num::NonZeroUsize;
use std::ops::Deref;
use std::ops::Range;
use std::ptr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;

use rayon_core::ThreadPool;
use rayon_core::ThreadPoolBuilder;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::graph::GraphTx;
use crate::graph::Label;
use crate::graph::NodeId;
use crate::graph::RELATIONSHIP_CHUNK_SLOTS;
use crate::graph::Token;
use crate::graph::row_group;
use crate::result::QueryResult;
use crate::storage::ReadTransaction;
use crate::temporal::Clocks;

use super::aggregate::Groups;
use super::budget::row_bytes;
use super::budget::rows_bytes;
use super::datum::Datum;
use super::datum::Holder;
use super::datum::Limits;
use super::eval::Env;
use super::eval::Row;
use super::exec;
use super::exec::counted_label;
use super::join::Counted;
use super::join::Joins;
use super::plan::Expr;
use super::plan::Items;
use super::plan::MatchClause;
use super::plan::PatternPart;
use super::plan::Program;
use super::plan::Projection;
use super::plan::ReadClause;
use super::reap::Reaping;
use super::regex::Patterns;
use super::relationship_scan::Partial;
use super::relationship_scan::Prepared;
use super::rows::Rows;
use super::scan::row_at_a_time;
use super::stop::Stop;
use super::update::Graveyard;

const MORSELS_PER_THREAD: usize = 4;
const WORKER_STACK: usize = 2 << 20;
const DEFAULT_THRESHOLD: usize = 8192;
const RELATIONSHIPS_PER_START_NODE: u64 = 4;

/// How many threads one read query may run on, and how many start nodes a match must read
/// before it splits them across those threads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Parallelism {
    pub(crate) threads: usize,
    pub(crate) threshold: usize,
}

impl Parallelism {
    /// Whether [`run_read`] may split the work of `program` across threads.
    pub(crate) fn splits(self, program: &Program<ReadClause>) -> bool {
        self.threads >= 2 && !program.calls_host
    }

    /// How many start nodes a match must read before [`run_read`] splits it.
    pub(crate) fn start_nodes(self) -> usize {
        self.threshold.max(2)
    }

    /// How many relationship IDs the graph must have handed out before [`run_read`] splits the
    /// relationship chunks a scan folds.
    pub(crate) fn relationship_ids(self) -> u64 {
        u64::try_from(self.start_nodes())
            .unwrap_or(u64::MAX)
            .saturating_mul(RELATIONSHIPS_PER_START_NODE)
    }
}

impl Default for Parallelism {
    fn default() -> Self {
        Self {
            threads: thread::available_parallelism().map_or(1, NonZeroUsize::get),
            threshold: DEFAULT_THRESHOLD,
        }
    }
}

/// The threads running read queries of one database, its callers and their helpers, so a split
/// takes helpers only from the cores those threads leave idle, and the pool its helpers run on.
#[derive(Debug, Default)]
pub(crate) struct Workers {
    busy: AtomicUsize,
    pool: OnceLock<Option<ThreadPool>>,
}

/// Threads counted as busy in [`Workers`] until it drops.
#[derive(Debug)]
pub(crate) struct Busy<'w> {
    workers: &'w Workers,
    threads: usize,
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.workers.busy.fetch_sub(self.threads, Ordering::Relaxed);
    }
}

impl Workers {
    /// Counts the calling thread as busy while it runs a read query.
    pub(crate) fn enter(&self) -> Busy<'_> {
        self.busy.fetch_add(1, Ordering::Relaxed);
        Busy {
            workers: self,
            threads: 1,
        }
    }

    /// Takes up to `wanted` helper threads, as many as keep the busy threads within `threads`.
    pub(crate) fn reserve(&self, wanted: usize, threads: usize) -> Busy<'_> {
        let mut taken = 0;
        let _ = self
            .busy
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |busy| {
                taken = threads.saturating_sub(busy).min(wanted);
                (taken > 0).then(|| busy + taken)
            });
        Busy {
            workers: self,
            threads: taken,
        }
    }

    /// The `helpers` threads that run the helpers of every split, started by the first split and
    /// kept until the database drops, or `None` when they could not be started.
    pub(crate) fn pool(&self, helpers: usize) -> Option<&ThreadPool> {
        self.pool
            .get_or_init(|| {
                ThreadPoolBuilder::new()
                    .num_threads(helpers)
                    .stack_size(WORKER_STACK)
                    .thread_name(|index| format!("rhizodb-read-{index}"))
                    .build()
                    .ok()
            })
            .as_ref()
    }
}

/// The start nodes one worker of a parallel read matches its first pattern from: the run that
/// `range` holds of the `listed` start nodes, or else of the row group in `group`, which the
/// worker moves to each morsel it takes.
#[derive(Debug)]
pub(crate) struct Morsel<'a> {
    part: &'a PatternPart,
    listed: Option<&'a [NodeId]>,
    group: RefCell<Vec<NodeId>>,
    range: Cell<(usize, usize)>,
    /// Set when the clause on the morsel stops at its `LIMIT` because no row past it can fail,
    /// so the rows of a morsel after it are never needed once enough rows are found.
    pub(crate) stops: Cell<bool>,
    bar: RefCell<Option<Vec<Datum>>>,
}

/// The start nodes of a worker's morsel, borrowed from the listed start nodes or from the row
/// group the worker read.
pub(crate) enum MorselNodes<'a> {
    Listed(&'a [NodeId]),
    Group(Ref<'a, [NodeId]>),
}

impl Deref for MorselNodes<'_> {
    type Target = [NodeId];

    fn deref(&self) -> &[NodeId] {
        match self {
            Self::Listed(ids) => ids,
            Self::Group(ids) => ids,
        }
    }
}

impl<'a, T: ReadTransaction> Env<'a, T> {
    /// The start nodes of `part` on a worker of a parallel read, when `part` is the pattern its
    /// morsel splits.
    pub(crate) fn morsel_of(&self, part: &PatternPart) -> Option<MorselNodes<'a>> {
        let morsel = self.morsel.filter(|morsel| ptr::eq(morsel.part, part))?;
        let (start, end) = morsel.range.get();
        Some(match morsel.listed {
            Some(listed) => MorselNodes::Listed(&listed[start..end]),
            None => MorselNodes::Group(Ref::map(morsel.group.borrow(), |group| &group[start..end])),
        })
    }

    /// The keys a row of `part` must be ahead of to be kept by an ordered `LIMIT` on this
    /// worker's morsel, when an earlier morsel of the worker kept enough rows.
    pub(crate) fn morsel_bar(&self, part: &PatternPart) -> Option<Vec<Datum>> {
        let morsel = self.morsel.filter(|morsel| ptr::eq(morsel.part, part))?;
        morsel.bar.borrow().clone()
    }

    /// Keeps `keys`, the sort keys of the last row an ordered `LIMIT` kept on this worker's
    /// morsel of `part`, for the worker's later morsels.
    pub(crate) fn raise_morsel_bar(&self, part: &PatternPart, keys: &[Datum]) {
        if let Some(morsel) = self.morsel.filter(|morsel| ptr::eq(morsel.part, part)) {
            *morsel.bar.borrow_mut() = Some(keys.to_vec());
        }
    }

    /// Notes that the clause on this worker's morsel stops at its `LIMIT` once it has its rows.
    pub(crate) fn stopping_at_limit(&self) {
        if let Some(morsel) = self.morsel {
            morsel.stops.set(true);
        }
    }
}

/// Runs a read-only program, splitting a match that reads enough start nodes across
/// `parallelism.threads` threads, less those that other read queries of `workers` keep busy.
/// The rows, their order, and any error are those of [`exec::run_read`].
pub(crate) fn run_read<T: ReadTransaction>(
    tx: &GraphTx<T>,
    program: &Program<ReadClause>,
    parameters: &[Datum],
    now: &Clocks,
    limits: Limits,
    parallelism: Parallelism,
    workers: &Workers,
) -> Result<QueryResult, Error>
where
    GraphTx<T>: Sync,
{
    if !parallelism.splits(program) {
        return exec::run_read(tx, program, parameters, now, limits);
    }
    let _running = workers.enter();
    let split = exec::read_program(
        tx,
        program,
        parameters,
        now,
        limits,
        |env, clauses, rows| {
            env.read_run(clauses, rows, |clauses, streamed, rows| {
                let split_chunks = |prepared: &Prepared| {
                    split_relationships(env.tx, &env.now.stop, prepared, parallelism, workers)
                };
                if let Some(done) = env.relationship_clauses(clauses, &rows, split_chunks)? {
                    return Ok(done);
                }
                match split(env, parallelism, workers, clauses, streamed, &rows) {
                    Some(read) => match forgetting(env, read) {
                        Some(done) => Ok(done),
                        None => {
                            env.now.stop.check()?;
                            env.read_clauses_at(clauses, streamed, rows)
                        }
                    },
                    None => env.read_clauses_at(clauses, streamed, rows),
                }
            })
        },
    );
    match split {
        Err(error) if error.kind() == ErrorKind::QueryMemoryExceeded => {
            exec::run_read(tx, program, parameters, now, limits)
        }
        split => split,
    }
}

// ast-grep-ignore
// A split that falls back leaves nothing it counted on the calling thread, which then runs the clause itself unless the query must stop.
fn forgetting<'q, T: ReadTransaction>(
    env: &Env<'_, T>,
    read: Split<'q, '_>,
) -> Option<(Rows, usize)>
where
    GraphTx<T>: Sync,
{
    let base = env.held.get();
    let done = read.run(env);
    env.held.set(base);
    done
}

fn split_relationships<T: ReadTransaction>(
    tx: &GraphTx<T>,
    stop: &Stop,
    prepared: &Prepared,
    parallelism: Parallelism,
    workers: &Workers,
) -> Result<Option<Partial>, Error>
where
    GraphTx<T>: Sync,
{
    let (_, next) = tx.next_ids()?;
    if tx.holds_relationship_edits() || next < parallelism.relationship_ids() {
        return prepared.fold_all(tx, stop);
    }
    let helpers = workers.reserve(parallelism.threads - 1, parallelism.threads);
    let pool = match helpers.threads {
        0 => None,
        _ => workers.pool(parallelism.threads - 1),
    };
    let Some(pool) = pool else {
        return prepared.fold_all(tx, stop);
    };
    let chunks = u128::from(next.div_ceil(RELATIONSHIP_CHUNK_SLOTS as u64));
    let pieces = parallelism
        .threads
        .min(cores())
        .saturating_mul(MORSELS_PER_THREAD)
        .max(2);
    let boundary =
        |at: usize| (at > 0 && at < pieces).then(|| (chunks * at as u128 / pieces as u128) as u64);
    let ranges: Vec<(Option<u64>, Option<u64>)> = (0..pieces)
        .map(|at| (boundary(at), boundary(at + 1)))
        .collect();
    let next_range = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let done = Mutex::new(Vec::with_capacity(pieces));
    let work = || {
        let mut folded = Vec::new();
        while !failed.load(Ordering::Relaxed) {
            let at = next_range.fetch_add(1, Ordering::Relaxed);
            let Some(range) = ranges.get(at) else {
                break;
            };
            let part = prepared.fold(tx, stop, Some(*range));
            if part.is_err() {
                failed.store(true, Ordering::Relaxed);
            }
            folded.push((at, part));
        }
        done.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(folded);
    };
    pool.in_place_scope(|scope| {
        let work = &work;
        for _ in 0..helpers.threads.min(pieces - 1) {
            scope.spawn(move |_| {
                let _reaping = Reaping::new();
                work();
            });
        }
        work();
    });
    drop(helpers);
    #[cfg(test)]
    tests::split_relationships();
    let mut parts = done.into_inner().unwrap_or_else(PoisonError::into_inner);
    if failed.into_inner() || parts.len() != pieces {
        stop.check()?;
        return prepared.fold_all(tx, stop);
    }
    parts.sort_by_key(|(at, _)| *at);
    let mut partials = Vec::with_capacity(pieces);
    for (_, part) in parts {
        match part {
            Ok(part) => partials.push(part),
            Err(_) => return prepared.fold_all(tx, stop),
        }
    }
    Ok(prepared.merge(partials))
}

enum Job<'q> {
    Groups {
        found: &'q MatchClause,
        projection: &'q Projection,
    },
    Rows {
        next: Option<ReadClause>,
        projection: Option<&'q Projection>,
    },
}

enum Part<'q> {
    Groups(Groups<'q>),
    Rows(Rows, usize),
}

enum Source {
    Listed {
        ids: Vec<NodeId>,
        morsels: Vec<(usize, usize)>,
    },
    RowGroups(Option<Token<Label>>),
}

enum Claim {
    Nodes(usize, usize),
    EmptyUntil(usize),
    NoneLeft,
}

impl Source {
    fn claim<T: ReadTransaction>(
        &self,
        tx: &GraphTx<T>,
        index: usize,
        group: &mut Vec<NodeId>,
    ) -> Result<Claim, Error> {
        match self {
            Source::Listed { morsels, .. } => Ok(match morsels.get(index) {
                Some(&(start, end)) => Claim::Nodes(start, end),
                None => Claim::NoneLeft,
            }),
            Source::RowGroups(label) => {
                let from = index as u64;
                let mut claim = Claim::NoneLeft;
                tx.visit_node_groups(from, *label, |at, found| {
                    claim = if at == from {
                        group.clear();
                        group.extend_from_slice(found);
                        Claim::Nodes(0, found.len())
                    } else {
                        Claim::EmptyUntil(usize::try_from(at).unwrap_or(index + 1))
                    };
                    Ok::<_, Error>(false)
                })?;
                Ok(claim)
            }
        }
    }
}

struct Split<'q, 'w> {
    clause: &'q ReadClause,
    part: &'q PatternPart,
    job: Job<'q>,
    row: &'q Row,
    source: Source,
    alone: usize,
    enough: Option<usize>,
    helpers: Busy<'w>,
    pool: &'w ThreadPool,
}

/// A match that [`split`] may run across threads from one input row, given what
/// [`Env::streamed`] gives for `clauses`, before it looks at how many start nodes the match
/// reads and how many threads are idle.
pub(crate) fn splittable<'q, T: ReadTransaction>(
    env: &Env<'_, T>,
    clauses: &[&'q ReadClause],
    streamed: Option<usize>,
) -> Option<Splittable<'q>> {
    let (&clause, next) = (clauses.first()?, clauses.get(1).copied());
    let ReadClause::Match(found) = clause else {
        return None;
    };
    let [part, ..] = found.patterns.as_slice() else {
        return None;
    };
    if found.optional
        || part.start.bound
        || env.check.is_some()
        || env.morsel.is_some()
        || row_at_a_time()
        || env.seek_possible(part).ok()?
    {
        return None;
    }
    let job = match next {
        Some(ReadClause::Project(projection)) => match &projection.items {
            Items::Aggregate {
                keys, aggregates, ..
            } => {
                if counted_label(found, keys, aggregates).is_some() {
                    return None;
                }
                Job::Groups { found, projection }
            }
            Items::Plain(_) if projection.distinct && projection.limit.is_none() => return None,
            Items::Plain(_) => Job::Rows {
                next: Some(ReadClause::Project(Box::new(per_morsel(env, projection)?))),
                projection: Some(projection),
            },
        },
        Some(ReadClause::CallSubquery(call)) if call.table => Job::Rows {
            next: None,
            projection: None,
        },
        _ => Job::Rows {
            next: next.cloned(),
            projection: None,
        },
    };
    let enough = match &job {
        Job::Rows {
            next: Some(ReadClause::Project(per_morsel)),
            projection: Some(projection),
        } if projection.order_by.is_empty() && !projection.distinct => {
            per_morsel.limit.as_ref().and_then(|limit| match limit {
                Expr::Constant(Datum::Integer(kept)) => usize::try_from(*kept).ok(),
                _ => None,
            })
        }
        _ => None,
    };
    let stops = env.stops_early(clauses, streamed);
    Some(Splittable {
        clause,
        part,
        job,
        enough,
        stops,
    })
}

/// What [`splittable`] finds: the match, the part whose start nodes a split divides, the work
/// each thread does, how many rows a thread needs before the others may stop, and whether the
/// clauses stop early.
pub(crate) struct Splittable<'q> {
    clause: &'q ReadClause,
    part: &'q PatternPart,
    job: Job<'q>,
    enough: Option<usize>,
    pub(crate) stops: bool,
}

fn split<'q, 'w, T: ReadTransaction>(
    env: &Env<'_, T>,
    parallelism: Parallelism,
    workers: &'w Workers,
    clauses: &[&'q ReadClause],
    streamed: Option<usize>,
    rows: &'q [Row],
) -> Option<Split<'q, 'w>> {
    let ([row], Some(ReadClause::Match(_))) = (rows, clauses.first()) else {
        return None;
    };
    let Splittable {
        clause,
        part,
        job,
        enough,
        stops,
    } = splittable(env, clauses, streamed)?;
    let threshold = parallelism.start_nodes();
    let past = NodeId(u64::try_from(threshold).ok()?);
    if (stops && (enough.is_none() || !env.tx.may_hold_from(past).ok()?))
        || (!stops && env.scanned_count(&part.start, None).ok()? < u64::try_from(threshold).ok()?)
        || !ptr::eq(env.oriented(part, row).ok()?.0, part)
    {
        return None;
    }
    let helpers = workers.reserve(parallelism.threads - 1, parallelism.threads);
    if helpers.threads == 0 {
        return None;
    }
    let pool = workers.pool(parallelism.threads - 1)?;
    let (source, alone) = if stops {
        (
            Source::RowGroups(env.scanned_label(&part.start, None).ok()??),
            threshold,
        )
    } else {
        let ids = env.scanned_nodes(&part.start, None).ok()?;
        let merged = match &job {
            Job::Groups { projection, .. } => {
                matches!(&projection.items, Items::Aggregate { keys, .. } if !keys.is_empty())
            }
            Job::Rows {
                projection: Some(projection),
                ..
            } => !projection.order_by.is_empty(),
            Job::Rows { .. } => false,
        };
        let finely = if merged {
            0
        } else {
            parallelism.threads.min(cores())
        };
        let morsels = morsels(&ids, parallelism.threads, finely);
        (Source::Listed { ids, morsels }, 0)
    };
    Some(Split {
        clause,
        part,
        job,
        row,
        source,
        alone,
        enough,
        helpers,
        pool,
    })
}

fn cores() -> usize {
    static CORES: OnceLock<usize> = OnceLock::new();
    *CORES.get_or_init(|| thread::available_parallelism().map_or(1, NonZeroUsize::get))
}

fn morsels(ids: &[NodeId], threads: usize, finely: usize) -> Vec<(usize, usize)> {
    let mut groups = Vec::new();
    let mut start = 0;
    while let Some(first) = ids.get(start) {
        let group = row_group(*first);
        let end = start + ids[start..].partition_point(|id| row_group(*id) == group);
        groups.push((start, end));
        start = end;
    }
    let wanted = threads.saturating_mul(MORSELS_PER_THREAD);
    let fine = finely.saturating_mul(MORSELS_PER_THREAD);
    let pieces = threads.max(fine).div_ceil(groups.len().max(1));
    let size = ids.len().div_ceil(wanted).max(1);
    let mut morsels = Vec::new();
    for (start, end) in groups {
        if pieces > 1 {
            let piece = (end - start).div_ceil(pieces).max(1);
            morsels.extend(
                (start..end)
                    .step_by(piece)
                    .map(|at| (at, at.saturating_add(piece).min(end))),
            );
            continue;
        }
        match morsels.last_mut() {
            Some((first, last)) if *last == start && end - *first <= size => *last = end,
            _ => morsels.push((start, end)),
        }
    }
    morsels
}

fn settle(
    counts: &Mutex<Vec<Option<usize>>>,
    range: Range<usize>,
    count: usize,
    enough: usize,
) -> Option<usize> {
    let mut counts = counts.lock().unwrap_or_else(PoisonError::into_inner);
    if counts.len() < range.end {
        counts.resize(range.end, None);
    }
    counts[range].fill(Some(count));
    prefix_reaching(&counts, enough)
}

fn prefix_reaching(counts: &[Option<usize>], enough: usize) -> Option<usize> {
    let mut total = 0usize;
    for (index, count) in counts.iter().enumerate() {
        total = total.saturating_add((*count)?);
        if total >= enough {
            return Some(index);
        }
    }
    None
}

fn per_morsel<T: ReadTransaction>(env: &Env<'_, T>, projection: &Projection) -> Option<Projection> {
    let (skip, limit) = env.window(projection).ok()?;
    let kept = limit.and_then(|limit| i64::try_from(skip.saturating_add(limit)).ok());
    Some(Projection {
        skip: None,
        limit: kept.map(|kept| Expr::Constant(Datum::Integer(kept))),
        filter: None,
        ..projection.clone()
    })
}

impl<'q> Split<'q, '_> {
    fn run<T: ReadTransaction>(self, env: &Env<'_, T>) -> Option<(Rows, usize)>
    where
        GraphTx<T>: Sync,
    {
        let next = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let last = AtomicUsize::new(usize::MAX);
        let counts = Mutex::new(Vec::new());
        let charged = AtomicUsize::new(0);
        let (tx, slots, parameters, now, tokens, limits, holds) = (
            env.tx,
            env.slots,
            env.parameters,
            env.now,
            env.tokens,
            env.limits,
            env.holds,
        );
        let tables = env.joins.tables();
        let work = |budget: usize| {
            let _ledger = now.ledger.enter();
            let graveyard = Graveyard::default();
            let patterns = Patterns::default();
            let morsel = Morsel {
                part: self.part,
                listed: match &self.source {
                    Source::Listed { ids, .. } => Some(ids),
                    Source::RowGroups(_) => None,
                },
                group: RefCell::new(Vec::new()),
                range: Cell::new((0, 0)),
                stops: Cell::new(false),
                bar: RefCell::new(None),
            };
            let worker = Env {
                morsel: Some(&morsel),
                joins: Counted::Own(Joins::sharing(Arc::clone(tables))),
                ..Env::new(
                    tx, slots, parameters, now, &graveyard, &patterns, tokens, limits,
                )
                .with_holds(holds)
            };
            let mut done = Vec::new();
            let mut taken = 0;
            while taken < budget && !failed.load(Ordering::Relaxed) {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index > last.load(Ordering::Relaxed) {
                    break;
                }
                let claim = self.source.claim(tx, index, &mut morsel.group.borrow_mut());
                let read = match claim {
                    Ok(Claim::Nodes(start, end)) => {
                        morsel.range.set((start, end));
                        end - start
                    }
                    Ok(Claim::EmptyUntil(start)) => {
                        next.fetch_max(start, Ordering::Relaxed);
                        if let Some(enough) = self.enough
                            && let Some(at) = settle(&counts, index..start, 0, enough)
                        {
                            last.fetch_min(at, Ordering::Relaxed);
                        }
                        done.extend((index..start).map(|empty| (empty, Ok(None))));
                        continue;
                    }
                    Ok(Claim::NoneLeft) => {
                        last.fetch_min(index, Ordering::Relaxed);
                        done.push((index, Ok(None)));
                        break;
                    }
                    Err(error) => {
                        failed.store(true, Ordering::Relaxed);
                        done.push((index, Err(error)));
                        break;
                    }
                };
                taken += read;
                morsel.stops.set(false);
                worker.held.set(0);
                let part = self.part_of(&worker);
                let spent = worker.charged.replace(0);
                if charged
                    .fetch_add(spent, Ordering::Relaxed)
                    .saturating_add(spent)
                    > limits.query_bytes
                {
                    failed.store(true, Ordering::Relaxed);
                }
                match &part {
                    Err(_) => failed.store(true, Ordering::Relaxed),
                    Ok(Part::Rows(rows, 2)) if morsel.stops.get() => {
                        if let Some(enough) = self.enough
                            && let Some(at) = settle(&counts, index..index + 1, rows.len(), enough)
                        {
                            last.fetch_min(at, Ordering::Relaxed);
                        }
                    }
                    Ok(_) => {}
                }
                done.push((index, part.map(Some)));
            }
            done
        };
        let helpers = match &self.source {
            Source::Listed { morsels, .. } => {
                self.helpers.threads.min(morsels.len().saturating_sub(1))
            }
            Source::RowGroups(_) => self.helpers.threads,
        };
        let helped = Mutex::new(Vec::new());
        #[cfg_attr(
            not(test),
            expect(unused_variables, reason = "only tests read how many helpers ran")
        )]
        let (mut finished, spawned) = self.pool.in_place_scope(|scope| {
            let mut finished = work(self.alone);
            if failed.load(Ordering::Relaxed)
                || next.load(Ordering::Relaxed) > last.load(Ordering::Relaxed)
            {
                return (finished, 0);
            }
            let (work, helped) = (&work, &helped);
            for _ in 0..helpers {
                scope.spawn(move |_| {
                    let _reaping = Reaping::new();
                    let done = work(usize::MAX);
                    helped
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend(done);
                });
            }
            finished.extend(work(usize::MAX));
            (finished, helpers)
        });
        finished.extend(helped.into_inner().unwrap_or_else(PoisonError::into_inner));
        #[cfg(test)]
        tests::ran(spawned, &finished);
        let kept = last.into_inner().saturating_add(1);
        let mut parts: Vec<Option<Option<Part<'q>>>> = Vec::new();
        for (index, part) in finished {
            if index >= kept {
                continue;
            }
            if parts.len() <= index {
                parts.resize_with(index + 1, || None);
            }
            parts[index] = Some(part.ok()?);
        }
        let parts = parts.into_iter().collect::<Option<Vec<_>>>()?;
        if failed.into_inner() {
            return None;
        }
        let (rows, applied) = self
            .combine(env, parts.into_iter().flatten().collect())
            .ok()
            .flatten()?;
        let bound = charged
            .into_inner()
            .saturating_add(row_bytes(self.row, Holder::Row))
            .saturating_add(rows_bytes(&rows))
            .saturating_add(now.ledger.live());
        (bound <= limits.query_bytes).then_some((rows, applied))
    }

    fn part_of<T: ReadTransaction>(&self, worker: &Env<'_, T>) -> Result<Part<'q>, Error> {
        let rows = std::slice::from_ref(self.row);
        match &self.job {
            Job::Groups { found, projection } => match &projection.items {
                Items::Aggregate {
                    keys, aggregates, ..
                } => Ok(Part::Groups(
                    worker.match_groups(found, keys, aggregates, rows)?,
                )),
                Items::Plain(_) => Ok(Part::Rows(Rows::new(), 0)),
            },
            Job::Rows { next, .. } => {
                let clauses: Vec<&ReadClause> = std::iter::once(self.clause).chain(next).collect();
                let (rows, applied) =
                    worker.read_clauses(&clauses, rows.iter().cloned().collect())?;
                Ok(Part::Rows(rows, applied))
            }
        }
    }

    fn combine<T: ReadTransaction>(
        &self,
        env: &Env<'_, T>,
        parts: Vec<Part<'q>>,
    ) -> Result<Option<(Rows, usize)>, Error> {
        match &self.job {
            Job::Groups { projection, .. } => {
                let Items::Aggregate {
                    keys,
                    aggregates,
                    finals,
                } = &projection.items
                else {
                    return Ok(None);
                };
                let mut groups = env.groups(keys, aggregates);
                for part in parts {
                    let Part::Groups(part) = part else {
                        return Ok(None);
                    };
                    groups.merge(env, part)?;
                }
                let rows = groups.finish(env, finals)?;
                Ok(Some((env.arrange(projection, rows)?, 2)))
            }
            Job::Rows { projection, .. } => {
                let mut rows = Rows::new();
                let mut applied = None;
                for part in parts {
                    let Part::Rows(part, part_applied) = part else {
                        return Ok(None);
                    };
                    if applied.is_some_and(|applied| applied != part_applied) {
                        return Ok(None);
                    }
                    rows.extend(part);
                    applied = Some(part_applied);
                }
                Ok(match (applied, projection) {
                    (Some(2), Some(projection)) => Some((env.arrange(projection, rows)?, 2)),
                    (Some(1), _) => Some((rows, 1)),
                    _ => None,
                })
            }
        }
    }
}

#[cfg(test)]
#[path = "parallel.test.rs"]
mod tests;
