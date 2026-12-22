use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::hash::BuildHasherDefault;
use std::mem::size_of;

use crate::gql::ast::Selector;
use crate::graph::KeyHasher;
use crate::graph::NodeId;
use crate::graph::RelationshipId;

const NONE: u32 = u32::MAX;

#[derive(Clone, Copy, Debug)]
struct Reach {
    depth: u64,
    head: u32,
}

#[derive(Clone, Copy, Debug)]
struct Link {
    relationship: RelationshipId,
    from: NodeId,
    next: u32,
}

/// A breadth-first search from one start node for the shortest walks of a variable-length
/// relationship, one layer of nodes at a time. For `ALL SHORTEST` every node keeps each
/// relationship that reaches it from a node of the layer before, so the shortest walks to a
/// node are all the ways back from it to the start, and each is a trail. A reached node keeps its depth and the first of
/// its links, each a relationship from a node of the layer before that names the next link to
/// the same node, and the walk given last is the links chosen from its end back to the start.
///
/// The start is never reached again, so the only walk that ends there is the empty one.
#[derive(Debug)]
pub(crate) struct Shortest {
    pub(crate) selector: Selector,
    start: NodeId,
    reached: HashMap<NodeId, Reach, BuildHasherDefault<KeyHasher>>,
    links: Vec<Link>,
    layer: Vec<NodeId>,
    following: Vec<NodeId>,
    depth: u64,
    taken: usize,
    chosen: Vec<u32>,
    /// The end of the walk given last, while other walks to it may follow.
    pub(crate) end: Option<NodeId>,
    /// Set once no layer after this one can hold an end.
    pub(crate) last_layer: bool,
    /// How many relationships the search read at the nodes it expanded.
    pub(crate) scanned: usize,
    /// The only node that can be an end, once a lookup found that there is at most one.
    pub(crate) goal: Option<NodeId>,
    kept: Option<Nodes>,
    kept_bytes: usize,
}

/// A set of nodes.
pub(crate) type Nodes = HashSet<NodeId, BuildHasherDefault<KeyHasher>>;

/// The nodes on the shortest walks between the starts of two searches that met at the nodes of
/// `met`, each of which both reached: those nodes and every node on a way back from one of them
/// to either start. `fits` is asked with the bytes the set and the work on it hold each time
/// they grow, and the set is given up, as `None`, once it answers that they do not fit.
pub(crate) fn between(
    sides: &[Shortest; 2],
    met: &[NodeId],
    mut fits: impl FnMut(usize) -> bool,
) -> Option<Nodes> {
    let mut kept = Nodes::default();
    let mut pending: Vec<NodeId> = Vec::new();
    let mut counted = 0;
    let mut grown = |kept: &Nodes, pending: &Vec<NodeId>| {
        let bytes = kept
            .capacity()
            .saturating_mul(size_of::<NodeId>() + 1)
            .saturating_add(pending.capacity().saturating_mul(size_of::<NodeId>()));
        if bytes == counted {
            return true;
        }
        counted = bytes;
        fits(bytes)
    };
    for side in sides {
        pending.extend_from_slice(met);
        if !grown(&kept, &pending) {
            return None;
        }
        while let Some(node) = pending.pop() {
            kept.insert(node);
            for from in side.froms(node) {
                if kept.insert(from) {
                    pending.push(from);
                }
            }
            if !grown(&kept, &pending) {
                return None;
            }
        }
    }
    Some(kept)
}

impl Default for Shortest {
    fn default() -> Self {
        Self {
            selector: Selector::AnyShortest,
            start: NodeId(0),
            reached: HashMap::default(),
            links: Vec::new(),
            layer: Vec::new(),
            following: Vec::new(),
            depth: 0,
            taken: 0,
            chosen: Vec::new(),
            end: None,
            last_layer: false,
            scanned: 0,
            goal: None,
            kept: None,
            kept_bytes: 0,
        }
    }
}

impl Shortest {
    /// Begins the search again from `start`, keeping what it allocated.
    pub(crate) fn begin(&mut self, selector: Selector, start: NodeId) {
        self.selector = selector;
        self.start = start;
        self.reached.clear();
        self.reached.insert(
            start,
            Reach {
                depth: 0,
                head: NONE,
            },
        );
        self.links.clear();
        self.layer.clear();
        self.layer.push(start);
        self.following.clear();
        self.depth = 0;
        self.taken = 0;
        self.chosen.clear();
        self.end = None;
        self.last_layer = false;
        self.scanned = 0;
        self.goal = None;
        self.kept = None;
        self.kept_bytes = 0;
    }

    /// Begins the search again from its start, to reach only the nodes of `kept` from then on.
    /// The caller leaves out the relationships to nodes that [`Shortest::keeps`] refuses. When `kept` holds every node on a shortest walk from the start to the one end the search
    /// is for, the search finds the same walks to that end, in the same order, as it does
    /// unconfined: each node of `kept` is reached from the layer before only by nodes of
    /// `kept`, so leaving the other nodes out changes neither the order of a layer's kept
    /// nodes nor their links.
    pub(crate) fn confine(&mut self, kept: Nodes) {
        let goal = self.goal;
        self.begin(self.selector, self.start);
        self.goal = goal;
        self.kept_bytes = kept.capacity().saturating_mul(size_of::<NodeId>() + 1);
        self.kept = Some(kept);
    }

    /// Whether the search was [confined](Shortest::confine).
    pub(crate) fn confined(&self) -> bool {
        self.kept.is_some()
    }

    /// Whether a confined search may reach `node`.
    pub(crate) fn keeps(&self, node: NodeId) -> bool {
        self.kept.as_ref().is_none_or(|kept| kept.contains(&node))
    }

    /// The nodes of the current layer.
    pub(crate) fn layer(&self) -> &[NodeId] {
        &self.layer
    }

    /// How many relationships the shortest walks to `node` take, if the search reached it.
    pub(crate) fn depth_of(&self, node: NodeId) -> Option<u64> {
        self.reached.get(&node).map(|reach| reach.depth)
    }

    /// The nodes of the layer before that the kept links to `node` come from.
    pub(crate) fn froms(&self, node: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        let mut link = self.reached.get(&node).map_or(NONE, |reach| reach.head);
        std::iter::from_fn(move || {
            let held = self.links.get(link as usize)?;
            link = held.next;
            Some(held.from)
        })
    }

    /// The node the search began at.
    pub(crate) fn start(&self) -> NodeId {
        self.start
    }

    /// How many relationships the walks to the nodes of the current layer take.
    pub(crate) fn depth(&self) -> u64 {
        self.depth
    }

    /// The node of the current layer at `at`.
    pub(crate) fn layer_node(&self, at: usize) -> Option<NodeId> {
        self.layer.get(at).copied()
    }

    /// The next node of the current layer to take as an end.
    pub(crate) fn next_end(&mut self) -> Option<NodeId> {
        let end = self.layer.get(self.taken).copied()?;
        self.taken += 1;
        Some(end)
    }

    /// Notes that `relationship` leads from `from`, a node of the current layer, to `to`, and
    /// says whether the search holds more than before.
    ///
    /// Each call adds at most one link and costs the same however many links the node holds. A
    /// layer expands each of its nodes once, and a node's relationships come once each, so no
    /// link can arrive twice. `ANY SHORTEST` keeps only the first link to a node, since it
    /// walks back to the start along one way only.
    pub(crate) fn reach(&mut self, from: NodeId, relationship: RelationshipId, to: NodeId) -> bool {
        let depth = self.depth + 1;
        let at = u32::try_from(self.links.len()).unwrap_or(NONE);
        let next = match self.reached.entry(to) {
            Entry::Vacant(vacant) => {
                vacant.insert(Reach { depth, head: at });
                self.following.push(to);
                NONE
            }
            Entry::Occupied(mut occupied) => {
                let reach = occupied.get_mut();
                if reach.depth != depth || self.selector == Selector::AnyShortest {
                    return false;
                }
                std::mem::replace(&mut reach.head, at)
            }
        };
        self.links.push(Link {
            relationship,
            from,
            next,
        });
        true
    }

    /// Moves on to the nodes reached from the current layer, and says whether there are any.
    pub(crate) fn advance(&mut self) -> bool {
        std::mem::swap(&mut self.layer, &mut self.following);
        self.following.clear();
        self.depth += 1;
        self.taken = 0;
        !self.layer.is_empty()
    }

    /// The bytes the search holds.
    pub(crate) fn bytes(&self) -> usize {
        self.reached
            .capacity()
            .saturating_mul(size_of::<(NodeId, Reach)>() + 1)
            .saturating_add(self.links.capacity().saturating_mul(size_of::<Link>()))
            .saturating_add(self.kept_bytes)
            .saturating_add(
                (self.layer.capacity() + self.following.capacity() + self.chosen.capacity())
                    .saturating_mul(size_of::<NodeId>()),
            )
    }

    /// Chooses the first shortest walk to `end`, a node the search reached.
    pub(crate) fn first_walk(&mut self, end: NodeId) {
        self.chosen.clear();
        self.end = Some(end);
        if let Some(reach) = self.reached.get(&end)
            && reach.head != NONE
        {
            self.descend(reach.head);
        }
    }

    /// Chooses the next shortest walk to the end of the one chosen last, if there is one.
    pub(crate) fn next_walk(&mut self) -> bool {
        while let Some(last) = self.chosen.pop() {
            let sibling = self.links.get(last as usize).map_or(NONE, |link| link.next);
            if sibling != NONE {
                self.descend(sibling);
                return true;
            }
        }
        false
    }

    fn descend(&mut self, mut link: u32) {
        loop {
            self.chosen.push(link);
            let Some(from) = self.links.get(link as usize).map(|link| link.from) else {
                return;
            };
            if from == self.start {
                return;
            }
            match self.reached.get(&from) {
                Some(reach) if reach.head != NONE => link = reach.head,
                _ => return,
            }
        }
    }

    /// The relationships of the chosen walk from the start, each with the node it leads to.
    pub(crate) fn walk(&self) -> impl Iterator<Item = (RelationshipId, NodeId)> + '_ {
        let end = self.end.unwrap_or(self.start);
        (0..self.chosen.len()).rev().filter_map(move |at| {
            let link = self.links.get(self.chosen[at] as usize)?;
            let to = match at.checked_sub(1) {
                Some(before) => self.links.get(self.chosen[before] as usize)?.from,
                None => end,
            };
            Some((link.relationship, to))
        })
    }
}

#[cfg(test)]
#[path = "shortest.test.rs"]
mod tests;
