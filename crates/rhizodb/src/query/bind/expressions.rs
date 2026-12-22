use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::ast;
use crate::gql::visit;
use crate::query::datum::Datum;
use crate::query::functions::Function;
use crate::query::orient;
use crate::query::plan::Aggregate;
use crate::query::plan::AggregateFunction;
use crate::query::plan::Case;
use crate::query::plan::Clause;
use crate::query::plan::Expr;
use crate::query::plan::Labels;
use crate::query::plan::ListComprehension;
use crate::query::plan::MapProjection;
use crate::query::plan::PatternQuery;
use crate::query::plan::Quantified;
use crate::query::plan::ReadClause;
use crate::query::plan::Reduce;
use crate::query::plan::Slot;
use crate::query::plan::SubqueryKind;
use crate::query::reach;
use crate::query::shape::Shape;
use crate::query::shape::binary_error;
use crate::query::shape::index_error;
use crate::query::shape::label_test_error;
use crate::query::shape::operated_shape;
use crate::query::shape::slice_bound_error;
use crate::query::shape::slice_error;
use crate::query::shape::unary_error;
use crate::query::temporals::TemporalFunction;

use super::Binder;
use super::Body;
use super::IMPORT_ALL;
use super::Kind;
use super::Mode;
use super::PatternUse;
use super::Scope;
use super::current_clock;
use super::error;
use super::free::collect_clauses_free;
use super::free::collect_query_free;
use super::free::free_variables;
use super::free::names_of;
use super::is_simple_key;
use super::join;
use super::patterns::pattern_variables;
use super::patterns::with_element_filters;
use super::projection::ordered_input;
use super::projection::same_meaning;

fn per_element_aggregate() -> Error {
    error(
        ErrorKind::InvalidAggregation,
        "an aggregate cannot be computed once per list element",
    )
}

fn aggregate_not_allowed(mode: &Mode<'_>) -> Error {
    match mode {
        Mode::Grouped(_) => error(
            ErrorKind::NestedAggregation,
            "an aggregate cannot contain another aggregate",
        ),
        Mode::Plain | Mode::Projected(_) | Mode::Constant => error(
            ErrorKind::InvalidAggregation,
            "aggregates are only allowed in WITH and RETURN",
        ),
    }
}

#[derive(Default)]
struct Parts<'a> {
    always: Vec<&'a Expr>,
    sometimes: Vec<&'a Expr>,
    bound: Vec<Slot>,
    reads_graph: bool,
}

impl<'a> Parts<'a> {
    fn always(always: Vec<&'a Expr>) -> Self {
        Parts {
            always,
            ..Parts::default()
        }
    }

    fn matching(query: &'a PatternQuery, projection: Option<&'a Expr>) -> Self {
        let properties = query.patterns.iter().flat_map(|part| {
            std::iter::once(&part.start.properties)
                .chain(
                    part.steps
                        .iter()
                        .flat_map(|step| [&step.relationship.properties, &step.node.properties]),
                )
                .flatten()
        });
        let labels = query.patterns.iter().flat_map(|part| {
            std::iter::once(&part.start.labels)
                .chain(
                    part.steps
                        .iter()
                        .flat_map(|step| [&step.relationship.labels, &step.node.labels]),
                )
                .flatten()
                .flat_map(Labels::exprs)
        });
        Parts {
            sometimes: properties
                .chain(labels)
                .chain(&query.filter)
                .chain(projection)
                .collect(),
            reads_graph: true,
            ..Parts::default()
        }
    }
}

fn evaluated_parts(expr: &Expr) -> Option<Parts<'_>> {
    Some(match expr {
        Expr::List(items) | Expr::Call(_, items) => Parts::always(items.iter().collect()),
        Expr::Map(entries) => Parts::always(entries.iter().map(|(_, value)| value).collect()),
        Expr::Coalesce(args) => Parts {
            always: args.iter().take(1).collect(),
            sometimes: args.iter().skip(1).collect(),
            ..Parts::default()
        },
        Expr::MapProjection(projection) => Parts {
            always: vec![&projection.base],
            sometimes: projection.values().collect(),
            ..Parts::default()
        },
        Expr::Admit(_, operand)
        | Expr::Property(operand, _)
        | Expr::Not(operand)
        | Expr::Negate(operand)
        | Expr::UnaryPlus(operand)
        | Expr::IsNull { operand, .. }
        | Expr::Typed(operand, _)
        | Expr::Cast(operand, _)
        | Expr::Truth(operand, _)
        | Expr::Normalized(operand, _) => Parts::always(vec![operand]),
        Expr::HasLabels(operand, labels) => Parts {
            always: vec![operand],
            sometimes: labels.exprs(),
            ..Parts::default()
        },
        Expr::Distinct(a, b) => Parts::always(vec![a, b]),
        Expr::Index(base, index) | Expr::Binary(_, base, index) => Parts::always(vec![base, index]),
        Expr::Slice(base, from, to) => Parts::always(
            std::iter::once(&**base)
                .chain([from, to].into_iter().flatten().map(|bound| &**bound))
                .collect(),
        ),
        Expr::Chain(first, rest) => Parts::always(
            std::iter::once(&**first)
                .chain(rest.iter().map(|(_, operand)| operand))
                .collect(),
        ),
        Expr::Comparison(first, rest) => Parts::always(
            std::iter::once(&**first)
                .chain(rest.iter().map(|(_, operand)| operand))
                .collect(),
        ),
        Expr::Case(case) => {
            let mut always: Vec<&Expr> = case.scrutinee.iter().collect();
            let mut sometimes: Vec<&Expr> = Vec::new();
            for (position, (when, then)) in case.branches.iter().enumerate() {
                if position == 0 {
                    always.push(when);
                } else {
                    sometimes.push(when);
                }
                sometimes.push(then);
            }
            sometimes.extend(&case.otherwise);
            Parts {
                always,
                sometimes,
                ..Parts::default()
            }
        }
        Expr::ListComprehension(comprehension) => Parts {
            always: vec![&comprehension.source],
            sometimes: comprehension
                .filter
                .iter()
                .chain(&comprehension.projection)
                .collect(),
            bound: vec![comprehension.slot],
            ..Parts::default()
        },
        Expr::Quantified(quantified) => Parts {
            always: vec![&quantified.source],
            sometimes: vec![&quantified.predicate],
            bound: vec![quantified.slot],
            ..Parts::default()
        },
        Expr::Reduce(reduce) => Parts {
            always: vec![&reduce.init, &reduce.source],
            sometimes: std::iter::once(&reduce.body)
                .chain(&reduce.predicate)
                .collect(),
            bound: vec![reduce.accumulator, reduce.slot],
            ..Parts::default()
        },
        Expr::Exists(query) | Expr::CountMatches(query) => Parts::matching(query, None),
        Expr::Subquery(..) => Parts {
            reads_graph: true,
            ..Parts::default()
        },
        Expr::PatternComprehension(query, projection) => {
            Parts::matching(query, Some(&**projection))
        }
        Expr::Constant(_) | Expr::Parameter(_) | Expr::Slot(_) => return None,
    })
}

fn collect_closed<'a>(
    expr: &'a Expr,
    local: &mut Vec<Slot>,
    out: &mut Vec<&'a Expr>,
) -> Option<usize> {
    let base = local.len();
    let Some(parts) = evaluated_parts(expr) else {
        return match expr {
            Expr::Constant(_) => Some(usize::MAX),
            Expr::Slot(slot) => local.iter().rposition(|bound| bound == slot),
            _ => None,
        };
    };
    let mark = out.len();
    let mut outermost = (!parts.reads_graph).then_some(usize::MAX);
    for child in parts.always {
        outermost = join(outermost, collect_closed(child, local, out));
    }
    let covered = out.len();
    let depth = local.len();
    local.extend(parts.bound);
    for child in parts.sometimes {
        outermost = join(outermost, collect_closed(child, local, out));
    }
    local.truncate(depth);
    if outermost.is_some_and(|reach| reach >= base) {
        out.drain(mark..covered);
        out.push(expr);
    }
    outermost
}

fn is_closed(expr: &Expr) -> bool {
    collect_closed(expr, &mut Vec::new(), &mut Vec::new()).is_some()
}

fn qualified_name(call: &ast::FunctionCall) -> String {
    let mut parts: Vec<&str> = call.namespace.iter().map(|name| name.0.as_str()).collect();
    parts.push(&call.name.0);
    parts.join(".")
}

fn aggregate_function(name: &str) -> Option<AggregateFunction> {
    let functions = [
        ("count", AggregateFunction::Count),
        ("sum", AggregateFunction::Sum),
        ("avg", AggregateFunction::Avg),
        ("min", AggregateFunction::Min),
        ("max", AggregateFunction::Max),
        ("collect", AggregateFunction::Collect),
        ("stdev", AggregateFunction::StDev),
        ("stdevp", AggregateFunction::StDevP),
        ("percentilecont", AggregateFunction::PercentileCont),
        ("percentiledisc", AggregateFunction::PercentileDisc),
        ("collect_list", AggregateFunction::Collect),
        ("stddev_samp", AggregateFunction::StDev),
        ("stdev_samp", AggregateFunction::StDev),
        ("stddev_pop", AggregateFunction::StDevP),
        ("stdev_pop", AggregateFunction::StDevP),
        ("percentile_cont", AggregateFunction::PercentileCont),
        ("percentile_disc", AggregateFunction::PercentileDisc),
    ];
    functions
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, function)| *function)
}

fn chained(first: Expr, mut rest: Vec<(ast::BinaryOp, Expr)>) -> Expr {
    match rest.len() {
        0 => first,
        1 => {
            let (op, rhs) = rest.remove(0);
            Expr::Binary(op, Box::new(first), Box::new(rhs))
        }
        _ => Expr::Chain(Box::new(first), rest),
    }
}

fn chained_ast(first: &ast::Expr, rest: &[(ast::BinaryOp, ast::Expr)]) -> ast::Expr {
    match rest {
        [(op, rhs)] => ast::Expr::Binary {
            op: *op,
            lhs: Box::new(first.clone()),
            rhs: Box::new(rhs.clone()),
        },
        _ => ast::Expr::Chain {
            first: Box::new(first.clone()),
            rest: rest.to_vec(),
        },
    }
}

fn named_prefix(first: &ast::Expr, rest: &[(ast::BinaryOp, ast::Expr)], mode: &Mode<'_>) -> usize {
    let named: &[(ast::Expr, Slot)] = match mode {
        Mode::Projected(projected) => projected.items,
        Mode::Grouped(grouping) => &grouping.keys,
        Mode::Plain | Mode::Constant => return 0,
    };
    named
        .iter()
        .filter_map(|(item, _)| match item {
            ast::Expr::Binary { op, lhs, rhs } => {
                (rest.len() > 1 && **lhs == *first && rest[0].0 == *op && rest[0].1 == **rhs)
                    .then_some(1)
            }
            ast::Expr::Chain {
                first: item_first,
                rest: item_rest,
            } => (item_rest.len() < rest.len()
                && **item_first == *first
                && rest.starts_with(item_rest))
            .then_some(item_rest.len()),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

fn any_of(mut tests: Vec<Expr>) -> Option<Expr> {
    if tests.len() <= 1 {
        return tests.pop();
    }
    let later = tests.split_off(tests.len().div_ceil(2));
    Some(Expr::Binary(
        ast::BinaryOp::Or,
        Box::new(any_of(tests)?),
        Box::new(any_of(later)?),
    ))
}

pub(super) fn aggregate_call(expr: &ast::Expr) -> Option<(AggregateFunction, bool, &[ast::Expr])> {
    match expr {
        ast::Expr::CountStar => Some((AggregateFunction::Count, false, &[])),
        ast::Expr::Function(call) => aggregate_function(&qualified_name(call))
            .map(|function| (function, call.distinct, call.args.as_slice())),
        _ => None,
    }
}

pub(super) fn is_label_predicate(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::HasLabels { .. } => true,
        ast::Expr::Unary {
            op: ast::UnaryOp::Not,
            operand,
        } => is_label_predicate(operand),
        ast::Expr::Binary {
            op: ast::BinaryOp::And | ast::BinaryOp::Or | ast::BinaryOp::Xor,
            lhs,
            rhs,
        } => is_label_predicate(lhs) || is_label_predicate(rhs),
        _ => false,
    }
}

pub(super) fn contains_aggregate(expr: &ast::Expr) -> bool {
    aggregate_call(expr).is_some()
        || children_outside_bodies(expr)
            .into_iter()
            .any(contains_aggregate)
}

fn calls_rand(expr: &ast::Expr) -> bool {
    visit::any_expr(
        expr,
        &mut |expr| matches!(expr, ast::Expr::Function(call) if Function::lookup(&qualified_name(call)) == Some(Function::Rand)),
    )
}

pub(super) fn children_outside_bodies(expr: &ast::Expr) -> Vec<&ast::Expr> {
    match expr {
        ast::Expr::Literal(_)
        | ast::Expr::Parameter(_)
        | ast::Expr::Variable(_)
        | ast::Expr::CountStar
        | ast::Expr::Pattern(_)
        | ast::Expr::Exists(_)
        | ast::Expr::Count(_)
        | ast::Expr::Collect(_)
        | ast::Expr::Value(_) => Vec::new(),
        ast::Expr::List(items) => items.iter().collect(),
        ast::Expr::Map(entries) => entries.iter().map(|(_, value)| value).collect(),
        ast::Expr::MapProjection(projection) => projection.exprs().collect(),
        ast::Expr::Property { base, .. } => vec![base],
        ast::Expr::Index { base, index } => vec![base, index],
        ast::Expr::Slice { base, from, to } => std::iter::once(base.as_ref())
            .chain(from.as_deref())
            .chain(to.as_deref())
            .collect(),
        ast::Expr::HasLabels { operand, labels } => std::iter::once(operand.as_ref())
            .chain(labels.exprs())
            .collect(),
        ast::Expr::Unary { operand, .. } => vec![operand],
        ast::Expr::Binary { lhs, rhs, .. } => vec![lhs, rhs],
        ast::Expr::Chain { first, rest } => std::iter::once(first.as_ref())
            .chain(rest.iter().map(|(_, operand)| operand))
            .collect(),
        ast::Expr::Comparison { first, rest } => std::iter::once(first.as_ref())
            .chain(rest.iter().map(|(_, operand)| operand))
            .collect(),
        ast::Expr::IsNull { operand, .. } => vec![operand],
        ast::Expr::Is(test) => match &test.test {
            ast::Test::DistinctFrom(other) => vec![&test.operand, other],
            _ => vec![&test.operand],
        },
        ast::Expr::Cast(cast) => vec![&cast.operand],
        ast::Expr::Function(call) => call.args.iter().collect(),
        ast::Expr::Case(case) => case
            .scrutinee
            .as_deref()
            .into_iter()
            .chain(case.branches.iter().flat_map(|branch| {
                branch
                    .when
                    .iter()
                    .filter_map(ast::WhenOperand::expr)
                    .chain(std::iter::once(&branch.then))
            }))
            .chain(case.otherwise.as_deref())
            .collect(),
        ast::Expr::ListComprehension(comprehension) => vec![&comprehension.source],
        ast::Expr::ListPredicate(predicate) => vec![&predicate.source],
        ast::Expr::Reduce(reduce) => vec![&reduce.init, &reduce.source],
        ast::Expr::PatternComprehension(_) => Vec::new(),
    }
}

pub(super) fn kind_of(expr: &ast::Expr, scope: &Scope) -> Kind {
    match expr {
        ast::Expr::Variable(name) => scope
            .get(&name.0)
            .map_or(Kind::Unknown, |variable| variable.kind),
        ast::Expr::Literal(ast::Literal::Null) => Kind::Unknown,
        ast::Expr::List(_)
        | ast::Expr::ListComprehension(_)
        | ast::Expr::PatternComprehension(_)
        | ast::Expr::Collect(_) => Kind::List,
        ast::Expr::Binary {
            op: ast::BinaryOp::Add,
            lhs,
            rhs,
        } => {
            if kind_of(lhs, scope) == Kind::Value && kind_of(rhs, scope) == Kind::Value {
                Kind::Value
            } else {
                Kind::Unknown
            }
        }
        ast::Expr::Chain { first, rest } => {
            rest.iter()
                .fold(kind_of(first, scope), |lhs, (op, rhs)| match op {
                    ast::BinaryOp::Add
                        if lhs != Kind::Value || kind_of(rhs, scope) != Kind::Value =>
                    {
                        Kind::Unknown
                    }
                    _ => Kind::Value,
                })
        }
        ast::Expr::Literal(_)
        | ast::Expr::Map(_)
        | ast::Expr::Binary { .. }
        | ast::Expr::Comparison { .. }
        | ast::Expr::IsNull { .. }
        | ast::Expr::Is(_)
        | ast::Expr::Cast(_)
        | ast::Expr::HasLabels { .. }
        | ast::Expr::Unary { .. }
        | ast::Expr::ListPredicate(_)
        | ast::Expr::Pattern(_)
        | ast::Expr::Exists(_)
        | ast::Expr::Count(_)
        | ast::Expr::CountStar => Kind::Value,
        ast::Expr::Reduce(reduce) if reduce.predicate.is_some() => Kind::Value,
        _ => Kind::Unknown,
    }
}

fn literal_value(literal: &ast::Literal) -> Datum {
    match literal {
        ast::Literal::Integer(value) => Datum::Integer(*value),
        ast::Literal::Float(value) => Datum::Float(*value),
        ast::Literal::String(value) => Datum::string(value.clone()),
        ast::Literal::Boolean(value) => Datum::Boolean(*value),
        ast::Literal::Null => Datum::Null,
    }
}

impl Binder<'_> {
    fn boxed(
        &mut self,
        expr: &ast::Expr,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Box<Expr>, Error> {
        self.expr(expr, scope, mode).map(Box::new)
    }

    pub(super) fn exprs(
        &mut self,
        exprs: &[ast::Expr],
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Vec<Expr>, Error> {
        exprs
            .iter()
            .map(|expr| self.expr(expr, scope, mode))
            .collect()
    }

    pub(super) fn expr(
        &mut self,
        expr: &ast::Expr,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        self.expression_depth += 1;
        let bound = self.open_expr(expr, scope, mode);
        self.expression_depth -= 1;
        if self.expression_depth == 0
            && let Ok(bound) = &bound
        {
            self.close(bound);
        }
        bound
    }

    #[inline(never)]
    fn close(&mut self, bound: &Expr) {
        let mut closed = Vec::new();
        collect_closed(bound, &mut Vec::new(), &mut closed);
        self.closed.extend(closed.into_iter().cloned());
    }

    fn root<R>(&mut self, bind: impl FnOnce(&mut Self) -> R) -> R {
        let enclosing = std::mem::replace(&mut self.expression_depth, 0);
        let bound = bind(self);
        self.expression_depth = enclosing;
        bound
    }

    fn open_expr(
        &mut self,
        expr: &ast::Expr,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        if let Some(bound) = self.projected_slot(expr, scope, mode)? {
            return Ok(bound);
        }
        match expr {
            ast::Expr::Variable(name) => self.variable(name, scope, mode),
            ast::Expr::Map(entries) => self.map(entries, scope, mode),
            ast::Expr::MapProjection(projection) => self.map_projection(projection, scope, mode),
            ast::Expr::Property { base, key } => self.property(base, key, scope, mode),
            ast::Expr::Index { base, index } => self.index(base, index, scope, mode),
            ast::Expr::Slice { base, from, to } => {
                self.slice(base, from.as_deref(), to.as_deref(), scope, mode)
            }
            ast::Expr::HasLabels { operand, labels } => {
                self.has_labels(operand, labels, scope, mode)
            }
            ast::Expr::Unary { op, operand } => self.unary(*op, operand, scope, mode),
            ast::Expr::Binary { op, lhs, rhs } => self.binary(*op, lhs, rhs, scope, mode),
            ast::Expr::Chain { first, rest } => self.chain(first, rest, scope, mode),
            ast::Expr::Comparison { first, rest } => self.comparison(first, rest, scope, mode),
            ast::Expr::Function(call) => self.function(call, scope, mode),
            ast::Expr::Case(case) => self.case(case, scope, mode),
            ast::Expr::ListComprehension(comprehension) => {
                self.list_comprehension(comprehension, scope, mode)
            }
            ast::Expr::ListPredicate(predicate) => self.list_predicate(predicate, scope, mode),
            ast::Expr::Pattern(element) => self.pattern_predicate(element, scope, mode),
            ast::Expr::Exists(subquery) => self.subquery(subquery, false, scope, mode),
            ast::Expr::Count(subquery) => self.subquery(subquery, true, scope, mode),
            ast::Expr::Collect(query) => self.collect(query, false, scope, mode),
            ast::Expr::Value(query) => self.collect(query, true, scope, mode),
            ast::Expr::Reduce(reduce) => self.reduce(reduce, scope, mode),
            ast::Expr::PatternComprehension(comprehension) => {
                self.pattern_comprehension(comprehension, scope, mode)
            }
            ast::Expr::Is(test) => self.is_test(test, scope, mode),
            ast::Expr::Literal(_)
            | ast::Expr::Parameter(_)
            | ast::Expr::List(_)
            | ast::Expr::IsNull { .. }
            | ast::Expr::CountStar
            | ast::Expr::Cast(_) => self.plain_expr(expr, scope, mode),
        }
    }

    #[inline(never)]
    fn plain_expr(
        &mut self,
        expr: &ast::Expr,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        Ok(match expr {
            ast::Expr::Literal(_) | ast::Expr::Parameter(_) | ast::Expr::CountStar => {
                return self.leaf_expr(expr, mode);
            }
            ast::Expr::List(items) => Expr::List(self.exprs(items, scope, mode)?),
            ast::Expr::IsNull { operand, negated } => Expr::IsNull {
                operand: self.boxed(operand, scope, mode)?,
                negated: *negated,
            },
            ast::Expr::Cast(cast) => Expr::Cast(
                self.boxed(&cast.operand, scope, mode)?,
                Box::new(cast.target.clone()),
            ),
            _ => return self.open_expr(expr, scope, mode),
        })
    }

    #[inline(never)]
    fn leaf_expr(&mut self, expr: &ast::Expr, mode: &Mode<'_>) -> Result<Expr, Error> {
        Ok(match expr {
            ast::Expr::Literal(literal) => Expr::Constant(literal_value(literal)),
            ast::Expr::Parameter(name) => Expr::Parameter(self.parameter(&name.0)?),
            _ => return Err(aggregate_not_allowed(mode)),
        })
    }

    fn is_test(
        &mut self,
        test: &ast::IsTest,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let operand = self.boxed(&test.operand, scope, mode)?;
        let tested = match &test.test {
            ast::Test::Typed(types) => Expr::Typed(operand, Box::new(types.clone())),
            ast::Test::Truth(truth) => {
                self.expect_shape(&test.operand, scope, &[Shape::Boolean]);
                Expr::Truth(operand, *truth)
            }
            ast::Test::Normalized(form) => {
                self.expect_shape(&test.operand, scope, &[Shape::String]);
                Expr::Normalized(operand, *form)
            }
            ast::Test::DistinctFrom(other) => {
                Expr::Distinct(operand, self.boxed(other, scope, mode)?)
            }
        };
        Ok(if test.negated {
            Expr::Not(Box::new(tested))
        } else {
            tested
        })
    }

    fn projected_slot(
        &mut self,
        expr: &ast::Expr,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Option<Expr>, Error> {
        if let Mode::Projected(projected) = mode
            && let Some((_, slot)) = projected
                .items
                .iter()
                .find(|(item, _)| same_meaning(item, projected.scope, expr, scope))
        {
            return Ok(Some(Expr::Slot(*slot)));
        }
        if let Mode::Grouped(grouping) = mode {
            if let Some((key, slot)) = grouping.keys.iter().find(|(key, _)| {
                same_meaning(key, &grouping.input, expr, scope)
                    && (contains_aggregate(key) || !free_variables(key).is_empty())
            }) {
                if !is_simple_key(key) && !contains_aggregate(key) {
                    return Err(error(
                        ErrorKind::AmbiguousAggregationExpression,
                        "only a variable or a property of one can be used as a grouping key \
                         next to an aggregate",
                    ));
                }
                return Ok(Some(Expr::Slot(*slot)));
            }
            if let Some((function, distinct, args)) = aggregate_call(expr) {
                let aggregate = if grouping.ordering {
                    let registered = self.closed.len();
                    self.aggregate(function, distinct, args, scope)?;
                    self.closed.truncate(registered);
                    let input = ordered_input(grouping, scope, args)?;
                    self.aggregate(function, distinct, args, &input)?
                } else {
                    self.aggregate(function, distinct, args, &grouping.input)?
                };
                let slot = self.slot();
                grouping.aggregates.push((aggregate, slot));
                return Ok(Some(Expr::Slot(slot)));
            }
            if let ast::Expr::Variable(name) = expr
                && scope.get(&name.0).is_none()
                && (current_clock(&name.0).is_none() || grouping.input.get(&name.0).is_some())
            {
                let known = !grouping.ordering && grouping.input.get(&name.0).is_some();
                return Err(if known {
                    error(
                        ErrorKind::AmbiguousAggregationExpression,
                        format!(
                            "`{}` is neither a grouping key nor inside an aggregate",
                            name.0
                        ),
                    )
                } else {
                    error(
                        ErrorKind::UndefinedVariable,
                        format!("variable `{}` is not defined", name.0),
                    )
                });
            }
        }
        Ok(None)
    }

    fn variable(
        &mut self,
        name: &ast::Name,
        scope: &Scope,
        mode: &Mode<'_>,
    ) -> Result<Expr, Error> {
        if matches!(mode, Mode::Constant) && scope.get(&name.0).is_none() {
            return Err(error(
                ErrorKind::NonConstantExpression,
                "SKIP, LIMIT, and the rows of a transaction cannot refer to variables",
            ));
        }
        if scope.get(&name.0).is_none()
            && let Some(kind) = current_clock(&name.0)
        {
            return Ok(Expr::Call(
                Function::Temporal(TemporalFunction::Construct(kind)),
                Vec::new(),
            ));
        }
        Ok(Expr::Slot(self.lookup(&name.0, scope)?.slot))
    }

    fn map(
        &mut self,
        entries: &[(ast::Name, ast::Expr)],
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let mut bound = Vec::new();
        for (key, value) in entries {
            bound.push((key.0.clone(), self.expr(value, scope, mode)?));
        }
        Ok(Expr::Map(bound))
    }

    fn map_projection(
        &mut self,
        projection: &ast::MapProjection,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let base = self.expr(&projection.base, scope, mode)?;
        let mut items = Vec::new();
        for item in &projection.items {
            items.push(match item {
                ast::MapProjectionItem::Entry(key, value) => {
                    (Some(key.0.clone()), self.expr(value, scope, mode)?)
                }
                ast::MapProjectionItem::All => {
                    (None, Expr::Call(Function::Properties, vec![base.clone()]))
                }
            });
        }
        Ok(Expr::MapProjection(Box::new(MapProjection { base, items })))
    }

    fn property(
        &mut self,
        base: &ast::Expr,
        key: &ast::Name,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let bound = self.boxed(base, scope, mode)?;
        self.expect_shape(base, scope, &[Shape::Node, Shape::Relationship, Shape::Map]);
        Ok(Expr::Property(bound, key.0.clone()))
    }

    fn index(
        &mut self,
        base: &ast::Expr,
        index: &ast::Expr,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let bound_base = self.boxed(base, scope, mode)?;
        let bound_index = self.boxed(index, scope, mode)?;
        if let (Some(base), Some(index)) = (self.shape(base, scope), self.shape(index, scope)) {
            self.reject(index_error(base, index), || {
                format!(
                    "{} cannot be indexed with {}",
                    base.phrase(),
                    index.phrase()
                )
            });
        }
        Ok(Expr::Index(bound_base, bound_index))
    }

    fn slice(
        &mut self,
        base: &ast::Expr,
        from: Option<&ast::Expr>,
        to: Option<&ast::Expr>,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let bound_base = self.boxed(base, scope, mode)?;
        let bound_from = match from {
            Some(from) => Some(self.boxed(from, scope, mode)?),
            None => None,
        };
        let bound_to = match to {
            Some(to) => Some(self.boxed(to, scope, mode)?),
            None => None,
        };
        if let Some(shape) = self.shape(base, scope) {
            self.reject(slice_error(shape), || {
                format!("{} cannot be sliced", shape.phrase())
            });
            for bound in [from, to].into_iter().flatten() {
                if let Some(bound) = self.shape(bound, scope) {
                    self.reject(slice_bound_error(bound), || {
                        format!("a slice bound cannot be {}", bound.phrase())
                    });
                }
            }
        }
        Ok(Expr::Slice(bound_base, bound_from, bound_to))
    }

    fn has_labels(
        &mut self,
        operand: &ast::Expr,
        labels: &ast::LabelExpr,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let bound = self.boxed(operand, scope, mode)?;
        if let Some(shape) = self.shape(operand, scope) {
            self.reject(label_test_error(shape), || {
                format!("labels cannot be tested on {}", shape.phrase())
            });
        }
        let labels = self.labels(labels, scope, mode)?;
        Ok(Expr::HasLabels(bound, labels))
    }

    fn unary(
        &mut self,
        op: ast::UnaryOp,
        ast_operand: &ast::Expr,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let operand = self.boxed(ast_operand, scope, mode)?;
        if let Some(shape) = self.shape(ast_operand, scope) {
            self.reject(unary_error(op, shape), || {
                format!("{op:?} cannot take {}", shape.phrase())
            });
        }
        Ok(match op {
            ast::UnaryOp::Not => Expr::Not(operand),
            ast::UnaryOp::Negate => Expr::Negate(operand),
            ast::UnaryOp::Plus => Expr::UnaryPlus(operand),
        })
    }

    fn binary(
        &mut self,
        op: ast::BinaryOp,
        lhs: &ast::Expr,
        rhs: &ast::Expr,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let bound_lhs = self.boxed(lhs, scope, mode)?;
        let bound_rhs = self.boxed(rhs, scope, mode)?;
        if let (Some(left), Some(right)) = (self.shape(lhs, scope), self.shape(rhs, scope)) {
            self.reject(binary_error(op, left, right), || {
                format!(
                    "{op:?} cannot take {} and {}",
                    left.phrase(),
                    right.phrase()
                )
            });
        }
        Ok(Expr::Binary(op, bound_lhs, bound_rhs))
    }

    fn chain(
        &mut self,
        first: &ast::Expr,
        rest: &[(ast::BinaryOp, ast::Expr)],
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let named = named_prefix(first, rest, mode);
        let (head, mut left) = if named == 0 {
            (self.expr(first, scope, mode)?, self.shape(first, scope))
        } else {
            let prefix = chained_ast(first, &rest[..named]);
            (self.expr(&prefix, scope, mode)?, self.shape(&prefix, scope))
        };
        let mut chain = Vec::with_capacity(rest.len() - named);
        for (op, operand) in &rest[named..] {
            chain.push((*op, self.expr(operand, scope, mode)?));
            let right = self.shape(operand, scope);
            if let (Some(left), Some(right)) = (left, right) {
                self.reject(binary_error(*op, left, right), || {
                    format!(
                        "{op:?} cannot take {} and {}",
                        left.phrase(),
                        right.phrase()
                    )
                });
            }
            left = left
                .zip(right)
                .and_then(|(lhs, rhs)| operated_shape(*op, lhs, rhs));
        }
        let closed = if is_closed(&head) {
            chain
                .iter()
                .take_while(|(_, operand)| is_closed(operand))
                .count()
        } else {
            0
        };
        if closed == 0 || closed == chain.len() {
            return Ok(chained(head, chain));
        }
        let open = chain.split_off(closed);
        Ok(chained(chained(head, chain), open))
    }

    fn comparison(
        &mut self,
        first: &ast::Expr,
        rest: &[(ast::ComparisonOp, ast::Expr)],
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let first = self.boxed(first, scope, mode)?;
        let mut chain = Vec::new();
        for (op, operand) in rest {
            chain.push((*op, self.expr(operand, scope, mode)?));
        }
        Ok(Expr::Comparison(first, chain))
    }

    fn function(
        &mut self,
        call: &ast::FunctionCall,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let name = qualified_name(call);
        if aggregate_function(&name).is_some() {
            return Err(aggregate_not_allowed(mode));
        }
        let function = Function::lookup(&name).ok_or_else(|| {
            error(
                ErrorKind::UnknownFunction,
                format!("function `{name}` does not exist"),
            )
        })?;
        if !function.accepts(call.args.len()) {
            return Err(error(
                ErrorKind::InvalidNumberOfArguments,
                format!("function `{name}` got {} arguments", call.args.len()),
            ));
        }
        if let (Function::Exists, [ast::Expr::Pattern(element)]) = (function, call.args.as_slice())
        {
            return self.pattern_predicate(element, scope, mode);
        }
        let bound = self.exprs(&call.args, scope, mode)?;
        for (index, arg) in call.args.iter().enumerate() {
            self.expect_argument(
                arg,
                scope,
                function.parameter(index),
                function.argument_error(),
            );
        }
        Ok(match function {
            Function::Coalesce => Expr::Coalesce(bound),
            _ => Expr::Call(function, bound),
        })
    }

    fn case(
        &mut self,
        case: &ast::Case,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let plain = case
            .branches
            .iter()
            .all(|branch| matches!(branch.when.as_slice(), [ast::WhenOperand::Value(_)]));
        if !plain && let Some(scrutinee) = &case.scrutinee {
            return self.tested_case(scrutinee, case, scope, mode);
        }
        let scrutinee = match &case.scrutinee {
            Some(scrutinee) => Some(self.expr(scrutinee, scope, mode)?),
            None => None,
        };
        let mut branches = Vec::new();
        for branch in &case.branches {
            let [ast::WhenOperand::Value(condition)] = branch.when.as_slice() else {
                continue;
            };
            let when = self.expr(condition, scope, mode)?;
            if case.scrutinee.is_none() {
                self.expect_shape(condition, scope, &[Shape::Boolean]);
            }
            branches.push((when, self.expr(&branch.then, scope, mode)?));
        }
        let otherwise = match &case.otherwise {
            Some(otherwise) => Some(self.expr(otherwise, scope, mode)?),
            None => None,
        };
        Ok(Expr::Case(Box::new(Case {
            scrutinee,
            branches,
            otherwise,
        })))
    }

    fn tested_case(
        &mut self,
        scrutinee: &ast::Expr,
        case: &ast::Case,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let source = self.expr(scrutinee, scope, mode)?;
        let slot = self.slot();
        let held = || Box::new(Expr::Slot(slot));
        let mut branches = Vec::new();
        for branch in &case.branches {
            let mut tests = Vec::new();
            for operand in &branch.when {
                let test = match operand {
                    ast::WhenOperand::Value(value) => Expr::Comparison(
                        held(),
                        vec![(ast::ComparisonOp::Equal, self.expr(value, scope, mode)?)],
                    ),
                    ast::WhenOperand::Compare(op, value) => {
                        Expr::Comparison(held(), vec![(*op, self.expr(value, scope, mode)?)])
                    }
                    ast::WhenOperand::IsNull { negated } => Expr::IsNull {
                        operand: held(),
                        negated: *negated,
                    },
                };
                tests.push(test);
            }
            if let Some(condition) = any_of(tests) {
                branches.push((condition, self.expr(&branch.then, scope, mode)?));
            }
        }
        let otherwise = match &case.otherwise {
            Some(otherwise) => Some(self.expr(otherwise, scope, mode)?),
            None => None,
        };
        let projection = Expr::Case(Box::new(Case {
            scrutinee: None,
            branches,
            otherwise,
        }));
        Ok(Expr::Index(
            Box::new(Expr::ListComprehension(Box::new(ListComprehension {
                slot,
                source: Expr::List(vec![source]),
                filter: None,
                projection: Some(projection),
            }))),
            Box::new(Expr::Constant(Datum::Integer(0))),
        ))
    }

    fn list_comprehension(
        &mut self,
        comprehension: &ast::ListComprehension,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        if comprehension
            .filter
            .iter()
            .chain(&comprehension.projection)
            .any(|body| contains_aggregate(body))
        {
            return Err(per_element_aggregate());
        }
        let source = self.expr(&comprehension.source, scope, mode)?;
        let slot = self.slot();
        let mut inner = scope.clone();
        inner.insert(&comprehension.variable.0, slot, Kind::Unknown);
        let filter = match &comprehension.filter {
            Some(filter) => Some(self.filter(filter, &inner, mode)?),
            None => None,
        };
        let projection = match &comprehension.projection {
            Some(projection) => Some(self.expr(projection, &inner, mode)?),
            None => None,
        };
        Ok(Expr::ListComprehension(Box::new(ListComprehension {
            slot,
            source,
            filter,
            projection,
        })))
    }

    fn list_predicate(
        &mut self,
        predicate: &ast::ListPredicate,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        if contains_aggregate(&predicate.predicate) {
            return Err(per_element_aggregate());
        }
        let source = self.expr(&predicate.source, scope, mode)?;
        let slot = self.slot();
        let mut inner = scope.clone();
        inner.insert(&predicate.variable.0, slot, Kind::Unknown);
        let condition = self.filter(&predicate.predicate, &inner, mode)?;
        Ok(Expr::Quantified(Box::new(Quantified {
            quantifier: predicate.quantifier,
            slot,
            source,
            predicate: condition,
        })))
    }

    fn pattern_predicate(
        &mut self,
        element: &ast::PatternElement,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let scope = &self.pattern_scope(scope, names_of(pattern_variables(element)), mode)?;
        if let Some(name) = pattern_variables(element).find(|name| scope.get(&name.0).is_none()) {
            return Err(error(
                ErrorKind::UndefinedVariable,
                format!(
                    "variable `{}` is not defined; a pattern predicate cannot introduce one",
                    name.0
                ),
            ));
        }
        let part = ast::PatternPart {
            path_variable: None,
            selector: None,
            element: element.clone(),
        };
        Ok(Expr::Exists(Box::new(self.existence(
            std::slice::from_ref(&part),
            None,
            scope,
            mode,
        )?)))
    }

    fn subquery(
        &mut self,
        subquery: &ast::Subquery,
        count: bool,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        match subquery {
            ast::Subquery::Pattern { patterns, filter } => {
                let names = patterns
                    .iter()
                    .flat_map(|part| pattern_variables(&part.element));
                let scope = &self.pattern_scope(scope, names_of(names), mode)?;
                Ok(if count {
                    Expr::CountMatches(Box::new(self.pattern_query(
                        patterns,
                        filter.as_ref(),
                        scope,
                        mode,
                    )?))
                } else {
                    Expr::Exists(Box::new(self.existence(
                        patterns,
                        filter.as_ref(),
                        scope,
                        mode,
                    )?))
                })
            }
            ast::Subquery::Query(query) => {
                let kind = if count {
                    SubqueryKind::Count
                } else {
                    SubqueryKind::Exists
                };
                let (clauses, _) = self.subquery_clauses(query, true, scope, mode)?;
                Ok(Expr::Subquery(kind, clauses))
            }
        }
    }

    fn collect(
        &mut self,
        query: &ast::Query,
        value: bool,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let (clauses, output) = self.subquery_clauses(query, false, scope, mode)?;
        match (output.as_slice(), value) {
            ([slot], false) => Ok(Expr::Subquery(SubqueryKind::Collect(*slot), clauses)),
            ([slot], true) => Ok(Expr::Subquery(SubqueryKind::Value(*slot), clauses)),
            (_, false) => Err(error(
                ErrorKind::InvalidClauseComposition,
                "a COLLECT subquery must end with a RETURN of one column",
            )),
            (_, true) => Err(error(
                ErrorKind::InvalidClauseComposition,
                "a VALUE subquery must end with a RETURN of one column",
            )),
        }
    }

    fn subquery_clauses(
        &mut self,
        query: &ast::Query,
        rows_only: bool,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<(Vec<ReadClause>, Vec<Slot>), Error> {
        let ast::Query::Single(query) = query else {
            return self.combined_subquery(query, rows_only, scope, mode);
        };
        let mut free = Vec::new();
        collect_clauses_free(&query.clauses, &mut Vec::new(), &mut free);
        let scope = self.pattern_scope(scope, free.into_iter(), mode)?;
        let updates_allowed = std::mem::replace(&mut self.updates_allowed, false);
        let bound = self.root(|binder| binder.single_query(query, scope, Body::Expression));
        self.updates_allowed = updates_allowed;
        let (pipeline, _, _) = bound?;
        let clauses = pipeline
            .clauses
            .into_iter()
            .filter_map(|clause| match clause {
                Clause::Read(clause) => Some(clause),
                Clause::Update(_) => None,
            })
            .collect::<Vec<_>>();
        for clause in &clauses {
            self.bindings.read(clause);
        }
        Ok((clauses, pipeline.output))
    }

    #[inline(never)]
    fn combined_subquery(
        &mut self,
        query: &ast::Query,
        rows_only: bool,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<(Vec<ReadClause>, Vec<Slot>), Error> {
        let mut free = Vec::new();
        collect_query_free(query, &mut Vec::new(), &mut free);
        let scope = self.pattern_scope(scope, free.into_iter(), mode)?;
        let updates_allowed = std::mem::replace(&mut self.updates_allowed, false);
        let bound = self
            .root(|binder| binder.query_parts(query, Some(&IMPORT_ALL), &scope, Body::Expression));
        self.updates_allowed = updates_allowed;
        let mut bound = bound?;
        if rows_only && bound.columns.is_empty() {
            if bound.combine != ast::UnionKind::All {
                return Err(error(
                    ErrorKind::InvalidClauseComposition,
                    "each part of a subquery combined by anything but UNION ALL must end with RETURN",
                ));
            }
            let unit = self.slot();
            for part in &mut bound.parts {
                part.output = vec![unit];
            }
            bound.columns = vec![String::new()];
        }
        let columns = bound.columns.clone();
        let mut called = Scope::default();
        let Clause::Read(clause) =
            self.call_outputs(false, false, bound, &mut called, None, None)?
        else {
            return Err(error(
                ErrorKind::InvalidClauseComposition,
                "a subquery cannot update the graph",
            ));
        };
        let output = columns
            .iter()
            .filter_map(|name| called.get(name).map(|variable| variable.slot))
            .collect();
        self.bindings.read(&clause);
        Ok((vec![clause], output))
    }

    fn reduce(
        &mut self,
        reduce: &ast::Reduce,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        if contains_aggregate(&reduce.body)
            || reduce.predicate.as_ref().is_some_and(contains_aggregate)
        {
            return Err(per_element_aggregate());
        }
        if reduce.accumulator == reduce.variable {
            return Err(error(
                ErrorKind::VariableAlreadyBound,
                format!("variable `{}` is already bound", reduce.variable.0),
            ));
        }
        let init = self.expr(&reduce.init, scope, mode)?;
        let source = self.expr(&reduce.source, scope, mode)?;
        let accumulator = self.slot();
        let slot = self.slot();
        let mut inner = scope.clone();
        inner.insert(&reduce.accumulator.0, accumulator, Kind::Unknown);
        inner.insert(&reduce.variable.0, slot, Kind::Unknown);
        let body = self.expr(&reduce.body, &inner, mode)?;
        let predicate = reduce
            .predicate
            .as_ref()
            .map(|predicate| self.expr(predicate, &inner, mode))
            .transpose()?;
        Ok(Expr::Reduce(Box::new(Reduce {
            accumulator,
            init,
            slot,
            source,
            body,
            predicate,
        })))
    }

    fn pattern_comprehension(
        &mut self,
        comprehension: &ast::PatternComprehension,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<Expr, Error> {
        let part = ast::PatternPart {
            path_variable: comprehension.path_variable.clone(),
            selector: None,
            element: comprehension.element.clone(),
        };
        let mut inner =
            self.pattern_scope(scope, names_of(pattern_variables(&part.element)), mode)?;
        let written = with_element_filters(
            std::slice::from_ref(&part),
            comprehension.filter.as_deref(),
            &inner,
            &[],
        )?;
        if written
            .iter()
            .chain(std::iter::once(&*comprehension.projection))
            .any(contains_aggregate)
        {
            return Err(per_element_aggregate());
        }
        let mut introduced = Vec::new();
        let pattern =
            self.pattern_part(&part, &mut inner, PatternUse::Predicate, &mut introduced)?;
        let filter = match &written {
            Some(filter) => Some(self.filter(filter, &inner, mode)?),
            None => None,
        };
        let projection = self.expr(&comprehension.projection, &inner, mode)?;
        Ok(Expr::PatternComprehension(
            Box::new(PatternQuery {
                patterns: vec![pattern],
                filter,
            }),
            Box::new(projection),
        ))
    }

    fn pattern_scope<'n>(
        &self,
        scope: &Scope,
        names: impl Iterator<Item = &'n str>,
        mode: &Mode<'_>,
    ) -> Result<Scope, Error> {
        let mut visible = scope.clone();
        let hidden = |name: &str| match mode {
            Mode::Grouped(grouping) => grouping.input.get(name).map(|_| {
                if grouping.ordering {
                    ErrorKind::UndefinedVariable
                } else {
                    ErrorKind::AmbiguousAggregationExpression
                }
            }),
            Mode::Projected(projected) => projected
                .scope
                .get(name)
                .map(|_| ErrorKind::UndefinedVariable),
            Mode::Plain | Mode::Constant => None,
        };
        if let Mode::Grouped(grouping) = mode
            && !grouping.ordering
        {
            for (key, slot) in &grouping.keys {
                if let ast::Expr::Variable(name) = key
                    && visible.get(&name.0).is_none()
                {
                    visible.insert(&name.0, *slot, kind_of(key, &grouping.input));
                }
            }
        }
        for name in names {
            if visible.get(name).is_none()
                && let Some(kind) = hidden(name)
            {
                return Err(error(
                    kind,
                    format!("`{name}` is not visible next to this projection"),
                ));
            }
        }
        Ok(visible)
    }

    fn existence(
        &mut self,
        patterns: &[ast::PatternPart],
        filter: Option<&ast::Expr>,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<PatternQuery, Error> {
        let mut query = self.pattern_query(patterns, filter, scope, mode)?;
        reach::exists(&mut query.patterns, query.filter.as_ref());
        Ok(query)
    }

    fn pattern_query(
        &mut self,
        patterns: &[ast::PatternPart],
        filter: Option<&ast::Expr>,
        scope: &Scope,
        mode: &mut Mode<'_>,
    ) -> Result<PatternQuery, Error> {
        let mut inner = scope.clone();
        let written = with_element_filters(patterns, filter, &inner, &[])?;
        let filter = written.as_ref();
        if filter.is_some_and(contains_aggregate) {
            return Err(aggregate_not_allowed(&Mode::Plain));
        }
        let mut introduced = Vec::new();
        let mut bound = Vec::new();
        for part in patterns {
            bound.push(self.pattern_part(
                part,
                &mut inner,
                PatternUse::Predicate,
                &mut introduced,
            )?);
        }
        for part in &mut bound {
            orient::orient(part, |_| Vec::new());
        }
        let filter = match filter {
            Some(filter) => Some(self.filter(filter, &inner, mode)?),
            None => None,
        };
        Ok(PatternQuery {
            patterns: bound,
            filter,
        })
    }

    fn aggregate(
        &mut self,
        function: AggregateFunction,
        distinct: bool,
        args: &[ast::Expr],
        input: &Scope,
    ) -> Result<Aggregate, Error> {
        for arg in args {
            if contains_aggregate(arg) {
                return Err(error(
                    ErrorKind::NestedAggregation,
                    "an aggregate cannot contain another aggregate",
                ));
            }
            if calls_rand(arg) {
                return Err(error(
                    ErrorKind::NonConstantExpression,
                    "an aggregate cannot take a random value",
                ));
            }
        }
        let expected = match function {
            AggregateFunction::PercentileCont | AggregateFunction::PercentileDisc => 2,
            _ => 1,
        };
        let is_count_star = function == AggregateFunction::Count && args.is_empty();
        if !is_count_star && args.len() != expected {
            return Err(error(
                ErrorKind::InvalidNumberOfArguments,
                "wrong number of arguments to an aggregate",
            ));
        }
        let (argument, extra) = self.root(|binder| {
            let argument = match args.first() {
                Some(arg) => Some(binder.expr(arg, input, &mut Mode::Plain)?),
                None => None,
            };
            let extra = match args.get(1) {
                Some(arg) => Some(binder.expr(arg, input, &mut Mode::Plain)?),
                None => None,
            };
            Ok::<_, Error>((argument, extra))
        })?;
        for arg in args {
            self.expect_shape(arg, input, function.accepted());
        }
        for bound in argument.iter().chain(&extra) {
            if is_closed(bound) {
                self.closed
                    .push(Expr::Admit(function, Box::new(bound.clone())));
            }
        }
        Ok(Aggregate {
            function,
            distinct,
            argument,
            extra,
        })
    }
}
