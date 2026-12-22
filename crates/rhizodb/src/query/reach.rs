use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::hash::BuildHasherDefault;
use std::mem::size_of;

use crate::graph::KeyHasher;
use crate::graph::NodeId;
use crate::graph::RelationshipId;

use super::plan::Aggregate;
use super::plan::AggregateFunction;
use super::plan::Expr;
use super::plan::Hops;
use super::plan::Items;
use super::plan::MatchClause;
use super::plan::PatternPart;
use super::plan::Projection;
use super::seek::reads_only;

const CLOSED: usize = usize::MAX;

#[derive(Clone, Copy, Debug)]
struct Seen {
    frame: usize,
    given: bool,
}

/// What a walk finds at the node a relationship leads to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Arrival {
    /// The walk had not met the node, which is now an end to give.
    New,
    /// The frame at `frame` holds the relationships of the node not tried yet, which the walk
    /// tries from here on. `give` is set when the node is yet to be given as an end.
    Open { frame: usize, give: bool },
    /// Every relationship of the node was tried.
    Closed,
}

/// The nodes that the walks of a variable-length relationship from one node end at, each
/// once, in the order a search of every trail from that node first ends at them.
///
/// A search of every trail tries each relationship of a node again each time a trail comes
/// back to the node, and none of those later tries ends at a node the search had not met,
/// except through the relationships the first trail to the node had not tried yet when the
/// later one came. So the walk tries each relationship of a node once, and a walk that comes
/// to a node whose relationships are not all tried goes on with the rest of them from there.
#[derive(Debug, Default)]
pub(crate) struct Reach {
    seen: HashMap<NodeId, Seen, BuildHasherDefault<KeyHasher>>,
    taken: HashSet<RelationshipId, BuildHasherDefault<KeyHasher>>,
    /// Set once the walk gave the one end the row already binds.
    pub(crate) done: bool,
}

impl Reach {
    /// Begins the walk again at `start`, whose relationships the frame at `frame` holds,
    /// keeping what it allocated. `given` says whether the start is given as an end before any
    /// relationship is tried.
    pub(crate) fn begin(&mut self, start: NodeId, frame: usize, given: bool) {
        self.seen.clear();
        self.seen.insert(start, Seen { frame, given });
        self.taken.clear();
        self.done = false;
    }

    /// Notes that the walk came to `node`, and that the frame at `frame` holds the
    /// relationships of the node not tried yet unless all were.
    pub(crate) fn arrive(&mut self, node: NodeId, frame: usize) -> Arrival {
        match self.seen.entry(node) {
            Entry::Vacant(vacant) => {
                vacant.insert(Seen { frame, given: true });
                Arrival::New
            }
            Entry::Occupied(mut occupied) => {
                let seen = occupied.get_mut();
                if seen.frame == CLOSED {
                    return Arrival::Closed;
                }
                Arrival::Open {
                    frame: std::mem::replace(&mut seen.frame, frame),
                    give: !std::mem::replace(&mut seen.given, true),
                }
            }
        }
    }

    /// Notes that every relationship of `node` was tried.
    pub(crate) fn close(&mut self, node: NodeId) {
        if let Some(seen) = self.seen.get_mut(&node) {
            seen.frame = CLOSED;
        }
    }

    /// Notes that the walk tries `relationship`, which each of its two nodes lists, and says
    /// whether it had not tried it from the other node.
    pub(crate) fn take(&mut self, relationship: RelationshipId) -> bool {
        self.taken.insert(relationship)
    }

    /// The bytes the walk holds.
    pub(crate) fn bytes(&self) -> usize {
        self.seen
            .capacity()
            .saturating_mul(size_of::<(NodeId, Seen)>() + 1)
            .saturating_add(
                self.taken
                    .capacity()
                    .saturating_mul(size_of::<RelationshipId>() + 1),
            )
    }
}

fn steady(expr: &Expr) -> bool {
    reads_only(expr, &|_| true)
}

fn part_steady(part: &PatternPart) -> bool {
    std::iter::once(&part.start.properties)
        .chain(
            part.steps
                .iter()
                .flat_map(|step| [&step.relationship.properties, &step.node.properties]),
        )
        .flatten()
        .all(steady)
}

fn ends_decide(patterns: &[PatternPart], filter: Option<&Expr>) -> bool {
    let mut steps = patterns.iter().flat_map(|part| &part.steps);
    let (Some(step), None) = (steps.next(), steps.next()) else {
        return false;
    };
    let relationship = &step.relationship;
    matches!(
        relationship.length,
        Some(Hops {
            min: 0 | 1,
            max: None
        })
    ) && relationship.anonymous
        && !relationship.bound
        && relationship.group.is_none()
        && patterns
            .iter()
            .all(|part| part.path.is_none() && part.selector.is_none() && part_steady(part))
        && filter.is_none_or(steady)
}

fn repeats_unseen(projection: &Projection) -> bool {
    let unseen = |aggregate: &Aggregate| {
        (aggregate.distinct
            || matches!(
                aggregate.function,
                AggregateFunction::Min | AggregateFunction::Max
            ))
            && aggregate.argument.as_ref().is_none_or(steady)
            && aggregate.extra.as_ref().is_none_or(steady)
    };
    match &projection.items {
        Items::Plain(items) => projection.distinct && items.iter().all(|(item, _)| steady(item)),
        Items::Aggregate {
            keys, aggregates, ..
        } => {
            keys.iter().all(|(key, _)| steady(key))
                && aggregates.iter().all(|(aggregate, _)| unseen(aggregate))
        }
    }
}

fn mark(patterns: &mut [PatternPart]) {
    for part in patterns {
        for step in &mut part.steps {
            step.relationship.distinct_ends = true;
        }
        mark(&mut part.others);
    }
}

/// Has the variable-length relationship of `patterns` give each end node once when every
/// match is only asked whether it exists.
pub(crate) fn exists(patterns: &mut [PatternPart], filter: Option<&Expr>) {
    if ends_decide(patterns, filter) {
        mark(patterns);
    }
}

/// Has the variable-length relationship of `found` give each end node once when `projection`,
/// which takes the matches, gives the same rows however many times a match repeats.
pub(crate) fn projected(found: &mut MatchClause, projection: &Projection) {
    if !repeats_unseen(projection) || !ends_decide(&found.patterns, found.filter.as_ref()) {
        return;
    }
    mark(&mut found.patterns);
    if let Some(by_id) = &mut found.by_id {
        mark(&mut by_id.clause.patterns);
    }
}

#[cfg(test)]
#[path = "reach.test.rs"]
pub(crate) mod tests;
