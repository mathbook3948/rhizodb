//! Running a query with `CALL { ... } IN TRANSACTIONS`, which commits the subquery's work in
//! batches of input rows, each in a transaction of its own.
//!
//! The binder lets such a call stand only among the clauses of the outermost query, and only
//! where no updating clause outside such a call comes before it. So every stretch of clauses
//! before a batched call reads the graph and nothing else, and the query runs as a sequence of
//! transactions: each stretch of plain clauses runs in one, and each batch of a batched call in
//! one. Every transaction sees the commits of the ones before it, and a failure leaves the
//! commits before it in place.

use crate::error::Error;
use crate::error::ErrorKind;
use crate::graph::Graph;
use crate::graph::GraphTx;
use crate::result::QueryResult;
use crate::storage::ReadTransaction;
use crate::storage::Storage;
use crate::temporal::Clocks;

use super::datum::Datum;
use super::datum::Limits;
use super::eval::Env;
use super::exec;
use super::exec::WriteRun;
use super::plan::CallSubquery;
use super::plan::Clause;
use super::plan::Program;
use super::plan::UpdateClause;
use super::reap;
use super::regex::Patterns;
use super::rows::Rows;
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
                let mut graveyard = Graveyard::default();
                let rows = run_of.rows(tx, &mut graveyard, |writer| {
                    exec::part_outputs(part, writer.run(before, rows)?, &now.stop)
                })?;
                bury(&mut deleted, graveyard);
                run_of.results(&*tx, &deleted, rows)
            });
        };
        let (input, size) = committed(graph, |tx| {
            let mut graveyard = Graveyard::default();
            let input = run_of.rows(tx, &mut graveyard, |writer| writer.run(before, rows))?;
            let size = batch_size(&run_of, &*tx, call)?;
            Ok((input, size))
        })?;
        let mut output = Rows::new();
        let mut input = input.into_iter();
        loop {
            let batch: Rows = input.by_ref().take(size).collect();
            if batch.is_empty() {
                break;
            }
            let rows = committed(graph, |tx| {
                let mut graveyard = Graveyard::default();
                let rows = run_of.rows(tx, &mut graveyard, |writer| writer.apply(clause, batch))?;
                bury(&mut deleted, graveyard);
                Ok(rows)
            })?;
            output.extend(rows);
        }
        rows = output;
        clauses = after;
    }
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

fn batch_size<T: ReadTransaction>(
    run_of: &WriteRun<'_>,
    tx: &GraphTx<T>,
    call: &CallSubquery<Clause>,
) -> Result<usize, Error> {
    let Some(expr) = &call.batch else {
        return Ok(usize::MAX);
    };
    let graveyard = Graveyard::default();
    let env = Env::new(
        tx,
        run_of.program.slot_count,
        run_of.parameters,
        run_of.now,
        &graveyard,
        run_of.patterns,
        &run_of.program.tokens,
        run_of.limits,
    );
    match env.count(expr, &Vec::new(), "the rows of a transaction")? {
        0 => Err(Error::new(
            ErrorKind::InvalidArgumentValue,
            "the rows of a transaction must be at least 1",
        )),
        size => Ok(size),
    }
}

fn bury(deleted: &mut Graveyard, graveyard: Graveyard) {
    let Graveyard {
        deleted_nodes,
        nodes,
        relationships,
    } = graveyard;
    deleted.deleted_nodes.extend(deleted_nodes);
    deleted.nodes.extend(nodes);
    deleted.relationships.extend(relationships);
}
