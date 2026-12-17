use std::cell::Cell;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::HashMap;

use std::convert::Infallible;
use std::convert::identity;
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
use crate::gql::ast::Quantifier;
use crate::gql::ast::TypeExpr;
use crate::gql::ast::ValueType;
use crate::graph::AdjacencyReader;
use crate::graph::ChunkReader;
use crate::graph::ColumnReader;
use crate::graph::GraphError;
use crate::graph::GraphTx;
use crate::graph::Label;
use crate::graph::LabelReader;
use crate::graph::NodeId;
use crate::graph::NodeRecord;
use crate::graph::PropertyKey;
use crate::graph::RelationshipId;
use crate::graph::RelationshipRecord;
use crate::graph::RelationshipType;
use crate::graph::Target;
use crate::graph::Token;
use crate::graph::TokenKind;
use crate::storage::ReadTransaction;
use crate::temporal::Clocks;

use super::build::STEPPED_ITEMS;
use super::build::built_in_steps;
use super::compare::Comparison;
use super::compare::Key;
use super::compare::compare;
use super::compare::equals;
use super::datum::Datum;
use super::datum::Limits;
use super::datum::ListBuilder;
use super::datum::owned;
use super::functions;
use super::functions::Function;
use super::parallel::Morsel;
use super::plan::AggregateFunction;
use super::plan::Case;
use super::plan::Expr;
use super::plan::Holds;
use super::plan::ListComprehension;
use super::plan::MapProjection;
use super::plan::PatternQuery;
use super::plan::Quantified;
use super::plan::ReadClause;
use super::plan::Reduce;
use super::plan::Slot;
use super::plan::SubqueryKind;
use super::regex::Patterns;
use super::stream::Streamed;
use super::string::StringValue;
use super::taint;
use super::taint::Taint;
use super::temporals;
use super::types;
use super::update::Graveyard;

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

fn from_truth(value: Option<bool>) -> Datum {
    value.map_or(Datum::Null, Datum::Boolean)
}

fn overflow() -> Error {
    Error::new(ErrorKind::IntegerOverflow, "integer arithmetic overflowed")
}

impl<T: ReadTransaction> Env<'_, T> {
    pub(crate) fn node(&self, id: NodeId) -> Result<NodeRecord, Error> {
        let labels = self
            .with_labels(id, |labels| labels.iter().copied().collect())?
            .ok_or_else(deleted)?;
        let properties = self.node_properties(id)?.ok_or_else(deleted)?;
        Ok(NodeRecord { labels, properties })
    }

    /// Calls `read` with the labels of the node with ID `id`, if there is such a node. A read
    /// started inside `read` looks the labels up on its own.
    pub(crate) fn with_labels<R>(
        &self,
        id: NodeId,
        read: impl FnOnce(&[Token<Label>]) -> R,
    ) -> Result<Option<R>, Error> {
        let Ok(mut reader) = self.caches.labels.try_borrow_mut() else {
            return Ok(self.tx.node_labels(id)?.map(|labels| read(&labels)));
        };
        Ok(self.tx.with_labels(&mut reader, id, read)?)
    }

    pub(crate) fn label_token(&self, name: &str) -> Result<Option<Token<Label>>, Error> {
        self.token(name, &self.tokens.labels, &self.caches.label_tokens)
    }

    pub(crate) fn rel_type_token(
        &self,
        name: &str,
    ) -> Result<Option<Token<RelationshipType>>, Error> {
        self.token(name, &self.tokens.rel_types, &self.caches.rel_type_tokens)
    }

    fn token<K: TokenKind>(
        &self,
        name: &str,
        program: &RwLock<Names<Token<K>>>,
        own: &RefCell<Names<Token<K>>>,
    ) -> Result<Option<Token<K>>, Error> {
        if let Some(token) = kept_token(program, name) {
            return Ok(Some(token));
        }
        if let Some(token) = own.borrow().get(name) {
            return Ok(Some(token));
        }
        Ok(match self.tx.find_token::<K>(name)? {
            Some((token, true)) => {
                keep_token(program, name, token);
                Some(token)
            }
            Some((token, false)) => {
                own.borrow_mut().insert(name, token);
                Some(token)
            }
            None => None,
        })
    }

    /// The ID of the property index over `property` of the elements `target` covers, if any.
    pub(crate) fn property_index(
        &self,
        target: Target,
        property: Token<PropertyKey>,
    ) -> Result<Option<u32>, Error> {
        if let Some((_, _, index)) = self
            .caches
            .property_indexes
            .borrow()
            .iter()
            .find(|(held, key, _)| *held == target && *key == property)
        {
            return Ok(*index);
        }
        let index = self.tx.property_index(target, property)?;
        self.caches
            .property_indexes
            .borrow_mut()
            .push((target, property, index));
        Ok(index)
    }

    /// One property of the node with ID `id`, or `None` when there is no such node. A `key` of
    /// `None` names a property no node holds.
    pub(crate) fn node_property(
        &self,
        id: NodeId,
        key: Option<Token<PropertyKey>>,
    ) -> Result<Option<Option<crate::value::PropertyValue>>, Error> {
        self.node_property_read(id, key, |cell| cell.to_value())
    }

    fn node_property_read<R>(
        &self,
        id: NodeId,
        key: Option<Token<PropertyKey>>,
        read: impl Fn(crate::graph::Cell<'_>) -> Result<R, GraphError>,
    ) -> Result<Option<Option<R>>, Error> {
        let (Ok(mut labels), Ok(mut columns)) = (
            self.caches.labels.try_borrow_mut(),
            self.caches.columns.try_borrow_mut(),
        ) else {
            return Ok(self.tx.node_property(
                &mut LabelReader::default(),
                &mut ColumnReader::default(),
                id,
                key,
                read,
            )?);
        };
        Ok(self
            .tx
            .node_property(&mut labels, &mut columns, id, key, read)?)
    }

    /// Every property of the node with ID `id`, or `None` when there is no such node.
    pub(crate) fn node_properties(
        &self,
        id: NodeId,
    ) -> Result<Option<crate::graph::Properties>, Error> {
        let (Ok(mut labels), Ok(mut columns)) = (
            self.caches.labels.try_borrow_mut(),
            self.caches.columns.try_borrow_mut(),
        ) else {
            return Ok(self.tx.node_properties(
                &mut LabelReader::default(),
                &mut ColumnReader::default(),
                id,
            )?);
        };
        Ok(self.tx.node_properties(&mut labels, &mut columns, id)?)
    }

    fn with_chunks<R>(
        &self,
        read: impl FnOnce(&mut ChunkReader) -> Result<R, GraphError>,
    ) -> Result<R, Error> {
        Ok(match self.caches.chunks.try_borrow_mut() {
            Ok(mut chunks) => read(&mut chunks)?,
            Err(_) => read(&mut ChunkReader::default())?,
        })
    }

    pub(crate) fn relationship(&self, id: RelationshipId) -> Result<RelationshipRecord, Error> {
        self.tx.relationship(id)?.ok_or_else(deleted)
    }

    /// The type of a relationship, which stays readable after the query deleted it.
    pub(crate) fn relationship_type(&self, id: RelationshipId) -> Result<Arc<str>, Error> {
        let rel_type = match self.graveyard.relationships.get(&id) {
            Some(record) => record.rel_type,
            None => self
                .with_chunks(|chunks| self.tx.relationship_type(chunks, id))?
                .ok_or_else(deleted)?,
        };
        Ok(self.tx.token_name(rel_type)?)
    }

    pub(crate) fn label_names(
        &self,
        labels: impl IntoIterator<Item = Token<Label>>,
    ) -> Result<Vec<String>, Error> {
        labels
            .into_iter()
            .map(|label| Ok(self.tx.token_name(label)?.to_string()))
            .collect()
    }

    /// The label names of the node with ID `id`, read without its properties.
    pub(crate) fn node_label_names(&self, id: NodeId) -> Result<Vec<String>, Error> {
        self.with_labels(id, |labels| self.label_names(labels.iter().copied()))?
            .ok_or_else(deleted)?
    }

    /// The property names of the node with ID `id`, ascending, read without their values.
    pub(crate) fn node_keys(&self, id: NodeId) -> Result<Vec<Arc<str>>, Error> {
        let keys = match (
            self.caches.labels.try_borrow_mut(),
            self.caches.columns.try_borrow_mut(),
        ) {
            (Ok(mut labels), Ok(mut columns)) => {
                self.tx.node_property_keys(&mut labels, &mut columns, id)?
            }
            _ => self.tx.node_property_keys(
                &mut LabelReader::default(),
                &mut ColumnReader::default(),
                id,
            )?,
        };
        self.key_names(&keys.ok_or_else(deleted)?)
    }

    /// The property names of the relationship with ID `id`, ascending, read without their
    /// values.
    pub(crate) fn relationship_keys(&self, id: RelationshipId) -> Result<Vec<Arc<str>>, Error> {
        self.key_names(
            &self
                .with_chunks(|chunks| self.tx.relationship_keys(chunks, id))?
                .ok_or_else(deleted)?,
        )
    }

    fn key_names(&self, keys: &[Token<PropertyKey>]) -> Result<Vec<Arc<str>>, Error> {
        let mut names = keys
            .iter()
            .map(|key| Ok(self.tx.token_name(*key)?))
            .collect::<Result<Vec<_>, Error>>()?;
        names.sort_unstable();
        Ok(names)
    }

    pub(crate) fn property_map(
        &self,
        properties: &crate::graph::Properties,
    ) -> Result<BTreeMap<Arc<str>, Datum>, Error> {
        properties
            .iter()
            .map(|(key, value)| Ok((self.tx.token_name(*key)?, Datum::from(value.clone()))))
            .collect()
    }

    #[inline]
    pub(crate) fn property_key(&self, key: &str) -> Result<Option<Token<PropertyKey>>, Error> {
        self.token(key, &self.tokens.keys, &self.caches.keys)
    }

    fn element_property(&self, value: &Datum, key: &str) -> Result<Option<Datum>, Error> {
        self.element_property_by(value, self.property_key(key)?)
    }

    /// The property whose key has the token `token`, or none when the key has no token, of
    /// the node or relationship `value`, or `None` when `value` is neither.
    pub(crate) fn element_property_by(
        &self,
        value: &Datum,
        token: Option<Token<PropertyKey>>,
    ) -> Result<Option<Datum>, Error> {
        let stored = match (value, token) {
            (Datum::Node(id), token) => self.node_property_read(*id, token, Datum::of_cell)?,
            (Datum::Relationship(id), Some(token)) => self
                .with_chunks(|chunks| self.tx.relationship_property(chunks, *id, token))?
                .map(|value| value.map(Datum::from)),
            (Datum::Relationship(id), None) => self.tx.relationship(*id)?.map(|_| None),
            _ => return Ok(None),
        };
        Ok(Some(stored.ok_or_else(deleted)?.unwrap_or(Datum::Null)))
    }

    pub(crate) fn property(&self, value: &Datum, key: &str) -> Result<Datum, Error> {
        match value {
            Datum::Null => Ok(Datum::Null),
            Datum::Map(entries) => Ok(entries.get(key).cloned().unwrap_or(Datum::Null)),
            Datum::Node(_) | Datum::Relationship(_) => {
                Ok(self.element_property(value, key)?.unwrap_or(Datum::Null))
            }
            Datum::Temporal(value) => temporals::component(value, key),
            other => Err(Error::new(
                ErrorKind::PropertyAccessOnNonEntity,
                format!("cannot read property `{key}` of {}", other.type_phrase()),
            )),
        }
    }

    pub(crate) fn node_has_labels(
        &self,
        found: &[Token<Label>],
        labels: &LabelExpr,
    ) -> Result<bool, Error> {
        labels.matches(!found.is_empty(), &mut |name| {
            Ok(self
                .label_token(name)?
                .is_some_and(|token| found.binary_search(&token).is_ok()))
        })
    }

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
        labels: &LabelExpr,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (operand, taint) = self.tracked(operand, row)?;
        settle(
            self.has_labels(operand, labels),
            taint.is_whole(),
            taint.flatten(),
        )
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

    #[inline(never)]
    fn comprehension(
        &self,
        comprehension: &ListComprehension,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (source, source_taint) = self.tracked(&comprehension.source, row)?;
        if source_taint.is_whole() {
            return Ok((Datum::Null, Taint::Whole));
        }
        let Some(items) = list_operand(source)? else {
            return Ok((Datum::Null, Taint::Clean));
        };
        let taints = source_taint.items();
        let mut local = row.clone();
        let mut values = ListBuilder::new(self.limits);
        let mut value_taints = Vec::new();
        let mut doubtful = false;
        for (item, taint) in items.into_iter().zip(taints) {
            if self.stops(1) {
                return self.stopped();
            }
            set(&mut local, comprehension.slot, item.clone());
            let kept = self.bound(comprehension.slot, taint, || {
                if let Some(filter) = &comprehension.filter {
                    let (keep, unsure) = self.condition(filter, &local)?;
                    doubtful |= unsure;
                    if unsure || keep != Some(true) {
                        return Ok(None);
                    }
                }
                match &comprehension.projection {
                    Some(projection) => self.tracked(projection, &local).map(Some),
                    None => Ok(Some((item, self.slot_taint(comprehension.slot)))),
                }
            })?;
            if let Some((value, taint)) = kept {
                values.push(value)?;
                if self.check.is_some() {
                    value_taints.push(taint);
                }
            }
        }
        let taint = if doubtful {
            Taint::Whole
        } else {
            Taint::list(value_taints)
        };
        Ok((values.finish(), taint))
    }

    #[inline(never)]
    fn quantified(&self, quantified: &Quantified, row: &Row) -> Result<(Datum, Taint), Error> {
        let (source, source_taint) = self.tracked(&quantified.source, row)?;
        if source_taint.is_whole() {
            return Ok((Datum::Null, Taint::Whole));
        }
        let Some(items) = list_operand(source)? else {
            return Ok((Datum::Null, Taint::Clean));
        };
        let taints = source_taint.items();
        let mut local = row.clone();
        let mut trues = 0usize;
        let mut falses = 0usize;
        let mut nulls = 0usize;
        let mut doubtful = false;
        for (item, taint) in items.into_iter().zip(taints) {
            if self.stops(1) {
                return self.stopped();
            }
            set(&mut local, quantified.slot, item);
            let (truth, unsure) = self.bound(quantified.slot, taint, || {
                self.condition(&quantified.predicate, &local)
            })?;
            doubtful |= unsure;
            match truth {
                Some(true) => trues += 1,
                Some(false) => falses += 1,
                None => nulls += 1,
            }
        }
        let unknown = nulls > 0;
        let result = from_truth(match quantified.quantifier {
            Quantifier::All if falses > 0 => Some(false),
            Quantifier::All => (!unknown).then_some(true),
            Quantifier::Any if trues > 0 => Some(true),
            Quantifier::Any => (!unknown).then_some(false),
            Quantifier::None if trues > 0 => Some(false),
            Quantifier::None => (!unknown).then_some(true),
            Quantifier::Single if trues > 1 => Some(false),
            Quantifier::Single if unknown => None,
            Quantifier::Single => Some(trues == 1),
        });
        Ok((result, Taint::when(doubtful)))
    }

    #[inline(never)]
    fn exists(&self, query: &PatternQuery, row: &Row) -> Result<(Datum, Taint), Error> {
        let mut found = false;
        self.match_query(query, row, &mut |_| {
            found = true;
            Ok(false)
        })?;
        Ok((Datum::Boolean(found), Taint::Clean))
    }

    #[inline(never)]
    fn count_matches(&self, query: &PatternQuery, row: &Row) -> Result<(Datum, Taint), Error> {
        let mut found = 0i64;
        self.match_query(query, row, &mut |_| {
            found += 1;
            Ok(true)
        })?;
        Ok((Datum::Integer(found), Taint::Clean))
    }

    #[inline(never)]
    fn subquery(
        &self,
        kind: SubqueryKind,
        clauses: &[ReadClause],
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let (count, kept) = self.subquery_rows(kind, clauses, row)?;
        Ok((self.subquery_value(kind, count, kept)?, Taint::Clean))
    }

    /// How many rows the subquery `clauses` gives from `row`, with the values `kind` keeps of
    /// them. It streams the rows where it can, and `EXISTS` stops at the first one when no
    /// later row could fail. Each nested subquery leaves this frame on the stack, so the work
    /// before and after the rows is kept out of it.
    #[inline(never)]
    pub(crate) fn subquery_rows(
        &self,
        kind: SubqueryKind,
        clauses: &[ReadClause],
        row: &Row,
    ) -> Result<(usize, Vec<Datum>), Error> {
        let clauses: Vec<&ReadClause> = clauses.iter().collect();
        let mut count = 0usize;
        let mut kept = Vec::new();
        if self.streams()
            && !clauses
                .iter()
                .any(|clause| matches!(clause, ReadClause::CallSubquery(call) if call.table))
            && let Streamed::Done = self.each_row(
                &clauses,
                std::slice::from_ref(row),
                &mut |next, may_stop| {
                    count += 1;
                    keep(kind, &mut kept, next, count);
                    Ok(!(may_stop && matches!(kind, SubqueryKind::Exists)))
                },
            )?
        {
            return Ok((count, kept));
        }
        self.subquery_in_turn(kind, &clauses, row)
    }

    /// [`Env::subquery_rows`] with each clause applied to every row in turn.
    #[inline(never)]
    pub(crate) fn subquery_in_turn(
        &self,
        kind: SubqueryKind,
        clauses: &[&ReadClause],
        row: &Row,
    ) -> Result<(usize, Vec<Datum>), Error> {
        let mut count = 0usize;
        let mut kept = Vec::new();
        for next in self.in_turn(clauses, super::rows::Rows::one(row.clone()))? {
            count += 1;
            keep(kind, &mut kept, next, count);
        }
        Ok((count, kept))
    }

    /// The value of a subquery of `kind` that gave `count` rows and kept `kept` of them.
    #[inline(never)]
    pub(crate) fn subquery_value(
        &self,
        kind: SubqueryKind,
        count: usize,
        kept: Vec<Datum>,
    ) -> Result<Datum, Error> {
        Ok(match kind {
            SubqueryKind::Exists => Datum::Boolean(count > 0),
            SubqueryKind::Count => Datum::Integer(i64::try_from(count).unwrap_or(i64::MAX)),
            SubqueryKind::Collect(_) => self.limits.list(kept)?,
            SubqueryKind::Value(_) if count > 1 => {
                return Err(Error::new(
                    ErrorKind::CardinalityViolation,
                    format!("a VALUE subquery returned {count} rows"),
                ));
            }
            SubqueryKind::Value(_) => kept.into_iter().next().unwrap_or(Datum::Null),
        })
    }

    #[inline(never)]
    fn reduce(&self, reduce: &Reduce, row: &Row) -> Result<(Datum, Taint), Error> {
        let (mut accumulator, mut accumulator_taint) = self.tracked(&reduce.init, row)?;
        let (source, source_taint) = self.tracked(&reduce.source, row)?;
        if source_taint.is_whole() {
            return Ok((Datum::Null, Taint::Whole));
        }
        let Some(items) = list_operand(source)? else {
            return Ok((Datum::Null, Taint::Clean));
        };
        let extension = match &reduce.body {
            Expr::Binary(op @ (BinaryOp::Add | BinaryOp::Concat), lhs, rhs) => match **lhs {
                Expr::Slot(slot) if slot == reduce.accumulator => Some((*op, &**rhs)),
                _ => None,
            },
            _ => None,
        };
        let mut local = row.clone();
        for (item, taint) in items.into_iter().zip(source_taint.items()) {
            if self.stops(1) {
                return self.stopped();
            }
            set(&mut local, reduce.accumulator, accumulator);
            set(&mut local, reduce.slot, item);
            let Some((op, rhs)) = extension else {
                (accumulator, accumulator_taint) =
                    self.bound(reduce.accumulator, accumulator_taint, || {
                        self.bound(reduce.slot, taint, || self.tracked(&reduce.body, &local))
                    })?;
                continue;
            };
            let (rhs, rhs_taint) =
                self.bound(reduce.accumulator, accumulator_taint.clone(), || {
                    self.bound(reduce.slot, taint, || self.tracked(rhs, &local))
                })?;
            let lhs = local
                .get_mut(reduce.accumulator)
                .map_or(Datum::Null, |value| std::mem::replace(value, Datum::Null));
            let result = self.extended_by(op, lhs, rhs);
            (accumulator, accumulator_taint) = self.tolerated(settle(
                result,
                accumulator_taint.is_whole() || rhs_taint.is_whole(),
                Taint::when(accumulator_taint.is_tainted() || rhs_taint.is_tainted()),
            ))?;
        }
        Ok((accumulator, accumulator_taint))
    }

    #[inline(never)]
    fn extended_by(&self, op: BinaryOp, lhs: Datum, rhs: Datum) -> Result<Datum, Error> {
        if built_in_steps(op, &lhs, &rhs) {
            self.built(op, lhs, rhs)
        } else {
            extended(self.limits, op, lhs, rhs)
        }
    }

    #[inline(never)]
    fn pattern_comprehension(
        &self,
        query: &PatternQuery,
        projection: &Expr,
        row: &Row,
    ) -> Result<(Datum, Taint), Error> {
        let mut out = ListBuilder::new(self.limits);
        self.match_query(query, row, &mut |matched| {
            out.push(self.eval(projection, matched)?)?;
            Ok(true)
        })?;
        Ok((out.finish(), Taint::Clean))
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

    fn has_labels(&self, operand: Datum, labels: &LabelExpr) -> Result<Datum, Error> {
        match operand {
            Datum::Null => Ok(Datum::Null),
            Datum::Node(id) => Ok(Datum::Boolean(
                self.with_labels(id, |found| self.node_has_labels(found, labels))?
                    .ok_or_else(deleted)??,
            )),
            Datum::Relationship(id) => {
                let rel_type = self.relationship_type(id)?;
                let Ok(found) =
                    labels.matches::<Infallible>(true, &mut |name| Ok(name == &*rel_type));
                Ok(Datum::Boolean(found))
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

fn list_operand(value: Datum) -> Result<Option<Vec<Datum>>, Error> {
    match value {
        Datum::Null => Ok(None),
        Datum::List(items) => Ok(Some(owned(items))),
        other => Err(type_error(format!(
            "expected a list, got {}",
            other.type_phrase()
        ))),
    }
}

pub(crate) fn list_position(length: usize, index: i64) -> Option<usize> {
    let length = i64::try_from(length).ok()?;
    let position = if index < 0 { length + index } else { index };
    if (0..length).contains(&position) {
        usize::try_from(position).ok()
    } else {
        None
    }
}

fn slice(base: Datum, from: Option<&Datum>, to: Option<&Datum>) -> Result<Datum, Error> {
    let items = match base {
        Datum::Null => return Ok(Datum::Null),
        Datum::List(items) => owned(items),
        other => return Err(type_error(format!("cannot slice {}", other.type_phrase()))),
    };
    Ok(sliced(items, from, to)?.map_or(Datum::Null, Datum::list))
}

fn sliced<T>(
    items: Vec<T>,
    from: Option<&Datum>,
    to: Option<&Datum>,
) -> Result<Option<Vec<T>>, Error> {
    Ok(slice_range(items.len(), from, to)?.map(|range| {
        items
            .into_iter()
            .skip(range.start)
            .take(range.len())
            .collect()
    }))
}

/// The positions a slice from `from` to `to` keeps of a list of `length` items, or `None` when
/// a bound is null.
pub(crate) fn slice_range(
    length: usize,
    from: Option<&Datum>,
    to: Option<&Datum>,
) -> Result<Option<std::ops::Range<usize>>, Error> {
    let length = i64::try_from(length).unwrap_or(i64::MAX);
    let bound = |bound: Option<&Datum>, default: i64| -> Result<Option<i64>, Error> {
        match bound {
            None => Ok(Some(default)),
            Some(Datum::Null) => Ok(None),
            Some(Datum::Integer(value)) => {
                let value = if *value < 0 { length + value } else { *value };
                Ok(Some(value.clamp(0, length)))
            }
            Some(other) => Err(type_error(format!(
                "a slice bound must be an integer, not {}",
                other.type_phrase()
            ))),
        }
    };
    let (Some(from), Some(to)) = (bound(from, 0)?, bound(to, length)?) else {
        return Ok(None);
    };
    let from = usize::try_from(from).unwrap_or(0);
    let to = usize::try_from(to).unwrap_or(0);
    Ok(Some(from..to.max(from)))
}

fn negate(operand: Datum) -> Result<Datum, Error> {
    match operand {
        Datum::Null => Ok(Datum::Null),
        Datum::Integer(value) => value.checked_neg().map(Datum::Integer).ok_or_else(overflow),
        Datum::Float(value) => Ok(Datum::Float(-value)),
        other => Err(type_error(format!("cannot negate {}", other.type_phrase()))),
    }
}

fn unary_plus(operand: Datum) -> Result<Datum, Error> {
    match operand {
        value @ (Datum::Null | Datum::Integer(_) | Datum::Float(_)) => Ok(value),
        other => Err(type_error(format!(
            "unary plus needs a number, not {}",
            other.type_phrase()
        ))),
    }
}

fn settle(
    result: Result<Datum, Error>,
    doubtful: bool,
    taint: Taint,
) -> Result<(Datum, Taint), Error> {
    match result {
        Ok(value) => Ok((value, taint)),
        Err(_) if doubtful => Ok((Datum::Null, Taint::Whole)),
        Err(error) => Err(error),
    }
}

pub(crate) fn and(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

pub(crate) fn or(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

pub(crate) fn comparison(op: ComparisonOp, left: &Datum, right: &Datum) -> Option<bool> {
    match op {
        ComparisonOp::Equal => equals(left, right),
        ComparisonOp::NotEqual => equals(left, right).map(|equal| !equal),
        _ => match compare(left, right)? {
            Comparison::Unordered => Some(false),
            Comparison::Ordered(ordering) => Some(match op {
                ComparisonOp::Less => ordering.is_lt(),
                ComparisonOp::LessEqual => ordering.is_le(),
                ComparisonOp::Greater => ordering.is_gt(),
                _ => ordering.is_ge(),
            }),
        },
    }
}

pub(crate) fn binary(limits: Limits, op: BinaryOp, lhs: Datum, rhs: Datum) -> Result<Datum, Error> {
    match op {
        BinaryOp::And => Ok(from_truth(and(truth(&lhs)?, truth(&rhs)?))),
        BinaryOp::Or => Ok(from_truth(or(truth(&lhs)?, truth(&rhs)?))),
        BinaryOp::Xor => {
            let (lhs, rhs) = (truth(&lhs)?, truth(&rhs)?);
            Ok(from_truth(lhs.zip(rhs).map(|(a, b)| a != b)))
        }
        BinaryOp::In => membership(&lhs, rhs),
        BinaryOp::RegexMatch => Ok(Datum::Null),
        BinaryOp::StartsWith | BinaryOp::EndsWith | BinaryOp::Contains => {
            Ok(match (lhs.text(), rhs.text()) {
                (Some(text), Some(part)) => Datum::Boolean(match op {
                    BinaryOp::StartsWith => text.starts_with(part),
                    BinaryOp::EndsWith => text.ends_with(part),
                    _ => text.contains(part),
                }),
                _ => Datum::Null,
            })
        }
        BinaryOp::Add => add(limits, lhs, rhs),
        BinaryOp::Concat => match (lhs, rhs) {
            (Datum::Null, _) | (_, Datum::Null) => Ok(Datum::Null),
            (lhs @ Datum::List(_), rhs @ Datum::List(_)) => extended(limits, op, lhs, rhs),
            (lhs, rhs) if lhs.text().is_some() && rhs.text().is_some() => {
                text_joined(limits, op, lhs, rhs)
            }
            (lhs, rhs) => Err(type_error(format!(
                "|| cannot join {} and {}",
                lhs.type_phrase(),
                rhs.type_phrase()
            ))),
        },
        BinaryOp::Subtract
        | BinaryOp::Multiply
        | BinaryOp::Divide
        | BinaryOp::Modulo
        | BinaryOp::Power => arithmetic(op, lhs, rhs),
    }
}

fn membership(needle: &Datum, haystack: Datum) -> Result<Datum, Error> {
    let items = match haystack {
        Datum::Null => return Ok(Datum::Null),
        Datum::List(items) => items,
        other => {
            return Err(type_error(format!(
                "IN needs a list on the right, not {}",
                other.type_phrase()
            )));
        }
    };
    let mut unknown = false;
    for item in items.iter() {
        match equals(needle, item) {
            Some(true) => return Ok(Datum::Boolean(true)),
            None => unknown = true,
            Some(false) => {}
        }
    }
    Ok(if unknown {
        Datum::Null
    } else {
        Datum::Boolean(false)
    })
}

fn add(limits: Limits, lhs: Datum, rhs: Datum) -> Result<Datum, Error> {
    match (lhs, rhs) {
        (Datum::Null, _) | (_, Datum::Null) => Ok(Datum::Null),
        (lhs @ Datum::List(_), rhs) => extended(limits, BinaryOp::Add, lhs, rhs),
        (a, Datum::List(mut b)) => {
            limits.prepend(a, &mut b)?;
            Ok(Datum::List(b))
        }
        (lhs, rhs) if lhs.text().is_some() || rhs.text().is_some() => {
            text_joined(limits, BinaryOp::Add, lhs, rhs)
        }
        (lhs, rhs) => arithmetic(BinaryOp::Add, lhs, rhs),
    }
}

fn text_joined(limits: Limits, op: BinaryOp, lhs: Datum, rhs: Datum) -> Result<Datum, Error> {
    let number =
        |value: &Datum| op == BinaryOp::Add && matches!(value, Datum::Integer(_) | Datum::Float(_));
    match (lhs.into_text(), rhs.into_text()) {
        (Ok(a), Ok(b)) => joined(limits, a, &b),
        (Ok(a), Err(b)) if number(&b) => joined(limits, a, &number_text(&b)),
        (Err(a), Ok(b)) if number(&a) => joined(limits, StringValue::from(number_text(&a)), &b),
        (lhs, rhs) => arithmetic(
            op,
            lhs.map_or_else(identity, Datum::from),
            rhs.map_or_else(identity, Datum::from),
        ),
    }
}

fn extended(limits: Limits, op: BinaryOp, lhs: Datum, rhs: Datum) -> Result<Datum, Error> {
    let mut a = match lhs {
        Datum::List(a) if !rhs.is_null() => a,
        lhs => return binary(limits, op, lhs, rhs),
    };
    match rhs {
        Datum::List(b) => limits.extend(&mut a, b)?,
        b if op == BinaryOp::Add => limits.push(&mut a, b)?,
        b => return binary(limits, op, Datum::List(a), b),
    }
    Ok(Datum::List(a))
}

fn joined(limits: Limits, a: StringValue, b: &str) -> Result<Datum, Error> {
    limits.check_bytes(a.len().saturating_add(b.len()))?;
    let joined = match a.into_growable() {
        Ok(a) => a + b,
        Err(a) => [&*a, b].concat(),
    };
    Ok(Datum::string(joined))
}

/// Formats a number the way `toString` does.
pub(crate) fn number_text(value: &Datum) -> String {
    match value {
        Datum::Integer(value) => value.to_string(),
        Datum::Float(value) => float_text(*value),
        _ => String::new(),
    }
}

pub(crate) fn float_text(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_owned()
    } else if value.is_infinite() {
        if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned()
    } else if value == 0.0 || (1e-3..1e7).contains(&value.abs()) {
        with_fraction(format!("{value}"))
    } else {
        let text = format!("{value:e}");
        match text.split_once('e') {
            Some((mantissa, exponent)) => format!("{}E{exponent}", with_fraction(mantissa.into())),
            None => text,
        }
    }
}

fn with_fraction(text: String) -> String {
    if text.contains('.') {
        text
    } else {
        text + ".0"
    }
}

pub(crate) fn arithmetic(op: BinaryOp, lhs: Datum, rhs: Datum) -> Result<Datum, Error> {
    if let Some(result) = temporals::arithmetic(op, &lhs, &rhs) {
        return result;
    }
    match (lhs, rhs) {
        (Datum::Null, _) | (_, Datum::Null) => Ok(Datum::Null),
        (Datum::Integer(a), Datum::Integer(b)) => integer_arithmetic(op, a, b),
        (Datum::Integer(a), Datum::Float(b)) => Ok(float_arithmetic(op, a as f64, b)),
        (Datum::Float(a), Datum::Integer(b)) => Ok(float_arithmetic(op, a, b as f64)),
        (Datum::Float(a), Datum::Float(b)) => Ok(float_arithmetic(op, a, b)),
        (a, b) => Err(type_error(format!(
            "cannot apply an arithmetic operator to {} and {}",
            a.type_phrase(),
            b.type_phrase()
        ))),
    }
}

fn integer_arithmetic(op: BinaryOp, a: i64, b: i64) -> Result<Datum, Error> {
    let divide_by_zero = || Error::new(ErrorKind::DivisionByZero, "integer division by zero");
    let result = match op {
        BinaryOp::Add => a.checked_add(b),
        BinaryOp::Subtract => a.checked_sub(b),
        BinaryOp::Multiply => a.checked_mul(b),
        BinaryOp::Divide => {
            if b == 0 {
                return Err(divide_by_zero());
            }
            a.checked_div(b)
        }
        BinaryOp::Modulo => {
            if b == 0 {
                return Err(divide_by_zero());
            }
            Some(a.wrapping_rem(b))
        }
        _ => return Ok(Datum::Float((a as f64).powf(b as f64))),
    };
    result.map(Datum::Integer).ok_or_else(overflow)
}

fn float_arithmetic(op: BinaryOp, a: f64, b: f64) -> Datum {
    Datum::Float(match op {
        BinaryOp::Add => a + b,
        BinaryOp::Subtract => a - b,
        BinaryOp::Multiply => a * b,
        BinaryOp::Divide => a / b,
        BinaryOp::Modulo => a % b,
        _ => a.powf(b),
    })
}

/// Keeps the value of `row` that a subquery of `kind` returns, given that `row` is its
/// `count`th row.
pub(crate) fn keep(kind: SubqueryKind, kept: &mut Vec<Datum>, mut row: Row, count: usize) {
    let slot = match kind {
        SubqueryKind::Collect(slot) => slot,
        SubqueryKind::Value(slot) if count == 1 => slot,
        _ => return,
    };
    kept.push(
        row.get_mut(slot)
            .map_or(Datum::Null, |value| std::mem::replace(value, Datum::Null)),
    );
}
