use std::cell::Cell;
use std::cell::RefCell;

use crate::error::Error;
use crate::gql::ast::OnError;
use crate::gql::ast::SchemaIndex;
use crate::gql::ast::UnionKind;
use crate::graph::GraphTx;
use crate::result::QueryResult;
use crate::result::Value;
use crate::storage::ReadTransaction;
use crate::temporal::Clocks;

use super::datum::Datum;
use super::datum::Limits;
use super::eval::Env;
use super::exec::GroupRoute;
use super::exec::ReadRoute;
use super::exec::run;
use super::matcher::labelled_by_row;
use super::parallel::Parallelism;
use super::parallel::splittable;
use super::plan::Aggregate;
use super::plan::CallSubquery;
use super::plan::Clause;
use super::plan::Expr;
use super::plan::Items;
use super::plan::Labels;
use super::plan::MatchClause;
use super::plan::PatternPart;
use super::plan::Plan;
use super::plan::Program;
use super::plan::Projection;
use super::plan::ReadClause;
use super::plan::SchemaAction;
use super::plan::SeekElement;
use super::plan::SeekKey;
use super::plan::Slot;
use super::plan::UpdateClause;
use super::regex::Patterns;
use super::rows::Rows;
use super::update::Graveyard;
use super::update::WriteStep;

/// The operator of a match fed straight into the plain projection that ends its pipeline, each
/// match projected as it is found.
pub(crate) const MATCH_PROJECT: &str = "MatchProject";

/// The operator of `UNWIND`, ID lookups, and `CREATE`, read and created for every item at once.
pub(crate) const UNWIND_LOOKUP_CREATE: &str = "UnwindLookupCreate";

const COLUMNS: [&str; 3] = ["depth", "operator", "details"];

/// Describes how `plan` runs on `tx`, one row per step in the order the steps run, without
/// running it. Each step is the one the run picks, found by the functions the run calls to pick
/// it. `parallelism` is how a read-only plan may split across threads, or `None` where it runs
/// on the calling thread alone.
pub(crate) fn explain<T: ReadTransaction>(
    tx: &GraphTx<T>,
    plan: &Plan,
    parameters: &[Datum],
    now: &Clocks,
    limits: Limits,
    parallelism: Option<Parallelism>,
) -> Result<QueryResult, Error> {
    let graveyard = Graveyard::default();
    let patterns = Patterns::default();
    let lines = match plan {
        Plan::ReadOnly(program) => {
            let env = Env::new(
                tx,
                program.slot_count,
                parameters,
                now,
                &graveyard,
                &patterns,
                &program.tokens,
                limits,
            )
            .with_holds(&program.holds);
            let parallelism = parallelism.filter(|parallelism| parallelism.splits(program));
            Explainer::new(&env, parallelism).read_program(program)?
        }
        Plan::Updating(program) => {
            let env = Env::new(
                tx,
                program.slot_count,
                parameters,
                now,
                &graveyard,
                &patterns,
                &program.tokens,
                limits,
            )
            .with_holds(&program.holds);
            Explainer::new(&env, None).write_program(program)?
        }
    };
    let rows = lines
        .into_iter()
        .map(|line| {
            vec![
                Value::Integer(i64::try_from(line.depth).unwrap_or(i64::MAX)),
                Value::String(line.operator.to_owned()),
                Value::String(line.details),
            ]
        })
        .collect();
    Ok(QueryResult::new(
        COLUMNS.iter().map(|&column| column.to_owned()).collect(),
        rows,
    ))
}

struct Line {
    depth: usize,
    operator: &'static str,
    details: String,
}

struct Explainer<'e, 'a, T: ReadTransaction> {
    env: &'e Env<'a, T>,
    parallelism: Option<Parallelism>,
    lines: RefCell<Vec<Line>>,
    depth: Cell<usize>,
    one_row: Cell<bool>,
    part: Cell<Option<usize>>,
}

impl<'e, 'a, T: ReadTransaction> Explainer<'e, 'a, T> {
    fn new(env: &'e Env<'a, T>, parallelism: Option<Parallelism>) -> Self {
        Self {
            env,
            parallelism,
            lines: RefCell::new(Vec::new()),
            depth: Cell::new(0),
            one_row: Cell::new(false),
            part: Cell::new(None),
        }
    }

    fn push(&self, operator: &'static str, details: String) {
        self.lines.borrow_mut().push(Line {
            depth: self.depth.get(),
            operator,
            details,
        });
    }

    fn nested(&self, explain: impl FnOnce() -> Result<(), Error>) -> Result<(), Error> {
        self.depth.set(self.depth.get() + 1);
        let explained = explain();
        self.depth.set(self.depth.get() - 1);
        explained
    }

    fn enter_part<C>(&self, program: &Program<C>, clauses: &[C]) {
        let Some(at) = program
            .parts
            .iter()
            .position(|part| part.clauses.as_ptr() == clauses.as_ptr())
        else {
            return;
        };
        if self.part.replace(Some(at)) == Some(at) {
            return;
        }
        self.one_row.set(true);
        if program.conditions.is_some() {
            self.depth.set(0);
            self.push(
                "Part",
                format!("{} of {}, chosen by WHEN", at + 1, program.parts.len()),
            );
            self.depth.set(1);
        } else if program.parts.len() > 1 {
            self.depth.set(0);
            let combine = match program.combine {
                UnionKind::Distinct => "UNION",
                UnionKind::All => "UNION ALL",
                UnionKind::Except { all: false } => "EXCEPT",
                UnionKind::Except { all: true } => "EXCEPT ALL",
                UnionKind::Intersect { all: false } => "INTERSECT",
                UnionKind::Intersect { all: true } => "INTERSECT ALL",
                UnionKind::Otherwise => "OTHERWISE",
            };
            self.push(
                "Part",
                format!(
                    "{} of {}, combined by {combine}",
                    at + 1,
                    program.parts.len()
                ),
            );
            self.depth.set(1);
        }
    }

    fn finish(self) -> Vec<Line> {
        self.lines.into_inner()
    }

    fn read_program(self, program: &Program<ReadClause>) -> Result<Vec<Line>, Error> {
        run(
            program,
            &program.parts,
            &self.env.now.stop,
            &mut (),
            |(), clauses, rows| {
                self.enter_part(program, clauses);
                self.read_run(&clauses.iter().collect::<Vec<_>>(), rows)
            },
            |(), clauses, rows, _| {
                self.enter_part(program, clauses);
                self.finish_match(clauses, rows)
            },
            |(), _| Ok(()),
        )?;
        Ok(self.finish())
    }

    fn write_program(self, program: &Program<Clause>) -> Result<Vec<Line>, Error> {
        run(
            program,
            &program.parts,
            &self.env.now.stop,
            &mut (),
            |(), clauses, rows| {
                self.enter_part(program, clauses);
                self.write_step(clauses, rows)
            },
            |(), _, rows, _| Ok(Err(rows)),
            |(), _| Ok(()),
        )?;
        Ok(self.finish())
    }

    fn finish_match(
        &self,
        clauses: &[ReadClause],
        rows: Rows,
    ) -> Result<Result<Rows, Rows>, Error> {
        let Some((found, _)) = self.env.finished_by_match(clauses)? else {
            return Ok(Err(rows));
        };
        self.push(
            MATCH_PROJECT,
            format!(
                "{}, each match projected as it is found",
                self.match_details(found)?
            ),
        );
        Ok(Ok(Rows::new()))
    }

    fn write_step(&self, clauses: &[Clause], rows: Rows) -> Result<(Rows, usize), Error> {
        match WriteStep::of(clauses, self.env.streams()) {
            WriteStep::LookupCreate(create) => {
                self.push(
                    UNWIND_LOOKUP_CREATE,
                    format!(
                        "UNWIND, {} node ID {}, and CREATE for every item at once; the clauses \
                         run one at a time when an item is not of a form the lookups read",
                        create.lookups.len(),
                        plural(create.lookups.len(), "lookup", "lookups"),
                    ),
                );
                self.one_row.set(false);
                Ok((rows, create.applied()))
            }
            WriteStep::Reads(reads) => self.read_run(&reads, rows),
            WriteStep::Update(clause) => {
                self.update_clause(clause)?;
                self.one_row.set(false);
                Ok((rows, 1))
            }
            WriteStep::Done => Ok((rows, 0)),
        }
    }

    fn update_clause(&self, clause: &UpdateClause) -> Result<(), Error> {
        match clause {
            UpdateClause::Create(parts) => self.push(
                "Create",
                format!(
                    "{} {}",
                    parts.len(),
                    plural(parts.len(), "pattern", "patterns")
                ),
            ),
            UpdateClause::Merge(_) => self.push("Merge", String::new()),
            UpdateClause::Schema(action) => match &**action {
                SchemaAction::Create {
                    kind,
                    relationship,
                    target,
                    ..
                } => self.push(
                    "CreateIndex",
                    format!(
                        "{} index over {}",
                        match kind {
                            SchemaIndex::Property => "property",
                            SchemaIndex::Unique => "unique",
                            SchemaIndex::Keyword => "keyword",
                            SchemaIndex::Vector => "vector",
                        },
                        if *relationship {
                            format!("()-[:{target}]-()")
                        } else {
                            format!("(:{target})")
                        }
                    ),
                ),
                SchemaAction::Drop { constraint, .. } => self.push(
                    "DropIndex",
                    if *constraint { "constraint" } else { "index" }.to_owned(),
                ),
            },
            UpdateClause::Set(actions) => self.push(
                "Set",
                format!(
                    "{} {}",
                    actions.len(),
                    plural(actions.len(), "item", "items")
                ),
            ),
            UpdateClause::Remove(actions) => self.push(
                "Remove",
                format!(
                    "{} {}",
                    actions.len(),
                    plural(actions.len(), "item", "items")
                ),
            ),
            UpdateClause::Delete {
                detach, targets, ..
            } => self.push(
                if *detach { "DetachDelete" } else { "Delete" },
                format!(
                    "{} {}",
                    targets.len(),
                    plural(targets.len(), "target", "targets")
                ),
            ),
            UpdateClause::CallSubquery(call) => {
                self.push("CallSubquery", subquery_details(call));
                self.nested(|| {
                    for branch in &call.branches {
                        let mut clauses = branch.clauses.as_slice();
                        self.one_row.set(!call.table);
                        while !clauses.is_empty() {
                            let (_, applied) = self.write_step(clauses, Rows::new())?;
                            clauses = clauses.get(applied.max(1)..).unwrap_or_default();
                        }
                    }
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    fn read_run(&self, clauses: &[&ReadClause], rows: Rows) -> Result<(Rows, usize), Error> {
        self.env.read_run(clauses, rows, |clauses, streamed, rows| {
            let applied = self.read_step(clauses, streamed)?;
            self.one_row.set(false);
            Ok((rows, applied))
        })
    }

    fn read_step(&self, clauses: &[&ReadClause], streamed: Option<usize>) -> Result<usize, Error> {
        let Some(&clause) = clauses.first() else {
            return Ok(0);
        };
        let split = self.split_note(clauses, streamed);
        match self.env.read_route(clauses, streamed)? {
            ReadRoute::Groups {
                found,
                keys,
                aggregates,
                ..
            } => {
                let inputs = if self.one_row.get() { 1 } else { usize::MAX };
                let route = self.env.group_route(found, keys, aggregates, inputs)?;
                let (operator, mut details) =
                    self.group_details(found, keys, aggregates, &route)?;
                if !self.one_row.get() {
                    let alone = self.env.group_route(found, keys, aggregates, 1)?;
                    if alone.operator() != route.operator() {
                        details.push_str(&format!(
                            "; from one input row it runs as {}",
                            alone.operator()
                        ));
                    }
                }
                if let (GroupRoute::RelationshipChunks(_), Some(parallelism)) =
                    (&route, self.parallelism)
                {
                    details.push_str(&format!(
                        "; splits the chunks across threads once the graph has handed out {} \
                         relationship IDs",
                        parallelism.relationship_ids()
                    ));
                }
                if !matches!(route, GroupRoute::RelationshipChunks(_)) {
                    details.push_str(&split);
                }
                self.push(operator, details);
                Ok(2)
            }
            route @ ReadRoute::ScanProject(_) => {
                let ReadClause::Match(found) = clause else {
                    return Ok(1);
                };
                self.push(
                    route.operator(),
                    format!(
                        "{}, each kept node projected from the columns it reads{split}",
                        scan_details(found)
                    ),
                );
                Ok(2)
            }
            route @ ReadRoute::ScanMatch(_) => {
                let ReadClause::Match(found) = clause else {
                    return Ok(1);
                };
                self.push(route.operator(), format!("{}{split}", scan_details(found)));
                Ok(1)
            }
            ReadRoute::Stream(count) => {
                self.push(
                    ReadRoute::Stream(count).operator(),
                    format!("{count} clauses passing on one row at a time{split}"),
                );
                self.nested(|| {
                    for clause in &clauses[..count] {
                        self.read_clause(clause, "")?;
                    }
                    Ok(())
                })?;
                Ok(count)
            }
            route @ ReadRoute::UnwindLookups { .. } => {
                let ReadRoute::UnwindLookups { lookups, .. } = &route else {
                    return Ok(1);
                };
                self.push(
                    route.operator(),
                    format!(
                        "UNWIND and {} node ID {} for every item at once; the clauses run one \
                         at a time when an item is not of a form the lookups read",
                        lookups.len(),
                        plural(lookups.len(), "lookup", "lookups"),
                    ),
                );
                Ok(1 + lookups.len())
            }
            ReadRoute::Apply => {
                self.read_clause(clause, &split)?;
                Ok(1)
            }
        }
    }

    fn split_note(&self, clauses: &[&ReadClause], streamed: Option<usize>) -> String {
        let Some(parallelism) = self.parallelism else {
            return String::new();
        };
        let Some(splittable) = splittable(self.env, clauses, streamed) else {
            return String::new();
        };
        let from = if self.one_row.get() {
            ""
        } else {
            " from one input row"
        };
        if splittable.stops {
            format!(
                "; splits across threads{from} when node IDs reach {}",
                parallelism.start_nodes()
            )
        } else {
            format!(
                "; splits across threads{from} when it reads at least {} start nodes",
                parallelism.start_nodes()
            )
        }
    }

    fn group_details(
        &self,
        found: &MatchClause,
        keys: &[(Expr, Slot)],
        aggregates: &[(Aggregate, Slot)],
        route: &GroupRoute<'_, '_>,
    ) -> Result<(&'static str, String), Error> {
        let operator = route.operator();
        let details = match route {
            GroupRoute::CountedNodes(Some(label)) => {
                format!("the stored count of nodes labeled :{label}")
            }
            GroupRoute::CountedNodes(None) => "the stored count of all nodes".to_owned(),
            GroupRoute::RelationshipChunks(_) => format!(
                "{} folded from the stored relationship chunks, else {} when a value met could \
                 make the result depend on order",
                relationship_details(found),
                self.env
                    .scanned_group_route(found, keys, aggregates)?
                    .operator()
            ),
            GroupRoute::NodeScan(_) => format!(
                "{}, aggregated from the columns it reads",
                scan_details(found)
            ),
            GroupRoute::HopScan(_) => format!(
                "{} and one hop from each, aggregated from the columns it reads",
                scan_details(found)
            ),
            GroupRoute::EachMatch => {
                format!("{}, each match aggregated", self.match_details(found)?)
            }
        };
        Ok((operator, details))
    }

    fn read_clause(&self, clause: &ReadClause, note: &str) -> Result<(), Error> {
        match clause {
            ReadClause::Match(found) => self.push(
                if found.optional {
                    "OptionalMatch"
                } else {
                    "Match"
                },
                format!("{}{note}", self.match_details(found)?),
            ),
            ReadClause::Unwind { .. } => {
                self.push("Unwind", note.trim_start_matches("; ").to_owned())
            }
            ReadClause::Project(projection) => self.project(projection, note),
            ReadClause::Call(call) => self.push(
                "ProcedureCall",
                format!("{}{note}", call.callee.signature().name),
            ),
            ReadClause::Filter(_) => self.push("Filter", note.trim_start_matches("; ").to_owned()),
            ReadClause::Let(bindings) => self.push(
                "Let",
                format!(
                    "{} {}{note}",
                    bindings.len(),
                    plural(bindings.len(), "binding", "bindings")
                ),
            ),
            ReadClause::CallSubquery(call) => {
                self.push("CallSubquery", format!("{}{note}", subquery_details(call)));
                self.nested(|| {
                    for branch in &call.branches {
                        for clause in &branch.clauses {
                            self.read_clause(clause, "")?;
                        }
                    }
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    fn project(&self, projection: &Projection, note: &str) {
        let mut details = Vec::new();
        let operator = match &projection.items {
            Items::Plain(items) => {
                details.push(format!(
                    "{} {}",
                    items.len(),
                    plural(items.len(), "item", "items")
                ));
                "Project"
            }
            Items::Aggregate {
                keys, aggregates, ..
            } => {
                details.push(format!(
                    "{} grouping {}, {} {}",
                    keys.len(),
                    plural(keys.len(), "key", "keys"),
                    aggregates.len(),
                    plural(aggregates.len(), "aggregate", "aggregates")
                ));
                "Aggregate"
            }
        };
        if projection.distinct {
            details.push("DISTINCT".to_owned());
        }
        if !projection.order_by.is_empty() {
            details.push(format!(
                "ORDER BY {} {}",
                projection.order_by.len(),
                plural(projection.order_by.len(), "key", "keys")
            ));
        }
        if projection.skip.is_some() {
            details.push("SKIP".to_owned());
        }
        if projection.limit.is_some() {
            details.push("LIMIT".to_owned());
        }
        if projection.filter.is_some() {
            details.push("WHERE".to_owned());
        }
        self.push(operator, format!("{}{note}", details.join(", ")));
    }

    fn match_details(&self, found: &MatchClause) -> Result<String, Error> {
        let (patterns, filter, start) = match &found.by_id {
            Some(by_id) => (
                &by_id.clause.patterns,
                &by_id.clause.filter,
                Some("node by ID"),
            ),
            None => (&found.patterns, &found.filter, None),
        };
        let mut parts = Vec::with_capacity(patterns.len());
        for part in patterns {
            parts.push(self.part_details(part, start)?);
        }
        let mut details = parts.join("; ");
        if filter.is_some() {
            details.push_str(", then WHERE");
        }
        Ok(details)
    }

    fn part_details(&self, part: &PatternPart, start: Option<&str>) -> Result<String, Error> {
        let mut details = if let Some(start) = start {
            start.to_owned()
        } else if part.start.bound {
            "from a bound node".to_owned()
        } else {
            match self.env.served_seek(part)? {
                Some(seek) => match (seek.element, &seek.key) {
                    (SeekElement::Start, SeekKey::Id) => "node by ID".to_owned(),
                    (SeekElement::Start, SeekKey::Property(key)) => format!(
                        "index seek {}({key})",
                        match self.env.start_label(&part.start, None) {
                            Some(label) => format!(":{label}"),
                            None => String::new(),
                        }
                    ),
                    (SeekElement::FirstRelationship, SeekKey::Id) => {
                        "relationship by ID".to_owned()
                    }
                    (SeekElement::FirstRelationship, SeekKey::Property(key)) => format!(
                        "relationship index seek {}({key})",
                        label_text(
                            part.steps
                                .first()
                                .and_then(|step| step.relationship.labels.as_ref())
                        )
                    ),
                },
                None => match self.env.start_label(&part.start, None) {
                    Some(label) => format!("label scan :{label}"),
                    None => "all nodes scan".to_owned(),
                },
            }
        };
        if !part.start.bound && labelled_by_row(&part.start) {
            details.push_str(
                ", or the label scan or index seek of the label a dynamic label reads from each row",
            );
        }
        if !part.start.bound && self.env.others_served(part)? {
            details.push_str(
                " or another node of the pattern that a lookup serves, whichever finds fewer",
            );
        }
        let hops = part.steps.len();
        if hops > 0 {
            details.push_str(&format!(", {hops} {}", plural(hops, "hop", "hops")));
            let variable = part
                .steps
                .iter()
                .filter(|step| step.relationship.length.is_some())
                .count();
            if variable > 0 {
                details.push_str(&format!(" ({variable} of variable length)"));
            }
        }
        if part.selector.is_some() {
            details.push_str(", shortest paths");
        }
        Ok(details)
    }
}

fn subquery_details<C>(call: &CallSubquery<C>) -> String {
    let mut details = format!(
        "{} {}",
        call.branches.len(),
        plural(call.branches.len(), "branch", "branches")
    );
    if call.table {
        details.push_str(", run once on all rows");
    } else {
        details.push_str(", run from each row");
    }
    if call.optional {
        details.push_str(", OPTIONAL");
    }
    if call.conditions.is_some() {
        details.push_str(", conditional");
    }
    if let Some(batch) = &call.batch {
        details.push_str(match batch.concurrency {
            Some(_) => ", in concurrent transactions",
            None => ", in transactions",
        });
        details.push_str(match (batch.retry.is_some(), batch.on_error) {
            (false, OnError::Fail) => "",
            (false, OnError::Continue) => ", on error continue",
            (false, OnError::Break) => ", on error break",
            (true, OnError::Fail) => ", on error retry",
            (true, OnError::Continue) => ", on error retry then continue",
            (true, OnError::Break) => ", on error retry then break",
        });
        if batch.status.is_some() {
            details.push_str(", report status");
        }
    }
    details
}

fn scan_details(found: &MatchClause) -> String {
    let mut details = match found.patterns.first() {
        Some(part) => scan_text(part),
        None => String::new(),
    };
    if found.filter.is_some()
        || found
            .patterns
            .iter()
            .any(|part| part.start.properties.is_some())
    {
        details.push_str(", filtered on the columns it reads");
    }
    details
}

fn scan_text(part: &PatternPart) -> String {
    match part.start.labels.as_ref().and_then(Labels::required) {
        Some(label) => format!("label scan :{}", label.0),
        None => "all nodes scan".to_owned(),
    }
}

fn relationship_details(found: &MatchClause) -> String {
    let relationship = found
        .patterns
        .first()
        .and_then(|part| part.steps.first())
        .and_then(|step| step.relationship.labels.as_ref());
    match relationship.and_then(Labels::required) {
        Some(name) => format!("relationships of type :{}", name.0),
        None => "all relationships".to_owned(),
    }
}

fn label_text(labels: Option<&Labels>) -> String {
    match labels.and_then(Labels::required) {
        Some(name) => format!(":{}", name.0),
        None => String::new(),
    }
}

fn plural(count: usize, one: &'static str, many: &'static str) -> &'static str {
    if count == 1 { one } else { many }
}

#[cfg(test)]
pub(crate) use tests::taken;

#[cfg(test)]
#[path = "explain.test.rs"]
mod tests;
