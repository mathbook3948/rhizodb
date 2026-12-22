use std::collections::BTreeSet;
use std::sync::Arc;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::ast;
use crate::gql::ast::PropertyName;
use crate::procedure::Procedure;
use crate::procedure::Signature;
use crate::query::builtin::Builtin;
use crate::query::builtin::Search;
use crate::query::datum::Datum;
use crate::query::join;
use crate::query::plan::Batch;
use crate::query::plan::CallClause;
use crate::query::plan::CallSubquery;
use crate::query::plan::Callee;
use crate::query::plan::Clause;
use crate::query::plan::Expr;
use crate::query::plan::FilteredSearch;
use crate::query::plan::Listed;
use crate::query::plan::MergeClause;
use crate::query::plan::Pipeline;
use crate::query::plan::ReadClause;
use crate::query::plan::RemoveAction;
use crate::query::plan::SchemaAction;
use crate::query::plan::SetAction;
use crate::query::plan::Slot;
use crate::query::plan::UpdateClause;
use crate::query::reach;
use crate::query::routines;
use crate::query::seek;
use crate::query::shape::Shape;
use crate::query::shape::procedure_parameter;
use crate::query::show;

use super::Binder;
use super::Body;
use super::BoundQuery;
use super::IMPORT_ALL;
use super::IMPORT_NONE;
use super::Kind;
use super::Mode;
use super::PatternUse;
use super::Scope;
use super::Variable;
use super::clause_updates;
use super::error;
use super::expressions::is_label_predicate;
use super::expressions::kind_of;
use super::free::collect_clauses_free;
use super::free::free_variables;
use super::imported_scope;
use super::names;
use super::patterns::pattern_variables;
use super::patterns::with_element_filters;
use super::projection::reads_variables;
use super::query_updates;
use super::returns;
use super::union_parts;

const DEFAULT_BATCH_ROWS: i64 = 1000;
const DEFAULT_RETRY_SECONDS: i64 = 30;

enum Searched {
    Node,
    Relationship,
    Other,
}

fn searched_element(parts: &[ast::PatternPart], name: &str) -> Option<Searched> {
    parts.iter().find_map(|part| {
        if part
            .path_variable
            .as_ref()
            .is_some_and(|path| path.0 == name)
        {
            return Some(Searched::Other);
        }
        let element = &part.element;
        let named = |variable: &Option<ast::Name>| variable.as_ref().is_some_and(|v| v.0 == name);
        if named(&element.start.variable)
            || element.steps.iter().any(|step| named(&step.node.variable))
        {
            return Some(Searched::Node);
        }
        element
            .steps
            .iter()
            .find(|step| named(&step.relationship.variable))
            .map(|step| match step.relationship.length {
                None => Searched::Relationship,
                Some(_) => Searched::Other,
            })
    })
}

impl Binder<'_> {
    pub(super) fn single_query(
        &mut self,
        query: &ast::SingleQuery,
        mut scope: Scope,
        body: Body,
    ) -> Result<(Pipeline<Clause>, Vec<String>, bool), Error> {
        let mut clauses = Vec::new();
        let mut output = None;
        let mut result_reads_variables = false;
        let mut follows_update = false;
        let mut wrote = false;
        let last = query.clauses.len().saturating_sub(1);
        for (index, clause) in query.clauses.iter().enumerate() {
            if output.is_some() {
                return Err(error(
                    ErrorKind::InvalidClauseComposition,
                    "RETURN must be the last clause",
                ));
            }
            if let ast::Clause::Finish = clause {
                if index != last {
                    return Err(error(
                        ErrorKind::InvalidClauseComposition,
                        "FINISH must be the last clause",
                    ));
                }
                if body == Body::Expression {
                    return Err(error(
                        ErrorKind::InvalidClauseComposition,
                        "a subquery expression cannot end with FINISH",
                    ));
                }
                if index > 0 && !query.clauses.iter().any(clause_updates) {
                    clauses.push(self.clause(
                        &drained(),
                        &[],
                        false,
                        &mut scope,
                        &mut output,
                        &mut result_reads_variables,
                    )?);
                }
                continue;
            }
            if follows_update
                && matches!(
                    clause,
                    ast::Clause::Match(_)
                        | ast::Clause::Unwind(_)
                        | ast::Clause::Call(_)
                        | ast::Clause::CallSubquery(_)
                )
            {
                return Err(error(
                    ErrorKind::InvalidClauseComposition,
                    "WITH is needed between an updating clause and a reading clause",
                ));
            }
            let updates = clause_updates(clause);
            if matches!(clause, ast::Clause::CallSubquery(call) if call.batches.is_some()) {
                self.check_batches(body, wrote)?;
            } else {
                wrote |= updates;
            }
            follows_update = updates
                || (follows_update
                    && matches!(clause, ast::Clause::Filter(_) | ast::Clause::Let(_)));
            if updates && !self.updates_allowed {
                return Err(error(
                    ErrorKind::InvalidClauseComposition,
                    "a subquery cannot update the graph",
                ));
            }
            clauses.push(self.clause(
                clause,
                &query.clauses[index + 1..],
                body == Body::Query && query.clauses.len() == 1,
                &mut scope,
                &mut output,
                &mut result_reads_variables,
            )?);
            let ends_without_return = index == last && output.is_none() && body != Body::Expression;
            if ends_without_return
                && !updates
                && matches!(
                    clause,
                    ast::Clause::Match(_)
                        | ast::Clause::With(_)
                        | ast::Clause::Unwind(_)
                        | ast::Clause::Call(_)
                        | ast::Clause::Show(_)
                        | ast::Clause::CallSubquery(_)
                        | ast::Clause::Filter(_)
                        | ast::Clause::Let(_)
                )
            {
                return Err(error(
                    ErrorKind::InvalidClauseComposition,
                    "a query cannot end with a reading clause",
                ));
            }
        }
        for at in 1..clauses.len() {
            if let [
                Clause::Read(ReadClause::Match(found)),
                Clause::Read(ReadClause::Project(projection)),
            ] = &mut clauses[at - 1..=at]
            {
                reach::projected(found, projection);
            }
        }
        let (output, columns) = output.unwrap_or_default();
        Ok((
            Pipeline { clauses, output },
            columns,
            result_reads_variables,
        ))
    }

    fn clause(
        &mut self,
        clause: &ast::Clause,
        later: &[ast::Clause],
        standalone: bool,
        scope: &mut Scope,
        output: &mut Option<(Vec<Slot>, Vec<String>)>,
        reads: &mut bool,
    ) -> Result<Clause, Error> {
        match clause {
            ast::Clause::Match(found) => self.read_match(found, scope),
            ast::Clause::Unwind(unwind) => self.unwind_clause(unwind, scope),
            ast::Clause::Call(call) => self.call_clause(call, scope, standalone, output, reads),
            ast::Clause::Filter(condition) => self.filter_clause(condition, scope),
            ast::Clause::Let(bindings) => self.let_clause(bindings, scope),
            ast::Clause::CallSubquery(call) => {
                let batch = match &call.batches {
                    Some(batches) => Some(self.batch(batches)?),
                    None => None,
                };
                let mut clause = self.bound_call(
                    call.optional,
                    call.imports.as_ref(),
                    &call.body,
                    scope,
                    None,
                    batch,
                )?;
                if let Some(name) = call
                    .batches
                    .as_ref()
                    .and_then(|batches| batches.status.as_ref())
                    && let Clause::Update(UpdateClause::CallSubquery(call)) = &mut clause
                    && let Some(batch) = &mut call.batch
                {
                    batch.status = Some(self.status_variable(name, batch.on_error, scope)?);
                }
                Ok(clause)
            }
            ast::Clause::Foreach(call) => {
                if let ast::Query::Single(body) = &call.body
                    && let Some(ast::Clause::Unwind(unwind)) = body.clauses.first()
                {
                    self.expect_shape(&unwind.expr, scope, &[Shape::List]);
                }
                self.bound_call(
                    call.optional,
                    call.imports.as_ref(),
                    &call.body,
                    scope,
                    None,
                    None,
                )
            }
            ast::Clause::With(with) => self.with_clause(with, scope),
            ast::Clause::Return(returned) => self.return_clause(returned, scope, output, reads),
            ast::Clause::Insert(parts) => self.insert_clause(parts, scope),
            ast::Clause::Merge(merge) => self.merge_clause(merge, scope),
            ast::Clause::Set(items) => self.set_clause(items, scope),
            ast::Clause::Remove(items) => self.remove_clause(items, scope),
            ast::Clause::Delete(delete) => self.delete_clause(delete, later, scope),
            ast::Clause::Schema(schema) => self.schema_clause(schema, scope),
            ast::Clause::Show(show) => self.show_clause(show, scope, standalone, output, reads),
            ast::Clause::Finish => unreachable!("the query loop takes FINISH"),
        }
    }

    #[inline(never)]
    fn read_match(&mut self, found: &ast::Match, scope: &mut Scope) -> Result<Clause, Error> {
        match &found.search {
            Some(search) => self.searched_match(found, search, scope),
            None => Ok(Clause::Read(self.match_clause(found, scope)?)),
        }
    }

    #[inline(never)]
    fn searched_match(
        &mut self,
        found: &ast::Match,
        search: &ast::Search,
        scope: &mut Scope,
    ) -> Result<Clause, Error> {
        let name = &search.variable.0;
        if scope.get(name).is_some() {
            return Err(error(
                ErrorKind::VariableAlreadyBound,
                format!("variable `{name}` that SEARCH binds is already bound"),
            ));
        }
        let (searched, kind) = match searched_element(&found.patterns, name) {
            Some(Searched::Node) => (Search::VectorNodes, Kind::Node),
            Some(Searched::Relationship) => (Search::VectorRelationships, Kind::Relationship),
            Some(Searched::Other) => {
                return Err(error(
                    ErrorKind::VariableTypeConflict,
                    format!(
                        "SEARCH binds a node or a single relationship, and `{name}` is neither"
                    ),
                ));
            }
            None => {
                return Err(error(
                    ErrorKind::UndefinedVariable,
                    format!("variable `{name}` that SEARCH binds is not in its pattern"),
                ));
            }
        };
        let later = found
            .patterns
            .iter()
            .flat_map(|part| pattern_variables(&part.element).chain(&part.path_variable))
            .map(|variable| variable.0.as_str())
            .chain(search.score.iter().map(|score| score.0.as_str()))
            .filter(|variable| variable != name && scope.get(variable).is_none())
            .collect::<Vec<_>>();
        if let Some(read) = [&search.query, &search.limit]
            .into_iter()
            .chain(&search.filter)
            .flat_map(free_variables)
            .find(|read| later.contains(read))
        {
            return Err(error(
                ErrorKind::UndefinedVariable,
                format!(
                    "SEARCH runs before its MATCH binds `{read}`, so it reads only the variables bound before it and the one it binds"
                ),
            ));
        }
        let signature = searched.signature();
        let mut args = vec![Expr::Constant(Datum::string(search.index.0.clone()))];
        for (arg, (_, accepts)) in [&search.query, &search.limit]
            .into_iter()
            .zip(&signature.parameters[1..])
        {
            args.push(self.expr(arg, scope, &mut Mode::Plain)?);
            self.expect_shape(arg, scope, procedure_parameter(*accepts));
        }
        let score: Vec<&str> = search.score.iter().map(|score| score.0.as_str()).collect();
        let filter = with_element_filters(&found.patterns, found.filter.as_ref(), scope, &score)?;
        let slot = self.slot();
        let mut searching = scope.clone();
        searching.insert(name, slot, kind);
        let callee = match &search.filter {
            Some(filter) => Callee::Filtered(Box::new(FilteredSearch {
                search: searched,
                slot,
                filter: self.filter(filter, &searching, &mut Mode::Plain)?,
            })),
            None => Callee::Builtin(Builtin::Search(searched)),
        };
        *scope = searching;
        let bound = self.match_patterns(&found.patterns, scope)?;
        let mut outputs = bound.introduced.clone();
        outputs.push(slot);
        let mut yields = vec![(0, slot)];
        if let Some(score) = &search.score {
            if scope.get(&score.0).is_some() {
                return Err(error(
                    ErrorKind::VariableAlreadyBound,
                    format!("variable `{}` is already bound", score.0),
                ));
            }
            let score_slot = self.slot();
            scope.insert(&score.0, score_slot, Kind::Value);
            outputs.push(score_slot);
            yields.push((1, score_slot));
        }
        let matched = self.matched(false, bound, filter.as_ref(), scope)?;
        let call = CallClause {
            callee,
            args,
            yields,
            filter: None,
        };
        Ok(Clause::Read(ReadClause::CallSubquery(Box::new(
            CallSubquery {
                optional: found.optional,
                table: false,
                combine: ast::UnionKind::All,
                branches: vec![Pipeline {
                    clauses: vec![ReadClause::Call(Box::new(call)), matched],
                    output: outputs.clone(),
                }],
                outputs,
                batch: None,
                conditions: None,
            },
        ))))
    }

    #[inline(never)]
    fn set_clause(&mut self, items: &[ast::SetItem], scope: &mut Scope) -> Result<Clause, Error> {
        Ok(Clause::Update(UpdateClause::Set(
            self.set_items(items, scope)?,
        )))
    }

    #[inline(never)]
    fn call_clause(
        &mut self,
        call: &ast::Call,
        scope: &mut Scope,
        standalone: bool,
        output: &mut Option<(Vec<Slot>, Vec<String>)>,
        reads: &mut bool,
    ) -> Result<Clause, Error> {
        let (bound, columns) = self.call(call, scope, standalone)?;
        if standalone {
            *reads = true;
            let slots = bound.yields.iter().map(|(_, slot)| *slot).collect();
            *output = Some((slots, columns));
        }
        Ok(Clause::Read(ReadClause::Call(Box::new(bound))))
    }

    #[inline(never)]
    fn return_clause(
        &mut self,
        returned: &ast::Projection,
        scope: &Scope,
        output: &mut Option<(Vec<Slot>, Vec<String>)>,
        reads: &mut bool,
    ) -> Result<Clause, Error> {
        let reads_before = self.parameter_reads;
        let (projection, _, columns) = self.projection(returned, scope, false, None)?;
        *reads = reads_variables(returned, scope) || self.parameter_reads > reads_before;
        *output = Some((projection.outputs.clone(), columns));
        Ok(Clause::Read(ReadClause::Project(Box::new(projection))))
    }

    #[inline(never)]
    fn schema_clause(&mut self, schema: &ast::Schema, scope: &mut Scope) -> Result<Clause, Error> {
        let name = |binder: &mut Self, name: &ast::Expr| {
            binder.expect_shape(name, scope, &[Shape::String]);
            binder.expr(name, scope, &mut Mode::Plain)
        };
        let action = match schema {
            ast::Schema::Create(create) => SchemaAction::Create {
                name: name(self, &create.name)?,
                if_not_exists: create.if_not_exists,
                kind: create.kind,
                relationship: create.relationship,
                target: create.target.0.clone(),
                properties: create
                    .properties
                    .iter()
                    .map(|name| name.0.clone())
                    .collect(),
                options: match &create.options {
                    Some(options) => {
                        self.expect_shape(options, scope, &[Shape::Map]);
                        Some(self.expr(options, scope, &mut Mode::Plain)?)
                    }
                    None => None,
                },
            },
            ast::Schema::Drop {
                name: dropped,
                constraint,
                if_exists,
            } => SchemaAction::Drop {
                name: name(self, dropped)?,
                constraint: *constraint,
                if_exists: *if_exists,
            },
        };
        Ok(Clause::Update(UpdateClause::Schema(Box::new(action))))
    }

    #[inline(never)]
    fn delete_clause(
        &mut self,
        delete: &ast::Delete,
        later: &[ast::Clause],
        scope: &Scope,
    ) -> Result<Clause, Error> {
        let mut targets = Vec::new();
        for target in &delete.targets {
            if is_label_predicate(target) {
                return Err(error(
                    ErrorKind::InvalidDelete,
                    "DELETE takes an element, not a label expression",
                ));
            }
            self.expect_shape(
                target,
                scope,
                &[Shape::Node, Shape::Relationship, Shape::Path, Shape::List],
            );
            let bound = self.expr(target, scope, &mut Mode::Plain)?;
            if let ast::Expr::Variable(name) = target
                && self.lookup(&name.0, scope)?.kind == Kind::Value
            {
                return Err(error(
                    ErrorKind::InvalidArgumentType,
                    "DELETE takes a node, relationship, or path",
                ));
            }
            targets.push(bound);
        }
        let mut later_reads = Vec::new();
        collect_clauses_free(later, &mut Vec::new(), &mut later_reads);
        Ok(Clause::Update(UpdateClause::Delete {
            retain: later_reads.iter().any(|name| scope.get(name).is_some()),
            detach: delete.detach,
            targets,
        }))
    }

    #[inline(never)]
    fn unwind_clause(&mut self, unwind: &ast::Unwind, scope: &mut Scope) -> Result<Clause, Error> {
        let expr = self.expr(&unwind.expr, scope, &mut Mode::Plain)?;
        let name = &unwind.variable.0;
        if scope.get(name).is_some() {
            return Err(error(
                ErrorKind::VariableAlreadyBound,
                format!("variable `{name}` is already bound"),
            ));
        }
        let slot = self.slot();
        scope.insert(name, slot, Kind::Unknown);
        Ok(Clause::Read(ReadClause::Unwind { expr, slot }))
    }

    #[inline(never)]
    fn filter_clause(&mut self, condition: &ast::Expr, scope: &Scope) -> Result<Clause, Error> {
        let condition = self.filter(condition, scope, &mut Mode::Plain)?;
        Ok(Clause::Read(ReadClause::Filter(condition)))
    }

    #[inline(never)]
    fn let_clause(
        &mut self,
        bindings: &[(ast::Name, ast::Expr)],
        scope: &mut Scope,
    ) -> Result<Clause, Error> {
        let mut bound = Vec::new();
        let mut names: Vec<(&str, Slot, Kind)> = Vec::new();
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for (variable, value) in bindings {
            let expr = self.expr(value, scope, &mut Mode::Plain)?;
            let name = variable.0.as_str();
            if scope.get(name).is_some() || !seen.insert(name) {
                return Err(error(
                    ErrorKind::VariableAlreadyBound,
                    format!("variable `{name}` is already bound"),
                ));
            }
            let slot = self.slot();
            names.push((name, slot, kind_of(value, scope)));
            bound.push((expr, slot));
        }
        for (name, slot, kind) in names {
            scope.insert(name, slot, kind);
        }
        Ok(Clause::Read(ReadClause::Let(bound)))
    }

    pub(super) fn query_parts(
        &mut self,
        query: &ast::Query,
        imports: Option<&ast::Imports>,
        outer: &Scope,
        body: Body,
    ) -> Result<BoundQuery, Error> {
        if let ast::Query::Next(blocks) = query {
            return self.next_chain(blocks, imports, outer);
        }
        if let ast::Query::When(when) = query {
            return self.when_parts(when, imports, outer, body);
        }
        let (singles, combine) = union_parts(query);
        self.singles(singles, combine, imports, outer, body)
    }

    fn singles(
        &mut self,
        singles: Vec<&ast::SingleQuery>,
        combine: ast::UnionKind,
        imports: Option<&ast::Imports>,
        outer: &Scope,
        body: Body,
    ) -> Result<BoundQuery, Error> {
        let mut parts = Vec::new();
        let mut columns: Option<Vec<String>> = None;
        let mut reads = false;
        for single in singles {
            let scope = imported_scope(imports, single, outer)?;
            let (pipeline, part_columns, part_reads) = self.single_query(single, scope, body)?;
            reads |= part_reads;
            if columns.as_ref().is_some_and(|first| *first != part_columns) {
                return Err(error(
                    ErrorKind::DifferentColumnsInUnion,
                    "all parts of a UNION, EXCEPT, INTERSECT, OTHERWISE, or WHEN must return the same columns",
                ));
            }
            columns = Some(part_columns);
            parts.push(pipeline);
        }
        Ok(BoundQuery {
            parts,
            combine,
            columns: columns.unwrap_or_default(),
            reads,
            conditions: None,
        })
    }

    #[inline(never)]
    fn when_parts(
        &mut self,
        when: &ast::When,
        imports: Option<&ast::Imports>,
        outer: &Scope,
        body: Body,
    ) -> Result<BoundQuery, Error> {
        let imports = imports.or(Some(&IMPORT_NONE));
        let mut bound = self.singles(
            when.queries().collect(),
            ast::UnionKind::All,
            imports,
            outer,
            body,
        )?;
        let no_clauses = ast::SingleQuery {
            clauses: Vec::new(),
        };
        let scope = imported_scope(imports, &no_clauses, outer)?;
        let conditions = when
            .branches
            .iter()
            .map(|(condition, _)| self.filter(condition, &scope, &mut Mode::Plain))
            .collect::<Result<Vec<_>, Error>>()?;
        bound.conditions = Some(conditions);
        Ok(bound)
    }

    #[inline(never)]
    fn next_chain(
        &mut self,
        blocks: &[ast::Block],
        imports: Option<&ast::Imports>,
        outer: &Scope,
    ) -> Result<BoundQuery, Error> {
        let mut scope = outer.clone();
        let mut imports = imports;
        let mut clauses = Vec::new();
        let last = blocks.len().saturating_sub(1);
        for (index, block) in blocks.iter().enumerate() {
            if index != last
                && union_parts(&block.query)
                    .0
                    .iter()
                    .any(|single| matches!(single.clauses.last(), Some(ast::Clause::Finish)))
            {
                return Err(error(
                    ErrorKind::InvalidClauseComposition,
                    "only the last statement of a NEXT chain can end with FINISH",
                ));
            }
            if let Some(names) = &block.yields {
                let mut kept = Scope::default();
                for name in names {
                    let variable = self.lookup(&name.0, &scope)?;
                    kept.insert(&name.0, variable.slot, variable.kind);
                }
                scope = kept;
            }
            if index == last
                && let ast::Query::Single(single) = &block.query
            {
                let inner = imported_scope(imports, single, &scope)?;
                let (pipeline, columns, reads) = self.single_query(single, inner, Body::Call)?;
                clauses.extend(pipeline.clauses);
                let pipeline = Pipeline {
                    clauses,
                    output: pipeline.output,
                };
                return Ok(BoundQuery {
                    parts: vec![pipeline],
                    combine: ast::UnionKind::All,
                    columns,
                    reads,
                    conditions: None,
                });
            }
            let mut columns = Vec::new();
            let clause = self.bound_call(
                false,
                imports,
                &block.query,
                &mut scope,
                Some(&mut columns),
                None,
            )?;
            let outputs = columns
                .iter()
                .filter_map(|name| scope.get(name).map(|variable| variable.slot))
                .collect();
            clauses.push(clause);
            imports = Some(&IMPORT_ALL);
            if index == last {
                let pipeline = Pipeline {
                    clauses,
                    output: outputs,
                };
                return Ok(BoundQuery {
                    parts: vec![pipeline],
                    combine: ast::UnionKind::All,
                    columns,
                    reads: true,
                    conditions: None,
                });
            }
        }
        Ok(BoundQuery {
            parts: Vec::new(),
            combine: ast::UnionKind::All,
            columns: Vec::new(),
            reads: false,
            conditions: None,
        })
    }

    fn check_batches(&self, body: Body, wrote: bool) -> Result<(), Error> {
        if body != Body::Query || !self.batches_allowed {
            return Err(error(
                ErrorKind::InvalidClauseComposition,
                "CALL { ... } IN TRANSACTIONS must be a clause of the outermost query, outside \
                 UNION, NEXT, and WHEN",
            ));
        }
        if wrote {
            return Err(error(
                ErrorKind::InvalidClauseComposition,
                "CALL { ... } IN TRANSACTIONS cannot follow an updating clause outside one",
            ));
        }
        Ok(())
    }

    fn batch(&mut self, batches: &ast::InTransactions) -> Result<Batch, Error> {
        let rows = match &batches.rows {
            Some(rows) => self.expr(rows, &Scope::default(), &mut Mode::Constant)?,
            None => Expr::Constant(Datum::Integer(DEFAULT_BATCH_ROWS)),
        };
        let concurrency = match &batches.concurrent {
            Some(Some(transactions)) => {
                Some(self.expr(transactions, &Scope::default(), &mut Mode::Constant)?)
            }
            Some(None) => Some(Expr::Constant(Datum::Integer(1))),
            None => None,
        };
        let retry = match &batches.retry {
            Some(Some(seconds)) => {
                Some(self.expr(seconds, &Scope::default(), &mut Mode::Constant)?)
            }
            Some(None) => Some(Expr::Constant(Datum::Integer(DEFAULT_RETRY_SECONDS))),
            None => None,
        };
        Ok(Batch {
            rows,
            concurrency,
            retry,
            on_error: batches.on_error,
            status: None,
        })
    }

    fn status_variable(
        &mut self,
        name: &ast::Name,
        on_error: ast::OnError,
        scope: &mut Scope,
    ) -> Result<Slot, Error> {
        if on_error == ast::OnError::Fail {
            return Err(error(
                ErrorKind::InvalidClauseComposition,
                "REPORT STATUS needs ON ERROR CONTINUE or ON ERROR BREAK",
            ));
        }
        if scope.get(&name.0).is_some() {
            return Err(error(
                ErrorKind::VariableAlreadyBound,
                format!("variable `{}` is already bound", name.0),
            ));
        }
        let slot = self.slot();
        scope.insert(&name.0, slot, Kind::Value);
        Ok(slot)
    }

    fn bound_call(
        &mut self,
        optional: bool,
        imports: Option<&ast::Imports>,
        body: &ast::Query,
        scope: &mut Scope,
        next: Option<&mut Vec<String>>,
        batch: Option<Batch>,
    ) -> Result<Clause, Error> {
        let updating = query_updates(body);
        if !updating && !returns(body) {
            return Err(error(
                ErrorKind::InvalidClauseComposition,
                "a query that does not update the graph must end with RETURN",
            ));
        }
        let bound = self.query_parts(body, imports, scope, Body::Call)?;
        self.call_outputs(optional, updating, bound, scope, next, batch)
    }

    #[inline(never)]
    pub(super) fn call_outputs(
        &mut self,
        optional: bool,
        updating: bool,
        bound: BoundQuery,
        scope: &mut Scope,
        next: Option<&mut Vec<String>>,
        batch: Option<Batch>,
    ) -> Result<Clause, Error> {
        let BoundQuery {
            parts: mut branches,
            combine,
            columns,
            conditions,
            ..
        } = bound;
        let table = next.is_some();
        if table {
            *scope = Scope::default();
        }
        let mut outputs = Vec::new();
        for name in &columns {
            if scope.get(name).is_some() {
                return Err(error(
                    ErrorKind::VariableAlreadyBound,
                    format!("variable `{name}` is already bound"),
                ));
            }
            let slot = self.slot();
            scope.insert(name, slot, Kind::Unknown);
            outputs.push(slot);
        }
        if updating || batch.is_some() {
            for clause in branches.iter_mut().flat_map(|branch| &mut branch.clauses) {
                if let Clause::Update(UpdateClause::Delete { retain, .. }) = clause {
                    *retain = true;
                }
            }
            let call = CallSubquery {
                optional,
                table,
                combine,
                branches,
                outputs,
                batch,
                conditions,
            };
            if let Some(next) = next {
                *next = columns;
            }
            return Ok(Clause::Update(UpdateClause::CallSubquery(Box::new(call))));
        }
        let branches = branches
            .into_iter()
            .map(|branch| Pipeline {
                clauses: branch
                    .clauses
                    .into_iter()
                    .filter_map(|clause| match clause {
                        Clause::Read(clause) => Some(clause),
                        Clause::Update(_) => None,
                    })
                    .collect(),
                output: branch.output,
            })
            .collect();
        let call = CallSubquery {
            optional,
            table,
            combine,
            branches,
            outputs,
            batch: None,
            conditions,
        };
        if let Some(next) = next {
            *next = columns;
        }
        Ok(Clause::Read(ReadClause::CallSubquery(Box::new(call))))
    }

    #[inline(never)]
    fn with_clause(&mut self, with: &ast::With, scope: &mut Scope) -> Result<Clause, Error> {
        let (projection, next, _) =
            self.projection(&with.projection, scope, true, with.filter.as_ref())?;
        *scope = next;
        Ok(Clause::Read(ReadClause::Project(Box::new(projection))))
    }

    #[inline(never)]
    fn insert_clause(
        &mut self,
        parts: &[ast::PatternPart],
        scope: &mut Scope,
    ) -> Result<Clause, Error> {
        let mut introduced = Vec::new();
        let mut parts_bound = Vec::new();
        for part in parts {
            parts_bound.push(self.pattern_part(
                part,
                scope,
                PatternUse::Create,
                &mut introduced,
            )?);
        }
        Ok(Clause::Update(UpdateClause::Create(parts_bound)))
    }

    #[inline(never)]
    fn merge_clause(&mut self, merge: &ast::Merge, scope: &mut Scope) -> Result<Clause, Error> {
        let mut introduced = Vec::new();
        let mut pattern =
            self.pattern_part(&merge.pattern, scope, PatternUse::Merge, &mut introduced)?;
        pattern.seeks = seek::derive(&pattern, None, &introduced);
        pattern.join = join::derive(std::slice::from_ref(&pattern), None, &introduced);
        let on_create = self.set_items(&merge.on_create, scope)?;
        let on_match = self.set_items(&merge.on_match, scope)?;
        Ok(Clause::Update(UpdateClause::Merge(Box::new(MergeClause {
            pattern,
            on_create,
            on_match,
        }))))
    }

    fn property_key(
        &mut self,
        key: &ast::PropertyName,
        scope: &Scope,
    ) -> Result<PropertyName<Expr>, Error> {
        Ok(match key {
            ast::PropertyName::Name(name) => PropertyName::Name(name.clone()),
            ast::PropertyName::Dynamic(key) => {
                self.expect_shape(key, scope, &[Shape::String]);
                PropertyName::Dynamic(self.expr(key, scope, &mut Mode::Plain)?)
            }
        })
    }

    #[inline(never)]
    fn remove_clause(&mut self, items: &[ast::RemoveItem], scope: &Scope) -> Result<Clause, Error> {
        let mut actions = Vec::new();
        for item in items {
            actions.push(match item {
                ast::RemoveItem::Property { base, key } => RemoveAction::Property {
                    target: self.expr(base, scope, &mut Mode::Plain)?,
                    key: self.property_key(key, scope)?,
                },
                ast::RemoveItem::Labels { variable, labels } => RemoveAction::Labels {
                    target: self.lookup(&variable.0, scope)?.slot,
                    labels: self.label_set(labels, scope)?,
                },
            });
        }
        Ok(Clause::Update(UpdateClause::Remove(actions)))
    }

    fn host_procedure(&mut self, name: &str) -> Result<Arc<Procedure>, Error> {
        self.calls_host = true;
        self.procedures.get(name).cloned().ok_or_else(|| {
            error(
                ErrorKind::ProcedureNotFound,
                format!("procedure `{name}` is not registered"),
            )
        })
    }

    fn call(
        &mut self,
        call: &ast::Call,
        scope: &mut Scope,
        standalone: bool,
    ) -> Result<(CallClause, Vec<String>), Error> {
        let name = names(&call.name).join(".");
        let callee = match Builtin::named(&name) {
            Some(builtin) => Callee::Builtin(builtin),
            None => Callee::Host(self.host_procedure(&name)?),
        };
        let signature = callee.signature();
        let args = match &call.args {
            Some(args) => {
                if args.len() != signature.parameters.len() {
                    return Err(error(
                        ErrorKind::InvalidNumberOfArguments,
                        format!(
                            "procedure `{name}` takes {} arguments, not {}",
                            signature.parameters.len(),
                            args.len()
                        ),
                    ));
                }
                let bound = self.exprs(args, scope, &mut Mode::Plain)?;
                for (arg, (_, accepts)) in args.iter().zip(&signature.parameters) {
                    self.expect_shape(arg, scope, procedure_parameter(*accepts));
                }
                bound
            }
            None if !standalone && !signature.parameters.is_empty() => {
                return Err(error(
                    ErrorKind::InvalidArgumentPassingMode,
                    format!("a CALL inside a query must pass the arguments of `{name}`"),
                ));
            }
            None => signature
                .parameters
                .iter()
                .map(|(parameter, _)| Ok(Expr::Parameter(self.parameter(parameter)?)))
                .collect::<Result<_, Error>>()?,
        };
        let all_outputs = || {
            signature
                .outputs
                .iter()
                .map(|output| ast::YieldItem {
                    output: ast::Name::new(output.as_str()),
                    alias: None,
                })
                .collect::<Vec<_>>()
        };
        let (items, filter) = match &call.yields {
            Some(ast::Yield::Items { items, filter }) => (items.clone(), filter.as_ref()),
            Some(ast::Yield::Star) if standalone => (all_outputs(), None),
            Some(ast::Yield::Star) => {
                return Err(error(
                    ErrorKind::InvalidClauseComposition,
                    "`YIELD *` is allowed only in a query that is a single `CALL`",
                ));
            }
            None if standalone => (all_outputs(), None),
            None => (Vec::new(), None),
        };
        let Yields {
            yields,
            columns,
            filter,
        } = self.yields(
            &format!("procedure `{name}`"),
            signature,
            &items,
            filter,
            scope,
        )?;
        Ok((
            CallClause {
                callee,
                args,
                yields,
                filter,
            },
            columns,
        ))
    }

    fn yields(
        &mut self,
        owner: &str,
        signature: &Signature,
        items: &[ast::YieldItem],
        filter: Option<&ast::Expr>,
        scope: &mut Scope,
    ) -> Result<Yields, Error> {
        let mut yields = Vec::new();
        let mut columns: Vec<String> = Vec::new();
        for item in items {
            let output = &item.output.0;
            let index = signature
                .outputs
                .iter()
                .position(|candidate| candidate == output)
                .ok_or_else(|| {
                    error(
                        ErrorKind::UnknownProcedureOutput,
                        format!("{owner} has no output `{output}`"),
                    )
                })?;
            let target = item.alias.as_ref().unwrap_or(&item.output).0.as_str();
            if scope.get(target).is_some() || columns.iter().any(|column| column == target) {
                return Err(error(
                    ErrorKind::VariableAlreadyBound,
                    format!("variable `{target}` is already bound"),
                ));
            }
            yields.push((index, self.slot()));
            columns.push(target.to_owned());
        }
        for (column, (_, slot)) in columns.iter().zip(&yields) {
            scope.insert(column, *slot, Kind::Unknown);
        }
        let filter = filter
            .map(|filter| self.filter(filter, scope, &mut Mode::Plain))
            .transpose()?;
        Ok(Yields {
            yields,
            columns,
            filter,
        })
    }

    #[inline(never)]
    fn show_clause(
        &mut self,
        show: &ast::Show,
        scope: &mut Scope,
        standalone: bool,
        output: &mut Option<(Vec<Slot>, Vec<String>)>,
        reads: &mut bool,
    ) -> Result<Clause, Error> {
        let signature = show::signature_of(show.listing);
        let items = show.listing.shown(&show.columns);
        let Yields {
            yields,
            columns,
            filter,
        } = self.yields(
            &format!("`{}`", signature.name),
            signature,
            &items,
            show.filter.as_ref(),
            scope,
        )?;
        let callee = match show.listing {
            ast::Listing::Functions(kind) => Callee::Listed(Arc::new(Listed {
                signature,
                rows: routines::function_rows(kind),
            })),
            ast::Listing::Procedures => Callee::Listed(Arc::new(Listed {
                signature,
                rows: routines::procedure_rows(self.procedures),
            })),
            listing => Callee::Builtin(Builtin::Show(listing)),
        };
        let bound = CallClause {
            callee,
            args: Vec::new(),
            yields,
            filter,
        };
        if standalone {
            *reads = true;
            let slots = bound.yields.iter().map(|(_, slot)| *slot).collect();
            *output = Some((slots, columns));
        }
        Ok(Clause::Read(ReadClause::Call(Box::new(bound))))
    }

    pub(super) fn lookup(&self, name: &str, scope: &Scope) -> Result<Variable, Error> {
        scope.get(name).ok_or_else(|| {
            error(
                ErrorKind::UndefinedVariable,
                format!("variable `{name}` is not defined"),
            )
        })
    }

    #[inline(never)]
    fn set_items(
        &mut self,
        items: &[ast::SetItem],
        scope: &Scope,
    ) -> Result<Vec<SetAction>, Error> {
        let mut actions = Vec::new();
        for item in items {
            actions.push(match item {
                ast::SetItem::Property { base, key, value } => SetAction::Property {
                    target: self.expr(base, scope, &mut Mode::Plain)?,
                    key: self.property_key(key, scope)?,
                    value: self.expr(value, scope, &mut Mode::Plain)?,
                },
                ast::SetItem::ReplaceProperties { variable, value } => SetAction::Properties {
                    target: self.lookup(&variable.0, scope)?.slot,
                    value: self.expr(value, scope, &mut Mode::Plain)?,
                    replace: true,
                },
                ast::SetItem::MergeProperties { variable, value } => SetAction::Properties {
                    target: self.lookup(&variable.0, scope)?.slot,
                    value: self.expr(value, scope, &mut Mode::Plain)?,
                    replace: false,
                },
                ast::SetItem::Labels { variable, labels } => SetAction::Labels {
                    target: self.lookup(&variable.0, scope)?.slot,
                    labels: self.label_set(labels, scope)?,
                },
            });
        }
        Ok(actions)
    }

    #[inline(never)]
    fn match_clause(&mut self, found: &ast::Match, scope: &mut Scope) -> Result<ReadClause, Error> {
        let filter = with_element_filters(&found.patterns, found.filter.as_ref(), scope, &[])?;
        let bound = self.match_patterns(&found.patterns, scope)?;
        self.matched(found.optional, bound, filter.as_ref(), scope)
    }
}

struct Yields {
    yields: Vec<(usize, Slot)>,
    columns: Vec<String>,
    filter: Option<Expr>,
}

fn drained() -> ast::Clause {
    ast::Clause::With(ast::With {
        projection: ast::Projection {
            distinct: false,
            items: ast::ProjectionItems::Items(vec![ast::ProjectionItem {
                expr: ast::Expr::CountStar,
                alias: Some(ast::Name::new(" finished")),
                span: ast::Span { start: 0, end: 0 },
            }]),
            order_by: Vec::new(),
            skip: None,
            limit: None,
        },
        filter: None,
    })
}
