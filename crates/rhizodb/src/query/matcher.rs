use std::borrow::Cow;
use std::cell::RefCell;
use std::convert::Infallible;
use std::sync::Arc;

use crate::error::Error;
use crate::gql::ast::Direction;
use crate::gql::ast::LabelExpr;
use crate::gql::ast::LabelQuantifier;
use crate::graph;
use crate::graph::Adjacent;
use crate::graph::FoundAdjacent;
use crate::graph::Label;
use crate::graph::NodeId;
use crate::graph::PropertyKey;
use crate::graph::RelationshipId;
use crate::graph::RelationshipRecord;
use crate::graph::Token;
use crate::storage::ReadTransaction;
use crate::value::PropertyValue;

use super::compare::equals;
use super::datum::Datum;
use super::eval::Env;
use super::eval::Row;
use super::eval::label_names;
use super::eval::set;
use super::eval::type_error;
use super::plan::Expr;
use super::plan::Labels;
use super::plan::MatchClause;
use super::plan::NodePattern;
use super::plan::PatternPart;
use super::plan::PatternQuery;
use super::plan::RelationshipPattern;
use super::plan::Slot;
use super::seek::Sought;
use super::seek::fixed;

pub(crate) use search::Matches;

mod search;

/// Receives each complete match. Returning `false` stops the search.
pub(crate) type Emit<'a> = dyn FnMut(&Row) -> Result<bool, Error> + 'a;

/// Matches that share everything but the relationship and the node of their last hop: `row`
/// with each of `adjacents` put in turn in the `relationship` and `node` slots.
#[derive(Clone, Copy)]
pub(crate) struct LastHops<'a> {
    row: &'a Row,
    relationship: Slot,
    node: Slot,
    adjacents: &'a [Adjacent],
}

fn complete(row: &mut Row, (relationship, node): (Slot, Slot), adjacent: &Adjacent) {
    set(
        row,
        relationship,
        Datum::Relationship(adjacent.relationship),
    );
    set(row, node, Datum::Node(adjacent.other));
}

/// A [`Sink`] that takes every match, each run of [`LastHops`] at once, and passes each to
/// `each` in a row it reuses.
pub(crate) struct EachMatch<F> {
    row: Row,
    each: F,
}

impl<F: FnMut(&Row) -> Result<(), Error>> EachMatch<F> {
    /// Passes every match to `each`.
    pub(crate) fn new(each: F) -> Self {
        Self {
            row: Row::new(),
            each,
        }
    }
}

impl<F: FnMut(&Row) -> Result<(), Error>> Sink for EachMatch<F> {
    fn row(&mut self, row: &Row) -> Result<bool, Error> {
        (self.each)(row)?;
        Ok(true)
    }

    fn whole(&mut self) -> Option<&mut dyn WholeHops> {
        Some(self)
    }
}

impl<F: FnMut(&Row) -> Result<(), Error>> WholeHops for EachMatch<F> {
    fn take(&mut self, hops: LastHops<'_>) -> Result<(), Error> {
        self.row.clone_from(hops.row);
        for adjacent in hops.adjacents {
            complete(&mut self.row, (hops.relationship, hops.node), adjacent);
            (self.each)(&self.row)?;
        }
        Ok(())
    }
}

/// Receives the matches of a search one at a time, and may take the matches of a last hop
/// all at once.
pub(crate) trait Sink {
    /// Takes one complete match, and says whether to go on.
    fn row(&mut self, row: &Row) -> Result<bool, Error>;

    /// What takes every match of a last hop at once, which the search then tests whole, or
    /// none when the matches come one at a time and each is tested only once it is reached.
    fn whole(&mut self) -> Option<&mut dyn WholeHops> {
        None
    }
}

/// Takes every match of a last hop at once.
pub(crate) trait WholeHops {
    /// Takes the matches of `hops`.
    fn take(&mut self, hops: LastHops<'_>) -> Result<(), Error>;
}

impl<F: FnMut(&Row) -> Result<bool, Error> + ?Sized> Sink for F {
    fn row(&mut self, row: &Row) -> Result<bool, Error> {
        self(row)
    }
}

type ExpectedProperties = Vec<(Option<Token<PropertyKey>>, Datum)>;

const FEW_ENTRIES: usize = 8;

#[derive(Default)]
struct Fixed<'s>(RefCell<Vec<(&'s Expr, ExpectedProperties)>>);

fn row_free(expr: &Expr) -> bool {
    match expr {
        Expr::Constant(_) | Expr::Parameter(_) => true,
        Expr::List(items) => items.iter().all(row_free),
        Expr::Map(entries) => entries.iter().all(|(_, value)| row_free(value)),
        _ => false,
    }
}

/// How a hop of one relationship pattern reads the relationships at a node.
#[derive(Clone, Copy, Debug)]
pub(crate) enum HopRead {
    /// The relationships on one side, of one type or of every type.
    Stored(graph::Direction, Option<Token<graph::RelationshipType>>),
    /// The relationships on one side, each tested against the pattern's type names.
    Tested(graph::Direction),
    /// None, since the pattern is undirected or names a type no relationship has.
    Nothing,
}

impl HopRead {
    /// The read of the same relationships from their other ends.
    pub(crate) fn reversed(self) -> Self {
        let turned = |direction| match direction {
            graph::Direction::Outgoing => graph::Direction::Incoming,
            graph::Direction::Incoming => graph::Direction::Outgoing,
            graph::Direction::Both => graph::Direction::Both,
        };
        match self {
            Self::Stored(direction, rel_type) => Self::Stored(turned(direction), rel_type),
            Self::Tested(direction) => Self::Tested(turned(direction)),
            Self::Nothing => Self::Nothing,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Known {
    labels: bool,
    served: Option<Token<PropertyKey>>,
}

impl Known {
    const NOTHING: Self = Self {
        labels: false,
        served: None,
    };
}

/// The start nodes of a pattern part: those a lookup, a bound node, or a morsel gives, or the
/// nodes of the start's label, or every node, read one row group at a time.
#[derive(Debug)]
pub(crate) enum Candidates {
    Listed(std::vec::IntoIter<NodeId>),
    Scanned {
        label: Option<Token<Label>>,
        group: std::vec::IntoIter<NodeId>,
        next: Option<u64>,
    },
}

impl Candidates {
    fn next<T: ReadTransaction>(&mut self, env: &Env<'_, T>) -> Result<Option<NodeId>, Error> {
        match self {
            Self::Listed(ids) => Ok(ids.next()),
            Self::Scanned { label, group, next } => loop {
                if let Some(id) = group.next() {
                    return Ok(Some(id));
                }
                let Some(from) = *next else {
                    return Ok(None);
                };
                match env.tx.node_group(from, *label)? {
                    Some((at, ids)) => {
                        *group = ids.into_iter();
                        *next = at.checked_add(1);
                    }
                    None => *next = None,
                }
            },
        }
    }
}

impl<'e, T: ReadTransaction> Env<'e, T> {
    /// Passes every extension of `row` that matches all `patterns` to `sink`, until it says to
    /// stop.
    pub(crate) fn match_patterns(
        &self,
        patterns: &[PatternPart],
        row: &Row,
        sink: &mut (impl Sink + ?Sized),
    ) -> Result<(), Error> {
        self.matches(patterns, row.clone()).each(self, sink)
    }

    /// Matches a pattern predicate or comprehension from `row`, applying its filter.
    pub(crate) fn match_query(
        &self,
        query: &PatternQuery,
        row: &Row,
        emit: &mut Emit<'_>,
    ) -> Result<(), Error> {
        self.match_patterns(
            &query.patterns,
            row,
            &mut |matched: &Row| match &query.filter {
                Some(filter) if !self.predicate(filter, matched)? => Ok(true),
                _ => emit(matched),
            },
        )
    }

    fn expected_properties(&self, expected: &Expr, row: &Row) -> Result<ExpectedProperties, Error> {
        #[cfg(test)]
        tests::evaluated();
        if let Expr::Map(entries) = expected
            && entries.len() <= FEW_ENTRIES
        {
            let mut properties = ExpectedProperties::with_capacity(entries.len());
            for (at, (key, value)) in entries.iter().enumerate() {
                let value = self.eval(value, row)?;
                if entries[at + 1..].iter().all(|(later, _)| later != key) {
                    properties.push((self.property_key(key)?, value));
                }
            }
            return Ok(properties);
        }
        let entries = match self.eval(expected, row)? {
            Datum::Map(entries) => entries,
            other => {
                return Err(type_error(format!(
                    "pattern properties must be a map, not {}",
                    other.type_phrase()
                )));
            }
        };
        Arc::unwrap_or_clone(entries)
            .into_iter()
            .map(|(key, value)| Ok((self.property_key(&key)?, value)))
            .collect()
    }

    fn with_expected<'p, R>(
        &self,
        expected: &'p Expr,
        row: &Row,
        fixed: Option<&Fixed<'p>>,
        test: impl FnOnce(&ExpectedProperties) -> Result<R, Error>,
    ) -> Result<R, Error> {
        let Some(fixed) = fixed.filter(|_| row_free(expected)) else {
            return test(&self.expected_properties(expected, row)?);
        };
        let held = fixed
            .0
            .borrow()
            .iter()
            .position(|(held, _)| std::ptr::eq(*held, expected));
        let index = match held {
            Some(index) => index,
            None => {
                let properties = self.expected_properties(expected, row)?;
                let mut maps = fixed.0.borrow_mut();
                maps.push((expected, properties));
                maps.len() - 1
            }
        };
        test(&fixed.0.borrow()[index].1)
    }

    fn node_labelled(&self, id: NodeId, labels: &Labels, row: &Row) -> Result<Option<bool>, Error> {
        match labels {
            LabelExpr::Name(name) => {
                let label = self.label_token(&name.0)?;
                self.with_labels(id, |found| {
                    label.is_some_and(|label| found.binary_search(&label).is_ok())
                })
            }
            labels => self.node_labelled_by(id, labels, row),
        }
    }

    fn node_matches<'p>(
        &self,
        id: NodeId,
        pattern: &'p NodePattern,
        known: Known,
        row: &Row,
        fixed: Option<&Fixed<'p>>,
    ) -> Result<bool, Error> {
        if known.labels && pattern.properties.is_none() {
            return Ok(true);
        }
        if !known.labels {
            let labelled = match &pattern.labels {
                Some(labels) => self.node_labelled(id, labels, row)?,
                None => self.with_labels(id, |_| true)?,
            };
            if labelled != Some(true) {
                return Ok(false);
            }
        }
        let Some(expected) = &pattern.properties else {
            return Ok(true);
        };
        self.with_expected(expected, row, fixed, |expected| {
            holds(expected, known.served, |key| {
                Ok(self.node_property(id, Some(key))?.flatten())
            })
        })
    }

    fn relationship_matches<'p>(
        &self,
        id: RelationshipId,
        pattern: &'p RelationshipPattern,
        row: &Row,
        fixed: &Fixed<'p>,
    ) -> Result<bool, Error> {
        let Some(expected) = &pattern.properties else {
            return Ok(true);
        };
        self.with_expected(expected, row, Some(fixed), |expected| {
            let held = self.tx.with_relationship(id, |bytes| {
                holds(expected, None, |key| {
                    Ok(RelationshipRecord::property(bytes, key)?)
                })
            })?;
            Ok(held == Some(true))
        })
    }

    fn start_candidates<'p>(
        &self,
        part: &'p PatternPart,
        row: &Row,
    ) -> Result<(&'p PatternPart, Candidates, Known), Error> {
        if let Some(ids) = self.morsel_of(part) {
            let known = Known {
                labels: label_scan_decides(&part.start),
                served: None,
            };
            return Ok((
                part,
                Candidates::Listed(Vec::from(&*ids).into_iter()),
                known,
            ));
        }
        let (part, sought) = self.oriented(part, row)?;
        let pattern = &part.start;
        if pattern.bound {
            let nodes = match row.get(pattern.slot) {
                Some(Datum::Node(id)) => vec![*id],
                _ => Vec::new(),
            };
            return Ok((part, Candidates::Listed(nodes.into_iter()), Known::NOTHING));
        }
        let labels_known = label_scan_decides(pattern) || self.dynamic_scan_decides(pattern, row);
        if let Some(sought) = sought {
            let known = Known {
                labels: labels_known && sought.labelled,
                served: sought.served,
            };
            return Ok((part, Candidates::Listed(sought.nodes.into_iter()), known));
        }
        let known = Known {
            labels: labels_known,
            served: None,
        };
        let candidates = match self.scanned_label(pattern, Some(row))? {
            Some(label) => Candidates::Scanned {
                label,
                group: Vec::new().into_iter(),
                next: Some(0),
            },
            None => Candidates::Listed(Vec::new().into_iter()),
        };
        Ok((part, candidates, known))
    }

    /// The order to walk `part` in from `row`, and the start nodes a lookup found for it. The
    /// part begins at the leftmost of its starts that has the fewest start nodes: as many as
    /// a lookup finds, or else as many as the start's label holds. A later start's lookup
    /// stops reading index entries once it reaches the fewest found so far, and none is tried
    /// once a start has at most one node.
    pub(crate) fn oriented<'p>(
        &self,
        part: &'p PatternPart,
        row: &Row,
    ) -> Result<(&'p PatternPart, Option<Sought>), Error> {
        let sought = self.seek_start(part, row)?;
        if part.others.is_empty() {
            return Ok((part, sought));
        }
        let mut fewest = match &sought {
            Some(sought) => sought.nodes.len(),
            None => {
                usize::try_from(self.scanned_count(&part.start, Some(row))?).unwrap_or(usize::MAX)
            }
        };
        let mut chosen = (part, sought);
        for other in &part.others {
            if fewest <= 1 {
                break;
            }
            if let Some(found) = self.seek_within(&other.head, row, fewest - 1)? {
                fewest = found.nodes.len();
                chosen = (other.walk(part), Some(found));
            }
        }
        Ok(chosen)
    }

    /// Whether [`Env::oriented`] may begin `part`, whose leftmost start no lookup serves, at
    /// another of its starts.
    pub(crate) fn may_move(&self, part: &PatternPart) -> Result<bool, Error> {
        Ok(self.others_served(part)? && self.scanned_count(&part.start, None)? > 1)
    }

    /// Whether a lookup serves another start of `part`.
    pub(crate) fn others_served(&self, part: &PatternPart) -> Result<bool, Error> {
        for other in &part.others {
            if self.seek_served(&other.head)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// How many nodes [`Env::scanned_nodes`] gives, read from the node counts once per
    /// statement.
    pub(crate) fn scanned_count(
        &self,
        pattern: &NodePattern,
        row: Option<&Row>,
    ) -> Result<u64, Error> {
        let label = match self.start_label(pattern, row) {
            Some(label) => match self.label_token(&label)? {
                Some(token) => Some(token),
                None => return Ok(0),
            },
            None => None,
        };
        if let Some((_, count)) = self
            .node_counts
            .borrow()
            .iter()
            .find(|(held, _)| *held == label)
        {
            return Ok(*count);
        }
        let count = match label {
            Some(token) => self.tx.count_nodes_with_label(token)?,
            None => self.tx.count_nodes()?,
        };
        self.node_counts.borrow_mut().push((label, count));
        Ok(count)
    }

    /// The nodes a pattern starts from when no seek serves it: those of its required label, or
    /// every node, in ascending ID order.
    pub(crate) fn scanned_nodes(
        &self,
        pattern: &NodePattern,
        row: Option<&Row>,
    ) -> Result<Vec<NodeId>, Error> {
        let expected = usize::try_from(self.scanned_count(pattern, row)?).unwrap_or(0);
        Ok(match self.scanned_label(pattern, row)? {
            Some(label) => self.tx.node_ids_reserving(label, expected)?,
            None => Vec::new(),
        })
    }

    /// The label whose nodes [`Env::scanned_nodes`] gives, or none for every node, or `None`
    /// when no node carries the required label.
    pub(crate) fn scanned_label(
        &self,
        pattern: &NodePattern,
        row: Option<&Row>,
    ) -> Result<Option<Option<Token<Label>>>, Error> {
        Ok(match self.start_label(pattern, row) {
            Some(label) => self.label_token(&label)?.map(Some),
            None => Some(None),
        })
    }

    /// A label that every node `pattern` matches carries: one the pattern names, or else the
    /// first that a dynamic label among the conjuncts of its label expression gives. A dynamic
    /// label that reads the row gives one only when `row` is at hand, and one whose value is
    /// not a string or a list of strings gives none, so the test of each node raises the error
    /// where it would have.
    #[inline(always)]
    pub(crate) fn start_label<'p>(
        &self,
        pattern: &'p NodePattern,
        row: Option<&Row>,
    ) -> Option<Cow<'p, str>> {
        let labels = pattern.labels.as_ref()?;
        match labels.required() {
            Some(label) => Some(Cow::Borrowed(&label.0)),
            None => self.dynamic_start_label(labels, row),
        }
    }

    fn dynamic_scan_decides(&self, pattern: &NodePattern, row: &Row) -> bool {
        let Some(LabelExpr::Dynamic(label, LabelQuantifier::All)) = &pattern.labels else {
            return false;
        };
        !pattern.bound
            && self
                .eval(label, row)
                .is_ok_and(|value| first_label_name(&value).is_some_and(|(_, count)| count == 1))
    }

    #[cold]
    fn dynamic_start_label(&self, labels: &Labels, row: Option<&Row>) -> Option<Cow<'static, str>> {
        let dynamic = required_dynamic(labels)?;
        let empty = Row::new();
        let row = match row {
            _ if fixed(dynamic) => &empty,
            Some(row) => row,
            None => return None,
        };
        let value = self.eval(dynamic, row).ok()?;
        first_label_name(&value).map(|(name, _)| Cow::Owned(name.to_owned()))
    }

    /// Whether node `id` has what `pattern` asks for, its labels and properties read in full.
    pub(crate) fn node_fits(
        &self,
        id: NodeId,
        pattern: &NodePattern,
        row: &Row,
    ) -> Result<bool, Error> {
        self.node_matches(id, pattern, Known::NOTHING, row, None)
    }

    /// How a hop of `pattern` reads the relationships at a node.
    pub(crate) fn hop_read(&self, pattern: &RelationshipPattern) -> Result<HopRead, Error> {
        let direction = match pattern.direction {
            Direction::Outgoing | Direction::UndirectedOrOutgoing => graph::Direction::Outgoing,
            Direction::Incoming | Direction::IncomingOrUndirected => graph::Direction::Incoming,
            Direction::IncomingOrOutgoing | Direction::Any => graph::Direction::Both,
            Direction::Undirected => return Ok(HopRead::Nothing),
        };
        Ok(match &pattern.labels {
            None => HopRead::Stored(direction, None),
            Some(LabelExpr::Name(only)) => match self.rel_type_token(&only.0)? {
                Some(token) => HopRead::Stored(direction, Some(token)),
                None => HopRead::Nothing,
            },
            Some(_) => HopRead::Tested(direction),
        })
    }

    /// Appends the relationships at `node` that match `pattern`, read as `read` says, to `found`.
    /// A dynamic type of the pattern reads `row`.
    #[inline]
    pub(crate) fn hop_into(
        &self,
        node: NodeId,
        pattern: &RelationshipPattern,
        read: HopRead,
        row: &Row,
        found: &mut impl FoundAdjacent,
    ) -> Result<(), Error> {
        let direction = match read {
            HopRead::Stored(direction, rel_type) => {
                return Ok(self.tx.adjacent_into(
                    &mut self.caches.adjacency.borrow_mut(),
                    node,
                    direction,
                    rel_type,
                    found,
                )?);
            }
            HopRead::Tested(direction) => direction,
            HopRead::Nothing => return Ok(()),
        };
        let Some(labels) = &pattern.labels else {
            return Ok(());
        };
        if !labels.is_dynamic() {
            return self.typed_hop(node, direction, labels, |_| &[], found);
        }
        let typed = labels.try_map(&mut |label| {
            label_names(&self.eval(label, row)?)?
                .into_iter()
                .map(|name| self.rel_type_token(name))
                .collect::<Result<Vec<_>, Error>>()
        })?;
        self.typed_hop(node, direction, &typed, Vec::as_slice, found)
    }

    fn typed_hop<E>(
        &self,
        node: NodeId,
        direction: graph::Direction,
        labels: &LabelExpr<E>,
        named: impl Fn(&E) -> &[Option<Token<graph::RelationshipType>>],
        found: &mut impl FoundAdjacent,
    ) -> Result<(), Error> {
        let mut tokens = Vec::new();
        for name in labels.names() {
            tokens.push((name.0.as_str(), self.rel_type_token(&name.0)?));
        }
        let adjacent = self.tx.adjacent_with(
            &mut self.caches.adjacency.borrow_mut(),
            node,
            direction,
            None,
        )?;
        for adjacent in adjacent {
            let is =
                |token: &Option<Token<graph::RelationshipType>>| *token == Some(adjacent.rel_type);
            let Ok(matched) = labels.matches::<Infallible>(
                true,
                &mut |name| {
                    Ok(tokens
                        .iter()
                        .any(|(known, token)| *known == name && is(token)))
                },
                &mut |label, quantifier| {
                    let named = named(label);
                    Ok(match quantifier {
                        LabelQuantifier::All => named.iter().all(is),
                        LabelQuantifier::Any => named.iter().any(is),
                    })
                },
            );
            if matched {
                found.adjacent(adjacent);
            }
        }
        Ok(())
    }
}

fn holds<E>(
    expected: &ExpectedProperties,
    skipped: Option<Token<PropertyKey>>,
    stored: impl Fn(Token<PropertyKey>) -> Result<Option<PropertyValue>, E>,
) -> Result<bool, E> {
    for (key, value) in expected {
        if key.is_some() && *key == skipped {
            continue;
        }
        let stored = match key {
            Some(key) => stored(*key)?.map_or(Datum::Null, Datum::from),
            None => Datum::Null,
        };
        if equals(&stored, value) != Some(true) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The nodes a match clause matches one each, with nothing else to test, as in `MATCH (n)` or
/// `MATCH (n:Label)`: the slot each match binds, and the label, if any.
pub(crate) fn counted_nodes(found: &MatchClause) -> Option<(Slot, Option<&str>)> {
    let [part] = found.patterns.as_slice() else {
        return None;
    };
    let start = &part.start;
    let simple = !found.optional
        && found.filter.is_none()
        && part.path.is_none()
        && part.steps.is_empty()
        && part.seeks.is_empty()
        && !start.bound
        && start.properties.is_none();
    match &start.labels {
        _ if !simple => None,
        None => Some((start.slot, None)),
        Some(LabelExpr::Name(name)) => Some((start.slot, Some(&name.0))),
        Some(_) => None,
    }
}

fn first_label_name(value: &Datum) -> Option<(&str, usize)> {
    if let Some(text) = value.text() {
        return Some((text, 1));
    }
    let Datum::List(items) = value else {
        return None;
    };
    if !items.iter().all(|item| item.text().is_some()) {
        return None;
    }
    Some((items.first()?.text()?, items.len()))
}

fn required_dynamic(labels: &Labels) -> Option<&Expr> {
    match labels {
        LabelExpr::Dynamic(label, LabelQuantifier::All) => Some(label),
        LabelExpr::And(operands) => operands.iter().find_map(required_dynamic),
        _ => None,
    }
}

/// Whether the label a match of `pattern` starts from comes from a dynamic label that reads
/// the row, so the scan or seek it starts with differs from row to row.
pub(crate) fn labelled_by_row(pattern: &NodePattern) -> bool {
    pattern.labels.as_ref().is_some_and(|labels| {
        labels.required().is_none() && required_dynamic(labels).is_some_and(|label| !fixed(label))
    })
}

fn label_scan_decides(pattern: &NodePattern) -> bool {
    !pattern.bound && matches!(pattern.labels, Some(LabelExpr::Name(_)))
}

#[cfg(test)]
#[path = "matcher.test.rs"]
mod tests;
