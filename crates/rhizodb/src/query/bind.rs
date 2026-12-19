use std::collections::BTreeMap;
use std::sync::Arc;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::ast;
use crate::procedure::Procedures;
use crate::result::Parameters;
use crate::temporal::build::Kind as TemporalKind;

use super::eval::Tokens;
use super::plan::Aggregate;
use super::plan::Clause;
use super::plan::Expr;
use super::plan::Items;
use super::plan::LabelSet;
use super::plan::Labels;
use super::plan::Pipeline;
use super::plan::Plan;
use super::plan::Program;
use super::plan::Slot;
use super::plan::UpdateClause;
use super::shape::Shape;
use super::shape::admits;
use super::shape::operated_shape;
use super::stream::Bindings;

mod clauses;
mod expressions;
mod free;
mod patterns;
mod projection;

/// Resolves every variable of `query` to a row slot and rejects queries that are malformed by
/// scope or by clause order. Parameters are folded in as constants.
pub(crate) fn bind(
    query: &ast::Query,
    source: &str,
    parameters: &Parameters,
    procedures: &Procedures,
    explain: bool,
) -> Result<Plan, Error> {
    let mut binder = Binder {
        source,
        parameters,
        procedures,
        slot_count: 0,
        closed: Vec::new(),
        expression_depth: 0,
        parameter_reads: 0,
        parameter_names: Vec::new(),
        type_error: None,
        calls_host: false,
        updates_allowed: true,
        batches_allowed: matches!(query, ast::Query::Single(_)),
        bindings: Bindings::default(),
    };
    let BoundQuery {
        mut parts,
        combine,
        columns,
        reads: results_read_variables,
        conditions,
    } = binder.query_parts(query, None, &Scope::default(), Body::Query)?;
    if results_read_variables {
        for clause in parts.iter_mut().flat_map(|part| &mut part.clauses) {
            if let Clause::Update(UpdateClause::Delete { retain, .. }) = clause {
                *retain = true;
            }
        }
    }
    if let Some(type_error) = binder.type_error {
        return Err(type_error);
    }
    let slot_count = binder.slot_count;
    let mut bindings = binder.bindings;
    for clause in parts.iter().flat_map(|part| &part.clauses) {
        match clause {
            Clause::Read(clause) => bindings.read(clause),
            Clause::Update(clause) => bindings.update(clause),
        }
    }
    let holds = bindings.holds(slot_count);
    let closed = binder.closed;
    let parameters = binder.parameter_names;
    let calls_host = binder.calls_host;
    let updating = parts.iter().any(|part| {
        part.clauses
            .iter()
            .any(|clause| matches!(clause, Clause::Update(_)))
    });
    let batched = parts.iter().flat_map(|part| &part.clauses).any(|clause| {
        matches!(clause, Clause::Update(UpdateClause::CallSubquery(call)) if call.batch.is_some())
    });
    if updating {
        return Ok(Plan::Updating(Arc::new(Program {
            parts,
            combine,
            columns,
            slot_count,
            closed,
            parameters,
            calls_host,
            holds,
            tokens: Tokens::default(),
            explain,
            batched,
            conditions,
        })));
    }
    let parts = parts
        .into_iter()
        .map(|part| Pipeline {
            clauses: part
                .clauses
                .into_iter()
                .filter_map(|clause| match clause {
                    Clause::Read(clause) => Some(clause),
                    Clause::Update(_) => None,
                })
                .collect(),
            output: part.output,
        })
        .collect();
    Ok(Plan::ReadOnly(Arc::new(Program {
        parts,
        combine,
        columns,
        slot_count,
        closed,
        parameters,
        calls_host,
        holds,
        tokens: Tokens::default(),
        explain,
        batched: false,
        conditions,
    })))
}

fn query_updates(query: &ast::Query) -> bool {
    let (singles, _) = union_parts(query);
    singles
        .iter()
        .any(|single| single.clauses.iter().any(clause_updates))
}

fn clause_updates(clause: &ast::Clause) -> bool {
    match clause {
        ast::Clause::Insert(_)
        | ast::Clause::Merge(_)
        | ast::Clause::Set(_)
        | ast::Clause::Remove(_)
        | ast::Clause::Delete(_) => true,
        ast::Clause::CallSubquery(call) => query_updates(&call.body),
        ast::Clause::Foreach(_) | ast::Clause::Schema(_) => true,
        ast::Clause::Match(_)
        | ast::Clause::With(_)
        | ast::Clause::Return(_)
        | ast::Clause::Unwind(_)
        | ast::Clause::Call(_)
        | ast::Clause::Show(_)
        | ast::Clause::Finish
        | ast::Clause::Filter(_)
        | ast::Clause::Let(_) => false,
    }
}

fn current_clock(name: &str) -> Option<TemporalKind> {
    [
        ("CURRENT_DATE", TemporalKind::Date),
        ("CURRENT_TIME", TemporalKind::Time),
        ("CURRENT_TIMESTAMP", TemporalKind::DateTime),
        ("LOCAL_TIME", TemporalKind::LocalTime),
        ("LOCAL_TIMESTAMP", TemporalKind::LocalDateTime),
        ("LOCAL_DATETIME", TemporalKind::LocalDateTime),
    ]
    .into_iter()
    .find(|(held, _)| held.eq_ignore_ascii_case(name))
    .map(|(_, kind)| kind)
}

fn union_parts(query: &ast::Query) -> (Vec<&ast::SingleQuery>, ast::UnionKind) {
    match query {
        ast::Query::Single(single) => (vec![single], ast::UnionKind::All),
        ast::Query::Union(union) => (
            std::iter::once(&union.first).chain(&union.rest).collect(),
            union.kind,
        ),
        ast::Query::Next(blocks) => (
            blocks
                .iter()
                .flat_map(|block| union_parts(&block.query).0)
                .collect(),
            ast::UnionKind::All,
        ),
        ast::Query::When(when) => (when.queries().collect(), ast::UnionKind::All),
    }
}

fn returns(query: &ast::Query) -> bool {
    let last = match query {
        ast::Query::Next(blocks) => blocks.last().map(|block| &block.query),
        _ => Some(query),
    };
    last.is_some_and(|last| {
        union_parts(last)
            .0
            .iter()
            .all(|single| matches!(single.clauses.last(), Some(ast::Clause::Return(_))))
    })
}

static IMPORT_ALL: ast::Imports = ast::Imports::All;
static IMPORT_NONE: ast::Imports = ast::Imports::Variables(Vec::new());

fn imported_scope(
    imports: Option<&ast::Imports>,
    body: &ast::SingleQuery,
    outer: &Scope,
) -> Result<Scope, Error> {
    let mut inner = Scope::default();
    match imports {
        Some(ast::Imports::All) => return Ok(outer.clone()),
        Some(ast::Imports::Variables(names)) => {
            for name in names {
                let Some(variable) = outer.get(&name.0) else {
                    return Err(error(
                        ErrorKind::UndefinedVariable,
                        format!("variable `{}` is not defined", name.0),
                    ));
                };
                inner.variables.insert(name.0.clone(), variable);
            }
        }
        None => {
            if let Some(ast::Clause::With(with)) = body.clauses.first() {
                match &with.projection.items {
                    ast::ProjectionItems::Star(_) => return Ok(outer.clone()),
                    ast::ProjectionItems::Items(items) => {
                        for item in items {
                            if let ast::Expr::Variable(name) = &item.expr
                                && let Some(variable) = outer.get(&name.0)
                            {
                                inner.variables.insert(name.0.clone(), variable);
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(inner)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Node,
    Relationship,
    RelationshipList,
    Path,
    List,
    /// Known not to be a graph element, such as a literal or arithmetic result.
    Value,
    Unknown,
}

#[derive(Clone, Copy, Debug)]
struct Variable {
    slot: Slot,
    kind: Kind,
}

#[derive(Clone, Debug, Default)]
struct Scope {
    variables: BTreeMap<String, Variable>,
}

impl Scope {
    fn get(&self, name: &str) -> Option<Variable> {
        self.variables.get(name).copied()
    }

    fn insert(&mut self, name: &str, slot: Slot, kind: Kind) {
        self.variables
            .insert(name.to_owned(), Variable { slot, kind });
    }
}

enum Mode<'a> {
    /// Against the scope. Aggregates are not allowed.
    Plain,
    /// Inside an aggregating projection: subexpressions equal to a grouping key read the key's
    /// slot, aggregates are collected and read their result slot, and any other variable of the
    /// incoming scope is ambiguous.
    Grouped(&'a mut Grouping),
    /// Against the scope, where subexpressions with the meaning of a projected item read the
    /// item's slot. That is how the `WHERE` and `ORDER BY` of `WITH DISTINCT` name an earlier
    /// variable's property.
    Projected(Projected<'a>),
    /// Inside `SKIP` or `LIMIT`, where no variable may appear.
    Constant,
}

type ItemsBound = (Items, Vec<(Expr, ast::SortDirection)>, Scope);

type ProjectedOut<'a> = (
    &'a mut Scope,
    &'a mut Vec<Slot>,
    &'a mut Vec<(ast::Expr, Slot)>,
);

struct NamedItems {
    items: Vec<(ast::Expr, String)>,
    columns: Vec<String>,
    missing_alias: bool,
    repeated: Option<String>,
    aggregating: bool,
}

#[derive(Default)]
struct BoundItems {
    next: Scope,
    outputs: Vec<Slot>,
    item_slots: Vec<(ast::Expr, Slot)>,
}

#[derive(Clone, Copy)]
struct Projected<'a> {
    items: &'a [(ast::Expr, Slot)],
    scope: &'a Scope,
}

struct Grouping {
    keys: Vec<(ast::Expr, Slot)>,
    input: Scope,
    aggregates: Vec<(Aggregate, Slot)>,
    ordering: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PatternUse {
    Match,
    Create,
    Merge,
    Predicate,
}

struct Binder<'a> {
    source: &'a str,
    parameters: &'a Parameters,
    procedures: &'a Procedures,
    slot_count: usize,
    closed: Vec<Expr>,
    expression_depth: usize,
    parameter_reads: usize,
    parameter_names: Vec<String>,
    type_error: Option<Error>,
    calls_host: bool,
    updates_allowed: bool,
    batches_allowed: bool,
    /// What the clauses of each subquery expression bind, which no clause of the query holds.
    pub(crate) bindings: Bindings,
}

struct BoundQuery {
    parts: Vec<Pipeline<Clause>>,
    combine: ast::UnionKind,
    columns: Vec<String>,
    reads: bool,
    conditions: Option<Vec<Expr>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Body {
    Query,
    Call,
    Expression,
}

fn error(kind: ErrorKind, message: impl Into<String>) -> Error {
    Error::new(kind, message)
}

/// The error for a query that reads the parameter `name` when it was not supplied.
pub(crate) fn missing_parameter(name: &str) -> Error {
    error(
        ErrorKind::MissingParameter,
        format!("parameter `${name}` was not supplied"),
    )
}

impl Binder<'_> {
    fn slot(&mut self) -> Slot {
        let slot = self.slot_count;
        self.slot_count += 1;
        slot
    }

    fn expect_shape(&mut self, expr: &ast::Expr, scope: &Scope, accepted: &[Shape]) {
        self.expect_argument(expr, scope, accepted, None);
    }

    fn expect_argument(
        &mut self,
        expr: &ast::Expr,
        scope: &Scope,
        accepted: &[Shape],
        kind: Option<ErrorKind>,
    ) {
        if let Some(shape) = self.shape(expr, scope)
            && !admits(accepted, shape)
        {
            self.reject(Some(kind.unwrap_or(ErrorKind::InvalidArgumentType)), || {
                format!(
                    "{} cannot be used here; expected one of {}",
                    shape.phrase(),
                    accepted
                        .iter()
                        .map(|shape| shape.name())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            });
        }
    }

    fn reject(&mut self, kind: Option<ErrorKind>, message: impl FnOnce() -> String) {
        let Some(kind) = kind else {
            return;
        };
        if self.type_error.is_none() {
            let kind = match kind {
                ErrorKind::TypeMismatch => ErrorKind::InvalidArgumentType,
                kind => kind,
            };
            self.type_error = Some(error(kind, message()));
        }
    }

    fn shape(&self, expr: &ast::Expr, scope: &Scope) -> Option<Shape> {
        match expr {
            ast::Expr::Variable(name) => match scope.get(&name.0)?.kind {
                Kind::Node => Some(Shape::Node),
                Kind::Relationship => Some(Shape::Relationship),
                Kind::Path => Some(Shape::Path),
                Kind::RelationshipList => Some(Shape::List),
                Kind::List | Kind::Value | Kind::Unknown => None,
            },
            ast::Expr::Literal(literal) => match literal {
                ast::Literal::Integer(_) => Some(Shape::Integer),
                ast::Literal::Float(_) => Some(Shape::Float),
                ast::Literal::String(_) => Some(Shape::String),
                ast::Literal::Boolean(_) => Some(Shape::Boolean),
                ast::Literal::Null => None,
            },
            ast::Expr::List(_)
            | ast::Expr::ListComprehension(_)
            | ast::Expr::PatternComprehension(_)
            | ast::Expr::Collect(_) => Some(Shape::List),
            ast::Expr::Count(_) => Some(Shape::Integer),
            ast::Expr::Map(_) | ast::Expr::MapProjection(_) => Some(Shape::Map),
            ast::Expr::Comparison { .. }
            | ast::Expr::IsNull { .. }
            | ast::Expr::Is(_)
            | ast::Expr::HasLabels { .. }
            | ast::Expr::ListPredicate(_)
            | ast::Expr::Pattern(_)
            | ast::Expr::Exists(_) => Some(Shape::Boolean),
            ast::Expr::Reduce(reduce) if reduce.predicate.is_some() => Some(Shape::Boolean),
            ast::Expr::Unary {
                op: ast::UnaryOp::Not,
                ..
            } => Some(Shape::Boolean),
            ast::Expr::Binary { op, lhs, rhs } => match op {
                ast::BinaryOp::And
                | ast::BinaryOp::Or
                | ast::BinaryOp::Xor
                | ast::BinaryOp::In
                | ast::BinaryOp::StartsWith
                | ast::BinaryOp::EndsWith
                | ast::BinaryOp::Contains
                | ast::BinaryOp::RegexMatch => Some(Shape::Boolean),
                ast::BinaryOp::Concat
                | ast::BinaryOp::Add
                | ast::BinaryOp::Subtract
                | ast::BinaryOp::Multiply
                | ast::BinaryOp::Divide
                | ast::BinaryOp::Modulo
                | ast::BinaryOp::Power => {
                    operated_shape(*op, self.shape(lhs, scope)?, self.shape(rhs, scope)?)
                }
            },
            ast::Expr::Chain { first, rest } => rest
                .iter()
                .try_fold(self.shape(first, scope)?, |lhs, (op, rhs)| {
                    operated_shape(*op, lhs, self.shape(rhs, scope)?)
                }),
            _ => None,
        }
    }

    fn parameter(&mut self, name: &str) -> Result<usize, Error> {
        self.parameter_reads += 1;
        if self.parameters.get(name).is_none() {
            return Err(missing_parameter(name));
        }
        Ok(
            match self.parameter_names.iter().position(|known| known == name) {
                Some(index) => index,
                None => {
                    self.parameter_names.push(name.to_owned());
                    self.parameter_names.len() - 1
                }
            },
        )
    }
}

fn join(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    a.zip(b).map(|(a, b)| a.min(b))
}

fn is_simple_key(key: &ast::Expr) -> bool {
    match key {
        ast::Expr::Variable(_) => true,
        ast::Expr::Property { base, .. } => matches!(base.as_ref(), ast::Expr::Variable(_)),
        _ => false,
    }
}

fn names(names: &[ast::Name]) -> Vec<String> {
    names.iter().map(|name| name.0.clone()).collect()
}

impl Binder<'_> {
    fn labels(
        &mut self,
        labels: &ast::LabelExpr,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Labels, Error> {
        labels.try_map(&mut |label| {
            let bound = self.expr(label, scope, mode)?;
            self.expect_shape(label, scope, &[Shape::String, Shape::List]);
            Ok(bound)
        })
    }

    fn label_set(&mut self, labels: &ast::LabelExpr, scope: &Scope) -> Result<LabelSet, Error> {
        let bound = self.labels(labels, scope, &mut Mode::Plain)?;
        let Some((names, dynamic)) = bound.label_set() else {
            return Err(error(
                ErrorKind::NoLabelSet,
                "SET and REMOVE take labels joined by `&` or `:` only",
            ));
        };
        Ok(LabelSet {
            names: names.into_iter().map(|name| name.0.clone()).collect(),
            dynamic: dynamic.into_iter().cloned().collect(),
        })
    }
}

#[cfg(test)]
#[path = "bind.test.rs"]
mod tests;
