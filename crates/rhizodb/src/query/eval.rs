use std::cell::Cell;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::HashMap;

use std::ops::Deref;
use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::RwLock;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::ast::BinaryOp;
use crate::gql::ast::ComparisonOp;
use crate::gql::ast::LabelExpr;

use crate::gql::ast::NormalForm;
use crate::gql::ast::TypeExpr;
use crate::gql::ast::ValueType;
use crate::graph::AdjacencyReader;
use crate::graph::ChunkReader;
use crate::graph::ColumnReader;
use crate::graph::GraphTx;
use crate::graph::Label;
use crate::graph::LabelReader;
use crate::graph::PropertyKey;
use crate::graph::RelationshipType;
use crate::graph::Target;
use crate::graph::Token;
use crate::storage::ReadTransaction;
use crate::temporal::Clocks;

use super::build::STEPPED_ITEMS;
use super::build::built_in_steps;
use super::compare::Key;
use super::compare::equals;
use super::datum::Datum;
use super::datum::Limits;
use super::functions;
use super::functions::Function;
use super::join::Counted;
use super::join::Joins;
use super::parallel::Morsel;
use super::plan::AggregateFunction;
use super::plan::Case;
use super::plan::Expr;
use super::plan::Holds;
use super::plan::Labels;
use super::plan::MapProjection;
use super::plan::Slot;
use super::regex::Patterns;
use super::taint;
use super::taint::Taint;
use super::types;
use super::update::Graveyard;

use super::operators::and;
use super::operators::binary;
use super::operators::comparison;
use super::operators::list_position;
use super::operators::negate;
use super::operators::settle;
use super::operators::slice;
use super::operators::sliced;
use super::operators::unary_plus;

mod elements;
mod subqueries;

pub(crate) use elements::label_names;
use elements::no_names;
use elements::owned_names;
pub(crate) use elements::rel_type_matches;

/// One row: a value for every slot of the query.
pub(crate) type Row = Vec<Datum>;

/// A property index looked up: what it covers, its property, and its ID or none.
pub(crate) type IndexLookup = (Target, Token<PropertyKey>, Option<u32>);

/// Evaluates expressions and matches patterns against one transaction's view of the graph.
pub(crate) struct Env<'a, T: ReadTransaction> {
    pub(crate) tx: &'a GraphTx<T>,
    /// How many slots each row of the query has.
    pub(crate) slots: usize,
    /// The values of [`Program::parameters`](super::plan::Program::parameters), in order.
    pub(crate) parameters: &'a [Datum],
    /// The statement and transaction instants, which the clock functions other than `realtime`
    /// read.
    pub(crate) now: &'a Clocks,
    /// What the query deleted so far.
    pub(crate) graveyard: &'a Graveyard,
    /// The regular expressions the query compiled so far.
    pub(crate) patterns: &'a Patterns,
    /// The committed tokens of the names the program reads, found by earlier runs of it.
    pub(crate) tokens: &'a Tokens,
    /// How large a value the query builds may grow.
    pub(crate) limits: Limits,
    /// Set when evaluation only looks for the type errors the query text fixes.
    pub(crate) check: Option<&'a Check>,
    /// What evaluation read and looked up so far.
    pub(crate) caches: Held<'a>,
    /// The node counts read so far, per required label or none for every node. A count stays
    /// as first read for the rest of the statement, as only the choice of where a pattern
    /// starts reads it.
    pub(crate) node_counts: RefCell<Vec<(Option<Token<Label>>, u64)>>,
    /// The pattern parts joined by a table of their start nodes so far.
    pub(crate) joins: Counted<'a>,
    /// Set on a worker of a parallel read, which starts its first pattern from these nodes only.
    pub(crate) morsel: Option<&'a Morsel<'a>>,
    /// Per slot, what every value it holds is known to be.
    pub(crate) holds: &'a [Holds],
    /// How many bytes of rows the clauses this environment is applying hold, as
    /// [`Env::hold`] counts them.
    pub(crate) held: Cell<usize>,
    /// Every byte [`Env::charge`] counted, which it never takes back.
    pub(crate) charged: Cell<usize>,
    /// How many bytes the last `LET`, filter, or plain projection added to or took from the rows it read, so the
    /// next look at the query's rows adds that to what they held instead of counting them again.
    pub(crate) changed: Cell<Option<isize>>,
}

impl<'a, T: ReadTransaction> Env<'a, T> {
    /// This environment, taking `holds` as what each slot holds.
    pub(crate) fn with_holds(self, holds: &'a [Holds]) -> Self {
        Self { holds, ..self }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the program's tokens join the inputs of every environment"
    )]
    pub(crate) fn new(
        tx: &'a GraphTx<T>,
        slots: usize,
        parameters: &'a [Datum],
        now: &'a Clocks,
        graveyard: &'a Graveyard,
        patterns: &'a Patterns,
        tokens: &'a Tokens,
        limits: Limits,
    ) -> Self {
        Self::holding(
            tx,
            slots,
            parameters,
            now,
            graveyard,
            patterns,
            tokens,
            limits,
            Held::Own(Box::default()),
        )
    }

    /// An environment reading through `caches`, which an earlier environment over the same
    /// transaction may have filled. The writes made in between leave `caches` valid: its
    /// readers hold only stored state, which the transaction writes back at commit alone and
    /// which every read checks the transaction's own writes before, and its token and index
    /// caches hold only what no write takes away.
    #[expect(
        clippy::too_many_arguments,
        reason = "the caches join the inputs of every environment"
    )]
    pub(crate) fn sharing(
        tx: &'a GraphTx<T>,
        slots: usize,
        parameters: &'a [Datum],
        now: &'a Clocks,
        graveyard: &'a Graveyard,
        patterns: &'a Patterns,
        tokens: &'a Tokens,
        limits: Limits,
        caches: &'a Caches,
    ) -> Self {
        Self::holding(
            tx,
            slots,
            parameters,
            now,
            graveyard,
            patterns,
            tokens,
            limits,
            Held::Shared(caches),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the caches join the inputs of every environment"
    )]
    fn holding(
        tx: &'a GraphTx<T>,
        slots: usize,
        parameters: &'a [Datum],
        now: &'a Clocks,
        graveyard: &'a Graveyard,
        patterns: &'a Patterns,
        tokens: &'a Tokens,
        limits: Limits,
        caches: Held<'a>,
    ) -> Self {
        Self {
            tx,
            slots,
            parameters,
            now,
            graveyard,
            patterns,
            tokens,
            limits,
            check: None,
            caches,
            node_counts: RefCell::default(),
            joins: Counted::Own(Joins::default()),
            morsel: None,
            holds: &[],
            held: Cell::new(0),
            charged: Cell::new(0),
            changed: Cell::new(None),
        }
    }
}

/// Names looked up so far, each with its token. The first few are searched in order, since a
/// query names few and hashing a short name costs more than comparing it.
#[derive(Debug)]
pub(crate) struct Names<T> {
    few: Vec<(Box<str>, T)>,
    many: HashMap<Box<str>, T>,
}

const FEW_NAMES: usize = 8;

static NULL: Datum = Datum::Null;

impl<T> Default for Names<T> {
    fn default() -> Self {
        Self {
            few: Vec::new(),
            many: HashMap::new(),
        }
    }
}

impl<T: Copy> Names<T> {
    /// The token of `name`, if it was looked up.
    pub(crate) fn get(&self, name: &str) -> Option<T> {
        if let Some((_, token)) = self.few.iter().find(|(held, _)| &**held == name) {
            return Some(*token);
        }
        if self.many.is_empty() {
            return None;
        }
        self.many.get(name).copied()
    }

    /// Keeps the token of `name`.
    pub(crate) fn insert(&mut self, name: &str, token: T) {
        if self.few.len() < FEW_NAMES {
            self.few.push((name.into(), token));
        } else {
            self.many.insert(name.into(), token);
        }
    }
}

/// The committed tokens of the names one program reads, each kept by the first run that finds
/// it. A committed token never changes and no element of an older snapshot refers to it, so every
/// later run of the program, in any transaction of the database, reads the token kept here.
#[derive(Debug, Default)]
pub(crate) struct Tokens {
    labels: RwLock<Names<Token<Label>>>,
    rel_types: RwLock<Names<Token<RelationshipType>>>,
    keys: RwLock<Names<Token<PropertyKey>>>,
}

impl Clone for Tokens {
    fn clone(&self) -> Self {
        Self::default()
    }
}

fn kept_token<T: Copy>(names: &RwLock<Names<T>>, name: &str) -> Option<T> {
    names
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(name)
}

fn keep_token<T: Copy>(names: &RwLock<Names<T>>, name: &str, token: T) {
    let mut names = names.write().unwrap_or_else(PoisonError::into_inner);
    if names.get(name).is_none() {
        names.insert(name, token);
    }
}

/// What evaluation read and looked up from a transaction, which a later evaluation over the
/// same transaction can carry on with.
#[derive(Default)]
pub(crate) struct Caches {
    /// The property columns read so far.
    pub(crate) columns: RefCell<ColumnReader>,
    /// The property keys looked up so far that have a token.
    pub(crate) keys: RefCell<Names<Token<PropertyKey>>>,
    /// The reader of node labels, opened on the first read.
    pub(crate) labels: RefCell<LabelReader>,
    /// The labels looked up so far that have a token.
    pub(crate) label_tokens: RefCell<Names<Token<Label>>>,
    /// The property indexes looked up so far, each with its ID or none.
    pub(crate) property_indexes: RefCell<Vec<IndexLookup>>,
    /// The adjacency segments read last.
    pub(crate) adjacency: RefCell<AdjacencyReader>,
    /// The relationship chunk read last.
    pub(crate) chunks: RefCell<ChunkReader>,
    /// The relationship types looked up so far that have a token.
    pub(crate) rel_type_tokens: RefCell<Names<Token<RelationshipType>>>,
    /// The steps of work until the query next looks at whether it must stop, which every
    /// environment that shares these caches counts down.
    pub(crate) ticks: super::stop::Steps,
}

/// The caches an [`Env`] reads through: its own, or those of the statement it serves.
pub(crate) enum Held<'a> {
    Own(Box<Caches>),
    Shared(&'a Caches),
}

impl Deref for Held<'_> {
    type Target = Caches;

    fn deref(&self) -> &Caches {
        match self {
            Held::Own(caches) => caches,
            Held::Shared(caches) => caches,
        }
    }
}

/// The state of an evaluation that only looks for the type errors the query text fixes. A step
/// that fails with a value error gives null instead, so the steps after it are still checked, and
/// each value carries a [`Taint`] that marks the parts read as null this way. A type error counts
/// only when no such part decides it.
#[derive(Default)]
pub(crate) struct Check {
    bound: Cell<Vec<(Slot, Taint)>>,
}

pub(crate) fn type_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::TypeMismatch, message)
}

fn deleted() -> Error {
    Error::new(
        ErrorKind::DeletedEntityAccess,
        "the element was deleted earlier in the query",
    )
}

/// Reads a value as a boolean for three-valued logic. `None` is null.
pub(crate) fn truth(value: &Datum) -> Result<Option<bool>, Error> {
    match value {
        Datum::Boolean(value) => Ok(Some(*value)),
        Datum::Null => Ok(None),
        other => Err(type_error(format!(
            "expected a boolean, got {}",
            other.type_phrase()
        ))),
    }
}

pub(super) fn from_truth(value: Option<bool>) -> Datum {
    value.map_or(Datum::Null, Datum::Boolean)
}

pub(super) fn overflow() -> Error {
    Error::new(ErrorKind::IntegerOverflow, "integer arithmetic overflowed")
}

impl<T: ReadTransaction> Env<'_, T> {
    pub(crate) fn predicate(&self, expr: &Expr, row: &Row) -> Result<bool, Error> {
        Ok(truth(&self.eval(expr, row)?)? == Some(true))
    }

    pub(crate) fn eval(&self, expr: &Expr, row: &Row) -> Result<Datum, Error> {
        Ok(self.tracked(expr, row)?.0)
    }

    fn tracked(&self, expr: &Expr, row: &Row) -> Result<(Datum, Taint), Error> {
        if self.check.is_none() {
            return match self.leaf_value(expr, row) {
                Some(value) => Ok((value.clone(), Taint::Clean)),
                None => self.eval_node(expr, row),
            };
        }
        self.tolerated(self.eval_node(expr, row))
    }

    fn leaf_value<'v>(&'v self, expr: &'v Expr, row: &'v Row) -> Option<&'v Datum> {
        let value = match expr {
            Expr::Slot(slot) => row.get(*slot),
            Expr::Parameter(index) => self.parameters.get(*index),
            Expr::Constant(value) => Some(value),
            _ => return None,
        };
        Some(value.unwrap_or(&NULL))
    }

    fn tolerated(&self, result: Result<(Datum, Taint), Error>) -> Result<(Datum, Taint), Error> {
        match result {
            Err(error) if self.check.is_some() && !error.is_type_error() => {
                Ok((Datum::Null, Taint::Whole))
            }
            result => result,
        }
    }

    fn condition(&self, expr: &Expr, row: &Row) -> Result<(Option<bool>, bool), Error> {
        let (value, taint) = self.tracked(expr, row)?;
        match truth(&value) {
            Ok(truth) => Ok((truth, taint.is_tainted())),
            Err(_) if taint.is_whole() => Ok((None, true)),
            Err(error) => Err(error),
        }
    }

    fn bound<R>(&self, slot: Slot, taint: Taint, body: impl FnOnce() -> R) -> R {
        let Some(check) = self.check else {
            return body();
        };
        let mut bound = check.bound.take();
        bound.push((slot, taint));
        check.bound.set(bound);
        let result = body();
        let mut bound = check.bound.take();
        bound.pop();
        check.bound.set(bound);
        result
    }

    fn tracked_all(&self, exprs: &[Expr], row: &Row) -> Result<(Vec<Datum>, Vec<Taint>), Error> {
        let mut values = Vec::with_capacity(exprs.len());
        let mut taints = Vec::new();
        for expr in exprs {
            let (value, taint) = self.tracked(expr, row)?;
            values.push(value);
            if self.check.is_some() {
                taints.push(taint);
            }
        }
        Ok((values, taints))
    }

    fn slot_taint(&self, slot: Slot) -> Taint {
        let Some(check) = self.check else {
            return Taint::Clean;
        };
        let bound = check.bound.take();
        let taint = bound
            .iter()
            .rev()
            .find(|(bound, _)| *bound == slot)
            .map(|(_, taint)| taint.clone())
            .unwrap_or_default();
        check.bound.set(bound);
        taint
    }

    fn eval_node(&self, expr: &Expr, row: &Row) -> Result<(Datum, Taint), Error> {
        match expr {
            Expr::List(items) => self.list(items, row),
            Expr::Property(base, key) => self.property_of(base, key, row),
            Expr::Index(base, index) => self.indexed(base, index, row),
            Expr::Slice(base, from, to) => self.sliced_value(base, from, to, row),
            Expr::Not(operand) => self.not(operand, row),
            Expr::Binary(op, lhs, rhs) => self.binary(*op, lhs, rhs, row),
            Expr::Comparison(first, rest) => self.comparison(first, rest, row),
            Expr::IsNull { operand, negated } => self.is_null(operand, *negated, row),
            Expr::Call(function, args) => self.called(*function, args, row),
            Expr::Coalesce(args) => self.coalesce(args, row),
            Expr::Case(case) => self.case(case, row),
            Expr::ListComprehension(comprehension) => self.comprehension(comprehension, row),
            Expr::Quantified(quantified) => self.quantified(quantified, row),
            Expr::Exists(query) => self.exists(query, row),
            Expr::CountMatches(query) => self.count_matches(query, row),
            Expr::Subquery(kind, clauses) => self.subquery(*kind, clauses, row),
            Expr::Reduce(reduce) => self.reduce(reduce, row),
            Expr::Truth(operand, truth) => self.truth(operand, *truth, row),
            _ => self.other_node(expr, row),
        }
    }

    #[inline(never)]
    fn other_node(&self, expr: &Expr, row: &Row) -> Result<(Datum, Taint), Error> {
        match expr {
            Expr::Constant(_) | Expr::Parameter(_) | Expr::Slot(_) => self.leaf(expr, row),
            Expr::Map(entries) => self.map(entries, row),
            Expr::MapProjection(projection) => self.map_projection(projection, row),
            Expr::HasLabels(operand, labels) => self.labels_test(operand, labels, row),
            Expr::Negate(operand) => self.negated(operand, row),
            Expr::UnaryPlus(operand) => self.plus(operand, row),
            Expr::Chain(first, rest) => self.chain(first, rest, row),
            Expr::Admit(function, argument) => self.admitted(*function, argument, row),
            Expr::PatternComprehension(query, projection) => {
                self.pattern_comprehension(query, projection, row)
            }
            Expr::Typed(operand, types) => self.typed(operand, types, row),
            Expr::Cast(operand, target) => self.cast_value(operand, target, row),
            Expr::Normalized(operand, form) => self.normalized(operand, *form, row),
            Expr::Distinct(a, b) => self.distinct(a, b, row),
            _ => self.eval_node(expr, row),
        }
    }

    #[inline(never)]
    fn leaf(&self, expr: &Expr, row: &Row) -> Result<(Datum, Taint), Error> {
        Ok(match expr {
            Expr::Constant(value) => (value.clone(), Taint::Clean),
            Expr::Parameter(index) => (
                self.parameters.get(*index).cloned().unwrap_or(Datum::Null),
                Taint::Clean,
            ),
            Expr::Slot(slot) => (
                row.get(*slot).cloned().unwrap_or(Datum::Null),
                self.slot_taint(*slot),
            ),
            _ => return self.eval_node(expr, row),
        })
    }

    #[inline(never)]
    fn typed(&self, operand: &Expr, types: &TypeExpr, row: &Row) -> Result<(Datum, Taint), Error> {
        let (value, taint) = self.tracked(operand, row)?;
        Ok((
            Datum::Boolean(types::is_typed(&value, types)),
            Taint::when(taint.is_tainted()),
        ))
    }

    #[inline(never)]
    fn cast_value(
        &self,
        operand: &Expr,
        target: &ValueType,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (value, taint) = self.tracked(operand, row)?;
        let doubtful = taint.is_tainted();
        settle(self.cast(value, target), doubtful, Taint::when(doubtful))
    }

    #[inline(never)]
    fn distinct(&self, a: &Expr, b: &Expr, row: &Row) -> Result<(Datum, Taint), Error> {
        let (a, a_taint) = self.tracked(a, row)?;
        let (b, b_taint) = self.tracked(b, row)?;
        Ok((
            Datum::Boolean(Key(vec![a]) != Key(vec![b])),
            Taint::when(a_taint.is_tainted() || b_taint.is_tainted()),
        ))
    }

    #[inline(never)]
    fn truth(
        &self,
        operand: &Expr,
        truth: Option<bool>,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (value, taint) = self.tracked(operand, row)?;
        let doubtful = taint.is_whole();
        let result = match value {
            Datum::Null => Ok(Datum::Boolean(truth.is_none())),
            Datum::Boolean(value) => Ok(Datum::Boolean(truth == Some(value))),
            other => Err(type_error(format!(
                "a truth value test takes a boolean, not {}",
                other.type_phrase()
            ))),
        };
        settle(result, doubtful, Taint::when(doubtful))
    }

    #[inline(never)]
    fn normalized(
        &self,
        operand: &Expr,
        form: NormalForm,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (value, taint) = self.tracked(operand, row)?;
        let doubtful = taint.is_whole();
        let result = match (value.text(), &value) {
            (_, Datum::Null) => Ok(Datum::Null),
            (Some(text), _) => Ok(Datum::Boolean(functions::normalized(text, form) == text)),
            (None, other) => Err(type_error(format!(
                "IS NORMALIZED takes a string, not {}",
                other.type_phrase()
            ))),
        };
        settle(result, doubtful, Taint::when(doubtful))
    }

    #[inline(never)]
    fn list(&self, items: &[Expr], row: &Row) -> Result<(Datum, Taint), Error> {
        let (values, taints) = self.tracked_all(items, row)?;
        Ok((self.limits.list(values)?, Taint::list(taints)))
    }

    #[inline(never)]
    fn map(&self, entries: &[(String, Expr)], row: &Row) -> Result<(Datum, Taint), Error> {
        let mut values = BTreeMap::new();
        let mut taints = BTreeMap::new();
        for (key, value) in entries {
            let (value, taint) = self.tracked(value, row)?;
            if taint.is_tainted() {
                taints.insert(key.clone(), taint);
            } else {
                taints.remove(key);
            }
            values.insert(Arc::from(key.as_str()), value);
        }
        Ok((self.limits.map(values)?, Taint::map(taints)))
    }

    #[inline(never)]
    fn map_projection(
        &self,
        projection: &MapProjection,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let projected = |base: &Datum| match base {
            Datum::Null => Ok(false),
            Datum::Node(_) | Datum::Relationship(_) | Datum::Map(_) => Ok(true),
            other => Err(type_error(format!(
                "a map projection reads a node, a relationship, or a map, not {}",
                other.type_phrase()
            ))),
        };
        let (projects, taint) = match &projection.base {
            Expr::Slot(slot) => (
                projected(row.get(*slot).unwrap_or(&Datum::Null))?,
                self.slot_taint(*slot),
            ),
            base => {
                let (base, taint) = self.tracked(base, row)?;
                (projected(&base)?, taint)
            }
        };
        if !projects {
            return Ok((Datum::Null, taint.flatten()));
        }
        let mut values = BTreeMap::new();
        let mut taints = BTreeMap::new();
        for (key, value) in &projection.items {
            let (value, taint) = self.tracked(value, row)?;
            match (key, value) {
                (Some(key), value) => {
                    if taint.is_tainted() {
                        taints.insert(key.clone(), taint);
                    } else {
                        taints.remove(key);
                    }
                    values.insert(Arc::from(key.as_str()), value);
                }
                (None, Datum::Map(entries)) => {
                    for (key, value) in entries.iter() {
                        let entry = taint.entry(key);
                        if entry.is_tainted() {
                            taints.insert(key.to_string(), entry);
                        } else {
                            taints.remove(key.as_ref());
                        }
                        values.insert(key.clone(), value.clone());
                    }
                }
                (None, _) => {}
            }
        }
        Ok((self.limits.map(values)?, Taint::map(taints)))
    }

    #[inline(never)]
    fn property_of(&self, base: &Expr, key: &str, row: &Row) -> Result<(Datum, Taint), Error> {
        if let Expr::Slot(slot) = base {
            let taint = self.slot_taint(*slot);
            return settle(
                self.property(row.get(*slot).unwrap_or(&Datum::Null), key),
                taint.is_whole(),
                taint.entry(key),
            );
        }
        let (base, taint) = self.tracked(base, row)?;
        settle(
            self.property(&base, key),
            taint.is_whole(),
            taint.entry(key),
        )
    }

    #[inline(never)]
    fn indexed(&self, base: &Expr, index: &Expr, row: &Row) -> Result<(Datum, Taint), Error> {
        if self.check.is_none()
            && let Some(base) = self.leaf_value(base, row)
            && let Some(index) = self.leaf_value(index, row)
        {
            return Ok((self.index(base, index)?, Taint::Clean));
        }
        if let Expr::Parameter(at) = base {
            return self.parameter_indexed(*at, index, row);
        }
        let (base, base_taint) = self.tracked(base, row)?;
        let (index, index_taint) = self.tracked(index, row)?;
        let taint = if index_taint.is_tainted() {
            Taint::Whole
        } else {
            base_taint.at(&base, &index)
        };
        settle(
            self.index(&base, &index),
            base_taint.is_whole() || index_taint.is_whole(),
            taint,
        )
    }

    #[inline(never)]
    fn parameter_indexed(
        &self,
        at: usize,
        index: &Expr,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let base = self.parameters.get(at).unwrap_or(&Datum::Null);
        let (index, index_taint) = self.tracked(index, row)?;
        let whole = index_taint.is_whole();
        settle(
            self.index(base, &index),
            whole,
            Taint::when(index_taint.is_tainted()),
        )
    }

    #[inline(never)]
    fn sliced_value(
        &self,
        base: &Expr,
        from: &Option<Box<Expr>>,
        to: &Option<Box<Expr>>,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (base, base_taint) = self.tracked(base, row)?;
        let (from, from_taint) = self.slice_bound(from.as_deref(), row)?;
        let (to, to_taint) = self.slice_bound(to.as_deref(), row)?;
        let doubtful = base_taint.is_whole() || from_taint.is_whole() || to_taint.is_whole();
        let taint = match base_taint {
            _ if from_taint.is_tainted() || to_taint.is_tainted() => Taint::Whole,
            Taint::List(items) => Taint::list(
                sliced(items, from.as_ref(), to.as_ref())
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
            ),
            other => other.flatten(),
        };
        self.sliced_datum(base, from, to, doubtful, taint)
    }

    #[inline(never)]
    fn sliced_datum(
        &self,
        base: Datum,
        from: Option<Datum>,
        to: Option<Datum>,
        doubtful: bool,
        taint: Taint,
    ) -> Result<(Datum, Taint), Error> {
        let sliced = match base {
            Datum::List(items) if items.len() >= STEPPED_ITEMS => {
                self.sliced_list(&items, from.as_ref(), to.as_ref())
            }
            base => slice(base, from.as_ref(), to.as_ref()),
        };
        settle(sliced, doubtful, taint)
    }

    #[inline(never)]
    fn labels_test(
        &self,
        operand: &Expr,
        labels: &Labels,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (operand, mut taint) = self.tracked(operand, row)?;
        let mut doubtful = taint.is_whole();
        if !labels.is_dynamic() || !matches!(operand, Datum::Node(_) | Datum::Relationship(_)) {
            return settle(
                self.has_labels(operand, labels, no_names),
                doubtful,
                taint.flatten(),
            );
        }
        let values = labels.try_map(&mut |label| {
            let (value, label_taint) = self.tracked(label, row)?;
            if label_taint.is_tainted() {
                doubtful = true;
                taint = Taint::Whole;
            }
            Ok::<_, Error>(value)
        })?;
        let tested = values
            .try_map(&mut owned_names)
            .and_then(|named| self.has_labels(operand, &named, Vec::as_slice));
        settle(tested, doubtful, taint.flatten())
    }

    #[inline(never)]
    fn not(&self, operand: &Expr, row: &Row) -> Result<(Datum, Taint), Error> {
        let (operand, taint) = self.tracked(operand, row)?;
        settle(
            truth(&operand).map(|value| from_truth(value.map(|value| !value))),
            taint.is_whole(),
            taint.flatten(),
        )
    }

    #[inline(never)]
    fn negated(&self, operand: &Expr, row: &Row) -> Result<(Datum, Taint), Error> {
        let (operand, taint) = self.tracked(operand, row)?;
        settle(negate(operand), taint.is_whole(), taint.flatten())
    }

    #[inline(never)]
    fn plus(&self, operand: &Expr, row: &Row) -> Result<(Datum, Taint), Error> {
        let (operand, taint) = self.tracked(operand, row)?;
        settle(unary_plus(operand), taint.is_whole(), taint.flatten())
    }

    #[inline(never)]
    fn binary(
        &self,
        op: BinaryOp,
        lhs: &Expr,
        rhs: &Expr,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (lhs, lhs_taint) = self.tracked(lhs, row)?;
        self.operated(op, lhs, lhs_taint, rhs, row)
    }

    #[inline(never)]
    fn chain(
        &self,
        first: &Expr,
        rest: &[(BinaryOp, Expr)],
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (mut lhs, mut lhs_taint) = self.tracked(first, row)?;
        let Some(((last_op, last), init)) = rest.split_last() else {
            return Ok((lhs, lhs_taint));
        };
        for (op, rhs) in init {
            (lhs, lhs_taint) = self.tolerated(self.operated(*op, lhs, lhs_taint, rhs, row))?;
        }
        self.operated(*last_op, lhs, lhs_taint, last, row)
    }

    #[inline(always)]
    fn operated(
        &self,
        op: BinaryOp,
        lhs: Datum,
        lhs_taint: Taint,
        rhs: &Expr,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (rhs, rhs_taint) = self.tracked(rhs, row)?;
        let result = self.combined(op, lhs, rhs);
        settle(
            result,
            lhs_taint.is_whole() || rhs_taint.is_whole(),
            Taint::when(lhs_taint.is_tainted() || rhs_taint.is_tainted()),
        )
    }

    #[inline(never)]
    fn combined(&self, op: BinaryOp, lhs: Datum, rhs: Datum) -> Result<Datum, Error> {
        match (op, lhs, rhs) {
            (BinaryOp::Add | BinaryOp::Concat, Datum::String(mut a), Datum::String(b)) => {
                self.limits.check_bytes(a.len() + b.len())?;
                a.push_str(&b);
                Ok(Datum::string(a))
            }
            (BinaryOp::RegexMatch, lhs, rhs) => match (lhs.text(), rhs.text()) {
                (Some(text), Some(pattern)) => {
                    self.patterns.matches(text, pattern).map(Datum::Boolean)
                }
                _ => binary(self.limits, op, lhs, rhs),
            },
            (op, lhs, rhs) if built_in_steps(op, &lhs, &rhs) => self.built(op, lhs, rhs),
            (op, lhs, rhs) => binary(self.limits, op, lhs, rhs),
        }
    }

    #[inline(never)]
    fn comparison(
        &self,
        first: &Expr,
        rest: &[(ComparisonOp, Expr)],
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (mut left, first_taint) = self.tracked(first, row)?;
        let mut tainted = first_taint.is_tainted();
        let mut result = Some(true);
        for (op, operand) in rest {
            let (right, taint) = self.tracked(operand, row)?;
            tainted |= taint.is_tainted();
            result = and(result, comparison(*op, &left, &right));
            left = right;
        }
        Ok((from_truth(result), Taint::when(tainted)))
    }

    #[inline(never)]
    fn is_null(&self, operand: &Expr, negated: bool, row: &Row) -> Result<(Datum, Taint), Error> {
        let (operand, taint) = self.tracked(operand, row)?;
        Ok((
            Datum::Boolean(operand.is_null() != negated),
            Taint::when(taint.is_whole()),
        ))
    }

    #[inline(never)]
    fn called(
        &self,
        function: Function,
        args: &[Expr],
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (args, taints) = self.tracked_all(args, row)?;
        let (taint, doubtful) = taint::call(function, &args, taints);
        settle(self.call(function, args), doubtful, taint)
    }

    #[inline(never)]
    fn coalesce(&self, args: &[Expr], row: &Row) -> Result<(Datum, Taint), Error> {
        for arg in args {
            let (value, taint) = self.tracked(arg, row)?;
            if !value.is_null() || taint.is_whole() {
                return Ok((value, taint));
            }
        }
        Ok((Datum::Null, Taint::Clean))
    }

    /// Evaluates `expr` for its errors alone, as [`Env::eval`] would raise them. A call of
    /// `range()` then builds no list.
    pub(crate) fn discarded(&self, expr: &Expr, row: &Row) -> Result<(), Error> {
        let Expr::Call(Function::Range, args) = expr else {
            return self.eval(expr, row).map(drop);
        };
        let (args, taints) = self.tracked_all(args, row)?;
        let (taint, doubtful) = taint::call(Function::Range, &args, taints);
        let checked = functions::range_items(args, self.limits).map(|_| Datum::Null);
        self.tolerated(settle(checked, doubtful, taint)).map(drop)
    }

    #[inline(never)]
    fn admitted(
        &self,
        function: AggregateFunction,
        argument: &Expr,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (value, taint) = self.tracked(argument, row)?;
        let doubtful = taint.is_tainted();
        settle(
            function.admit(&value).map(|()| value),
            doubtful,
            Taint::Whole,
        )
    }

    #[inline(never)]
    fn case(&self, case: &Case, row: &Row) -> Result<(Datum, Taint), Error> {
        match &case.scrutinee {
            Some(scrutinee) => self.simple_case(case, scrutinee, row),
            None => self.searched_case(case, row),
        }
    }

    #[inline(never)]
    fn simple_case(
        &self,
        case: &Case,
        scrutinee: &Expr,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (scrutinee, scrutinee_taint) = self.tracked(scrutinee, row)?;
        for (when, then) in &case.branches {
            let (when, when_taint) = self.tracked(when, row)?;
            if scrutinee_taint.is_tainted() || when_taint.is_tainted() {
                return Ok((Datum::Null, Taint::Whole));
            }
            if equals(&scrutinee, &when) == Some(true) {
                return self.tracked(then, row);
            }
        }
        self.otherwise(case, row)
    }

    #[inline(never)]
    fn searched_case(&self, case: &Case, row: &Row) -> Result<(Datum, Taint), Error> {
        for (when, then) in &case.branches {
            let (truth, doubtful) = self.condition(when, row)?;
            if doubtful {
                return Ok((Datum::Null, Taint::Whole));
            }
            if truth == Some(true) {
                return self.tracked(then, row);
            }
        }
        self.otherwise(case, row)
    }

    fn otherwise(&self, case: &Case, row: &Row) -> Result<(Datum, Taint), Error> {
        match &case.otherwise {
            Some(otherwise) => self.tracked(otherwise, row),
            None => Ok((Datum::Null, Taint::Clean)),
        }
    }

    fn slice_bound(
        &self,
        bound: Option<&Expr>,
        row: &Row,
    ) -> Result<(Option<Datum>, Taint), Error> {
        match bound {
            None => Ok((None, Taint::Clean)),
            Some(bound) => {
                let (value, taint) = self.tracked(bound, row)?;
                Ok((Some(value), taint))
            }
        }
    }

    fn has_labels<E>(
        &self,
        operand: Datum,
        labels: &LabelExpr<E>,
        names: impl Fn(&E) -> &[String],
    ) -> Result<Datum, Error> {
        match operand {
            Datum::Null => Ok(Datum::Null),
            Datum::Node(id) => Ok(Datum::Boolean(
                self.with_labels(id, |found| self.node_has_labels(found, labels, names))?
                    .ok_or_else(deleted)??,
            )),
            Datum::Relationship(id) => {
                let rel_type = self.relationship_type(id)?;
                Ok(Datum::Boolean(rel_type_matches(&rel_type, labels, names)?))
            }
            other => Err(type_error(format!(
                "labels can only be tested on a node or a relationship, not {}",
                other.type_phrase()
            ))),
        }
    }

    fn index(&self, base: &Datum, index: &Datum) -> Result<Datum, Error> {
        match (base, index) {
            (Datum::Null, _) | (_, Datum::Null) => Ok(Datum::Null),
            (Datum::List(items), Datum::Integer(index)) => Ok(list_position(items.len(), *index)
                .and_then(|position| items.get(position).cloned())
                .unwrap_or(Datum::Null)),
            (Datum::List(_), other) => Err(Error::new(
                ErrorKind::ListElementAccessByNonInteger,
                format!(
                    "a list index must be an integer, not {}",
                    other.type_phrase()
                ),
            )),
            (Datum::Map(entries), key) if let Some(key) = key.text() => {
                Ok(entries.get(key).cloned().unwrap_or(Datum::Null))
            }
            (base @ (Datum::Node(_) | Datum::Relationship(_)), key)
                if let Some(key) = key.text() =>
            {
                self.property(base, key)
            }
            (Datum::Map(_) | Datum::Node(_) | Datum::Relationship(_), other) => Err(Error::new(
                ErrorKind::MapElementAccessByNonString,
                format!("a map key must be a string, not {}", other.type_phrase()),
            )),
            (other, _) => Err(type_error(format!("cannot index {}", other.type_phrase()))),
        }
    }
}

pub(crate) fn set(row: &mut Row, slot: Slot, value: Datum) {
    if let Some(entry) = row.get_mut(slot) {
        *entry = value;
    }
}
