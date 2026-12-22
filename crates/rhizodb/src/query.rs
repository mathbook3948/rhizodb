mod aggregate;
mod batches;
mod bind;
mod budget;
mod build;
mod builtin;
mod cache;
mod catalog;
mod collections;
mod compare;
mod cursor;
mod datum;
mod eval;
mod exec;
mod explain;
mod finish;
mod functions;
#[cfg(any(test, fuzzing))]
pub(crate) mod fuzz;
mod join;
mod keys;
mod lookup;
mod magnitude;
mod matcher;
mod members;
mod operators;
mod orient;
mod packed;
mod parallel;
mod plan;
mod reach;
mod reap;
mod regex;
mod relationship_scan;
mod routines;
mod rows;
mod scalars;
mod scan;
mod schema;
mod seek;
mod shape;
mod shortest;
mod show;
mod sort;
mod spatial;
pub(crate) mod stop;
mod stream;
pub(crate) mod string;
mod string_functions;
mod taint;
mod temporals;
mod types;
mod update;
mod uuids;
mod vectors;

use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::RwLock;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::error::SyntaxError;
use crate::gql::error::SyntaxErrorKind;
use crate::gql::parser::parse_statement;
use crate::graph::Graph;
use crate::graph::GraphTx;
use crate::procedure::Procedure;
use crate::procedure::Procedures;
use crate::result::Parameters;
use crate::result::QueryResult;
use crate::storage::ReadTransaction;
use crate::storage::Storage;
use crate::storage::WriteTransaction;
use crate::temporal::Clocks;
use crate::temporal::DateTime;

pub(crate) use self::builtin::is_reserved;
use self::cache::PlanCache;
pub(crate) use self::cursor::Fresh;
pub(crate) use self::cursor::Own;
pub(crate) use self::cursor::Query;
pub(crate) use self::cursor::Run;
pub(crate) use self::cursor::View;
use self::datum::Datum;
pub(crate) use self::datum::Limits;
use self::datum::from_parameter;
pub(crate) use self::operators::float_text;
pub(crate) use self::operators::float32_text;
pub(crate) use self::parallel::Parallelism;
use self::parallel::Workers;
use self::plan::Plan;
use self::plan::Program;
use self::plan::ReadClause;
use self::stop::Interrupts;

/// The procedures that `CALL` reaches, the plans of the queries bound against them, and how many
/// threads a read query may run on, which a database shares with its transactions. A plan is looked up, or bound and cached, while the
/// procedures are locked for reading, so a registration, which locks them for writing, never
/// leaves a plan bound against the procedures it replaced.
#[derive(Debug, Default)]
pub(crate) struct Statements {
    procedures: RwLock<Procedures>,
    plans: PlanCache,
    parallelism: Parallelism,
    limits: Limits,
    workers: Workers,
    interrupts: Interrupts,
}

impl Statements {
    pub(crate) fn new(parallelism: Parallelism, limits: Limits) -> Self {
        Self {
            parallelism,
            limits,
            ..Self::default()
        }
    }

    /// Stops every query that started before this call.
    pub(crate) fn interrupt(&self) {
        self.interrupts.interrupt();
    }

    /// Makes the queries that start from now on stop after `steps` steps of work, or never with
    /// `None`, to test where queries look at whether they must stop.
    #[cfg(test)]
    pub(crate) fn interrupt_after(
        &self,
        steps: Option<i64>,
    ) -> Option<Arc<std::sync::atomic::AtomicI64>> {
        let hook = steps.map(|steps| Arc::new(std::sync::atomic::AtomicI64::new(steps)));
        *self
            .interrupts
            .hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook.clone();
        hook
    }

    fn stop(&self) -> stop::Stop {
        self.interrupts.stop(self.limits.query_time)
    }

    /// What makes an index built outside a query from now on stop once
    /// [`interrupt`](Self::interrupt) is called.
    pub(crate) fn build_pace(&self) -> crate::graph::Pace {
        self.interrupts.stop(None).pace()
    }

    /// Makes `procedure` callable by its name, replacing any procedure of that name, and forgets
    /// every bound plan.
    pub(crate) fn register(&self, procedure: Procedure) {
        let mut procedures = self
            .procedures
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        procedures.insert(procedure.signature.name.clone(), Arc::new(procedure));
        self.plans.clear();
    }

    fn prepare(&self, query: &str, parameters: &Parameters) -> Result<(Plan, Vec<Datum>), Error> {
        let procedures = self
            .procedures
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let plan = match self.plans.get(query) {
            Some(plan) => plan,
            None => {
                let statement = parse_statement(query)?;
                let plan = bind::bind(
                    &statement.query,
                    query,
                    parameters,
                    &procedures,
                    statement.explain,
                )?;
                self.plans.insert(query, plan.clone());
                plan
            }
        };
        drop(procedures);
        let values = plan
            .parameters()
            .iter()
            .map(|name| {
                parameters
                    .get(name)
                    .ok_or_else(|| bind::missing_parameter(name))
                    .and_then(from_parameter)
            })
            .collect::<Result<_, Error>>()?;
        Ok((plan, values))
    }
}

/// Parses, binds, and runs one query in a transaction of its own. A query that updates commits
/// only when every clause succeeded.
pub(crate) fn execute<S: Storage>(
    graph: &Graph<S>,
    statements: &Statements,
    query: &str,
    parameters: &Parameters,
) -> Result<QueryResult, Error>
where
    for<'a> GraphTx<S::Read<'a>>: Sync,
{
    let _reaping = reap::Reaping::new();
    let (plan, values) = statements.prepare(query, parameters)?;
    if plan.explains() {
        return explain::explain(
            &graph.read()?,
            &plan,
            &values,
            &Clocks::for_own_transaction().stopping(statements.stop()),
            statements.limits,
            Some(statements.parallelism),
        );
    }
    match &plan {
        Plan::ReadOnly(program) => parallel::run_read(
            &graph.read()?,
            program,
            &values,
            &Clocks::for_own_transaction().stopping(statements.stop()),
            statements.limits,
            statements.parallelism,
            &statements.workers,
        ),
        Plan::Updating(program) if program.batched => batches::run(
            graph,
            program,
            &values,
            &Clocks::for_own_transaction().stopping(statements.stop()),
            statements.limits,
        ),
        Plan::Updating(program) => {
            let mut tx = graph.write()?;
            let result = exec::run_write(
                &mut tx,
                program,
                &values,
                &Clocks::for_own_transaction().stopping(statements.stop()),
                statements.limits,
            )
            .inspect_err(|_| {
                if reap::reaping() {
                    reap::reap(tx.shed());
                }
            })?;
            tx.commit()?;
            Ok(result)
        }
    }
}

/// Parses, binds, and runs one query in a read transaction, refusing a query that updates.
pub(crate) fn execute_read<T: ReadTransaction>(
    tx: &GraphTx<T>,
    began: &DateTime,
    statements: &Statements,
    query: &str,
    parameters: &Parameters,
) -> Result<QueryResult, Error>
where
    GraphTx<T>: Sync,
{
    let _reaping = reap::Reaping::new();
    let (plan, values) = statements.prepare(query, parameters)?;
    if plan.explains() {
        return explain::explain(
            tx,
            &plan,
            &values,
            &Clocks::within(began).stopping(statements.stop()),
            statements.limits,
            Some(statements.parallelism),
        );
    }
    match &plan {
        Plan::ReadOnly(program) => parallel::run_read(
            tx,
            program,
            &values,
            &Clocks::within(began).stopping(statements.stop()),
            statements.limits,
            statements.parallelism,
            &statements.workers,
        ),
        Plan::Updating(program) if program.batched => Err(in_transaction()),
        Plan::Updating(_) => Err(Error::new(
            ErrorKind::ReadOnlyTransaction,
            "a read transaction cannot run a query that updates the graph",
        )),
    }
}

/// Parses and binds one query to read one row at a time, refusing a query that updates.
pub(crate) fn prepare(
    statements: &Statements,
    query: &str,
    parameters: &Parameters,
) -> Result<(Arc<Program<ReadClause>>, Vec<Datum>), Error> {
    let (plan, values) = statements.prepare(query, parameters)?;
    if plan.explains() {
        return Err(SyntaxError::new(0, SyntaxErrorKind::UnsupportedFeature).into());
    }
    match plan {
        Plan::ReadOnly(program) => Ok((program, values)),
        Plan::Updating(_) => Err(Error::new(
            ErrorKind::UpdatingStatement,
            "a statement cannot run a query that updates the graph",
        )),
    }
}

/// How a query run in a write transaction failed: before it could change the transaction, or
/// after it may have written part of its changes.
pub(crate) enum WriteFailure {
    Untouched(Error),
    Aborted(Error),
}

/// Parses, binds, and runs one query in a write transaction, which the caller commits. A query
/// that fails to parse or bind, or misses a parameter, has run nothing and leaves the transaction
/// as it was, and a query that fails while it runs may leave some of its writes in it.
pub(crate) fn execute_write<W: WriteTransaction>(
    tx: &mut GraphTx<W>,
    began: &DateTime,
    statements: &Statements,
    query: &str,
    parameters: &Parameters,
) -> Result<QueryResult, WriteFailure> {
    let _reaping = reap::Reaping::new();
    let (plan, values) = statements
        .prepare(query, parameters)
        .map_err(WriteFailure::Untouched)?;
    if plan.explains() {
        return explain::explain(
            &*tx,
            &plan,
            &values,
            &Clocks::within(began).stopping(statements.stop()),
            statements.limits,
            None,
        )
        .map_err(WriteFailure::Untouched);
    }
    match &plan {
        Plan::ReadOnly(program) => exec::run_read(
            tx,
            program,
            &values,
            &Clocks::within(began).stopping(statements.stop()),
            statements.limits,
        )
        .map_err(WriteFailure::Aborted),
        Plan::Updating(program) if program.batched => {
            Err(WriteFailure::Untouched(in_transaction()))
        }
        Plan::Updating(program) => exec::run_write(
            tx,
            program,
            &values,
            &Clocks::within(began).stopping(statements.stop()),
            statements.limits,
        )
        .map_err(WriteFailure::Aborted),
    }
}

fn in_transaction() -> Error {
    Error::new(
        ErrorKind::ImplicitTransactionRequired,
        "CALL { ... } IN TRANSACTIONS runs only in a query of its own, not in a transaction",
    )
}
