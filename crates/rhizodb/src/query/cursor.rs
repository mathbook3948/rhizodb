use std::sync::Arc;

use crate::error::Error;
use crate::gql::ast::UnionKind;
use crate::graph::Graph;
use crate::graph::GraphTx;
use crate::result::Value;
use crate::storage::ReadTransaction;
use crate::storage::Storage;
use crate::temporal::Clocks;
use crate::temporal::DateTime;

use super::Statements;
use super::budget::rows_bytes;
use super::datum::Datum;
use super::eval::Env;
use super::eval::Row;
use super::exec::Output;
use super::finish::Finished;
use super::plan::Pipeline;
use super::plan::Program;
use super::plan::ReadClause;
use super::reap::Reaping;
use super::regex::Patterns;
use super::rows::Rows;
use super::rows::Taken;
use super::stop::stopped;
use super::stream::Stream;
use super::stream::breaks;
use super::string::Ledger;
use super::update::Graveyard;

/// What a [`Query`] reads: a transaction it runs in, which began at `began`.
pub(crate) struct View<'t, T: ReadTransaction> {
    pub(crate) tx: &'t GraphTx<T>,
    pub(crate) began: &'t DateTime,
}

/// A read-only query bound with its parameters against a transaction, which [`Query::run`]
/// runs as often as asked, each run giving its rows one at a time.
pub(crate) struct Query<'t, T: ReadTransaction> {
    view: View<'t, T>,
    statements: &'t Statements,
    program: Arc<Program<ReadClause>>,
    parameters: Vec<Datum>,
    now: Clocks,
    graveyard: Graveyard,
    patterns: Patterns,
}

impl<'t, T: ReadTransaction> Query<'t, T> {
    pub(crate) fn new(
        view: View<'t, T>,
        statements: &'t Statements,
        program: Arc<Program<ReadClause>>,
        parameters: Vec<Datum>,
    ) -> Self {
        Self {
            view,
            statements,
            program,
            parameters,
            now: Clocks::for_own_transaction(),
            graveyard: Graveyard::default(),
            patterns: Patterns::default(),
        }
    }

    /// The names of the columns of each row.
    pub(crate) fn columns(&self) -> &[String] {
        &self.program.columns
    }

    /// Starts a run of the query, whose statement time and limits start now.
    pub(crate) fn run(&mut self) -> Run<'_, T> {
        self.now = Clocks::within(self.view.began).stopping(self.statements.stop());
        start(
            self.view.tx,
            self.statements,
            &self.program,
            &self.parameters,
            &self.now,
            &self.graveyard,
            &self.patterns,
        )
    }
}

/// A read-only query bound with its parameters against a graph, each run of which reads a
/// snapshot of its own, taken as the run starts.
pub(crate) struct Fresh<'g, S: Storage> {
    graph: &'g Graph<S>,
    statements: &'g Statements,
    program: Arc<Program<ReadClause>>,
    parameters: Arc<[Datum]>,
}

impl<'g, S: Storage> Fresh<'g, S> {
    pub(crate) fn new(
        graph: &'g Graph<S>,
        statements: &'g Statements,
        program: Arc<Program<ReadClause>>,
        parameters: Vec<Datum>,
    ) -> Self {
        Self {
            graph,
            statements,
            program,
            parameters: parameters.into(),
        }
    }

    /// The names of the columns of each row.
    pub(crate) fn columns(&self) -> &[String] {
        &self.program.columns
    }

    /// What one run reads and keeps: a snapshot of the graph as it is committed now, with the
    /// statement time and limits starting now.
    pub(crate) fn take(&self) -> Result<Own<'g, S::Read<'g>>, Error> {
        Ok(Own {
            tx: self.graph.read()?,
            statements: self.statements,
            program: Arc::clone(&self.program),
            parameters: Arc::clone(&self.parameters),
            now: Clocks::for_own_transaction().stopping(self.statements.stop()),
            graveyard: Graveyard::default(),
            patterns: Patterns::default(),
        })
    }
}

/// What one run of a [`Fresh`] query reads and keeps, which [`Own::run`] borrows, so the
/// snapshot ends when the run's owner drops it.
pub(crate) struct Own<'g, T: ReadTransaction> {
    tx: GraphTx<T>,
    statements: &'g Statements,
    program: Arc<Program<ReadClause>>,
    parameters: Arc<[Datum]>,
    now: Clocks,
    graveyard: Graveyard,
    patterns: Patterns,
}

impl<T: ReadTransaction> Own<'_, T> {
    /// The snapshot the run reads.
    pub(crate) fn tx(&self) -> &GraphTx<T> {
        &self.tx
    }

    /// Starts the run on `tx`, which is [`Own::tx`] as the run's own type names it.
    pub(crate) fn run<'q, U: ReadTransaction>(&'q self, tx: &'q GraphTx<U>) -> Run<'q, U> {
        start(
            tx,
            self.statements,
            &self.program,
            &self.parameters,
            &self.now,
            &self.graveyard,
            &self.patterns,
        )
    }
}

fn start<'q, T: ReadTransaction>(
    tx: &'q GraphTx<T>,
    statements: &Statements,
    program: &'q Program<ReadClause>,
    parameters: &'q [Datum],
    now: &'q Clocks,
    graveyard: &'q Graveyard,
    patterns: &'q Patterns,
) -> Run<'q, T> {
    {
        let _ledger = now.ledger.enter();
        Ledger::exempt(parameters);
    }
    let env = Env::new(
        tx,
        program.slot_count,
        parameters,
        now,
        graveyard,
        patterns,
        &program.tokens,
        statements.limits,
    )
    .with_holds(&program.holds);
    Run {
        env,
        program,
        parts: &program.parts,
        state: State::Start,
    }
}

/// One run of a [`Query`], which streams the clauses of each part from its last clause that
/// holds every row it reads on, so it holds no more rows than those clauses need.
pub(crate) struct Run<'q, T: ReadTransaction> {
    env: Env<'q, T>,
    program: &'q Program<ReadClause>,
    parts: &'q [Pipeline<ReadClause>],
    state: State<'q>,
}

enum State<'q> {
    Start,
    Part(usize),
    Streaming(Streaming<'q>),
    Held {
        part: usize,
        rows: Taken,
        output: Option<Output<'q>>,
        base: usize,
    },
    Ended,
}

struct Streaming<'q> {
    part: usize,
    source: Source<'q>,
    tail: Vec<&'q ReadClause>,
    output: Output<'q>,
    input: Option<Rows>,
    given: usize,
    base: usize,
}

enum Source<'q> {
    Stream(Stream<'q, 'q>),
    Finished(Box<Finished<'q, Taken>>),
}

impl<'q> Streaming<'q> {
    fn next<T: ReadTransaction>(&mut self, env: &Env<'q, T>) -> Result<Option<Row>, Error> {
        #[cfg(test)]
        if self.input.is_some() && tests::fails_after(self.given) {
            return Err(Error::new(
                crate::error::ErrorKind::DivisionByZero,
                "a failure the test put in",
            ));
        }
        let row = match &mut self.source {
            Source::Stream(stream) => stream.next(env)?.map(|row| self.output.take(row)),
            Source::Finished(finished) => finished.next(env)?,
        };
        self.given += usize::from(row.is_some());
        Ok(row)
    }

    fn redoes(&self, error: &Error) -> bool {
        self.input.is_some()
            && match &self.source {
                Source::Stream(stream) => stream.redoes(error),
                Source::Finished(_) => !stopped(error),
            }
    }
}

impl<T: ReadTransaction> Run<'_, T> {
    /// The names of the columns of each row.
    pub(crate) fn columns(&self) -> &[String] {
        &self.program.columns
    }

    /// The next row, with one value per column, or `None` once the run ends. Once it gives an
    /// error or `None`, it gives `None` from then on.
    pub(crate) fn next(&mut self) -> Result<Option<Vec<Value>>, Error> {
        let _reaping = Reaping::new();
        let _ledger = self.env.now.ledger.enter();
        let next = self.advance();
        if !matches!(next, Ok(Some(_))) {
            self.state = State::Ended;
        }
        next
    }

    fn advance(&mut self) -> Result<Option<Vec<Value>>, Error> {
        let env = &self.env;
        let program = self.program;
        loop {
            self.state = match std::mem::replace(&mut self.state, State::Ended) {
                State::Ended => return Ok(None),
                State::Start => {
                    env.now.stop.check()?;
                    env.check_closed(&program.closed)?;
                    self.parts = env.program_parts(program)?;
                    begin(env, program, self.parts, 0)?
                }
                State::Part(part) => begin(env, program, self.parts, part)?,
                State::Streaming(mut streaming) => match streaming.next(env) {
                    Ok(Some(row)) => {
                        self.state = State::Streaming(streaming);
                        return values(env, row).map(Some);
                    }
                    Ok(None) => {
                        env.held.set(streaming.base);
                        State::Part(streaming.part + 1)
                    }
                    Err(error) => redo(env, streaming, error)?,
                },
                State::Held {
                    part,
                    mut rows,
                    mut output,
                    base,
                } => match rows.next() {
                    Some(row) => {
                        let row = match &mut output {
                            Some(output) => output.take(row),
                            None => row,
                        };
                        self.state = State::Held {
                            part,
                            rows,
                            output,
                            base,
                        };
                        env.step()?;
                        return values(env, row).map(Some);
                    }
                    None => {
                        env.held.set(base);
                        State::Part(part + 1)
                    }
                },
            };
        }
    }
}

fn begin<'q, T: ReadTransaction>(
    env: &Env<'q, T>,
    program: &'q Program<ReadClause>,
    parts: &'q [Pipeline<ReadClause>],
    at: usize,
) -> Result<State<'q>, Error> {
    let Some(part) = parts.get(at) else {
        return Ok(State::Ended);
    };
    let base = env.held.get();
    if at == 0 && program.parts.len() > 1 && program.combine != UnionKind::All {
        let rows = env.program_rows(program)?;
        return held(env, program.parts.len() - 1, rows, None, base);
    }
    let clauses: Vec<&'q ReadClause> = part.clauses.iter().collect();
    let split = match (part.output.is_empty(), env.streams()) {
        (false, true) => clauses
            .iter()
            .rposition(|clause| breaks(clause) || table_call(clause))
            .map_or(0, |at| at + 1),
        _ => clauses.len(),
    };
    let rows = env.read_through(
        &clauses[..split],
        Rows::one(vec![Datum::Null; program.slot_count]),
    )?;
    if part.output.is_empty() {
        drop(rows);
        env.held.set(base);
        return Ok(State::Part(at + 1));
    }
    let tail = clauses[split..].to_vec();
    let output = Output::new(&part.output);
    if tail.is_empty() {
        return held(env, at, rows, Some(output), base);
    }
    let (source, input) = match env.finished_by_match(&part.clauses[split..])? {
        Some((found, items)) => {
            let input = rows.clone();
            env.enter(&rows);
            let finished = Finished::new(found, items, &part.output, rows.into_iter());
            (Source::Finished(Box::new(finished)), Some(input))
        }
        None => {
            let Some((stages, exact)) = env.stages(&tail, rows.len() == 1) else {
                let rows = env.in_turn(&tail, rows)?;
                return held(env, at, rows, Some(output), base);
            };
            let mut stream = Stream::new(stages, exact);
            let input = stream.may_redo().then(|| rows.clone());
            env.enter(&rows);
            stream.start_owned(rows);
            (Source::Stream(stream), input)
        }
    };
    Ok(State::Streaming(Streaming {
        part: at,
        source,
        tail,
        output,
        input,
        given: 0,
        base,
    }))
}

fn redo<'q, T: ReadTransaction>(
    env: &Env<'q, T>,
    mut streaming: Streaming<'q>,
    error: Error,
) -> Result<State<'q>, Error> {
    if !streaming.redoes(&error) {
        return Err(error);
    }
    let Some(input) = streaming.input.take() else {
        return Err(error);
    };
    drop(streaming.source);
    env.held.set(streaming.base);
    let rows = env.in_turn(&streaming.tail, input)?;
    let mut state = held(
        env,
        streaming.part,
        rows,
        Some(streaming.output),
        streaming.base,
    )?;
    if let State::Held { rows, .. } = &mut state {
        rows.take(streaming.given).for_each(drop);
    }
    Ok(state)
}

fn held<'q, T: ReadTransaction>(
    env: &Env<'q, T>,
    part: usize,
    rows: Rows,
    output: Option<Output<'q>>,
    base: usize,
) -> Result<State<'q>, Error> {
    env.held.set(base);
    env.charge(rows_bytes(&rows))?;
    Ok(State::Held {
        part,
        rows: rows.into_iter(),
        output,
        base,
    })
}

fn table_call(clause: &ReadClause) -> bool {
    matches!(clause, ReadClause::CallSubquery(call) if call.table)
}

fn values<T: ReadTransaction>(env: &Env<'_, T>, row: Row) -> Result<Vec<Value>, Error> {
    row.into_iter()
        .map(|value| env.value::<false>(value, env.graveyard))
        .collect()
}

#[cfg(test)]
#[path = "cursor.test.rs"]
mod tests;
