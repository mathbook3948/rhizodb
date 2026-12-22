use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::mem::size_of;
use std::sync::Arc;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::ast::Direction;
use crate::gql::ast::LabelExpr;
use crate::gql::ast::LabelQuantifier;
use crate::gql::ast::PropertyName;
use crate::graph::AdjacencyReader;
use crate::graph::Direction as Adjacency;
use crate::graph::GraphError;
use crate::graph::GraphTx;
use crate::graph::Label;
use crate::graph::NodeDeaths;
use crate::graph::NodeId;
use crate::graph::NodeRecord;
use crate::graph::Properties;
use crate::graph::PropertyKey;
use crate::graph::RelationshipId;
use crate::graph::RelationshipRecord;
use crate::graph::RelationshipType;
use crate::graph::Token;
use crate::graph::TokenKind;
use crate::storage::WriteTransaction;
use crate::temporal::Clocks;
use crate::value::PropertyValue;

use super::budget::row_bytes;
use super::budget::rows_bytes;
use super::budget::within;
use super::datum::Datum;
use super::datum::Holder;
use super::datum::Limits;
use super::datum::PathIds;
use super::datum::check_item;
use super::datum::into_property;
use super::datum::owned;
use super::datum::to_property;
use super::eval::Caches;
use super::eval::Env;
use super::eval::Row;
use super::eval::Tokens;
use super::eval::label_names;
use super::eval::set;
use super::eval::type_error;
use super::exec::branch_rows;
use super::exec::extend_row;
use super::exec::table_rows;
use super::join::Counted;
use super::join::Joins;
use super::lookup::IdLookup;
use super::lookup::id_lookups;
use super::plan::Clause;
use super::plan::Expr;
use super::plan::Holds;
use super::plan::LabelSet;
use super::plan::MergeClause;
use super::plan::NodePattern;
use super::plan::PatternPart;
use super::plan::ReadClause;
use super::plan::RemoveAction;
use super::plan::SetAction;
use super::plan::Slot;
use super::plan::UpdateClause;
use super::regex::Patterns;
use super::rows::Rows;

/// What a query deleted. The records are kept so the query can still return them, and the
/// deleted nodes are checked for relationships left behind before each transaction of the query
/// commits.
#[derive(Default)]
pub(crate) struct Graveyard {
    pub(crate) deleted_nodes: BTreeSet<NodeId>,
    /// The nodes the current transaction deleted, which its commit checks for relationships
    /// left behind and its rollback forgets.
    pub(crate) fresh_nodes: Vec<NodeId>,
    fresh_relationships: Vec<RelationshipId>,
    pub(crate) nodes: BTreeMap<NodeId, NodeRecord>,
    pub(crate) relationships: BTreeMap<RelationshipId, RelationshipRecord>,
    /// The bytes of the records kept, which count toward what the query may hold for as long
    /// as it runs.
    pub(crate) bytes: usize,
}

impl Graveyard {
    fn bury(&mut self, node: NodeId) {
        if self.deleted_nodes.insert(node) {
            self.fresh_nodes.push(node);
        }
    }

    fn keep_node(&mut self, node: NodeId, record: NodeRecord) {
        self.bury(node);
        self.bytes = self.bytes.saturating_add(node_bytes(&record));
        if let Some(earlier) = self.nodes.insert(node, record) {
            self.bytes = self.bytes.saturating_sub(node_bytes(&earlier));
        }
    }

    fn bury_relationship(&mut self, relationship: RelationshipId, record: RelationshipRecord) {
        self.bytes = self.bytes.saturating_add(relationship_bytes(&record));
        match self.relationships.insert(relationship, record) {
            Some(earlier) => {
                self.bytes = self.bytes.saturating_sub(relationship_bytes(&earlier));
            }
            None => self.fresh_relationships.push(relationship),
        }
    }

    /// Keeps what the current transaction deleted, once it has committed.
    pub(crate) fn settle(&mut self) {
        self.fresh_nodes.clear();
        self.fresh_relationships.clear();
    }

    /// Forgets what the current transaction deleted, once it has rolled back.
    pub(crate) fn forget(&mut self) {
        for node in self.fresh_nodes.drain(..) {
            self.deleted_nodes.remove(&node);
            if let Some(record) = self.nodes.remove(&node) {
                self.bytes = self.bytes.saturating_sub(node_bytes(&record));
            }
        }
        for relationship in self.fresh_relationships.drain(..) {
            if let Some(record) = self.relationships.remove(&relationship) {
                self.bytes = self.bytes.saturating_sub(relationship_bytes(&record));
            }
        }
    }
}

fn node_bytes(record: &NodeRecord) -> usize {
    node_own_bytes(record.labels.len()).saturating_add(properties_bytes(&record.properties))
}

fn relationship_bytes(record: &RelationshipRecord) -> usize {
    relationship_own_bytes().saturating_add(properties_bytes(&record.properties))
}

fn properties_bytes(properties: &Properties) -> usize {
    properties.values().fold(0, |bytes: usize, value| {
        bytes.saturating_add(property_entry_bytes(value))
    })
}

/// The bytes the record of a node with `labels` labels takes where a query keeps it, as what
/// it deleted or in a result, besides its properties.
pub(crate) fn node_own_bytes(labels: usize) -> usize {
    size_of::<(NodeId, NodeRecord)>()
        .saturating_add(labels.saturating_mul(size_of::<Token<Label>>()))
}

/// The bytes the record of a relationship takes where a query keeps it, besides its
/// properties.
pub(crate) fn relationship_own_bytes() -> usize {
    size_of::<(RelationshipId, RelationshipRecord)>()
}

/// The bytes a property of `value` adds to the record a query keeps.
#[inline(always)]
pub(crate) fn property_entry_bytes(value: &PropertyValue) -> usize {
    size_of::<Token<PropertyKey>>().saturating_add(property_bytes(value))
}

#[inline(always)]
fn property_bytes(value: &PropertyValue) -> usize {
    size_of::<PropertyValue>().saturating_add(match value {
        PropertyValue::String(text) => text.len(),
        PropertyValue::Bytes(bytes) => bytes.len(),
        PropertyValue::Vector(vector) => vector.byte_size(),
        PropertyValue::List(items) => items_bytes(items),
        _ => 0,
    })
}

fn items_bytes(items: &[PropertyValue]) -> usize {
    items.iter().fold(0, |bytes: usize, item| {
        bytes.saturating_add(property_bytes(item))
    })
}

const RECENT_TOKENS: usize = 8;

/// How [`Writer::step`] applies the clauses at a point of a pipeline that updates.
pub(crate) enum WriteStep<'c> {
    /// `UNWIND`, the ID lookups after it, and the `CREATE` after them, read and created for
    /// every item at once. When a value met is not of a form a lookup reads, the reads run on
    /// their own.
    LookupCreate(LookupCreate<'c>),
    /// The reads up to the first update, as [`Env::read_run`] applies them.
    Reads(Vec<&'c ReadClause>),
    Update(&'c UpdateClause),
    Done,
}

impl<'c> WriteStep<'c> {
    /// The step for `clauses`, where `streams` says whether the environment reads rows one at a
    /// time, which reading the lookups for every item at once needs.
    pub(crate) fn of(clauses: &'c [Clause], streams: bool) -> Self {
        match clauses {
            [Clause::Read(ReadClause::Unwind { expr, slot }), ..] if streams => {
                let lookups = id_lookups(clauses[1..].iter().map_while(read));
                let at = lookups.len() + 1;
                match clauses.get(at) {
                    Some(Clause::Update(UpdateClause::Create(parts))) if !lookups.is_empty() => {
                        Self::LookupCreate(LookupCreate {
                            expr,
                            slot: *slot,
                            lookups,
                            parts,
                        })
                    }
                    _ => Self::Reads(reads(clauses)),
                }
            }
            [Clause::Read(_), ..] => Self::Reads(reads(clauses)),
            [Clause::Update(clause), ..] => Self::Update(clause),
            [] => Self::Done,
        }
    }
}

/// `UNWIND expr AS slot`, the ID `lookups` after it, and the `CREATE` of `parts` after them.
pub(crate) struct LookupCreate<'c> {
    pub(crate) expr: &'c Expr,
    pub(crate) slot: Slot,
    pub(crate) lookups: Vec<IdLookup<'c>>,
    pub(crate) parts: &'c [PatternPart],
}

impl LookupCreate<'_> {
    /// How many clauses it applies.
    pub(crate) fn applied(&self) -> usize {
        self.lookups.len() + 2
    }
}

const FEWEST_MERGED: usize = 2;

fn reads(clauses: &[Clause]) -> Vec<&ReadClause> {
    clauses.iter().map_while(read).collect()
}

fn read(clause: &Clause) -> Option<&ReadClause> {
    match clause {
        Clause::Read(clause) => Some(clause),
        Clause::Update(_) => None,
    }
}

/// Applies updating clauses to the rows of one query.
pub(crate) struct Writer<'a, W> {
    pub(crate) tx: &'a mut GraphTx<W>,
    pub(crate) slots: usize,
    pub(crate) parameters: &'a [Datum],
    pub(crate) now: &'a Clocks,
    pub(crate) patterns: &'a Patterns,
    pub(crate) program_tokens: &'a Tokens,
    pub(crate) graveyard: &'a mut Graveyard,
    pub(crate) limits: Limits,
    /// Per token kind tag, the tokens written so far by name, past the first few `recent` holds.
    pub(crate) tokens: [HashMap<String, u32>; 3],
    /// Per token kind tag, the first few tokens written, which are compared by name before
    /// `tokens` is hashed, since a statement writes few names over many rows.
    pub(crate) recent: [Vec<(String, u32)>; 3],
    /// Per slot, what every value it holds is known to be.
    pub(crate) holds: &'a [Holds],
    /// What the query's evaluations read and looked up so far, and the steps of work until the
    /// query next looks at whether it must stop, which its updating clauses and every
    /// environment it makes count down together.
    pub(crate) caches: Caches,
    /// The values of a map literal's entries, kept from row to row so a row allocates none.
    pub(crate) literal_values: Vec<(usize, Datum)>,
    /// What the `MERGE` being applied learned so far about finding the start nodes of its
    /// pattern in a table, kept from row to row and in step with what the clause writes. `None`
    /// outside a `MERGE`, for one of too few rows to build a table, and once the clause found
    /// that it never looks its start nodes up in one.
    pub(crate) merging: Option<Box<Joins>>,
    /// How many bytes of rows the statement holds where no environment the writer makes sees
    /// them: the rows an updating clause reads and gives while the clauses inside it run, and
    /// the rows held outside the writer's transaction. Every environment starts from this and
    /// what the graveyard keeps, so the clauses of a statement count toward one budget. A
    /// clause counts each row as it gives it, lets go of a row it reads once it has taken the
    /// row apart or given it on, and sets this back once it has given them all,
    /// since the clause after it counts the rows it reads.
    pub(crate) held: usize,
}

impl<W: WriteTransaction> Writer<'_, W> {
    /// Applies one updating clause to every row, in row order. Later rows see earlier rows' writes.
    /// The clause and each row it walks count as steps of work.
    pub(crate) fn apply(&mut self, clause: &UpdateClause, rows: Rows) -> Result<Rows, Error> {
        self.step_once()?;
        match clause {
            UpdateClause::Create(parts) => {
                let mut rows = rows;
                self.each(&mut rows, |writer, row| {
                    for part in parts {
                        writer.create(part, row, false, None)?;
                    }
                    Ok(())
                })?;
                Ok(rows)
            }
            UpdateClause::Merge(merge) => {
                let before = self.enter(&rows);
                let mut out = Rows::new();
                if rows.len() > FEWEST_MERGED && !self.env().never_joins(&merge.pattern)? {
                    self.merging = Some(Box::default());
                }
                let merged = self.each(rows, |writer, row| writer.merge(merge, row, &mut out));
                self.merging = None;
                merged?;
                self.held = before;
                Ok(out)
            }
            UpdateClause::Set(actions) => {
                self.each(&rows, |writer, row| writer.set_all(actions, row))?;
                Ok(rows)
            }
            UpdateClause::Remove(actions) => {
                self.each(&rows, |writer, row| {
                    for action in actions {
                        writer.remove(action, row)?;
                    }
                    Ok(())
                })?;
                Ok(rows)
            }
            UpdateClause::Delete {
                detach,
                targets,
                retain,
            } => {
                self.delete(*detach, *retain, targets, &rows)?;
                Ok(rows)
            }
            UpdateClause::Schema(action) => {
                self.each(&rows, |writer, row| writer.schema(action, row))?;
                Ok(rows)
            }
            UpdateClause::CallSubquery(call) if call.table => {
                let before = self.enter(&rows);
                let mut parts = Vec::new();
                for branch in &call.branches {
                    let inner = self.run(&branch.clauses, rows.clone())?;
                    let part = branch_rows(branch, inner, &self.now.stop, &self.caches.ticks.0)?;
                    self.hold_all(&part)?;
                    parts.push(part);
                }
                self.held = before;
                table_rows(
                    call,
                    parts,
                    self.slots,
                    &self.now.stop,
                    &self.caches.ticks.0,
                )
            }
            UpdateClause::CallSubquery(call) if call.outputs.is_empty() => {
                let before = self.enter(&rows);
                self.each(&rows, |writer, row| {
                    for branch in writer.env().chosen(call, row)? {
                        writer.run(&branch.clauses, Rows::one(row.clone()))?;
                    }
                    Ok(())
                })?;
                self.held = before;
                Ok(rows)
            }
            UpdateClause::CallSubquery(call) => {
                let before = self.enter(&rows);
                let mut out = Rows::new();
                self.each(rows, |writer, row| {
                    let from = out.len();
                    let given = row_bytes(&row, Holder::Row);
                    let mut parts = Vec::new();
                    let branches = writer.env().chosen(call, &row)?;
                    let held = writer.held;
                    for (at, branch) in branches.iter().enumerate() {
                        let inner = writer.run(&branch.clauses, Rows::one(row.clone()))?;
                        let part =
                            branch_rows(branch, inner, &writer.now.stop, &writer.caches.ticks.0)?;
                        if at + 1 < branches.len() {
                            writer.hold_all(&part)?;
                        }
                        parts.push(part);
                    }
                    writer.held = held;
                    extend_row(
                        call,
                        row,
                        parts,
                        &mut out,
                        &writer.now.stop,
                        &writer.caches.ticks.0,
                    )?;
                    writer.held = writer.held.saturating_sub(given);
                    writer.hold_all(&out[from..])
                })?;
                self.held = before;
                Ok(out)
            }
        }
    }

    fn charge(&mut self, bytes: usize) -> Result<(), Error> {
        self.held = self.held.saturating_add(bytes);
        self.fits()
    }

    fn fits(&self) -> Result<(), Error> {
        within(
            self.limits,
            self.held
                .saturating_add(self.graveyard.bytes)
                .saturating_add(self.now.ledger.live()),
        )
    }

    /// Counts `rows`, which the statement holds from here on, toward what it may hold.
    pub(crate) fn hold_all(&mut self, rows: &[Row]) -> Result<(), Error> {
        self.charge(rows_bytes(rows))
    }

    fn enter(&mut self, rows: &[Row]) -> usize {
        let before = self.held;
        self.held = before.saturating_add(rows_bytes(rows));
        before
    }

    #[inline(never)]
    fn step_once(&self) -> Result<(), Error> {
        self.now.stop.tick(&self.caches.ticks.0, 1)
    }

    fn each<I: IntoIterator>(
        &mut self,
        items: I,
        mut apply: impl FnMut(&mut Self, I::Item) -> Result<(), Error>,
    ) -> Result<(), Error> {
        for item in items {
            self.step_once()?;
            apply(self, item)?;
        }
        Ok(())
    }

    /// Applies the first of `clauses`, with the one after it when a read can fuse the two, and
    /// says how many it applied.
    pub(crate) fn step(&mut self, clauses: &[Clause], rows: Rows) -> Result<(Rows, usize), Error> {
        let reads = match WriteStep::of(clauses, self.env().streams()) {
            WriteStep::LookupCreate(create) => {
                if let Some(applied) = self.create_from_lookups(&create, clauses.len(), &rows)? {
                    return Ok(applied);
                }
                reads(clauses)
            }
            WriteStep::Reads(reads) => reads,
            WriteStep::Update(clause) => return Ok((self.apply(clause, rows)?, 1)),
            WriteStep::Done => return Ok((rows, 0)),
        };
        let env = self.env();
        env.read_run(&reads, rows, |clauses, streamed, rows| {
            env.read_clauses_at(clauses, streamed, rows)
        })
    }

    fn create_from_lookups(
        &mut self,
        create: &LookupCreate<'_>,
        count: usize,
        rows: &[Row],
    ) -> Result<Option<(Rows, usize)>, Error> {
        let LookupCreate {
            expr,
            slot,
            lookups,
            parts,
        } = create;
        let applied = create.applied();
        let seen = self.tx.node_deaths();
        let env = self.env();
        let _input_held_while_looking_up = env.enter(rows);
        let Some(mut found) = env.unwind_lookups(expr, *slot, lookups, rows)? else {
            return Ok(None);
        };
        #[cfg(test)]
        super::explain::taken(super::explain::UNWIND_LOOKUP_CREATE);
        let later_clauses_read_rows = count > applied;
        let before = self.enter(rows);
        let mut out = Rows::new();
        let mut row = Row::new();
        let mut source = None;
        self.each(0..found.len(), |writer, at| {
            if source != Some(found.source(at)) {
                source = Some(found.source(at));
                row.clone_from(&rows[found.source(at)]);
            }
            found.fill(at, &mut row);
            for part in *parts {
                writer.create(part, &mut row, false, Some((seen, found.nodes())))?;
            }
            if later_clauses_read_rows {
                writer.charge(row_bytes(&row, Holder::Row))?;
                out.push(row.clone());
            }
            Ok(())
        })?;
        self.held = before;
        Ok(Some((out, applied)))
    }

    pub(crate) fn run(&mut self, clauses: &[Clause], mut rows: Rows) -> Result<Rows, Error> {
        let mut clauses = clauses;
        while !clauses.is_empty() {
            let (next, applied) = self.step(clauses, rows)?;
            rows = next;
            clauses = clauses.get(applied.max(1)..).unwrap_or_default();
        }
        Ok(rows)
    }

    pub(super) fn env(&self) -> Env<'_, W> {
        let env = Env::sharing(
            &*self.tx,
            self.slots,
            self.parameters,
            self.now,
            &*self.graveyard,
            self.patterns,
            self.program_tokens,
            self.limits,
            &self.caches,
        )
        .with_holds(self.holds);
        env.held.set(self.held.saturating_add(self.graveyard.bytes));
        env
    }

    fn token<K: TokenKind>(&mut self, name: &str) -> Result<Token<K>, Error> {
        let kind = usize::from(K::TAG);
        if let Some((_, id)) = self.recent[kind].iter().find(|(held, _)| held == name) {
            return Ok(Token::new(*id));
        }
        if let Some(id) = self.tokens[kind].get(name) {
            return Ok(Token::new(*id));
        }
        let token = self.tx.intern_token::<K>(name)?;
        if self.recent[kind].len() < RECENT_TOKENS {
            self.recent[kind].push((name.to_owned(), token.id()));
        } else {
            self.tokens[kind].insert(name.to_owned(), token.id());
        }
        Ok(token)
    }

    fn eval(&self, expr: &Expr, row: &Row) -> Result<Datum, Error> {
        self.env().eval(expr, row)
    }

    fn properties(
        &mut self,
        expr: Option<&Expr>,
        row: &Row,
        merging: bool,
    ) -> Result<Properties, Error> {
        let mut properties = Properties::new();
        match expr {
            None => {}
            Some(Expr::Map(entries)) => {
                let mut values = std::mem::take(&mut self.literal_values);
                let put = self
                    .literal_values(entries, row, &mut values)
                    .and_then(|()| {
                        values.drain(..).try_for_each(|(at, value)| {
                            self.put_property(&mut properties, &entries[at].0, value, merging)
                        })
                    });
                self.literal_values = values;
                put?;
            }
            Some(expr) => {
                for (key, value) in self.map_operand(self.eval(expr, row)?)? {
                    self.put_property(&mut properties, &key, value, merging)?;
                }
            }
        }
        Ok(properties)
    }

    fn put_property(
        &mut self,
        properties: &mut Properties,
        key: &str,
        value: Datum,
        merging: bool,
    ) -> Result<(), Error> {
        match into_property(value)? {
            Some(value) => {
                properties.insert(self.token::<PropertyKey>(key)?, value);
                Ok(())
            }
            None if merging => Err(Error::new(
                ErrorKind::NullMergeProperty,
                format!("MERGE cannot use a null value for property `{key}`"),
            )),
            None => Ok(()),
        }
    }

    fn literal_values(
        &self,
        entries: &[(String, Expr)],
        row: &Row,
        values: &mut Vec<(usize, Datum)>,
    ) -> Result<(), Error> {
        values.clear();
        let env = self.env();
        for (at, (_, expr)) in entries.iter().enumerate() {
            values.push((at, env.eval(expr, row)?));
        }
        values.reverse();
        values.sort_by(|left, right| entries[left.0].0.cmp(&entries[right.0].0));
        values.dedup_by(|later, earlier| entries[later.0].0 == entries[earlier.0].0);
        for (_, value) in values.iter() {
            check_item(value)?;
        }
        Ok(())
    }

    fn map_operand(&self, value: Datum) -> Result<BTreeMap<Arc<str>, Datum>, Error> {
        let env = self.env();
        match value {
            Datum::Map(entries) => Ok(owned(entries)),
            Datum::Node(id) => env.property_map(&env.node(id)?.properties),
            Datum::Relationship(id) => env.property_map(&env.relationship(id)?.properties),
            Datum::Null => Ok(BTreeMap::new()),
            other => Err(type_error(format!(
                "expected a map of properties, got {}",
                other.type_phrase()
            ))),
        }
    }

    fn node(
        &mut self,
        pattern: &NodePattern,
        row: &mut Row,
        merging: bool,
    ) -> Result<NodeId, Error> {
        if pattern.bound {
            return match row.get(pattern.slot) {
                Some(Datum::Node(id)) => Ok(*id),
                Some(other) => Err(type_error(format!(
                    "expected a node to connect, got {}",
                    other.type_phrase()
                ))),
                None => Err(type_error("expected a node to connect")),
            };
        }
        let mut record = NodeRecord {
            properties: self.properties(pattern.properties.as_ref(), row, merging)?,
            ..NodeRecord::default()
        };
        if let Some(labels) = &pattern.labels {
            for label in labels.names() {
                record.labels.insert(self.token::<Label>(&label.0)?);
            }
            for label in labels.exprs() {
                let value = self.eval(label, row)?;
                for name in label_names(&value)? {
                    record.labels.insert(self.token::<Label>(name)?);
                }
            }
        }
        let Some(joins) = self.merging.as_deref().filter(|joins| joins.began()) else {
            let id = self.tx.create_node(record)?;
            set(row, pattern.slot, Datum::Node(id));
            return Ok(id);
        };
        let labels: Vec<Token<Label>> = record.labels.iter().copied().collect();
        let id = self.tx.create_node(record)?;
        let mut env = self.env();
        env.joins = Counted::Lent(joins);
        if !env.joins_created(id, &labels)? {
            self.merging = Some(Box::default());
        }
        set(row, pattern.slot, Datum::Node(id));
        Ok(id)
    }

    fn create(
        &mut self,
        part: &PatternPart,
        row: &mut Row,
        merging: bool,
        seen_live: Option<(NodeDeaths, &[Slot])>,
    ) -> Result<(), Error> {
        let mut current = self.node(&part.start, row, merging)?;
        let mut current_slot = part.start.slot;
        let mut trail = part.path.map(|_| PathIds {
            nodes: vec![current],
            relationships: Vec::new(),
        });
        for step in &part.steps {
            let next = self.node(&step.node, row, merging)?;
            let relationship = &step.relationship;
            let (source, target) = match relationship.direction {
                Direction::Incoming | Direction::IncomingOrUndirected => (next, current),
                Direction::Outgoing
                | Direction::UndirectedOrOutgoing
                | Direction::IncomingOrOutgoing
                | Direction::Any
                | Direction::Undirected => (current, next),
            };
            let rel_type = match &relationship.labels {
                Some(LabelExpr::Name(name)) => self.token::<RelationshipType>(&name.0)?,
                Some(LabelExpr::Dynamic(label, LabelQuantifier::All)) => {
                    let value = self.eval(label, row)?;
                    match label_names(&value)?.as_slice() {
                        [name] => self.token::<RelationshipType>(name)?,
                        names => {
                            return Err(Error::new(
                                ErrorKind::NoSingleRelationshipType,
                                format!(
                                    "a relationship to create needs exactly one type, and its \
                                     dynamic type gave {}",
                                    names.len()
                                ),
                            ));
                        }
                    }
                }
                _ => return Err(type_error("a relationship to create needs one type")),
            };
            let record = RelationshipRecord {
                rel_type,
                source,
                target,
                properties: self.properties(relationship.properties.as_ref(), row, merging)?,
            };
            let id = match seen_live {
                Some((seen, slots))
                    if slots.contains(&current_slot) && slots.contains(&step.node.slot) =>
                {
                    self.tx.create_relationship_seen_live(&record, seen)?
                }
                _ => self.tx.create_relationship(&record)?,
            };
            set(row, relationship.slot, Datum::Relationship(id));
            if let Some(trail) = &mut trail {
                trail.relationships.push(id);
                trail.nodes.push(next);
            }
            current = next;
            current_slot = step.node.slot;
        }
        if let (Some(path), Some(trail)) = (part.path, trail) {
            set(row, path, Datum::Path(trail));
        }
        Ok(())
    }

    fn merge(&mut self, merge: &MergeClause, row: Row, out: &mut Rows) -> Result<(), Error> {
        let mut matches = Vec::new();
        let given = row_bytes(&row, Holder::Row);
        let mut env = self.env();
        if let Some(joins) = &self.merging {
            env.joins = Counted::Lent(joins);
        }
        env.match_patterns(
            std::slice::from_ref(&merge.pattern),
            &row,
            &mut |found: &Row| {
                env.hold(found)?;
                matches.push(found.clone());
                Ok(true)
            },
        )?;
        self.held = env
            .held
            .get()
            .saturating_sub(self.graveyard.bytes)
            .saturating_sub(given);
        if self.merging.as_ref().is_some_and(|joins| joins.refused()) {
            self.merging = None;
        }
        if matches.is_empty() {
            let mut row = row;
            self.create(&merge.pattern, &mut row, true, None)?;
            self.set_all(&merge.on_create, &row)?;
            self.charge(row_bytes(&row, Holder::Row))?;
            out.push(row);
            return Ok(());
        }
        for found in matches {
            self.set_all(&merge.on_match, &found)?;
            out.push(found);
        }
        Ok(())
    }

    fn set_all(&mut self, actions: &[SetAction], row: &Row) -> Result<(), Error> {
        for action in actions {
            self.set(action, row)?;
        }
        Ok(())
    }

    fn set(&mut self, action: &SetAction, row: &Row) -> Result<(), Error> {
        match action {
            SetAction::Property { target, key, value } => {
                let target = self.eval(target, row)?;
                let key = self.property_key(key, row)?;
                let value = to_property(&self.eval(value, row)?)?;
                self.write_property(&target, &key, value)
            }
            SetAction::Properties {
                target,
                value,
                replace,
            } => {
                let target = row.get(*target).cloned().unwrap_or(Datum::Null);
                if target.is_null() {
                    return Ok(());
                }
                let entries = self.map_operand(self.eval(value, row)?)?;
                let mut changes = Vec::new();
                if *replace {
                    for key in self.map_operand(target.clone())?.into_keys() {
                        if !entries.contains_key(&key) {
                            changes.push((key.to_string(), None));
                        }
                    }
                }
                for (key, value) in entries {
                    changes.push((key.to_string(), to_property(&value)?));
                }
                self.write_properties(&target, changes)
            }
            SetAction::Labels { target, labels } => match row.get(*target) {
                Some(Datum::Node(id)) => {
                    let mut tokens = Vec::new();
                    for label in self.label_set(labels, row)? {
                        tokens.push(self.token::<Label>(&label)?);
                    }
                    if self
                        .merging
                        .as_ref()
                        .is_some_and(|joins| joins.hashes_a_label())
                    {
                        self.merging = Some(Box::default());
                    }
                    self.tx.add_labels(*id, &tokens)?;
                    Ok(())
                }
                Some(Datum::Null) | None => Ok(()),
                Some(other) => Err(type_error(format!(
                    "labels can only be set on a node, not {}",
                    other.type_phrase()
                ))),
            },
        }
    }

    fn label_set(&self, labels: &LabelSet, row: &Row) -> Result<Vec<String>, Error> {
        let mut names = labels.names.clone();
        for label in &labels.dynamic {
            let value = self.eval(label, row)?;
            names.extend(label_names(&value)?.into_iter().map(str::to_owned));
        }
        Ok(names)
    }

    fn property_token(
        &mut self,
        key: &str,
        writing: bool,
    ) -> Result<Option<Token<PropertyKey>>, Error> {
        match writing {
            true => Ok(Some(self.token(key)?)),
            false => self.env().property_key(key),
        }
    }

    fn live(&self, target: &Datum) -> Result<(), Error> {
        match target {
            Datum::Node(id) if self.tx.node_labels(*id)?.is_none() => {
                Err(GraphError::NodeNotFound(*id).into())
            }
            Datum::Relationship(id) if self.tx.relationship(*id)?.is_none() => {
                Err(GraphError::RelationshipNotFound(*id).into())
            }
            _ => Ok(()),
        }
    }

    fn write_property(
        &mut self,
        target: &Datum,
        key: &str,
        value: Option<PropertyValue>,
    ) -> Result<(), Error> {
        match target {
            Datum::Null => Ok(()),
            Datum::Node(id) => {
                let Some(token) = self.property_token(key, value.is_some())? else {
                    return self.live(target);
                };
                if self
                    .merging
                    .as_ref()
                    .is_some_and(|joins| joins.hashes(token))
                {
                    self.merging = Some(Box::default());
                }
                match value {
                    Some(value) => self.tx.set_node_property(*id, token, value)?,
                    None => self.tx.remove_node_property(*id, token)?,
                }
                Ok(())
            }
            Datum::Relationship(id) => {
                let Some(token) = self.property_token(key, value.is_some())? else {
                    return self.live(target);
                };
                match value {
                    Some(value) => self.tx.set_relationship_property(*id, token, value)?,
                    None => self.tx.remove_relationship_property(*id, token)?,
                }
                Ok(())
            }
            other => Err(type_error(format!(
                "properties can only be set on a node or relationship, not {}",
                other.type_phrase()
            ))),
        }
    }

    fn write_properties(
        &mut self,
        target: &Datum,
        changes: Vec<(String, Option<PropertyValue>)>,
    ) -> Result<(), Error> {
        let Datum::Relationship(id) = target else {
            if changes.is_empty() {
                return self.live(target);
            }
            for (key, value) in changes {
                self.write_property(target, &key, value)?;
            }
            return Ok(());
        };
        let mut tokens = Vec::new();
        for (key, value) in changes {
            if let Some(token) = self.property_token(&key, value.is_some())? {
                tokens.push((token, value));
            }
        }
        if tokens.is_empty() {
            return self.live(target);
        }
        self.tx.set_relationship_properties(*id, tokens)?;
        Ok(())
    }

    fn property_key<'k>(
        &self,
        key: &'k PropertyName<Expr>,
        row: &Row,
    ) -> Result<Cow<'k, str>, Error> {
        match key {
            PropertyName::Name(name) => Ok(Cow::Borrowed(&name.0)),
            PropertyName::Dynamic(key) => {
                let value = self.eval(key, row)?;
                match value.text() {
                    Some(text) => Ok(Cow::Owned(text.to_owned())),
                    None => Err(type_error(format!(
                        "a dynamic property key must be a string, not {}",
                        value.type_phrase()
                    ))),
                }
            }
        }
    }

    fn remove(&mut self, action: &RemoveAction, row: &Row) -> Result<(), Error> {
        match action {
            RemoveAction::Property { target, key } => {
                let target = self.eval(target, row)?;
                let key = self.property_key(key, row)?;
                self.write_property(&target, &key, None)
            }
            RemoveAction::Labels { target, labels } => match row.get(*target) {
                Some(Datum::Node(id)) => {
                    let mut tokens = Vec::new();
                    let names = self.label_set(labels, row)?;
                    let env = self.env();
                    for label in names {
                        if let Some(token) = env.label_token(&label)? {
                            tokens.push(token);
                        }
                    }
                    self.tx.remove_labels(*id, &tokens)?;
                    Ok(())
                }
                Some(Datum::Null) | None => Ok(()),
                Some(other) => Err(type_error(format!(
                    "labels can only be removed from a node, not {}",
                    other.type_phrase()
                ))),
            },
        }
    }

    fn delete(
        &mut self,
        detach: bool,
        retain: bool,
        targets: &[Expr],
        rows: &[Row],
    ) -> Result<(), Error> {
        let before = self.held;
        let mut nodes: Vec<NodeId> = Vec::new();
        let mut relationships: Vec<RelationshipId> = Vec::new();
        self.each(rows, |writer, row| {
            for target in targets {
                collect_targets(writer.eval(target, row)?, &mut nodes, &mut relationships)?;
            }
            Ok(())
        })?;
        self.now
            .stop
            .sort_by(&self.caches.ticks.0, &mut nodes, Ord::cmp)?;
        nodes.dedup();
        if detach {
            let mut reader = AdjacencyReader::default();
            let mut adjacent = Vec::new();
            self.each(&nodes, |writer, node| {
                if writer.tx.node_label_set(*node)?.is_some() {
                    adjacent.clear();
                    writer.tx.adjacent_into(
                        &mut reader,
                        *node,
                        Adjacency::Both,
                        None,
                        &mut adjacent,
                    )?;
                    writer.charge(adjacent.len().saturating_mul(size_of::<RelationshipId>()))?;
                    relationships.extend(adjacent.iter().map(|found| found.relationship));
                }
                Ok(())
            })?;
        }
        self.now
            .stop
            .sort_by(&self.caches.ticks.0, &mut relationships, Ord::cmp)?;
        relationships.dedup();
        self.each(relationships, |writer, relationship| {
            if !retain {
                writer.tx.remove_relationship(relationship)?;
            } else if let Some(record) = writer.tx.delete_relationship(relationship)? {
                writer.graveyard.bury_relationship(relationship, record);
                writer.fits()?;
            }
            Ok(())
        })?;
        self.held = before;
        self.each(nodes, |writer, node| {
            if !retain {
                if writer.tx.remove_node(node)? {
                    writer.graveyard.bury(node);
                }
            } else if let Some(record) = writer.tx.delete_node(node)? {
                writer.graveyard.keep_node(node, record);
                writer.fits()?;
            }
            Ok(())
        })
    }
}

fn collect_targets(
    value: Datum,
    nodes: &mut Vec<NodeId>,
    relationships: &mut Vec<RelationshipId>,
) -> Result<(), Error> {
    match value {
        Datum::Null => {}
        Datum::Node(id) => nodes.push(id),
        Datum::Relationship(id) => relationships.push(id),
        Datum::Path(path) => {
            nodes.extend(path.nodes);
            relationships.extend(path.relationships);
        }
        Datum::List(items) => {
            for item in Arc::unwrap_or_clone(items) {
                collect_targets(item, nodes, relationships)?;
            }
        }
        other => {
            return Err(type_error(format!(
                "DELETE takes a node, relationship, or path, not {}",
                other.type_phrase()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "update.test.rs"]
mod tests;
