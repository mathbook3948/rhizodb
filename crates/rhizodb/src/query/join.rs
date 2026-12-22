use std::cell::Cell;
use std::cell::OnceCell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::Hasher;
use std::mem::size_of;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use crate::error::Error;
use crate::gql::ast::BinaryOp;
use crate::gql::ast::ComparisonOp;
use crate::graph::Label;
use crate::graph::NodeId;
use crate::graph::PropertyKey;
use crate::graph::Token;
use crate::storage::ReadTransaction;

use super::eval::Env;
use super::eval::Row;
use super::eval::truth;
use super::keys::Probe;
use super::keys::Seed;
use super::plan::Expr;
use super::plan::Join;
use super::plan::Labels;
use super::plan::MatchClause;
use super::plan::Operand;
use super::plan::PatternPart;
use super::plan::SeekElement;
use super::plan::SeekKey;
use super::plan::SeekTest;
use super::plan::Slot;
use super::seek::fixed;
use super::seek::independent;
use super::stream::Sure;

const FEWEST_TESTS: u64 = 64;
const BUDGET_SHARE: usize = 4;
const SCANS_PER_TABLE: usize = 4;
const HASHED_STEPS: usize = 256;
const FRESH_BYTES: usize = 4 * size_of::<(u64, NodeId)>();

/// The join that finds the start nodes of the first of `parts` by the values of their
/// properties, from its property map and the conjuncts of `filter`, or `None` when no equality
/// ties one to something that differs from row to row. `parts` holds that part and the parts
/// after it, and `bound` the slots they bind.
pub(crate) fn derive(
    parts: &[PatternPart],
    filter: Option<&Expr>,
    bound: &[Slot],
) -> Option<Box<Join>> {
    let part = parts.first()?;
    let varies = |test: &SeekTest| matches!(test, SeekTest::Equal(value) if !fixed(value));
    if part.start.bound
        || part.seeks.iter().any(|seek| seek.key == SeekKey::Id)
        || !part
            .seeks
            .iter()
            .any(|seek| seek.element == SeekElement::Start && seek.tests.iter().any(varies))
        || parts.iter().any(names_labels_dynamically)
    {
        return None;
    }
    let mut split = Split {
        start: part.start.slot,
        bound,
        join: Join::default(),
    };
    for (at, part) in parts.iter().enumerate() {
        split.properties(part.start.properties.as_ref(), at == 0);
        for step in &part.steps {
            split.properties(step.node.properties.as_ref(), false);
            split.properties(step.relationship.properties.as_ref(), false);
            if let Some(group) = &step.relationship.group {
                split.properties(group.near.properties.as_ref(), false);
                split.properties(group.far.properties.as_ref(), false);
                if let Some(filter) = &group.filter {
                    split.condition(filter);
                }
            }
        }
    }
    if let Some(filter) = filter {
        split.conjunct(filter);
    }
    let join = split.join;
    join.keys
        .iter()
        .any(|(_, value)| !fixed(&join.given[*value].expr))
        .then(|| Box::new(join))
}

fn names_labels_dynamically(part: &PatternPart) -> bool {
    let dynamic = |labels: &Option<Labels>| labels.as_ref().is_some_and(Labels::is_dynamic);
    dynamic(&part.start.labels)
        || part.steps.iter().any(|step| {
            dynamic(&step.node.labels)
                || dynamic(&step.relationship.labels)
                || step
                    .relationship
                    .group
                    .as_ref()
                    .is_some_and(|group| dynamic(&group.near.labels) || dynamic(&group.far.labels))
        })
}

struct Split<'b> {
    start: Slot,
    bound: &'b [Slot],
    join: Join,
}

impl Split<'_> {
    fn operand(&mut self, expr: &Expr, condition: bool) -> Option<usize> {
        let given = independent(expr, self.bound);
        let operands = if given {
            &mut self.join.given
        } else {
            &mut self.join.varying
        };
        operands.push(Operand {
            expr: expr.clone(),
            condition,
        });
        given.then(|| operands.len() - 1)
    }

    fn properties(&mut self, properties: Option<&Expr>, start: bool) {
        let Some(properties) = properties else {
            return;
        };
        let Expr::Map(entries) = properties else {
            self.operand(properties, false);
            return;
        };
        for (at, (key, value)) in entries.iter().enumerate() {
            let last = entries[at + 1..].iter().all(|(later, _)| later != key);
            if let Some(value) = self.operand(value, false)
                && start
                && last
            {
                self.join.keys.push((key.clone(), value));
            }
        }
    }

    fn conjunct(&mut self, expr: &Expr) {
        match expr {
            Expr::Binary(BinaryOp::And, left, right) => {
                self.conjunct(left);
                self.conjunct(right);
            }
            Expr::Comparison(left, rest)
                if let [(ComparisonOp::Equal, right)] = rest.as_slice() =>
            {
                let values = (self.operand(left, false), self.operand(right, false));
                let key = match values {
                    (None, Some(value)) => self.start_key(left).map(|key| (key, value)),
                    (Some(value), None) => self.start_key(right).map(|key| (key, value)),
                    _ => None,
                };
                self.join.keys.extend(key);
            }
            _ => self.condition(expr),
        }
    }

    fn start_key(&self, expr: &Expr) -> Option<String> {
        match expr {
            Expr::Property(base, key) if matches!(**base, Expr::Slot(slot) if slot == self.start) => {
                Some(key.clone())
            }
            _ => None,
        }
    }

    fn condition(&mut self, expr: &Expr) {
        match expr {
            _ if independent(expr, self.bound) => {
                self.operand(expr, true);
            }
            Expr::Binary(BinaryOp::And | BinaryOp::Or | BinaryOp::Xor, left, right) => {
                self.condition(left);
                self.condition(right);
            }
            Expr::Not(operand) => self.condition(operand),
            Expr::Comparison(first, rest) => {
                self.operand(first, false);
                for (_, operand) in rest {
                    self.operand(operand, false);
                }
            }
            Expr::Binary(
                BinaryOp::StartsWith | BinaryOp::EndsWith | BinaryOp::Contains,
                left,
                right,
            ) => {
                self.operand(left, false);
                self.operand(right, false);
            }
            _ => {
                self.operand(expr, true);
            }
        }
    }
}

#[derive(Debug)]
struct Table {
    seed: Seed,
    starts: Vec<u32>,
    entries: Vec<(u64, NodeId)>,
}

impl Table {
    fn bucket(starts: &[u32], hash: u64) -> usize {
        (hash & (starts.len() as u64 - 2)) as usize
    }

    fn nodes(&self, hash: u64, below: usize) -> Option<Vec<NodeId>> {
        let bucket = Self::bucket(&self.starts, hash);
        let (start, end) = (self.starts[bucket], self.starts[bucket + 1]);
        let entries = &self.entries[start as usize..end as usize];
        (entries.len() < below).then(|| {
            entries
                .iter()
                .filter(|(held, _)| *held == hash)
                .map(|(_, node)| *node)
                .collect()
        })
    }
}

type Source = (Option<Token<Label>>, Vec<Token<PropertyKey>>);

/// The tables one statement built, which every thread that runs it reads. A table holds the
/// nodes of a label, or every node, that hold all of some properties, by a hash that equal
/// values share, so a lookup may also give nodes whose values differ.
#[derive(Debug, Default)]
pub(crate) struct Tables {
    held: Mutex<HeldTables>,
}

#[derive(Debug, Default)]
struct HeldTables {
    tables: Vec<(Source, Option<Arc<Table>>)>,
    bytes: usize,
}

#[derive(Clone, Debug)]
enum State {
    /// The part was searched before, each time by testing as many nodes as this.
    Tested(u64),
    /// The part never looks its start nodes up in a table.
    Refused,
    Ready(Arc<Lookup>),
}

/// How a pattern part finds its start nodes in a table, which is absent when no node holds one
/// of the properties. The operands in `checked` are evaluated only to see that none fails.
#[derive(Debug)]
pub(crate) struct Lookup {
    table: Option<Arc<Table>>,
    checked: Vec<usize>,
}

/// The joins of one statement so far. A part is first searched by testing every node, and a
/// table is built for it only once the statement tested as many nodes as the table reads, beyond
/// those that `spent` counts for earlier tables, so building one costs no more than the
/// statement already spent.
#[derive(Debug, Default)]
pub(crate) struct Joins {
    tested: Cell<u64>,
    spent: Cell<u64>,
    parts: RefCell<Vec<(Slot, State)>>,
    tables: OnceCell<Arc<Tables>>,
    fresh: RefCell<Vec<Fresh>>,
}

#[derive(Debug)]
struct Fresh {
    table: Arc<Table>,
    nodes: HashMap<u64, Vec<NodeId>>,
}

/// The joins an environment counts in: its own, or those of the clause that made it, which
/// outlive it.
#[derive(Debug)]
pub(crate) enum Counted<'a> {
    Own(Joins),
    Lent(&'a Joins),
}

impl Deref for Counted<'_> {
    type Target = Joins;

    #[inline(always)]
    fn deref(&self) -> &Joins {
        match self {
            Counted::Own(joins) => joins,
            Counted::Lent(joins) => joins,
        }
    }
}

impl Joins {
    /// The joins of a thread that helps run the statement whose tables are `tables`.
    pub(crate) fn sharing(tables: Arc<Tables>) -> Self {
        Self {
            tables: OnceCell::from(tables),
            ..Self::default()
        }
    }

    /// Whether the joins hold anything a write could leave out of date: a part that was
    /// searched, or a table.
    #[inline]
    pub(crate) fn began(&self) -> bool {
        self.tables.get().is_some() || !self.parts.borrow().is_empty()
    }

    /// Whether the one part searched so far never looks its start nodes up in a table.
    #[inline]
    pub(crate) fn refused(&self) -> bool {
        matches!(self.parts.borrow().first(), Some((_, State::Refused)))
    }

    /// Whether a table hashes the nodes by the property `key`, so a write of that property to a
    /// node leaves the table out of date.
    pub(crate) fn hashes(&self, key: Token<PropertyKey>) -> bool {
        self.tables.get().is_some_and(|tables| {
            let held = tables.held.lock().unwrap_or_else(PoisonError::into_inner);
            held.tables
                .iter()
                .any(|((_, keys), table)| table.is_some() && keys.contains(&key))
        })
    }

    /// Whether a table holds the nodes of one label, so a node that gains or loses a label
    /// may leave the table out of date.
    pub(crate) fn hashes_a_label(&self) -> bool {
        self.tables.get().is_some_and(|tables| {
            let held = tables.held.lock().unwrap_or_else(PoisonError::into_inner);
            held.tables
                .iter()
                .any(|((label, _), table)| table.is_some() && label.is_some())
        })
    }

    /// The tables of the statement.
    pub(crate) fn tables(&self) -> &Arc<Tables> {
        self.tables.get_or_init(Arc::default)
    }

    /// Counts one more node that a search tested.
    #[inline(always)]
    pub(crate) fn tested(&self) {
        self.tested.set(self.tested.get().wrapping_add(1));
    }

    /// Counts `nodes` more nodes that a scan tested on their columns, which takes a fraction of
    /// what hashing them takes.
    pub(crate) fn scanned(&self, nodes: usize) {
        let tested = (nodes / SCANS_PER_TABLE) as u64;
        self.tested.set(self.tested.get().wrapping_add(tested));
    }
}

impl<T: ReadTransaction> Env<'_, T> {
    /// How to look up the start nodes of `part`, whose search is about to begin, or `None` when
    /// the search tests every node. It gives a lookup only where the matches, their order, and
    /// any error are those of testing every node.
    #[inline]
    pub(crate) fn join(&self, part: &PatternPart) -> Result<Option<Arc<Lookup>>, Error> {
        match &part.join {
            Some(join) if self.joins.tested.get() >= FEWEST_TESTS => self.prepared(part, join),
            _ => Ok(None),
        }
    }

    /// Whether `part` never looks its start nodes up in a table, whatever the rows: it has no
    /// join, or something else already finds its start nodes.
    pub(crate) fn never_joins(&self, part: &PatternPart) -> Result<bool, Error> {
        Ok(part.join.is_none() || self.searched(part)?)
    }

    /// Whether the start nodes of `found`, a match of one pattern part, come from a lookup.
    pub(crate) fn joins(&self, found: &MatchClause) -> Result<bool, Error> {
        Ok(match found.patterns.as_slice() {
            [part] => self.join(part)?.is_some(),
            _ => false,
        })
    }

    #[inline(never)]
    fn prepared(&self, part: &PatternPart, join: &Join) -> Result<Option<Arc<Lookup>>, Error> {
        #[cfg(test)]
        if tests::tests_every_node() {
            return Ok(None);
        }
        let slot = part.start.slot;
        let mut parts = self.joins.parts.borrow_mut();
        let Some((_, state)) = parts.iter_mut().find(|(held, _)| *held == slot) else {
            drop(parts);
            let state = match self.searched(part)? {
                true => State::Refused,
                false => State::Tested(self.scanned_count(&part.start, None)?),
            };
            self.joins.parts.borrow_mut().push((slot, state));
            return Ok(None);
        };
        let count = match state {
            State::Refused => return Ok(None),
            State::Ready(lookup) => return Ok(Some(Arc::clone(lookup))),
            State::Tested(count) => *count,
        };
        let tested = self.joins.tested.get();
        let spent = self.joins.spent.get();
        if tested.wrapping_sub(spent) < count {
            return Ok(None);
        }
        drop(parts);
        let lookup = self.lookup(part, join, count)?.map(Arc::new);
        let state = match &lookup {
            Some(lookup) => {
                self.joins.spent.set(spent.wrapping_add(count));
                State::Ready(Arc::clone(lookup))
            }
            None => State::Refused,
        };
        let mut parts = self.joins.parts.borrow_mut();
        if let Some((_, held)) = parts.iter_mut().find(|(held, _)| *held == slot) {
            *held = state;
        }
        Ok(lookup)
    }

    #[cold]
    fn searched(&self, part: &PatternPart) -> Result<bool, Error> {
        Ok(
            self.morsel_of(part).is_some()
                || self.seek_served(part)?
                || self.others_served(part)?,
        )
    }

    #[cold]
    fn lookup(&self, part: &PatternPart, join: &Join, count: u64) -> Result<Option<Lookup>, Error> {
        let sure = Sure::new(self);
        let cannot_fail = |operand: &Operand| match operand.condition {
            true => sure.condition(&operand.expr, false),
            false => sure.value(&operand.expr, false),
        };
        if !join.varying.iter().all(cannot_fail) {
            return Ok(None);
        }
        let checked = (0..join.given.len())
            .filter(|at| {
                join.keys.iter().all(|(_, value)| value != at) && !cannot_fail(&join.given[*at])
            })
            .collect();
        let Some(label) = self.scanned_label(&part.start, None)? else {
            return Ok(None);
        };
        let mut keys = Vec::with_capacity(join.keys.len());
        for (key, _) in &join.keys {
            match self.property_key(key)? {
                Some(key) => keys.push(key),
                None => {
                    return Ok(Some(Lookup {
                        table: None,
                        checked,
                    }));
                }
            }
        }
        Ok(self.table((label, keys), count)?.map(|table| Lookup {
            table: Some(table),
            checked,
        }))
    }

    fn table(&self, source: Source, count: u64) -> Result<Option<Arc<Table>>, Error> {
        let mut held = self
            .joins
            .tables()
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((_, table)) = held.tables.iter().find(|(held, _)| *held == source) {
            return Ok(table.clone());
        }
        let nodes = usize::try_from(count).unwrap_or(usize::MAX);
        let entries = nodes.saturating_mul(size_of::<(u64, NodeId)>());
        let starts = nodes.saturating_mul(2 * size_of::<u32>());
        let bytes = entries.saturating_add(starts);
        let share = self.limits.query_bytes / BUDGET_SHARE;
        let table = if u32::try_from(nodes).is_ok()
            && held.bytes.saturating_add(bytes).saturating_add(entries) <= share
        {
            held.bytes += bytes;
            Some(Arc::new(self.hashed(&source, nodes)?))
        } else {
            None
        };
        held.tables.push((source, table.clone()));
        Ok(table)
    }

    fn hashed(&self, (label, keys): &Source, nodes: usize) -> Result<Table, Error> {
        #[cfg(test)]
        tests::built();
        let seed = Seed::default();
        let tokens: Vec<Option<Token<PropertyKey>>> = keys.iter().copied().map(Some).collect();
        let mut found: Vec<(u64, NodeId)> = Vec::with_capacity(nodes);
        self.tx.visit_node_groups(0, *label, |_, ids| {
            let Some(first) = ids.first() else {
                return Ok(true);
            };
            let group = self.tx.scan_group(*first, &tokens)?;
            for chunk in ids.chunks(HASHED_STEPS) {
                if self.stops(u32::try_from(chunk.len()).unwrap_or(u32::MAX)) {
                    return self.stopped();
                }
                'nodes: for id in chunk {
                    let mut hasher = seed.hasher();
                    for column in 0..tokens.len() {
                        let Some(cell) = group.cell(*id, column)? else {
                            continue 'nodes;
                        };
                        Probe::of_cell(cell)?.hash(&mut hasher);
                    }
                    found.push((hasher.finish(), *id));
                }
            }
            Ok::<_, Error>(true)
        })?;
        let mut starts = vec![0u32; found.len().next_power_of_two() + 1];
        for entry in self.walk(&found) {
            let bucket = Table::bucket(&starts, entry?.0);
            starts[bucket + 1] += 1;
        }
        let mut next = Vec::with_capacity(starts.len());
        let mut total = 0;
        for start in self.walk(&mut starts) {
            let start = start?;
            total += *start;
            *start = total;
            next.push(total);
        }
        let mut entries = vec![(0, NodeId(0)); found.len()];
        for entry in self.walk(&found) {
            let entry = entry?;
            let at = &mut next[Table::bucket(&starts, entry.0)];
            entries[*at as usize] = *entry;
            *at += 1;
        }
        Ok(Table {
            seed,
            starts,
            entries,
        })
    }

    /// The nodes that `lookup` finds for `row`, in ascending ID order: every start node of
    /// `part` that may match, each still to be tested in full. `None` when something the match
    /// evaluates fails on `row`, so testing every node raises the error where it would have, or
    /// when there may be `below` nodes or more.
    pub(crate) fn joined_nodes(
        &self,
        part: &PatternPart,
        lookup: &Lookup,
        row: &Row,
        below: usize,
    ) -> Option<Vec<NodeId>> {
        let join = part.join.as_ref()?;
        for at in &lookup.checked {
            let operand = &join.given[*at];
            let value = self.eval(&operand.expr, row).ok()?;
            if operand.condition {
                truth(&value).ok()?;
            }
        }
        let mut hasher = lookup.table.as_ref().map(|table| table.seed.hasher());
        let mut null = false;
        for (_, value) in &join.keys {
            let value = self.eval(&join.given[*value].expr, row).ok()?;
            null |= value.is_null();
            if let Some(hasher) = &mut hasher {
                Probe::from(&value).hash(hasher);
            }
        }
        #[cfg(test)]
        tests::looked_up();
        match (&lookup.table, hasher) {
            (Some(table), Some(hasher)) if !null => {
                let hash = hasher.finish();
                let mut nodes = table.nodes(hash, below)?;
                let fresh = self.joins.fresh.borrow();
                if let Some(fresh) = fresh.iter().find(|fresh| Arc::ptr_eq(&fresh.table, table))
                    && let Some(created) = fresh.nodes.get(&hash)
                {
                    if nodes.len().saturating_add(created.len()) >= below {
                        return None;
                    }
                    nodes.extend_from_slice(created);
                }
                Some(nodes)
            }
            _ => Some(Vec::new()),
        }
    }

    /// Adds the node `id`, which the statement just created with `labels`, to each table that
    /// would have held it had it been built now, so the lookups that follow find the node. Says
    /// `false` when the joins cannot be kept in step with the node and must be begun again:
    /// a lookup had no table because no node held one of its properties, or the tables with
    /// the node pass their share of the memory a query may hold.
    pub(crate) fn joins_created(&self, id: NodeId, labels: &[Token<Label>]) -> Result<bool, Error> {
        let absent = |(_, state): &(Slot, State)| matches!(state, State::Ready(lookup) if lookup.table.is_none());
        if self.joins.parts.borrow().iter().any(absent) {
            return Ok(false);
        }
        let Some(tables) = self.joins.tables.get() else {
            return Ok(true);
        };
        let mut held = tables.held.lock().unwrap_or_else(PoisonError::into_inner);
        let share = self.limits.query_bytes / BUDGET_SHARE;
        let mut added = 0usize;
        for ((label, keys), table) in &held.tables {
            let Some(table) = table else {
                continue;
            };
            if label.is_some_and(|label| !labels.contains(&label)) {
                continue;
            }
            let tokens: Vec<Option<Token<PropertyKey>>> = keys.iter().copied().map(Some).collect();
            let group = self.tx.scan_group(id, &tokens)?;
            let mut hasher = table.seed.hasher();
            let mut holds_all = true;
            for column in 0..tokens.len() {
                match group.cell(id, column)? {
                    Some(cell) => Probe::of_cell(cell)?.hash(&mut hasher),
                    None => {
                        holds_all = false;
                        break;
                    }
                }
            }
            if !holds_all {
                continue;
            }
            let mut fresh = self.joins.fresh.borrow_mut();
            let at = match fresh
                .iter()
                .position(|fresh| Arc::ptr_eq(&fresh.table, table))
            {
                Some(at) => at,
                None => {
                    fresh.push(Fresh {
                        table: Arc::clone(table),
                        nodes: HashMap::new(),
                    });
                    fresh.len() - 1
                }
            };
            fresh[at].nodes.entry(hasher.finish()).or_default().push(id);
            added = added.saturating_add(FRESH_BYTES);
        }
        held.bytes = held.bytes.saturating_add(added);
        Ok(held.bytes <= share)
    }
}

#[cfg(test)]
#[path = "join.test.rs"]
mod tests;
