use std::collections::HashMap;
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
/// relationship, one layer of nodes at a time. Every node keeps each relationship that reaches
/// it from a node of the layer before, so the shortest walks to a node are all the ways back
/// from it to the start, and each is a trail. A reached node keeps its depth and the first of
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
    /// says whether `to` was reached for the first time.
    pub(crate) fn reach(&mut self, from: NodeId, relationship: RelationshipId, to: NodeId) -> bool {
        let depth = self.depth + 1;
        let at = u32::try_from(self.links.len()).unwrap_or(NONE);
        match self.reached.entry(to) {
            Entry::Vacant(vacant) => {
                vacant.insert(Reach { depth, head: at });
                self.links.push(Link {
                    relationship,
                    from,
                    next: NONE,
                });
                self.following.push(to);
                true
            }
            Entry::Occupied(mut occupied) => {
                let reach = occupied.get_mut();
                if reach.depth != depth {
                    return false;
                }
                let mut link = reach.head;
                while let Some(held) = self.links.get(link as usize) {
                    if held.relationship == relationship && held.from == from {
                        return false;
                    }
                    link = held.next;
                }
                self.links.push(Link {
                    relationship,
                    from,
                    next: reach.head,
                });
                reach.head = at;
                false
            }
        }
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
