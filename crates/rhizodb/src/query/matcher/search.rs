use std::sync::Arc;

use crate::error::Error;
use crate::gql::ast::Direction;
use crate::gql::ast::LabelExpr;
use crate::gql::ast::Selector;
use crate::graph;
use crate::graph::Adjacent;
use crate::graph::Adjacents;
use crate::graph::Label;
use crate::graph::NodeId;
use crate::graph::RelationshipId;
use crate::graph::Token;
use crate::query::datum::Datum;
use crate::query::datum::PathIds;
use crate::query::eval::Env;
use crate::query::eval::Row;
use crate::query::eval::set;
use crate::query::plan::Expr;
use crate::query::plan::Group;
use crate::query::plan::Hops;
use crate::query::plan::PatternPart;
use crate::query::plan::RelationshipPattern;
use crate::query::plan::Step;
use crate::query::reach::Arrival;
use crate::query::reach::Reach;
use crate::query::shortest;
use crate::query::shortest::Circuits;
use crate::query::shortest::Shortest;
use crate::query::stream::Sure;
use crate::storage::ReadTransaction;

use super::Candidates;
use super::Fixed;
use super::HopRead;
use super::Known;
use super::LastHops;
use super::Sink;
use super::complete;
use super::label_scan_decides;
use super::row_free;

#[cfg(test)]
use super::tests;

struct Search<'s> {
    patterns: &'s [PatternPart],
    used: Vec<RelationshipId>,
    trails: Vec<Trail<'s>>,
    fixed: Fixed<'s>,
    spare_lists: Vec<Vec<Adjacent>>,
    spare: Vec<Adjacents>,
    spare_shortest: Option<Box<Shortest>>,
    whole: bool,
    live: u16,
    began: u16,
    eager: u16,
}

fn circuits(step: &Step, hops: Hops, start: NodeId, row: &Row) -> Circuits {
    let bound = step.node.bound.then(|| row.get(step.node.slot));
    let only = match bound {
        None => false,
        Some(Some(Datum::Node(end))) if *end == start => true,
        Some(_) => return Circuits::None,
    };
    match step.relationship.direction {
        _ if hops.min == 0 => Circuits::None,
        Direction::IncomingOrOutgoing | Direction::Any if only => Circuits::UndirectedOnly,
        Direction::IncomingOrOutgoing | Direction::Any => Circuits::Undirected,
        _ => Circuits::Directed,
    }
}

#[inline(always)]
fn ends_once(relationship: &RelationshipPattern) -> bool {
    #[cfg(test)]
    if crate::query::reach::tests::every_trail() {
        return false;
    }
    relationship.distinct_ends
}

#[inline(always)]
fn bit(index: usize) -> u16 {
    if index < 16 { 1 << index } else { 0 }
}

/// How many nodes a search holds for a pattern part that matches the same nodes each time.
pub(super) const HELD_NODES: usize = 8192;
const FEW_NODES: usize = 16;
const WIDE: usize = 1024;
const LEAD: usize = 1;
const FAR: usize = 64;

struct Settling<'s> {
    alone: Vec<&'s Expr>,
    settles: Vec<&'s Expr>,
    held: Held,
}

enum Held {
    Nothing,
    /// The nodes matched so far in the search of the part that is running.
    Filling(Vec<NodeId>),
    Full(Arc<[NodeId]>),
    /// The part does not repeat, or matches more than [`HELD_NODES`] nodes.
    Never,
}

enum Kept {
    Nothing,
    Filling,
    Nodes(Arc<[NodeId]>),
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
    settling: Option<Settling<'s>>,
    reach: Option<Box<Reach>>,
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

    fn weight(&self) -> usize {
        match self {
            Self::Decoded { list, .. } => list.len(),
            Self::Read(adjacents) => adjacents.weight(),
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
    /// The nodes a pattern part matched before, from the one at `tried`, which are not tested
    /// again.
    Held {
        index: usize,
        nodes: Arc<[NodeId]>,
        tried: usize,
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
    /// One node that the walks of a variable-length relationship end at, of a step that gives
    /// each end once. `give` is set while the node is yet to be given as an end, and `adjacents`
    /// are its relationships not tried yet, until a frame above takes them to go on from there.
    Reach {
        index: usize,
        step_index: usize,
        node: NodeId,
        give: bool,
        adjacents: Option<Hop>,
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
        race: Race,
    },
}

fn wide() -> usize {
    #[cfg(test)]
    if let Some(wide) = tests::wide() {
        return wide;
    }
    WIDE
}

fn far() -> usize {
    #[cfg(test)]
    if let Some(far) = tests::far() {
        return far;
    }
    FAR
}

#[derive(Debug)]
enum Race {
    Early,
    Running(Box<Narrow>),
    Over,
}

#[derive(Debug)]
struct Narrow {
    sides: [Shortest; 2],
    side: usize,
    at: usize,
    scanned: usize,
    hop: Option<(NodeId, Hop)>,
}

enum Raced {
    On,
    Reached,
    Kept,
    Nothing,
}

enum Layer {
    Done,
    Again,
    Nothing,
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
    #[inline(always)]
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
                        settling: None,
                        reach: None,
                    })
                    .collect(),
                fixed: Fixed::default(),
                spare_lists: Vec::new(),
                spare: Vec::new(),
                spare_shortest: None,
                whole: false,
                live: match patterns {
                    [] | [_] => 0,
                    patterns => patterns
                        .iter()
                        .enumerate()
                        .filter(|(_, part)| part.repeats.is_some() || !part.settles.is_empty())
                        .fold(0, |live, (index, _)| live | bit(index)),
                },
                began: 0,
                eager: 0,
            },
            row,
            frames: Vec::new(),
            begun: false,
        }
    }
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
                            if search.eager & bit(index) != 0 {
                                search.end_part(index);
                            }
                            frames.pop();
                            false
                        }
                    }
                }
                Frame::Held {
                    index,
                    nodes,
                    tried,
                } => match nodes.get(*tried) {
                    Some(&id) => {
                        *tried += 1;
                        let index = *index;
                        search.resume(env, index, id, row, frames)?
                    }
                    None => {
                        frames.pop();
                        false
                    }
                },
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
                            arrived
                                .iter()
                                .for_each(|_| crate::query::stream::produced());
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
                                crate::query::stream::produced();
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
                                        row,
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
                            match search.next_walk(env, index, step_index, node, adjacents, row)? {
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
                Frame::Reach {
                    index,
                    step_index,
                    node,
                    give,
                    adjacents,
                } => {
                    let (index, step_index, node) = (*index, *step_index, *node);
                    if std::mem::take(give) {
                        search.reach_end(env, index, step_index, node, row, frames)?
                    } else {
                        let next = match adjacents {
                            Some(adjacents) => {
                                search.next_reach(env, index, step_index, adjacents, row)?
                            }
                            None => None,
                        };
                        match next {
                            Some(adjacent) => {
                                search.reach(env, index, step_index, adjacent, row, frames)?
                            }
                            None => {
                                if adjacents.is_some()
                                    && let Some(reach) = &mut search.trails[index].reach
                                {
                                    reach.close(node);
                                }
                                search.recycle(frames.pop());
                            }
                        }
                        false
                    }
                }
                Frame::Shortest {
                    index,
                    step_index,
                    base,
                    walked,
                    search: shortest,
                    race,
                } => {
                    let (index, step_index, base) = (*index, *step_index, *base);
                    for _ in 0..std::mem::take(walked) {
                        search.retract(index);
                    }
                    match search.next_shortest(env, index, step_index, shortest, race, row)? {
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
            crate::query::stream::produced();
            return Ok(true);
        };
        let bit = self.live & bit(index);
        let again = self.began & bit != 0;
        if again {
            self.eager |= bit;
        }
        let kept = match again {
            true => self.held(env, index)?,
            false => Kept::Nothing,
        };
        let most = match &kept {
            Kept::Nothing => usize::MAX,
            Kept::Filling => 0,
            Kept::Nodes(nodes) => nodes.len(),
        };
        if most > FEW_NODES
            && let Some(lookup) = env.join(part)?
            && let Some(nodes) = env.joined_nodes(part, &lookup, row, most)
        {
            self.trails[index].part = part;
            frames.push(Frame::Part {
                index,
                candidates: Candidates::Listed(nodes.into_iter()),
                known: Known {
                    labels: label_scan_decides(&part.start),
                    served: None,
                },
            });
            return Ok(false);
        }
        if let Kept::Nodes(nodes) = kept {
            frames.push(Frame::Held {
                index,
                nodes,
                tried: 0,
            });
            return Ok(false);
        }
        let (walked, candidates, known) = env.start_candidates(part, row)?;
        self.trails[index].part = walked;
        self.began |= bit;
        if matches!(candidates, Candidates::Scanned { .. }) {
            self.eager |= bit;
        }
        frames.push(Frame::Part {
            index,
            candidates,
            known,
        });
        Ok(false)
    }

    fn settling<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        index: usize,
    ) -> Result<&mut Settling<'s>, Error> {
        let slot = &mut self.trails[index].settling;
        if let Some(settling) = slot {
            return Ok(settling);
        }
        let part = &self.patterns[index];
        #[cfg(test)]
        if tests::whole_where_alone() {
            return Ok(slot.insert(Settling {
                alone: Vec::new(),
                settles: Vec::new(),
                held: Held::Never,
            }));
        }
        let sure = Sure::new(env);
        let cannot_fail = |conditions: &'s [Expr]| {
            conditions
                .iter()
                .filter(|condition| sure.condition(condition, false))
                .collect()
        };
        let (alone, held) = match &part.repeats {
            Some(repeats) if !(repeats.unless_sought && env.seek_served(part)?) => {
                (cannot_fail(&repeats.alone), Held::Nothing)
            }
            _ => (Vec::new(), Held::Never),
        };
        let settles: Vec<&Expr> = cannot_fail(&part.settles);
        if alone.is_empty() && settles.is_empty() && matches!(held, Held::Never) {
            self.live &= !bit(index);
            self.eager &= !bit(index);
        }
        Ok(slot.insert(Settling {
            alone,
            settles,
            held,
        }))
    }

    fn held<T: ReadTransaction>(&mut self, env: &Env<'_, T>, index: usize) -> Result<Kept, Error> {
        if self.patterns[index].repeats.is_none() {
            return Ok(Kept::Nothing);
        }
        let held = &mut self.settling(env, index)?.held;
        Ok(match held {
            Held::Nothing => {
                *held = Held::Filling(Vec::new());
                Kept::Filling
            }
            Held::Filling(_) => Kept::Filling,
            Held::Never => Kept::Nothing,
            Held::Full(nodes) => Kept::Nodes(Arc::clone(nodes)),
        })
    }

    fn keeps<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        index: usize,
        id: NodeId,
        row: &Row,
    ) -> Result<bool, Error> {
        if self.patterns[index].repeats.is_none() {
            return Ok(true);
        }
        let settling = self.settling(env, index)?;
        for condition in &settling.alone {
            if !env.predicate(condition, row)? {
                return Ok(false);
            }
        }
        if let Held::Filling(nodes) = &mut settling.held {
            if nodes.len() < HELD_NODES {
                nodes.push(id);
            } else {
                settling.held = Held::Never;
            }
        }
        Ok(true)
    }

    fn end_part(&mut self, index: usize) {
        if let Some(settling) = self
            .trails
            .get_mut(index)
            .and_then(|trail| trail.settling.as_mut())
            && let Held::Filling(nodes) = &mut settling.held
        {
            settling.held = Held::Full(std::mem::take(nodes).into());
        }
    }

    fn settles<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        index: usize,
        row: &Row,
    ) -> Result<bool, Error> {
        for condition in &self.settling(env, index)?.settles {
            if !env.predicate(condition, row)? {
                return Ok(false);
            }
        }
        Ok(true)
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
        #[cfg(test)]
        tests::started();
        env.joins.tested();
        let start = &self.trails[index].part.start;
        if !env.node_matches(id, start, known, row, Some(&self.fixed))? {
            return Ok(false);
        }
        set(row, start.slot, Datum::Node(id));
        if self.eager & bit(index) != 0 && !self.keeps(env, index, id, row)? {
            return Ok(false);
        }
        let trail = &mut self.trails[index];
        trail.nodes.clear();
        trail.nodes.push(id);
        trail.relationships.clear();
        self.begin_step(env, index, 0, id, row, frames)
    }

    fn resume<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        index: usize,
        id: NodeId,
        row: &mut Row,
        frames: &mut Vec<Frame>,
    ) -> Result<bool, Error> {
        #[cfg(test)]
        tests::started();
        env.joins.tested();
        let trail = &mut self.trails[index];
        set(row, trail.part.start.slot, Datum::Node(id));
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
            let bit = self.live & bit(index);
            if bit != 0 && !part.settles.is_empty() {
                if self.eager & bit == 0 {
                    self.eager |= bit;
                } else if !self.settles(env, index, row)? {
                    return Ok(false);
                }
            }
            return self.begin_part(env, index + 1, row, frames);
        };
        frames.push(match step.relationship.length {
            None if self.ends(index, step_index) => Frame::Last {
                index,
                step_index,
                adjacents: self.expand(env, current, &step.relationship, self.whole, row)?,
                label: None,
            },
            None => Frame::Hop {
                index,
                step_index,
                adjacents: match (step.node.bound, row.get(step.node.slot)) {
                    (true, Some(&Datum::Node(end))) if end != current => {
                        self.expand_between(env, current, end, &step.relationship, row)?
                    }
                    _ => self.expand(env, current, &step.relationship, self.whole, row)?,
                },
                extended: false,
            },
            Some(hops) if ends_once(&step.relationship) => {
                let reach = self.trails[index].reach.get_or_insert_default();
                reach.begin(current, frames.len(), hops.min == 0);
                Frame::Reach {
                    index,
                    step_index,
                    node: current,
                    give: hops.min == 0,
                    adjacents: Some(self.expand(env, current, &step.relationship, false, row)?),
                }
            }
            Some(hops) if let Some(selector) = part.selector => {
                let mut shortest = self.spare_shortest.take().unwrap_or_default();
                shortest.begin(selector, current, circuits(step, hops, current, row));
                Frame::Shortest {
                    index,
                    step_index,
                    base: self.trails[index].relationships.len(),
                    walked: 0,
                    search: shortest,
                    race: Race::Early,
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
            Some(labels) => env.node_labelled_by(node, labels, row)?,
        };
        Ok(labelled == Some(true))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "a step of a walk needs the walk and the row it checks the step in"
    )]
    fn next_walk<T: ReadTransaction>(
        &self,
        env: &Env<'_, T>,
        index: usize,
        step_index: usize,
        from: NodeId,
        adjacents: &mut Hop,
        row: &mut Row,
    ) -> Result<Option<Adjacent>, Error> {
        let part = self.trails[index].part;
        let relationship = &part.steps[step_index].relationship;
        while let Some(adjacent) = adjacents.next()? {
            if self.used.contains(&adjacent.relationship) {
                continue;
            }
            if let Some(group) = &relationship.group
                && !self.repeats(env, group, from, &adjacent, row)?
            {
                continue;
            }
            if env.relationship_matches(adjacent.relationship, relationship, row, &self.fixed)? {
                return Ok(Some(adjacent));
            }
        }
        Ok(None)
    }

    fn repeats<T: ReadTransaction>(
        &self,
        env: &Env<'_, T>,
        group: &'s Group,
        from: NodeId,
        adjacent: &Adjacent,
        row: &mut Row,
    ) -> Result<bool, Error> {
        set(row, group.near.slot, Datum::Node(from));
        set(row, group.far.slot, Datum::Node(adjacent.other));
        set(
            row,
            group.relationship,
            Datum::Relationship(adjacent.relationship),
        );
        Ok(
            env.node_matches(from, &group.near, Known::NOTHING, row, Some(&self.fixed))?
                && env.node_matches(
                    adjacent.other,
                    &group.far,
                    Known::NOTHING,
                    row,
                    Some(&self.fixed),
                )?
                && match &group.filter {
                    Some(filter) => env.predicate(filter, row)?,
                    None => true,
                },
        )
    }

    fn next_reach<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        index: usize,
        step_index: usize,
        adjacents: &mut Hop,
        row: &Row,
    ) -> Result<Option<Adjacent>, Error> {
        let part = self.trails[index].part;
        let relationship = &part.steps[step_index].relationship;
        let one_way = matches!(
            relationship.direction,
            Direction::Outgoing | Direction::Incoming
        );
        let Some(reach) = &mut self.trails[index].reach else {
            return Ok(None);
        };
        if reach.done {
            return Ok(None);
        }
        while let Some(adjacent) = adjacents.next()? {
            if !one_way {
                let held = reach.bytes();
                if !reach.take(adjacent.relationship) {
                    continue;
                }
                if reach.bytes() != held {
                    env.fits(reach.bytes())?;
                }
            }
            if env.relationship_matches(adjacent.relationship, relationship, row, &self.fixed)? {
                return Ok(Some(adjacent));
            }
        }
        Ok(None)
    }

    fn reach<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        index: usize,
        step_index: usize,
        adjacent: Adjacent,
        row: &Row,
        frames: &mut Vec<Frame>,
    ) -> Result<(), Error> {
        let part = self.trails[index].part;
        let node = adjacent.other;
        let Some(reach) = &mut self.trails[index].reach else {
            return Ok(());
        };
        let (give, adjacents) = match reach.arrive(node, frames.len()) {
            Arrival::Closed => return Ok(()),
            Arrival::New => {
                env.fits(reach.bytes())?;
                let relationship = &part.steps[step_index].relationship;
                (
                    true,
                    Some(self.expand(env, node, relationship, false, row)?),
                )
            }
            Arrival::Open { frame, give } => match frames.get_mut(frame) {
                Some(Frame::Reach { adjacents, .. }) => (give, adjacents.take()),
                _ => (give, None),
            },
        };
        let room = frames.capacity();
        frames.push(Frame::Reach {
            index,
            step_index,
            node,
            give,
            adjacents,
        });
        if frames.capacity() != room {
            let reached = self.trails[index]
                .reach
                .as_ref()
                .map_or(0, |reach| reach.bytes());
            env.fits(reached.saturating_add(frames.capacity().saturating_mul(size_of::<Frame>())))?;
        }
        Ok(())
    }

    fn reach_end<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        index: usize,
        step_index: usize,
        node: NodeId,
        row: &mut Row,
        frames: &mut Vec<Frame>,
    ) -> Result<bool, Error> {
        let pattern = &self.trails[index].part.steps[step_index].node;
        if pattern.bound {
            if row.get(pattern.slot) != Some(&Datum::Node(node)) {
                return Ok(false);
            }
            if let Some(reach) = &mut self.trails[index].reach {
                reach.done = true;
            }
        }
        self.arrive(env, index, step_index, node, row, frames)
    }

    fn walk_origin(&self, index: usize, step_index: usize, base: usize) -> NodeId {
        let trail = &self.trails[index];
        if step_index == trail.part.left && step_index > 0 {
            trail.nodes[0]
        } else {
            trail.nodes[base]
        }
    }

    fn expand<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        node: NodeId,
        pattern: &RelationshipPattern,
        whole: bool,
        row: &Row,
    ) -> Result<Hop, Error> {
        let read = env.hop_read(pattern)?;
        if whole {
            let mut list = self.spare_lists.pop().unwrap_or_default();
            env.hop_into(node, pattern, read, row, &mut list)?;
            return Ok(Hop::Decoded { list, tried: 0 });
        }
        let mut adjacents = self.spare.pop().unwrap_or_default();
        env.hop_into(node, pattern, read, row, &mut adjacents)?;
        Ok(Hop::Read(adjacents))
    }

    fn expand_between<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        node: NodeId,
        end: NodeId,
        pattern: &RelationshipPattern,
        row: &Row,
    ) -> Result<Hop, Error> {
        let read = env.hop_read(pattern)?;
        let mut adjacents = self.spare.pop().unwrap_or_default();
        env.hop_into(node, pattern, read, row, &mut adjacents)?;
        let HopRead::Stored(direction, rel_type) = read else {
            return Ok(Hop::Read(adjacents));
        };
        let mut near = adjacents.weight();
        if near < far() {
            return Ok(Hop::Read(adjacents));
        }
        let sides = match direction {
            graph::Direction::Outgoing => [Some(graph::Direction::Incoming), None],
            graph::Direction::Incoming => [Some(graph::Direction::Outgoing), None],
            graph::Direction::Both => [
                Some(graph::Direction::Incoming),
                Some(graph::Direction::Outgoing),
            ],
        };
        let mut list = self.spare_lists.pop().unwrap_or_default();
        let mut other = self.spare.pop().unwrap_or_default();
        let mut fewer = true;
        for side in sides.into_iter().flatten() {
            other.clear();
            env.hop_into(
                end,
                pattern,
                HopRead::Stored(side, rel_type),
                row,
                &mut other,
            )?;
            let weight = other.weight();
            if weight >= near {
                fewer = false;
                break;
            }
            near -= weight;
            while let Some(adjacent) = other.next()? {
                if adjacent.other == node {
                    list.push(Adjacent {
                        other: end,
                        ..adjacent
                    });
                }
            }
        }
        other.clear();
        self.spare.push(other);
        if !fewer {
            list.clear();
            self.spare_lists.push(list);
            return Ok(Hop::Read(adjacents));
        }
        adjacents.clear();
        self.spare.push(adjacents);
        #[cfg(test)]
        tests::turned();
        Ok(Hop::Decoded { list, tried: 0 })
    }

    fn recycle(&mut self, frame: Option<Frame>) {
        match frame {
            Some(
                Frame::Hop { adjacents, .. }
                | Frame::Last { adjacents, .. }
                | Frame::Reach {
                    adjacents: Some(adjacents),
                    ..
                }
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
        race: &mut Race,
        row: &Row,
    ) -> Result<Option<NodeId>, Error> {
        let step = &self.trails[index].part.steps[step_index];
        let Some(hops) = step.relationship.length else {
            return Ok(None);
        };
        let bound = match (step.node.bound, row.get(step.node.slot)) {
            (false, _) => None,
            (true, Some(Datum::Node(id))) => Some(*id),
            (true, _) => return Ok(None),
        };
        if shortest.end.is_some()
            && shortest.selector == Selector::AllShortest
            && shortest.next_walk()
        {
            return Ok(shortest.end);
        }
        let mut given = shortest.end.take().is_some();
        loop {
            let mut target = match shortest.circling() {
                true => None,
                false => bound.or(shortest.goal),
            };
            let mut more = !(given && target.is_some());
            while more {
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
                    break;
                }
                more = match self.expand_layer(
                    env,
                    index,
                    step_index,
                    shortest,
                    race,
                    &mut target,
                    row,
                )? {
                    Layer::Done => shortest.advance(),
                    Layer::Again => true,
                    Layer::Nothing => false,
                };
            }
            given = false;
            let start = shortest.start();
            if !shortest.circles_next()
                || target.is_some_and(|target| target != start)
                || matches!(
                    env.node_matches(start, &step.node, Known::NOTHING, row, Some(&self.fixed)),
                    Ok(false)
                )
            {
                return Ok(None);
            }
            shortest.circle();
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "a layer of the search needs both the search and the pattern state"
    )]
    fn expand_layer<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        index: usize,
        step_index: usize,
        shortest: &mut Shortest,
        race: &mut Race,
        target: &mut Option<NodeId>,
        row: &Row,
    ) -> Result<Layer, Error> {
        let part = self.trails[index].part;
        let relationship = &part.steps[step_index].relationship;
        let mut at = 0;
        while let Some(node) = shortest.layer_node(at) {
            if shortest.scanned >= wide() && !shortest.last_layer && !matches!(race, Race::Over) {
                match self.race(env, part, step_index, shortest, race, target, row)? {
                    Raced::On => {}
                    Raced::Reached => return Ok(Layer::Done),
                    Raced::Kept => return Ok(Layer::Again),
                    Raced::Nothing => return Ok(Layer::Nothing),
                }
            }
            at += 1;
            let mut adjacents = self.expand(env, node, relationship, false, row)?;
            shortest.scanned += adjacents.weight();
            let reached = if shortest.confined() {
                self.reach_kept(
                    env,
                    node,
                    relationship,
                    &mut adjacents,
                    shortest,
                    *target,
                    row,
                )
            } else {
                self.reach_from(
                    env,
                    node,
                    relationship,
                    &mut adjacents,
                    shortest,
                    *target,
                    row,
                )
            };
            self.recycle_hop(adjacents);
            if reached? && shortest.selector == Selector::AnyShortest {
                break;
            }
        }
        Ok(Layer::Done)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the race reads the search, the pattern, and the row"
    )]
    #[inline(never)]
    fn race<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        part: &'s PatternPart,
        step_index: usize,
        shortest: &mut Shortest,
        race: &mut Race,
        target: &mut Option<NodeId>,
        row: &Row,
    ) -> Result<Raced, Error> {
        let step = &part.steps[step_index];
        let relationship = &step.relationship;
        let Some(hops) = relationship.length else {
            return Ok(Raced::On);
        };
        if shortest.circling() {
            *race = Race::Over;
            return Ok(Raced::On);
        }
        let goal = match *target {
            Some(goal) => goal,
            None => {
                let sought = match part.others.first() {
                    Some(other) if other.start.slot == step.node.slot => {
                        env.seek_within(other, row, 1)?
                    }
                    _ => None,
                };
                let Some(sought) = sought else {
                    *race = Race::Over;
                    return Ok(Raced::On);
                };
                let Some(goal) = sought.nodes.first().copied() else {
                    return Ok(Raced::Nothing);
                };
                shortest.goal = Some(goal);
                *target = Some(goal);
                match shortest.depth_of(goal) {
                    Some(depth) if depth <= shortest.depth() => return Ok(Raced::Nothing),
                    Some(_) => {
                        shortest.last_layer = true;
                        *race = Race::Over;
                        return Ok(match shortest.selector {
                            Selector::AnyShortest => Raced::Reached,
                            Selector::AllShortest => Raced::On,
                        });
                    }
                    None => goal,
                }
            }
        };
        if goal == shortest.start() {
            *race = Race::Over;
            return Ok(Raced::On);
        }

        if matches!(race, Race::Early) {
            let mut sides = [Shortest::default(), Shortest::default()];
            sides[0].begin(Selector::AllShortest, shortest.start(), Circuits::None);
            sides[1].begin(Selector::AllShortest, goal, Circuits::None);
            *race = Race::Running(Box::new(Narrow {
                sides,
                side: 0,
                at: 0,
                scanned: 0,
                hop: None,
            }));
        }
        let Race::Running(narrow) = race else {
            return Ok(Raced::On);
        };
        let Narrow {
            sides,
            side,
            at,
            scanned,
            hop,
        } = &mut **narrow;
        let read = env.hop_read(relationship)?;
        let budget = shortest.scanned.saturating_mul(LEAD);
        let full = loop {
            if *scanned >= budget {
                return Ok(Raced::On);
            }
            let Some((node, adjacents)) = hop else {
                if let Some(node) = sides[*side].layer_node(*at) {
                    let read = if *side == 0 { read } else { read.reversed() };
                    let mut adjacents = self.spare.pop().unwrap_or_default();
                    env.hop_into(node, relationship, read, row, &mut adjacents)?;
                    *scanned += adjacents.weight();
                    *hop = Some((node, Hop::Read(adjacents)));
                    continue;
                }
                if !sides[*side].advance() {
                    return Ok(Raced::Nothing);
                }
                let far = &sides[1 - *side];
                let met: Vec<NodeId> = sides[*side]
                    .layer()
                    .iter()
                    .copied()
                    .filter(|node| far.depth_of(*node).is_some())
                    .collect();
                let walked = sides[0].depth() + sides[1].depth();
                if !met.is_empty() {
                    if walked < hops.min {
                        return Ok(Raced::Nothing);
                    }
                    let held = shortest
                        .bytes()
                        .saturating_add(sides[0].bytes())
                        .saturating_add(sides[1].bytes())
                        .saturating_add(met.capacity().saturating_mul(size_of::<NodeId>()));
                    let kept = shortest::between(sides, &met, |bytes| {
                        env.fits(held.saturating_add(bytes)).is_ok()
                    });
                    *race = Race::Over;
                    let Some(kept) = kept else {
                        return Ok(Raced::On);
                    };
                    shortest.confine(kept);
                    #[cfg(test)]
                    tests::confined();
                    return Ok(Raced::Kept);
                }
                if hops.max.is_some_and(|max| walked >= max) {
                    return Ok(Raced::Nothing);
                }
                *side = usize::from(sides[1].layer().len() < sides[0].layer().len());
                *at = 0;
                continue;
            };
            let node = *node;
            let mut full = false;
            while let Some(adjacent) = adjacents.next()? {
                if env.stops(1) {
                    return env.stopped();
                }
                if !self.used.contains(&adjacent.relationship)
                    && env.relationship_matches(
                        adjacent.relationship,
                        relationship,
                        row,
                        &self.fixed,
                    )?
                    && sides[*side].reach(node, adjacent.relationship, adjacent.other)
                {
                    let held = shortest
                        .bytes()
                        .saturating_add(sides[0].bytes())
                        .saturating_add(sides[1].bytes());
                    if env.fits(held).is_err() {
                        full = true;
                        break;
                    }
                }
            }
            if full {
                break true;
            }
            if let Some((_, adjacents)) = hop.take() {
                self.recycle_hop(adjacents);
            }
            *at += 1;
        };
        if full {
            *race = Race::Over;
        }
        Ok(Raced::On)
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

    #[allow(
        clippy::too_many_arguments,
        reason = "a layer of the search needs both the search and the pattern state"
    )]
    fn reach_kept<T: ReadTransaction>(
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
            if !shortest.keeps(adjacent.other) {
                continue;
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
        if let Some(group) = &relationship.group {
            let reversed = step_index < part.left;
            let origin = self.walk_origin(index, step_index, base);
            let walked = &self.trails[index].nodes[base + 1..];
            let near = std::iter::once(origin).chain(walked.iter().copied());
            let listed = |nodes: Vec<NodeId>| {
                let nodes = nodes.into_iter().map(Datum::Node);
                Datum::list(if reversed {
                    nodes.rev().collect()
                } else {
                    nodes.collect()
                })
            };
            if let Some(slot) = group.near_list {
                set(row, slot, listed(near.take(walked.len()).collect()));
            }
            if let Some(slot) = group.far_list {
                set(row, slot, listed(walked.to_vec()));
            }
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
