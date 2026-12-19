use crate::gql::ast;

use super::expressions::children_outside_bodies;
use super::patterns::pattern_variables;
use super::union_parts;

pub(super) fn free_variables(expr: &ast::Expr) -> Vec<&str> {
    let mut free = Vec::new();
    collect_free(expr, &mut Vec::new(), &mut free);
    free
}

fn collect_free<'a>(expr: &'a ast::Expr, bound: &mut Vec<&'a str>, free: &mut Vec<&'a str>) {
    match expr {
        ast::Expr::Variable(name) => collect_free_name(name, bound, free),
        ast::Expr::ListComprehension(comprehension) => {
            collect_free(&comprehension.source, bound, free);
            bound.push(&comprehension.variable.0);
            for body in comprehension.filter.iter().chain(&comprehension.projection) {
                collect_free(body, bound, free);
            }
            bound.pop();
        }
        ast::Expr::ListPredicate(predicate) => {
            collect_free(&predicate.source, bound, free);
            bound.push(&predicate.variable.0);
            collect_free(&predicate.predicate, bound, free);
            bound.pop();
        }
        ast::Expr::Pattern(element) => collect_pattern_free(element, bound, free),
        ast::Expr::Reduce(reduce) => {
            collect_free(&reduce.init, bound, free);
            collect_free(&reduce.source, bound, free);
            bound.push(&reduce.accumulator.0);
            bound.push(&reduce.variable.0);
            collect_free(&reduce.body, bound, free);
            if let Some(predicate) = &reduce.predicate {
                collect_free(predicate, bound, free);
            }
            bound.truncate(bound.len() - 2);
        }
        ast::Expr::Collect(query) | ast::Expr::Value(query) => {
            collect_query_free(query, bound, free);
        }
        ast::Expr::Exists(subquery) | ast::Expr::Count(subquery) => match subquery.as_ref() {
            ast::Subquery::Pattern { patterns, filter } => {
                for part in patterns {
                    collect_pattern_free(&part.element, bound, free);
                }
                if let Some(filter) = filter {
                    collect_free(filter, bound, free);
                }
            }
            ast::Subquery::Query(query) => collect_query_free(query, bound, free),
        },
        ast::Expr::PatternComprehension(comprehension) => {
            collect_pattern_free(&comprehension.element, bound, free);
            for body in comprehension
                .filter
                .iter()
                .chain(std::iter::once(&comprehension.projection))
            {
                collect_free(body, bound, free);
            }
        }
        other => {
            for child in children_outside_bodies(other) {
                collect_free(child, bound, free);
            }
        }
    }
}

pub(super) fn collect_query_free<'a>(
    query: &'a ast::Query,
    bound: &mut Vec<&'a str>,
    free: &mut Vec<&'a str>,
) {
    if let ast::Query::When(when) = query {
        for (condition, _) in &when.branches {
            collect_free(condition, bound, free);
        }
    }
    for single in union_parts(query).0 {
        collect_clauses_free(&single.clauses, bound, free);
    }
}

pub(super) fn names_of<'n>(
    names: impl Iterator<Item = &'n ast::Name>,
) -> impl Iterator<Item = &'n str> {
    names.map(|name| name.0.as_str())
}

fn first_statement(query: &ast::Query) -> Vec<&ast::SingleQuery> {
    match query {
        ast::Query::Next(blocks) => blocks
            .first()
            .map_or_else(Vec::new, |block| union_parts(&block.query).0),
        _ => union_parts(query).0,
    }
}

fn collect_leading_with_free<'a>(
    single: &'a ast::SingleQuery,
    bound: &mut Vec<&'a str>,
    free: &mut Vec<&'a str>,
) {
    let Some(ast::Clause::With(with)) = single.clauses.first() else {
        return;
    };
    match &with.projection.items {
        ast::ProjectionItems::Star(_) => collect_clauses_free(&single.clauses, bound, free),
        ast::ProjectionItems::Items(items) => {
            for item in items {
                if let ast::Expr::Variable(name) = &item.expr {
                    collect_free_name(name, bound, free);
                }
            }
        }
    }
}

pub(super) fn collect_clauses_free<'a>(
    clauses: &'a [ast::Clause],
    bound: &mut Vec<&'a str>,
    free: &mut Vec<&'a str>,
) {
    let depth = bound.len();
    for clause in clauses {
        match clause {
            ast::Clause::Match(clause) => {
                if let Some(search) = &clause.search {
                    collect_free(&search.query, bound, free);
                    collect_free(&search.limit, bound, free);
                }
                collect_patterns_free(&clause.patterns, bound, free);
                if let Some(search) = &clause.search {
                    if let Some(filter) = &search.filter {
                        collect_free(filter, bound, free);
                    }
                    bound.extend(names_of(search.score.iter()));
                }
                if let Some(filter) = &clause.filter {
                    collect_free(filter, bound, free);
                }
            }
            ast::Clause::Insert(patterns) => collect_patterns_free(patterns, bound, free),
            ast::Clause::Merge(merge) => {
                collect_patterns_free(std::slice::from_ref(&merge.pattern), bound, free);
                for item in merge.on_create.iter().chain(&merge.on_match) {
                    collect_set_item_free(item, bound, free);
                }
            }
            ast::Clause::Set(items) => {
                for item in items {
                    collect_set_item_free(item, bound, free);
                }
            }
            ast::Clause::Remove(items) => {
                for item in items {
                    match item {
                        ast::RemoveItem::Property { base, key } => {
                            collect_free(base, bound, free);
                            collect_key_free(key, bound, free);
                        }
                        ast::RemoveItem::Labels { variable, labels } => {
                            collect_free_name(variable, bound, free);
                            for label in labels.exprs() {
                                collect_free(label, bound, free);
                            }
                        }
                    }
                }
            }
            ast::Clause::Delete(delete) => {
                for target in &delete.targets {
                    collect_free(target, bound, free);
                }
            }
            ast::Clause::Unwind(unwind) => {
                collect_free(&unwind.expr, bound, free);
                bound.push(&unwind.variable.0);
            }
            ast::Clause::Filter(condition) => collect_free(condition, bound, free),
            ast::Clause::Schema(_) | ast::Clause::Finish => {}
            ast::Clause::Show(show) => {
                match &show.columns {
                    ast::ShowColumns::Default => bound.extend(show.listing.default_columns()),
                    ast::ShowColumns::All => bound.extend(show.listing.columns()),
                    ast::ShowColumns::Items(items) => bound.extend(
                        items
                            .iter()
                            .map(|item| item.alias.as_ref().unwrap_or(&item.output).0.as_str()),
                    ),
                }
                if let Some(filter) = &show.filter {
                    collect_free(filter, bound, free);
                }
            }
            ast::Clause::CallSubquery(call) | ast::Clause::Foreach(call) => {
                let (singles, _) = union_parts(&call.body);
                if let ast::Query::When(when) = &call.body
                    && call.imports.is_some()
                {
                    for (condition, _) in &when.branches {
                        collect_free(condition, bound, free);
                    }
                }
                match &call.imports {
                    Some(ast::Imports::Variables(names)) => {
                        for name in names {
                            collect_free_name(name, bound, free);
                        }
                    }
                    Some(ast::Imports::All) => {
                        for single in &singles {
                            collect_clauses_free(&single.clauses, bound, free);
                        }
                    }
                    None => {
                        for single in first_statement(&call.body) {
                            collect_leading_with_free(single, bound, free);
                        }
                    }
                }
                if let Some(ast::Clause::Return(projection)) =
                    singles.last().and_then(|single| single.clauses.last())
                    && let ast::ProjectionItems::Items(items) = &projection.items
                {
                    bound.extend(
                        items
                            .iter()
                            .filter_map(|item| match (&item.alias, &item.expr) {
                                (Some(alias), _) | (None, ast::Expr::Variable(alias)) => {
                                    Some(alias.0.as_str())
                                }
                                _ => None,
                            }),
                    );
                }
                if let Some(status) = call
                    .batches
                    .as_ref()
                    .and_then(|batches| batches.status.as_ref())
                {
                    bound.push(&status.0);
                }
            }
            ast::Clause::Let(bindings) => {
                for (_, value) in bindings {
                    collect_free(value, bound, free);
                }
                bound.extend(bindings.iter().map(|(variable, _)| variable.0.as_str()));
            }
            ast::Clause::Call(call) => {
                for arg in call.args.iter().flatten() {
                    collect_free(arg, bound, free);
                }
                if let Some(ast::Yield::Items { items, filter }) = &call.yields {
                    bound.extend(
                        items
                            .iter()
                            .map(|item| item.alias.as_ref().unwrap_or(&item.output).0.as_str()),
                    );
                    if let Some(filter) = filter {
                        collect_free(filter, bound, free);
                    }
                }
            }
            ast::Clause::With(with) => {
                if !collect_projection_free(&with.projection, with.filter.as_ref(), bound, free) {
                    break;
                }
            }
            ast::Clause::Return(projection) => {
                collect_projection_free(projection, None, bound, free);
                break;
            }
        }
    }
    bound.truncate(depth);
}

fn collect_patterns_free<'a>(
    patterns: &'a [ast::PatternPart],
    bound: &mut Vec<&'a str>,
    free: &mut Vec<&'a str>,
) {
    for part in patterns {
        collect_pattern_free(&part.element, bound, free);
    }
    for part in patterns {
        bound.extend(names_of(pattern_variables(&part.element)));
        bound.extend(names_of(part.path_variable.iter()));
    }
}

fn collect_key_free<'a>(
    key: &'a ast::PropertyName,
    bound: &mut Vec<&'a str>,
    free: &mut Vec<&'a str>,
) {
    if let ast::PropertyName::Dynamic(key) = key {
        collect_free(key, bound, free);
    }
}

fn collect_set_item_free<'a>(
    item: &'a ast::SetItem,
    bound: &mut Vec<&'a str>,
    free: &mut Vec<&'a str>,
) {
    match item {
        ast::SetItem::Property { base, key, value } => {
            collect_free(base, bound, free);
            collect_key_free(key, bound, free);
            collect_free(value, bound, free);
        }
        ast::SetItem::ReplaceProperties { variable, value }
        | ast::SetItem::MergeProperties { variable, value } => {
            collect_free_name(variable, bound, free);
            collect_free(value, bound, free);
        }
        ast::SetItem::Labels { variable, labels } => {
            collect_free_name(variable, bound, free);
            for label in labels.exprs() {
                collect_free(label, bound, free);
            }
        }
    }
}

fn collect_free_name<'a>(name: &'a ast::Name, bound: &[&'a str], free: &mut Vec<&'a str>) {
    if !bound.contains(&name.0.as_str()) {
        free.push(&name.0);
    }
}

fn collect_projection_free<'a>(
    projection: &'a ast::Projection,
    filter: Option<&'a ast::Expr>,
    bound: &mut Vec<&'a str>,
    free: &mut Vec<&'a str>,
) -> bool {
    let (items, keeps_scope) = match &projection.items {
        ast::ProjectionItems::Star(items) => (items, true),
        ast::ProjectionItems::Items(items) => (items, false),
    };
    for item in items {
        collect_free(&item.expr, bound, free);
    }
    bound.extend(
        items
            .iter()
            .filter_map(|item| match (&item.alias, &item.expr) {
                (Some(alias), _) => Some(alias.0.as_str()),
                (None, ast::Expr::Variable(name)) => Some(name.0.as_str()),
                (None, _) => None,
            }),
    );
    let rest = projection
        .order_by
        .iter()
        .map(|item| &item.expr)
        .chain(&projection.skip)
        .chain(&projection.limit)
        .chain(filter);
    for expr in rest {
        collect_free(expr, bound, free);
    }
    keeps_scope
}

fn collect_pattern_free<'a>(
    element: &'a ast::PatternElement,
    bound: &mut Vec<&'a str>,
    free: &mut Vec<&'a str>,
) {
    for name in pattern_variables(element) {
        if !bound.contains(&name.0.as_str()) {
            free.push(&name.0);
        }
    }
    let nodes = std::iter::once(&element.start.properties)
        .chain(element.steps.iter().map(|step| &step.node.properties));
    let relationships = element
        .steps
        .iter()
        .map(|step| &step.relationship.properties);
    let labels = std::iter::once(&element.start.labels)
        .chain(
            element
                .steps
                .iter()
                .flat_map(|step| [&step.relationship.labels, &step.node.labels]),
        )
        .flatten();
    for label in labels.flat_map(ast::LabelExpr::exprs) {
        collect_free(label, bound, free);
    }
    for properties in nodes.chain(relationships) {
        if let Some(ast::Properties::Map(entries)) = properties {
            for (_, value) in entries {
                collect_free(value, bound, free);
            }
        }
    }
    let filters = std::iter::once(&element.start.filter)
        .chain(
            element
                .steps
                .iter()
                .flat_map(|step| [&step.relationship.filter, &step.node.filter]),
        )
        .flatten();
    for filter in filters {
        collect_free(filter, bound, free);
    }
}
