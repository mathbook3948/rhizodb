use std::collections::BTreeSet;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::ast;
use crate::query::plan::Expr;
use crate::query::plan::Items;
use crate::query::plan::Projection;

use super::Binder;
use super::BoundItems;
use super::Grouping;
use super::ItemsBound;
use super::Mode;
use super::NamedItems;
use super::Projected;
use super::ProjectedOut;
use super::Scope;
use super::error;
use super::expressions::aggregate_call;
use super::expressions::children_outside_bodies;
use super::expressions::contains_aggregate;
use super::expressions::kind_of;
use super::free::free_variables;

pub(super) fn ordered_input(
    grouping: &Grouping,
    projected: &Scope,
    args: &[ast::Expr],
) -> Result<Scope, Error> {
    let mut input = grouping.input.clone();
    for name in args.iter().flat_map(free_variables) {
        let Some(variable) = projected.get(name) else {
            continue;
        };
        let source = grouping.keys.iter().find_map(|(key, slot)| match key {
            ast::Expr::Variable(source) if *slot == variable.slot => grouping.input.get(&source.0),
            _ => None,
        });
        let Some(source) = source else {
            return Err(error(
                ErrorKind::AmbiguousAggregationExpression,
                format!(
                    "an aggregate in this ORDER BY can read `{name}` only if it renames a variable"
                ),
            ));
        };
        input.insert(name, source.slot, source.kind);
    }
    Ok(input)
}

fn projected_variables<'a>(expr: &'a ast::Expr, out: &mut Vec<&'a ast::Expr>) {
    if aggregate_call(expr).is_some() {
        return;
    }
    if let ast::Expr::MapProjection(projection) = expr
        && contains_aggregate(expr)
    {
        out.push(&projection.base);
    }
    for child in children_outside_bodies(expr) {
        projected_variables(child, out);
    }
}

pub(super) fn reads_variables(projection: &ast::Projection, scope: &Scope) -> bool {
    match &projection.items {
        ast::ProjectionItems::Star(_) => true,
        ast::ProjectionItems::Items(items) => items.iter().any(|item| {
            free_variables(&item.expr)
                .iter()
                .any(|name| scope.get(name).is_some())
        }),
    }
}

pub(super) fn same_meaning(
    key: &ast::Expr,
    key_scope: &Scope,
    expr: &ast::Expr,
    scope: &Scope,
) -> bool {
    key == expr
        && free_variables(expr).iter().all(|name| {
            scope.get(name).is_none_or(|used| {
                key_scope
                    .get(name)
                    .is_some_and(|keyed| keyed.slot == used.slot)
            })
        })
}

impl Binder<'_> {
    fn column_name(&self, item: &ast::ProjectionItem) -> String {
        match &item.alias {
            Some(alias) => alias.0.clone(),
            None => self
                .source
                .get(item.span.start..item.span.end)
                .unwrap_or_default()
                .to_owned(),
        }
    }

    pub(super) fn projection(
        &mut self,
        projection: &ast::Projection,
        scope: &Scope,
        is_with: bool,
        filter: Option<&ast::Expr>,
    ) -> Result<(Projection, Scope, Vec<String>), Error> {
        let named = self.named_items(projection, scope, is_with)?;
        let mut bound = BoundItems::default();
        let mut out = (&mut bound.next, &mut bound.outputs, &mut bound.item_slots);
        let items = if named.aggregating {
            self.aggregate_items(projection, scope, &named.items, &mut out)
        } else {
            self.plain_items(projection, scope, &named.items, &mut out)
        };
        self.finish_projection(projection, scope, filter, named, bound, items?)
    }

    #[inline(never)]
    fn named_items(
        &mut self,
        projection: &ast::Projection,
        scope: &Scope,
        is_with: bool,
    ) -> Result<NamedItems, Error> {
        let mut items: Vec<(ast::Expr, String)> = Vec::new();
        let explicit = match &projection.items {
            ast::ProjectionItems::Star(extra) => {
                if !is_with && scope.variables.is_empty() {
                    return Err(error(
                        ErrorKind::NoVariablesInScope,
                        "`*` needs at least one variable in scope",
                    ));
                }
                for name in scope.variables.keys() {
                    items.push((
                        ast::Expr::Variable(ast::Name::new(name.as_str())),
                        name.clone(),
                    ));
                }
                extra
            }
            ast::ProjectionItems::Items(explicit) => explicit,
        };
        let missing_alias = is_with
            && explicit
                .iter()
                .any(|item| item.alias.is_none() && !matches!(item.expr, ast::Expr::Variable(_)));
        for item in explicit {
            items.push((item.expr.clone(), self.column_name(item)));
        }
        let mut columns: Vec<String> = Vec::new();
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut repeated = None;
        for (_, name) in &items {
            if !seen.insert(name.as_str()) {
                repeated.get_or_insert_with(|| name.clone());
            }
            columns.push(name.clone());
        }
        let aggregating = items.iter().any(|(expr, _)| contains_aggregate(expr));
        Ok(NamedItems {
            items,
            columns,
            missing_alias,
            repeated,
            aggregating,
        })
    }

    #[inline(never)]
    fn finish_projection(
        &mut self,
        projection: &ast::Projection,
        scope: &Scope,
        filter: Option<&ast::Expr>,
        named: NamedItems,
        bound: BoundItems,
        (items_bound, order_by, visible): ItemsBound,
    ) -> Result<(Projection, Scope, Vec<String>), Error> {
        if named.missing_alias {
            return Err(error(
                ErrorKind::NoExpressionAlias,
                "an expression in WITH needs an alias",
            ));
        }
        if let Some(name) = named.repeated {
            return Err(error(
                ErrorKind::ColumnNameConflict,
                format!("column `{name}` is projected twice"),
            ));
        }
        let skip = projection
            .skip
            .as_ref()
            .map(|skip| self.expr(skip, &Scope::default(), &mut Mode::Constant))
            .transpose()?;
        let limit = projection
            .limit
            .as_ref()
            .map(|limit| self.expr(limit, &Scope::default(), &mut Mode::Constant))
            .transpose()?;
        let projected = (projection.distinct && !named.aggregating).then_some(Projected {
            items: &bound.item_slots,
            scope,
        });
        let filter = filter
            .map(|filter| match projected {
                Some(projected) => self.filter(filter, &visible, &mut Mode::Projected(projected)),
                None => self.filter(filter, &visible, &mut Mode::Plain),
            })
            .transpose()?;
        Ok((
            Projection {
                items: items_bound,
                distinct: projection.distinct,
                outputs: bound.outputs,
                order_by,
                skip,
                limit,
                filter,
            },
            bound.next,
            named.columns,
        ))
    }

    #[inline(never)]
    fn aggregate_items(
        &mut self,
        projection: &ast::Projection,
        scope: &Scope,
        items: &[(ast::Expr, String)],
        out: &mut ProjectedOut<'_>,
    ) -> Result<ItemsBound, Error> {
        let (next, outputs, item_slots) = out;
        let mut grouping = Grouping {
            keys: Vec::new(),
            input: scope.clone(),
            aggregates: Vec::new(),
            ordering: false,
        };
        let mut keys = Vec::new();
        for (expr, _) in items {
            if !contains_aggregate(expr) {
                let slot = self.slot();
                keys.push((self.expr(expr, scope, &mut Mode::Plain)?, slot));
                grouping.keys.push((expr.clone(), slot));
            }
        }
        let mut projected = Vec::new();
        for (expr, _) in items {
            projected_variables(expr, &mut projected);
        }
        for base in projected {
            if !grouping
                .keys
                .iter()
                .any(|(key, _)| same_meaning(key, scope, base, scope))
            {
                let slot = self.slot();
                keys.push((self.expr(base, scope, &mut Mode::Plain)?, slot));
                grouping.keys.push((base.clone(), slot));
            }
        }
        let mut finals = Vec::new();
        let mut key_index = 0;
        for (expr, name) in items {
            let slot = if contains_aggregate(expr) {
                let slot = self.slot();
                let empty = Scope::default();
                let bound = self.expr(expr, &empty, &mut Mode::Grouped(&mut grouping))?;
                finals.push((bound, slot));
                slot
            } else {
                let slot = keys[key_index].1;
                key_index += 1;
                slot
            };
            next.insert(name, slot, kind_of(expr, scope));
            outputs.push(slot);
            item_slots.push((expr.clone(), slot));
        }
        let order_by = {
            let mut ordering = Grouping {
                keys: item_slots.clone(),
                input: scope.clone(),
                aggregates: std::mem::take(&mut grouping.aggregates),
                ordering: true,
            };
            let mut order_by = Vec::new();
            for item in &projection.order_by {
                let bound = match item_slots
                    .iter()
                    .find(|(expr, _)| same_meaning(expr, scope, &item.expr, next))
                {
                    Some((_, slot)) => Expr::Slot(*slot),
                    None => self.expr(&item.expr, next, &mut Mode::Grouped(&mut ordering))?,
                };
                order_by.push((bound, item.direction));
            }
            grouping.aggregates = ordering.aggregates;
            order_by
        };
        Ok((
            Items::Aggregate {
                keys,
                aggregates: grouping.aggregates,
                finals,
            },
            order_by,
            next.clone(),
        ))
    }

    #[inline(never)]
    fn plain_items(
        &mut self,
        projection: &ast::Projection,
        scope: &Scope,
        items: &[(ast::Expr, String)],
        out: &mut ProjectedOut<'_>,
    ) -> Result<ItemsBound, Error> {
        let (next, outputs, item_slots) = out;
        let mut plain = Vec::new();
        for (expr, name) in items {
            let slot = self.slot();
            plain.push((self.expr(expr, scope, &mut Mode::Plain)?, slot));
            next.insert(name, slot, kind_of(expr, scope));
            outputs.push(slot);
            item_slots.push((expr.clone(), slot));
        }
        let mut visible = if projection.distinct {
            Scope::default()
        } else {
            scope.clone()
        };
        for (name, variable) in &next.variables {
            visible.insert(name, variable.slot, variable.kind);
        }
        let mut order_by = Vec::new();
        for item in &projection.order_by {
            let projected = Projected {
                items: item_slots,
                scope,
            };
            let bound = self.expr(&item.expr, &visible, &mut Mode::Projected(projected))?;
            order_by.push((bound, item.direction));
        }
        Ok((Items::Plain(plain), order_by, visible))
    }
}
