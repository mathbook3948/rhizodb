use std::cell::RefCell;
use std::convert::Infallible;
use std::sync::Arc;

use crate::error::Error;
use crate::gql::ast::Direction;
use crate::gql::ast::LabelExpr;
use crate::gql::ast::Selector;
use crate::graph;
use crate::graph::Adjacent;
use crate::graph::Adjacents;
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
use super::datum::PathIds;
use super::eval::Env;
use super::eval::Row;
use super::eval::set;
use super::eval::type_error;
use super::plan::Expr;
use super::plan::Hops;
use super::plan::MatchClause;
use super::plan::NodePattern;
use super::plan::PatternPart;
use super::plan::PatternQuery;
use super::plan::RelationshipPattern;
use super::plan::Slot;
use super::plan::Step;
use super::seek::Sought;
use super::shortest::Shortest;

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

struct Search<'s> {
    patterns: &'s [PatternPart],
    used: Vec<RelationshipId>,
    trails: Vec<Trail<'s>>,
    fixed: Fixed<'s>,
    spare_lists: Vec<Vec<Adjacent>>,
    spare: Vec<Adjacents>,
    spare_shortest: Option<Box<Shortest>>,
    whole: bool,
}

/// A search for the extensions of a row that match a list of patterns, which gives them one at
/// a time from a stack of frames on the heap.
pub(crate) struct Matches<'s> {
    search: Search<'s>,
    row: Row,
    frames: Vec<Frame>,
    begun: bool,
}

struct Trail<'s> {
    part: &'s PatternPart,
    nodes: Vec<NodeId>,
    relationships: Vec<RelationshipId>,
    split: usize,
}

#[derive(Debug)]
enum Hop {
    Decoded { list: Vec<Adjacent>, tried: usize },
    Read(Adjacents),
}

impl Hop {
    #[inline]
    fn next(&mut self) -> Result<Option<Adjacent>, Error> {
        match self {
            Self::Decoded { list, tried } => {
                let next = list.get(*tried).copied();
                *tried += usize::from(next.is_some());
                Ok(next)
            }
            Self::Read(adjacents) => Ok(adjacents.next()?),
        }
    }

    fn rest(&mut self) -> Result<&mut [Adjacent], Error> {
        match self {
            Self::Decoded { list, tried } => Ok(&mut list[*tried..]),
            Self::Read(adjacents) => Ok(adjacents.rest()?),
        }
    }
}

#[derive(Debug)]
enum Frame {
    /// The start nodes of a pattern part not tried yet.
    Part {
        index: usize,
        candidates: Candidates,
        known: Known,
    },
    /// The relationships of a single-hop step not tried yet. `extended` is set while the trail
    /// ends with the one tried last.
    Hop {
        index: usize,
        step_index: usize,
        adjacents: Hop,
        extended: bool,
    },
    /// The relationships of the last single-hop step of the last pattern part not tried yet,
    /// with the token of the end's label once looked up.
    Last {
        index: usize,
        step_index: usize,
        adjacents: Hop,
        label: Option<Option<Token<Label>>>,
    },
    /// One node of a variable-length walk, which began where the trail had `base` relationships.
    Walk {
        index: usize,
        step_index: usize,
        hops: Hops,
        base: usize,
        node: NodeId,
        state: WalkState,
    },
    /// The shortest walks of a variable-length relationship from a node, which began where the
    /// trail had `base` relationships, and the trail now ends with the `walked` of the walk given
    /// last.
    Shortest {
        index: usize,
        step_index: usize,
        base: usize,
        walked: usize,
        search: Box<Shortest>,
    },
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

#[derive(Debug)]
enum WalkState {
    /// The walk ending at the node is yet to be matched against the rest of the pattern.
    Arriving,
    /// The walk ending at the node was matched, and the walks through it are yet to be tried.
    Arrived,
    /// The relationships that extend the walk not tried yet.
    Expanding { adjacents: Hop, extended: bool },
}

impl<'e, T: ReadTransaction> Env<'e, T> {
    /// The extensions of `row` that match all `patterns`, read one at a time.
    pub(crate) fn matches<'s>(&self, patterns: &'s [PatternPart], row: Row) -> Matches<'s> {
        Matches {
            search: Search {
                patterns,
                used: Vec::new(),
                trails: patterns
                    .iter()
                    .map(|part| Trail {
                        part,
                        nodes: Vec::new(),
                        relationships: Vec::new(),
                        split: 0,
                    })
                    .collect(),
                fixed: Fixed::default(),
                spare_lists: Vec::new(),
                spare: Vec::new(),
                spare_shortest: None,
                whole: false,
            },
            row,
            frames: Vec::new(),
            begun: false,
        }
    }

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

    fn node_labelled(&self, id: NodeId, labels: &LabelExpr) -> Result<Option<bool>, Error> {
        match labels {
            LabelExpr::Name(name) => {
                let label = self.label_token(&name.0)?;
                self.with_labels(id, |found| {
                    label.is_some_and(|label| found.binary_search(&label).is_ok())
                })
            }
            labels => self
                .with_labels(id, |found| self.node_has_labels(found, labels))?
                .transpose(),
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
                Some(labels) => self.node_labelled(id, labels)?,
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
        let labels_known = label_scan_decides(pattern);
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
        let candidates = match self.scanned_label(pattern)? {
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
            None => usize::try_from(self.scanned_count(&part.start)?).unwrap_or(usize::MAX),
        };
        let mut chosen = (part, sought);
        for other in &part.others {
            if fewest <= 1 {
                break;
            }
            if let Some(found) = self.seek_within(other, row, fewest - 1)? {
                fewest = found.nodes.len();
                chosen = (other, Some(found));
            }
        }
        Ok(chosen)
    }

    /// Whether [`Env::oriented`] may begin `part`, whose leftmost start no lookup serves, at
    /// another of its starts.
    pub(crate) fn may_move(&self, part: &PatternPart) -> Result<bool, Error> {
        Ok(self.others_served(part)? && self.scanned_count(&part.start)? > 1)
    }

    /// Whether a lookup serves another start of `part`.
    pub(crate) fn others_served(&self, part: &PatternPart) -> Result<bool, Error> {
        for other in &part.others {
            if self.seek_served(other)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// How many nodes [`Env::scanned_nodes`] gives, read from the node counts once per
    /// statement.
    pub(crate) fn scanned_count(&self, pattern: &NodePattern) -> Result<u64, Error> {
        let label = match pattern.labels.as_ref().and_then(LabelExpr::required) {
            Some(label) => match self.label_token(&label.0)? {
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
    pub(crate) fn scanned_nodes(&self, pattern: &NodePattern) -> Result<Vec<NodeId>, Error> {
        let expected = usize::try_from(self.scanned_count(pattern)?).unwrap_or(0);
        Ok(match self.scanned_label(pattern)? {
            Some(label) => self.tx.node_ids_reserving(label, expected)?,
            None => Vec::new(),
        })
    }

    /// The label whose nodes [`Env::scanned_nodes`] gives, or none for every node, or `None`
    /// when no node carries the required label.
    pub(crate) fn scanned_label(
        &self,
        pattern: &NodePattern,
    ) -> Result<Option<Option<Token<Label>>>, Error> {
        Ok(
            match pattern.labels.as_ref().and_then(LabelExpr::required) {
                Some(label) => self.label_token(&label.0)?.map(Some),
                None => Some(None),
            },
        )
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
    pub(crate) fn hop_into(
        &self,
        node: NodeId,
        pattern: &RelationshipPattern,
        read: HopRead,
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
            let Ok(matched) = labels.matches::<Infallible>(true, &mut |name| {
                Ok(tokens
                    .iter()
                    .any(|(known, token)| *known == name && *token == Some(adjacent.rel_type)))
            });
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

fn label_scan_decides(pattern: &NodePattern) -> bool {
    !pattern.bound && matches!(pattern.labels, Some(LabelExpr::Name(_)))
}

impl Matches<'_> {
    /// The next extension of the row that matches all the patterns and that `keep` keeps, or
    /// `None` once there are no more.
    pub(crate) fn next_kept<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        keep: &mut dyn FnMut(&Row) -> Result<bool, Error>,
    ) -> Result<Option<&Row>, Error> {
        if self.drive(env, &mut |matched: &Row| Ok(!keep(matched)?))? {
            return Ok(Some(&self.row));
        }
        Ok(None)
    }

    /// Passes each extension of the row that matches all the patterns to `emit` until it
    /// returns false, without a call to [`Matches::next_kept`] for each.
    pub(crate) fn each<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        sink: &mut (impl Sink + ?Sized),
    ) -> Result<(), Error> {
        self.drive(env, sink)?;
        Ok(())
    }

    /// Searches on, passing each match to `sink` until it says to stop, and says whether it
    /// stopped at a match rather than at the end of the search.
    pub(crate) fn drive<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        sink: &mut (impl Sink + ?Sized),
    ) -> Result<bool, Error> {
        let Self {
            search,
            row,
            frames,
            begun,
        } = self;
        search.whole = sink.whole().is_some();
        if !std::mem::replace(begun, true)
            && search.begin_part(env, 0, row, frames)?
            && !sink.row(row)?
        {
            return Ok(true);
        }
        loop {
            let Some(frame) = frames.last_mut() else {
                return Ok(false);
            };
            if env.stops(1) {
                return env.stopped();
            }
            let matched = match frame {
                Frame::Part {
                    index,
                    candidates,
                    known,
                } => {
                    let (index, known) = (*index, *known);
                    match candidates.next(env)? {
                        Some(id) => search.start(env, index, id, known, row, frames)?,
                        None => {
                            frames.pop();
                            false
                        }
                    }
                }
                Frame::Hop {
                    index,
                    step_index,
                    adjacents,
                    extended,
                } => {
                    let (index, step_index) = (*index, *step_index);
                    if std::mem::take(extended) {
                        search.retract(index);
                    }
                    match search.next_hop(env, index, step_index, adjacents, row)? {
                        Some(adjacent) => {
                            *extended = true;
                            search.extend(index, &adjacent);
                            search.arrive(env, index, step_index, adjacent.other, row, frames)?
                        }
                        None => {
                            search.recycle(frames.pop());
                            false
                        }
                    }
                }
                Frame::Last {
                    index,
                    step_index,
                    adjacents,
                    label,
                } => {
                    let step = &search.trails[*index].part.steps[*step_index];
                    let slots = (step.relationship.slot, step.node.slot);
                    match sink.whole() {
                        Some(whole) => {
                            let (arrived, failure) =
                                search.keep_arrivals(env, step, adjacents, label, row);
                            #[cfg(test)]
                            arrived.iter().for_each(|_| super::stream::produced());
                            whole.take(LastHops {
                                row,
                                relationship: slots.0,
                                node: slots.1,
                                adjacents: arrived,
                            })?;
                            search.recycle(frames.pop());
                            if let Some(failure) = failure {
                                return Err(failure);
                            }
                            false
                        }
                        None => match search.next_arrival(env, step, adjacents, label, row)? {
                            Some(adjacent) => {
                                complete(row, slots, &adjacent);
                                #[cfg(test)]
                                super::stream::produced();
                                true
                            }
                            None => {
                                search.recycle(frames.pop());
                                false
                            }
                        },
                    }
                }
                Frame::Walk {
                    index,
                    step_index,
                    hops,
                    base,
                    node,
                    state,
                } => {
                    let (index, step_index, hops, base, node) =
                        (*index, *step_index, *hops, *base, *node);
                    let depth = search.trails[index].relationships.len() - base;
                    match state {
                        WalkState::Arriving => {
                            *state = WalkState::Arrived;
                            (depth as u64) >= hops.min
                                && search
                                    .walk_end(env, index, step_index, base, node, row, frames)?
                        }
                        WalkState::Arrived => {
                            if hops.max.is_some_and(|max| depth as u64 >= max) {
                                frames.pop();
                            } else {
                                let part = search.trails[index].part;
                                *state = WalkState::Expanding {
                                    adjacents: search.expand(
                                        env,
                                        node,
                                        &part.steps[step_index].relationship,
                                        search.whole,
                                    )?,
                                    extended: false,
                                };
                            }
                            false
                        }
                        WalkState::Expanding {
                            adjacents,
                            extended,
                        } => {
                            if std::mem::take(extended) {
                                search.retract(index);
                            }
                            match search.next_walk(env, index, step_index, adjacents, row)? {
                                Some(adjacent) => {
                                    *extended = true;
                                    search.extend(index, &adjacent);
                                    frames.push(Frame::Walk {
                                        index,
                                        step_index,
                                        hops,
                                        base,
                                        node: adjacent.other,
                                        state: WalkState::Arriving,
                                    });
                                }
                                None => search.recycle(frames.pop()),
                            }
                            false
                        }
                    }
                }
                Frame::Shortest {
                    index,
                    step_index,
                    base,
                    walked,
                    search: shortest,
                } => {
                    let (index, step_index, base) = (*index, *step_index, *base);
                    for _ in 0..std::mem::take(walked) {
                        search.retract(index);
                    }
                    match search.next_shortest(env, index, step_index, shortest, row)? {
                        Some(end) => {
                            for (relationship, node) in shortest.walk() {
                                search.extend_to(index, relationship, node);
                                *walked += 1;
                            }
                            search.walk_end(env, index, step_index, base, end, row, frames)?
                        }
                        None => {
                            search.recycle(frames.pop());
                            false
                        }
                    }
                }
            };
            if matched && !sink.row(row)? {
                return Ok(true);
            }
        }
    }
}

impl<'s> Search<'s> {
    fn begin_part<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        index: usize,
        row: &mut Row,
        frames: &mut Vec<Frame>,
    ) -> Result<bool, Error> {
        let Some(part) = self.patterns.get(index) else {
            #[cfg(test)]
            super::stream::produced();
            return Ok(true);
        };
        let (walked, candidates, known) = env.start_candidates(part, row)?;
        self.trails[index].part = walked;
        frames.push(Frame::Part {
            index,
            candidates,
            known,
        });
        Ok(false)
    }

    fn start<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        index: usize,
        id: NodeId,
        known: Known,
        row: &mut Row,
        frames: &mut Vec<Frame>,
    ) -> Result<bool, Error> {
        let start = &self.trails[index].part.start;
        if !env.node_matches(id, start, known, row, Some(&self.fixed))? {
            return Ok(false);
        }
        set(row, start.slot, Datum::Node(id));
        let trail = &mut self.trails[index];
        trail.nodes.clear();
        trail.nodes.push(id);
        trail.relationships.clear();
        self.begin_step(env, index, 0, id, row, frames)
    }

    fn begin_step<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        index: usize,
        step_index: usize,
        current: NodeId,
        row: &mut Row,
        frames: &mut Vec<Frame>,
    ) -> Result<bool, Error> {
        let part = self.trails[index].part;
        let current = if step_index == part.left && step_index > 0 {
            self.trails[index].split = self.trails[index].relationships.len();
            self.trails[index].nodes[0]
        } else {
            current
        };
        let Some(step) = part.steps.get(step_index) else {
            if let Some(path) = part.path {
                set(row, path, Datum::Path(self.path(index)));
            }
            return self.begin_part(env, index + 1, row, frames);
        };
        frames.push(match step.relationship.length {
            None if self.ends(index, step_index) => Frame::Last {
                index,
                step_index,
                adjacents: self.expand(env, current, &step.relationship, self.whole)?,
                label: None,
            },
            None => Frame::Hop {
                index,
                step_index,
                adjacents: self.expand(env, current, &step.relationship, self.whole)?,
                extended: false,
            },
            Some(_) if let Some(selector) = part.selector => {
                let mut shortest = self.spare_shortest.take().unwrap_or_default();
                shortest.begin(selector, current);
                Frame::Shortest {
                    index,
                    step_index,
                    base: self.trails[index].relationships.len(),
                    walked: 0,
                    search: shortest,
                }
            }
            Some(hops) => Frame::Walk {
                index,
                step_index,
                hops,
                base: self.trails[index].relationships.len(),
                node: current,
                state: WalkState::Arriving,
            },
        });
        Ok(false)
    }

    fn next_hop<T: ReadTransaction>(
        &self,
        env: &Env<'_, T>,
        index: usize,
        step_index: usize,
        adjacents: &mut Hop,
        row: &mut Row,
    ) -> Result<Option<Adjacent>, Error> {
        let part = self.trails[index].part;
        let relationship = &part.steps[step_index].relationship;
        while let Some(adjacent) = adjacents.next()? {
            if self.used.contains(&adjacent.relationship) {
                continue;
            }
            if relationship.bound
                && row.get(relationship.slot) != Some(&Datum::Relationship(adjacent.relationship))
            {
                continue;
            }
            if !env.relationship_matches(adjacent.relationship, relationship, row, &self.fixed)? {
                continue;
            }
            set(
                row,
                relationship.slot,
                Datum::Relationship(adjacent.relationship),
            );
            return Ok(Some(adjacent));
        }
        Ok(None)
    }

    fn ends(&self, index: usize, step_index: usize) -> bool {
        let part = self.trails[index].part;
        let step = &part.steps[step_index];
        index + 1 == self.patterns.len()
            && step_index + 1 == part.steps.len()
            && part.path.is_none()
            && !step.node.bound
            && step.node.properties.is_none()
            && step.relationship.properties.as_ref().is_none_or(row_free)
    }

    fn keep_arrivals<'a, T: ReadTransaction>(
        &self,
        env: &Env<'_, T>,
        step: &'s Step,
        adjacents: &'a mut Hop,
        label: &mut Option<Option<Token<Label>>>,
        row: &Row,
    ) -> (&'a [Adjacent], Option<Error>) {
        let list = match adjacents.rest() {
            Ok(list) => list,
            Err(error) => return (&[], Some(error)),
        };
        let mut kept = 0;
        for at in 0..list.len() {
            let adjacent = list[at];
            match self.arrives(env, step, &adjacent, label, row) {
                Ok(false) => {}
                Ok(true) => {
                    list[kept] = adjacent;
                    kept += 1;
                }
                Err(error) => return (&list[..kept], Some(error)),
            }
        }
        (&list[..kept], None)
    }

    fn next_arrival<T: ReadTransaction>(
        &self,
        env: &Env<'_, T>,
        step: &'s Step,
        adjacents: &mut Hop,
        label: &mut Option<Option<Token<Label>>>,
        row: &Row,
    ) -> Result<Option<Adjacent>, Error> {
        while let Some(adjacent) = adjacents.next()? {
            if self.arrives(env, step, &adjacent, label, row)? {
                return Ok(Some(adjacent));
            }
        }
        Ok(None)
    }

    fn arrives<T: ReadTransaction>(
        &self,
        env: &Env<'_, T>,
        step: &'s Step,
        adjacent: &Adjacent,
        label: &mut Option<Option<Token<Label>>>,
        row: &Row,
    ) -> Result<bool, Error> {
        #[cfg(test)]
        tests::arrived();
        if env.stops(1) {
            return env.stopped();
        }
        let relationship = &step.relationship;
        if self.used.contains(&adjacent.relationship)
            || relationship.bound
                && row.get(relationship.slot) != Some(&Datum::Relationship(adjacent.relationship))
            || !env.relationship_matches(adjacent.relationship, relationship, row, &self.fixed)?
        {
            return Ok(false);
        }
        let node = adjacent.other;
        let labelled = match &step.node.labels {
            None => env.with_labels(node, |_| true)?,
            Some(LabelExpr::Name(name)) => {
                let token = match label {
                    Some(token) => *token,
                    None => *label.insert(env.label_token(&name.0)?),
                };
                env.with_labels(node, |found| {
                    token.is_some_and(|token| found.binary_search(&token).is_ok())
                })?
            }
            Some(labels) => env
                .with_labels(node, |found| env.node_has_labels(found, labels))?
                .transpose()?,
        };
        Ok(labelled == Some(true))
    }

    fn next_walk<T: ReadTransaction>(
        &self,
        env: &Env<'_, T>,
        index: usize,
        step_index: usize,
        adjacents: &mut Hop,
        row: &Row,
    ) -> Result<Option<Adjacent>, Error> {
        let part = self.trails[index].part;
        let relationship = &part.steps[step_index].relationship;
        while let Some(adjacent) = adjacents.next()? {
            if !self.used.contains(&adjacent.relationship)
                && env.relationship_matches(
                    adjacent.relationship,
                    relationship,
                    row,
                    &self.fixed,
                )?
            {
                return Ok(Some(adjacent));
            }
        }
        Ok(None)
    }

    fn expand<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        node: NodeId,
        pattern: &RelationshipPattern,
        whole: bool,
    ) -> Result<Hop, Error> {
        let read = env.hop_read(pattern)?;
        if whole {
            let mut list = self.spare_lists.pop().unwrap_or_default();
            env.hop_into(node, pattern, read, &mut list)?;
            return Ok(Hop::Decoded { list, tried: 0 });
        }
        let mut adjacents = self.spare.pop().unwrap_or_default();
        env.hop_into(node, pattern, read, &mut adjacents)?;
        Ok(Hop::Read(adjacents))
    }

    fn recycle(&mut self, frame: Option<Frame>) {
        match frame {
            Some(
                Frame::Hop { adjacents, .. }
                | Frame::Last { adjacents, .. }
                | Frame::Walk {
                    state: WalkState::Expanding { adjacents, .. },
                    ..
                },
            ) => self.recycle_hop(adjacents),
            Some(Frame::Shortest { search, .. }) => self.spare_shortest = Some(search),
            _ => {}
        }
    }

    #[inline]
    fn recycle_hop(&mut self, adjacents: Hop) {
        match adjacents {
            Hop::Decoded { mut list, .. } => {
                list.clear();
                self.spare_lists.push(list);
            }
            Hop::Read(mut adjacents) => {
                adjacents.clear();
                self.spare.push(adjacents);
            }
        }
    }

    fn path(&self, index: usize) -> PathIds {
        let trail = &self.trails[index];
        if trail.part.left == 0 {
            return PathIds {
                nodes: trail.nodes.clone(),
                relationships: trail.relationships.clone(),
            };
        }
        let split = trail.split;
        let (left, right) = trail.nodes.split_at(split + 1);
        let (left_relationships, right_relationships) = trail.relationships.split_at(split);
        PathIds {
            nodes: left[1..]
                .iter()
                .rev()
                .chain(&left[..1])
                .chain(right)
                .copied()
                .collect(),
            relationships: left_relationships
                .iter()
                .rev()
                .chain(right_relationships)
                .copied()
                .collect(),
        }
    }

    fn extend(&mut self, index: usize, adjacent: &Adjacent) {
        self.extend_to(index, adjacent.relationship, adjacent.other);
    }

    fn extend_to(&mut self, index: usize, relationship: RelationshipId, node: NodeId) {
        self.used.push(relationship);
        let trail = &mut self.trails[index];
        trail.relationships.push(relationship);
        trail.nodes.push(node);
    }

    fn next_shortest<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        index: usize,
        step_index: usize,
        shortest: &mut Shortest,
        row: &Row,
    ) -> Result<Option<NodeId>, Error> {
        let step = &self.trails[index].part.steps[step_index];
        let Some(hops) = step.relationship.length else {
            return Ok(None);
        };
        let target = match (step.node.bound, row.get(step.node.slot)) {
            (false, _) => None,
            (true, Some(Datum::Node(id))) => Some(*id),
            (true, _) => return Ok(None),
        };
        if hops.min > 0 && target == Some(shortest.start()) {
            return Ok(None);
        }
        if shortest.end.is_some()
            && shortest.selector == Selector::AllShortest
            && shortest.next_walk()
        {
            return Ok(shortest.end);
        }
        if shortest.end.take().is_some() && target.is_some() {
            return Ok(None);
        }
        loop {
            if let Some(end) = shortest.next_end() {
                if env.stops(1) {
                    return env.stopped();
                }
                if shortest.depth() < hops.min || target.is_some_and(|target| target != end) {
                    continue;
                }
                shortest.first_walk(end);
                return Ok(Some(end));
            }
            if shortest.last_layer || hops.max.is_some_and(|max| shortest.depth() >= max) {
                return Ok(None);
            }
            self.expand_layer(env, &step.relationship, shortest, target, row)?;
            if !shortest.advance() {
                return Ok(None);
            }
        }
    }

    fn expand_layer<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        relationship: &'s RelationshipPattern,
        shortest: &mut Shortest,
        target: Option<NodeId>,
        row: &Row,
    ) -> Result<(), Error> {
        let mut at = 0;
        while let Some(node) = shortest.layer_node(at) {
            at += 1;
            let mut adjacents = self.expand(env, node, relationship, false)?;
            let reached = self.reach_from(
                env,
                node,
                relationship,
                &mut adjacents,
                shortest,
                target,
                row,
            );
            self.recycle_hop(adjacents);
            if reached? && shortest.selector == Selector::AnyShortest {
                break;
            }
        }
        Ok(())
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "a layer of the search needs both the search and the pattern state"
    )]
    fn reach_from<T: ReadTransaction>(
        &self,
        env: &Env<'_, T>,
        node: NodeId,
        relationship: &'s RelationshipPattern,
        adjacents: &mut Hop,
        shortest: &mut Shortest,
        target: Option<NodeId>,
        row: &Row,
    ) -> Result<bool, Error> {
        let mut found = false;
        while let Some(adjacent) = adjacents.next()? {
            if env.stops(1) {
                return env.stopped();
            }
            if self.used.contains(&adjacent.relationship)
                || !env.relationship_matches(
                    adjacent.relationship,
                    relationship,
                    row,
                    &self.fixed,
                )?
            {
                continue;
            }
            if shortest.reach(node, adjacent.relationship, adjacent.other) {
                env.fits(shortest.bytes())?;
            }
            if target == Some(adjacent.other) {
                shortest.last_layer = true;
                found = true;
            }
        }
        Ok(found)
    }

    fn retract(&mut self, index: usize) {
        self.used.pop();
        let trail = &mut self.trails[index];
        trail.relationships.pop();
        trail.nodes.pop();
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "ending a walk needs both the walk and the search state"
    )]
    fn walk_end<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        index: usize,
        step_index: usize,
        base: usize,
        node: NodeId,
        row: &mut Row,
        frames: &mut Vec<Frame>,
    ) -> Result<bool, Error> {
        let part = self.trails[index].part;
        let relationship = &part.steps[step_index].relationship;
        if !relationship.anonymous {
            let walked = self.trails[index].relationships[base..]
                .iter()
                .copied()
                .map(Datum::Relationship);
            let value = Datum::list(if step_index < part.left {
                walked.rev().collect()
            } else {
                walked.collect()
            });
            if relationship.bound && row.get(relationship.slot) != Some(&value) {
                return Ok(false);
            }
            set(row, relationship.slot, value);
        }
        self.arrive(env, index, step_index, node, row, frames)
    }

    fn arrive<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        index: usize,
        step_index: usize,
        node: NodeId,
        row: &mut Row,
        frames: &mut Vec<Frame>,
    ) -> Result<bool, Error> {
        let part = self.trails[index].part;
        let pattern = &part.steps[step_index].node;
        if pattern.bound {
            if row.get(pattern.slot) != Some(&Datum::Node(node)) {
                return Ok(false);
            }
        } else {
            set(row, pattern.slot, Datum::Node(node));
        }
        if !env.node_matches(node, pattern, Known::NOTHING, row, Some(&self.fixed))? {
            return Ok(false);
        }
        self.begin_step(env, index, step_index + 1, node, row, frames)
    }
}

#[cfg(test)]
#[path = "matcher.test.rs"]
mod tests;
