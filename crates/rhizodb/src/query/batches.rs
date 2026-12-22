//! Running a query with `CALL { ... } IN TRANSACTIONS`, which commits the subquery's work in
//! batches of input rows, each in a transaction of its own.
//!
//! The binder lets such a call stand only among the clauses of the outermost query, and only
//! where no updating clause outside such a call comes before it. So every stretch of clauses
//! before a batched call reads the graph and nothing else, and the query runs as a sequence of
//! transactions: each stretch of plain clauses runs in one, and each batch of a batched call in
//! one. Every transaction sees the commits of the ones before it, and a failure leaves the
//! commits before it in place. With `ON ERROR CONTINUE` or `BREAK`, a failed batch rolls back,
//! forgets what it deleted, and gives its rows with null outputs.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::ast::OnError;
use crate::graph::Graph;
use crate::graph::GraphTx;
use crate::result::QueryResult;
use crate::storage::ReadTransaction;
use crate::storage::Storage;
use crate::temporal::Clocks;

use super::budget::rows_bytes;
use super::datum::Datum;
use super::datum::Limits;
use super::eval::Env;
use super::eval::Row;
use super::eval::set;
use super::exec;
use super::exec::WriteRun;
use super::plan::Clause;
use super::plan::Program;
use super::plan::Slot;
use super::plan::UpdateClause;
use super::reap;
use super::regex::Patterns;
use super::rows::Rows;
use super::stop::Stop;
use super::string::Ledger;
use super::update::Graveyard;

/// Runs `program`, whose one part holds a `CALL { ... } IN TRANSACTIONS`, in transactions of
/// its own on `graph`, and gives the rows it returns.
pub(crate) fn run<S: Storage>(
    graph: &Graph<S>,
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
    run_of.check_closed(&graph.read()?, &Graveyard::default())?;
    let Some(part) = program.parts.first() else {
        return Ok(QueryResult::new(program.columns.clone(), Vec::new()));
    };
    let mut deleted = Graveyard::default();
    let mut rows = Rows::one(vec![Datum::Null; program.slot_count]);
    let mut clauses = part.clauses.as_slice();
    loop {
        let at = clauses.iter().position(batched).unwrap_or(clauses.len());
        let (before, from) = clauses.split_at(at);
        let Some((Clause::Update(clause @ UpdateClause::CallSubquery(call)), after)) =
            from.split_first()
        else {
            return committed(graph, |tx| {
                let rows = run_of.rows(tx, &mut deleted, 0, |writer| {
                    exec::part_outputs(part, writer.run(before, rows)?, &now.stop)
                })?;
                run_of.results(&*tx, &deleted, rows)
            });
        };
        let Some(batch) = &call.batch else {
            return Ok(QueryResult::new(program.columns.clone(), Vec::new()));
        };
        let (input, size, retry) = committed(graph, |tx| {
            let input = run_of.rows(tx, &mut deleted, 0, |writer| writer.run(before, rows))?;
            let size = constant(&run_of, &*tx, &deleted, |env, row| {
                match env.count(&batch.rows, row, "the rows of a transaction")? {
                    0 => Err(Error::new(
                        ErrorKind::InvalidArgumentValue,
                        "the rows of a transaction must be at least 1",
                    )),
                    size => Ok(size),
                }
            })?;
            if let Some(concurrency) = &batch.concurrency {
                constant(&run_of, &*tx, &deleted, |env, row| {
                    match env.eval(concurrency, row)? {
                        Datum::Integer(_) => Ok(()),
                        other => Err(Error::new(
                            ErrorKind::InvalidArgumentType,
                            format!(
                                "the number of concurrent transactions must be an integer, not {}",
                                other.type_phrase()
                            ),
                        )),
                    }
                })?;
            }
            let retry = match &batch.retry {
                Some(seconds) => Some(constant(&run_of, &*tx, &deleted, |env, row| {
                    retry_time(env.eval(seconds, row)?)
                })?),
                None => None,
            };
            Ok((input, size, retry))
        })?;
        deleted.settle();
        let mut output = Rows::new();
        let mut waiting = rows_bytes(&input);
        let mut given = 0usize;
        let mut input = input.into_iter();
        let mut broken = false;
        loop {
            let rows: Rows = input.by_ref().take(size).collect();
            if rows.is_empty() {
                break;
            }
            let read = rows_bytes(&rows);
            waiting = waiting.saturating_sub(read);
            let held = waiting.saturating_add(given);
            if broken {
                let rest = rows.into_iter().chain(input.by_ref()).collect();
                output.extend(reported(rest, batch.status, Status::NotStarted));
                break;
            }
            let kept = (batch.on_error != OnError::Fail).then(|| rows.clone());
            let ran = match retry {
                None => committed(graph, |tx| {
                    run_of.rows(tx, &mut deleted, held, |writer| writer.apply(clause, rows))
                }),
                Some(time) => retried(time, &now.stop, &mut deleted, |deleted| {
                    committed(graph, |tx| {
                        run_of.rows(tx, deleted, held, |writer| {
                            writer.apply(clause, rows.clone())
                        })
                    })
                }),
            };
            match (ran, kept) {
                (Ok(rows), _) => {
                    given = given.saturating_add(rows_bytes(&rows));
                    deleted.settle();
                    output.extend(reported(rows, batch.status, Status::Committed));
                }
                (Err(error), Some(kept)) if caught(&error) => {
                    given = given.saturating_add(read);
                    deleted.forget();
                    output.extend(reported(kept, batch.status, Status::Failed(&error)));
                    broken = batch.on_error == OnError::Break;
                }
                (Err(error), _) => return Err(error),
            }
        }
        rows = output;
        clauses = after;
    }
}

const FIRST_RETRY_DELAY: Duration = Duration::from_millis(10);
const LONGEST_RETRY_DELAY: Duration = Duration::from_secs(1);
const RETRY_STOP_CHECK: Duration = Duration::from_millis(50);

fn retried<R>(
    time: Duration,
    stop: &Stop,
    deleted: &mut Graveyard,
    mut run: impl FnMut(&mut Graveyard) -> Result<R, Error>,
) -> Result<R, Error> {
    let mut deadline = None;
    let mut delay = FIRST_RETRY_DELAY;
    loop {
        let error = match run(deleted) {
            Ok(done) => return Ok(done),
            Err(error) => error,
        };
        let now = Instant::now();
        let deadline = *deadline.get_or_insert_with(|| now.checked_add(time));
        let retried = delay > FIRST_RETRY_DELAY;
        if !transient(&error) || (retried && deadline.is_some_and(|deadline| now > deadline)) {
            return Err(error);
        }
        deleted.forget();
        let wake = now.checked_add(delay).unwrap_or(now);
        let wake = deadline.map_or(wake, |deadline| wake.min(deadline.max(now)));
        while Instant::now() < wake {
            stop.check()?;
            std::thread::sleep(
                wake.saturating_duration_since(Instant::now())
                    .min(RETRY_STOP_CHECK),
            );
        }
        stop.check()?;
        delay = (delay * 2).min(LONGEST_RETRY_DELAY);
    }
}

fn transient(error: &Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::TransactionAborted | ErrorKind::Io | ErrorKind::WriterBusy
    )
}

fn retry_time(seconds: Datum) -> Result<Duration, Error> {
    let seconds = match seconds {
        Datum::Integer(seconds) => seconds as f64,
        Datum::Float(seconds) => seconds,
        other => {
            return Err(Error::new(
                ErrorKind::InvalidArgumentType,
                format!(
                    "the seconds of ON ERROR RETRY must be a number, not {}",
                    other.type_phrase()
                ),
            ));
        }
    };
    if seconds.is_nan() || seconds < 0.0 {
        return Err(Error::new(
            ErrorKind::InvalidArgumentValue,
            "the seconds of ON ERROR RETRY must be zero or more",
        ));
    }
    Ok(Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX))
}

fn batched(clause: &Clause) -> bool {
    matches!(clause, Clause::Update(UpdateClause::CallSubquery(call)) if call.batch.is_some())
}

fn committed<S: Storage, R>(
    graph: &Graph<S>,
    work: impl FnOnce(&mut GraphTx<S::Write<'_>>) -> Result<R, Error>,
) -> Result<R, Error> {
    let mut tx = graph.write()?;
    let done = work(&mut tx).inspect_err(|_| {
        if reap::reaping() {
            reap::reap(tx.shed());
        }
    })?;
    tx.commit()?;
    Ok(done)
}

fn constant<T: ReadTransaction, R>(
    run_of: &WriteRun<'_>,
    tx: &GraphTx<T>,
    deleted: &Graveyard,
    read: impl FnOnce(&Env<'_, T>, &Row) -> Result<R, Error>,
) -> Result<R, Error> {
    let env = Env::new(
        tx,
        run_of.program.slot_count,
        run_of.parameters,
        run_of.now,
        deleted,
        run_of.patterns,
        &run_of.program.tokens,
        run_of.limits,
    );
    let row = vec![Datum::Null; run_of.program.slot_count];
    read(&env, &row)
}

enum Status<'e> {
    Committed,
    Failed(&'e Error),
    NotStarted,
}

fn reported(mut rows: Rows, slot: Option<Slot>, status: Status<'_>) -> Rows {
    let Some(slot) = slot else {
        return rows;
    };
    let (started, committed, message) = match status {
        Status::Committed => (true, true, Datum::Null),
        Status::Failed(error) => (true, false, Datum::string(error.to_string())),
        Status::NotStarted => (false, false, Datum::Null),
    };
    let status = Datum::map(BTreeMap::from([
        (Arc::from("started"), Datum::Boolean(started)),
        (Arc::from("committed"), Datum::Boolean(committed)),
        (Arc::from("transactionId"), Datum::Null),
        (Arc::from("errorMessage"), message),
    ]));
    for row in rows.iter_mut() {
        set(row, slot, status.clone());
    }
    rows
}

fn caught(error: &Error) -> bool {
    !matches!(
        error.kind(),
        ErrorKind::QueryTimedOut
            | ErrorKind::QueryInterrupted
            | ErrorKind::QueryMemoryExceeded
            | ErrorKind::IdSpaceExhausted
            | ErrorKind::Storage
            | ErrorKind::CorruptData
            | ErrorKind::ReadOnly
            | ErrorKind::NotWriter
            | ErrorKind::Fenced
    )
}

#[cfg(test)]
#[path = "batches.test.rs"]
mod tests;
