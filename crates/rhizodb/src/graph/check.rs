use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::hash::Hash;
use std::rc::Rc;
use std::sync::Arc;

use crate::storage::ReadTransaction;
use crate::storage::StorageError;
use crate::storage::Table;
use crate::value::PropertyValue;

use super::FORMAT_VERSION;
use super::GraphError;
use super::GraphTx;
use super::NodeId;
use super::NodeRecord;
use super::RelationshipId;
use super::RelationshipRecord;
use super::adjacency;
use super::adjacency::Amended;
use super::adjacency::Change;
use super::adjacency::Edge;
use super::adjacency::PartRef;
use super::adjacency::SegmentId;
use super::adjacency::Side;
use super::columns;
use super::decode_u32;
use super::decode_u64;
use super::ids::Label;
use super::ids::PropertyKey;
use super::ids::RelationshipType;
use super::ids::Token;
use super::ids::TokenKind;
use super::index::ENTRY_TABLES;
use super::index::Element;
use super::index::Entry;
use super::index::Index;
use super::index::IndexKind;
use super::index::Target;
use super::index::document_length;
use super::index::encode_totals;
use super::keys;
use super::meta;
use super::meta::Delta;
use super::meta::LabelSetId;
use super::meta::MetaBytes;
use super::meta::MetaEdit;
use super::meta::Part;
use super::postings;
use super::postings::Block;
use super::records::Properties;
use super::relationships;
use super::relationships::ChunkRef;
use super::tokenize;

pub(super) const TOKEN_TAGS: [u8; 3] = [Label::TAG, RelationshipType::TAG, PropertyKey::TAG];

/// A counter in the metadata table that must stay above every identifier it has handed out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Counter {
    NodeId,
    RelationshipId,
    Token(u8),
    IndexId,
    LabelSetId,
}

/// One way a stored graph breaks an invariant of the key layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IntegrityViolation {
    FormatVersionMissing,
    FormatVersionMismatch(u32),
    TokenizerMismatch,
    Undecodable {
        table: Table,
        key: Vec<u8>,
    },
    CounterNotAboveAllocated {
        counter: Counter,
        highest: u64,
    },
    UnknownTokenTag(u8),
    TokenTablesDisagree {
        tag: u8,
        id: u32,
    },
    UnnamedToken {
        tag: u8,
        id: u32,
    },
    DanglingEndpoint {
        relationship: RelationshipId,
        node: NodeId,
    },
    MissingAdjacency {
        side: Side,
        relationship: RelationshipId,
    },
    OrphanAdjacency {
        side: Side,
        node: NodeId,
        relationship: RelationshipId,
    },
    NonCanonicalAdjacency(SegmentId),
    LabelSetTablesDisagree(u32),
    LabelSetUses {
        set: u32,
        stored: u64,
        actual: u64,
    },
    RelationshipCount {
        rel_type: u32,
        stored: u64,
        actual: u64,
    },
    UnknownLabelSet {
        node: NodeId,
        set: u32,
    },
    PropertyOfMissingNode {
        node: NodeId,
        key: u32,
    },
    NonCanonicalColumn {
        group: u64,
        key: u32,
    },
    NonCanonicalColumnDelta(NodeId),
    TooManyColumnDeltas(u64),
    OrphanColumns(u64),
    NonCanonicalNodeMeta(u64),
    StrayNodeMetaDelta(NodeId),
    DuplicateIndexId(u32),
    MissingIndexEntry {
        table: Table,
        key: Vec<u8>,
    },
    UnexpectedIndexEntry {
        table: Table,
        key: Vec<u8>,
    },
    WrongIndexEntry {
        table: Table,
        key: Vec<u8>,
    },
    SharedUniqueValue {
        index: u32,
        elements: (u64, u64),
    },
}

pub(super) type Resolve<'a> = &'a dyn Fn(LabelSetId) -> Option<Arc<[Token<Label>]>>;

#[derive(Default)]
pub(super) struct StoredGroup {
    pub(super) chunk: Option<Vec<u8>>,
    pub(super) deltas: Vec<(Vec<u8>, Vec<u8>)>,
}

pub(super) fn check_group(
    group: u64,
    stored: StoredGroup,
    label_sets: Resolve<'_>,
    violations: &mut Vec<IntegrityViolation>,
) -> Result<Option<MetaEdit>, GraphError> {
    let undecodable = |key: Vec<u8>| IntegrityViolation::Undecodable {
        table: Table::NodeChunks,
        key,
    };
    let Some(chunk) = stored.chunk else {
        for (key, value) in stored.deltas {
            match Delta::parse(&key, &value) {
                Ok(delta) => violations.push(IntegrityViolation::StrayNodeMetaDelta(
                    meta::node_at(group, delta.slot),
                )),
                Err(_) => violations.push(undecodable(key)),
            }
        }
        return Ok(None);
    };
    let Some(mut edit) = MetaBytes::parse(group, &chunk)
        .ok()
        .and_then(|bytes| bytes.to_edit().ok())
    else {
        violations.push(undecodable(meta::meta_key(group).to_vec()));
        return Ok(None);
    };
    let known = edit.live().all(|(_, set)| label_sets(set).is_some());
    let mut canonical = !known || encode(group, &edit, label_sets)? == Some(chunk);
    canonical &= stored.deltas.len() <= meta::MAX_DELTAS;
    for (key, value) in stored.deltas {
        let Ok(delta) = Delta::parse(&key, &value) else {
            violations.push(undecodable(key));
            continue;
        };
        if edit.label_set(delta.slot) != delta.before {
            violations.push(IntegrityViolation::StrayNodeMetaDelta(meta::node_at(
                group, delta.slot,
            )));
            continue;
        }
        canonical &= delta.before != delta.after;
        edit.set(delta.slot, delta.after);
    }
    canonical &= !edit.is_empty();
    if !canonical {
        violations.push(IntegrityViolation::NonCanonicalNodeMeta(group));
    }
    Ok(Some(edit))
}

pub(super) type StoredDelta = (usize, Vec<u8>, Vec<u8>);

pub(super) type DeltaEntry = (Token<PropertyKey>, Option<PropertyValue>);

#[derive(Default)]
pub(super) struct StoredSegment {
    parts: Vec<(Vec<u8>, Vec<u8>)>,
    cells: Vec<(usize, PropertyValue)>,
    unreadable: bool,
}

pub(super) fn check_part(
    key: &[u8],
    bytes: &[u8],
) -> Result<Vec<(usize, PropertyValue)>, GraphError> {
    columns::SegmentRef::parse(key, bytes)?
        .cells()
        .map(|cell| {
            let (at, cell) = cell?;
            Ok((at, cell.to_value()?))
        })
        .collect()
}

pub(super) fn decode_delta(key: &[u8], bytes: &[u8]) -> Result<Vec<DeltaEntry>, GraphError> {
    columns::DeltaRef::parse(key, bytes)?
        .entries()
        .map(|entry| {
            let (token, cell) = entry?;
            Ok((token, cell.map(columns::Cell::to_value).transpose()?))
        })
        .collect()
}

pub(super) fn encode(
    group: u64,
    edit: &MetaEdit,
    label_sets: Resolve<'_>,
) -> Result<Option<Vec<u8>>, GraphError> {
    edit.encode(group, |set| {
        label_sets(set).ok_or(GraphError::Corrupt(
            "a node has a label set that does not exist",
        ))
    })
}

pub(super) fn check_segment(
    id: &SegmentId,
    stored: &[adjacency::Stored],
    violations: &mut Vec<IntegrityViolation>,
) -> Result<Option<adjacency::Slots>, GraphError> {
    let undecodable = |key: &[u8]| IntegrityViolation::Undecodable {
        table: Table::Adjacency,
        key: key.to_vec(),
    };
    let mut parts = BTreeMap::new();
    let mut changes = BTreeMap::new();
    let mut readable = true;
    for (key, value) in stored {
        match adjacency::parse_key(key)? {
            (_, adjacency::Entry::Delta(position)) => match Change::parse(key, value) {
                Ok(change) => {
                    changes.insert(position, (change, value));
                }
                Err(_) => {
                    violations.push(undecodable(key));
                    readable = false;
                }
            },
            (_, adjacency::Entry::Part { .. }) => {
                match PartRef::parse(key, value).and_then(|part| part.slots()) {
                    Ok(slots) => parts.extend(slots),
                    Err(_) => {
                        violations.push(undecodable(key));
                        readable = false;
                    }
                }
            }
        }
    }
    if !readable {
        return Ok(None);
    }
    let held: Vec<(usize, &[Edge])> = parts
        .iter()
        .map(|(position, edges)| (*position, edges.as_slice()))
        .collect();
    let encoded = adjacency::encode_segment(id, &held)?;
    let stored_parts: Vec<adjacency::Stored> = stored
        .iter()
        .filter(|(key, _)| {
            matches!(
                adjacency::parse_key(key),
                Ok((_, adjacency::Entry::Part { .. }))
            )
        })
        .cloned()
        .collect();
    let mut canonical = encoded == stored_parts && changes.len() <= adjacency::MAX_DELTAS;
    canonical &= changes.is_empty() || !stored_parts.is_empty();
    let mut slots = parts;
    for (position, (change, bytes)) in changes {
        canonical &= change.encode(&id.delta_key(position)) == *bytes;
        let stored = slots.remove(&position).unwrap_or_default();
        let mut amended = Amended::new(Some(&change));
        let mut edges = Vec::new();
        let mut agrees = true;
        for edge in stored {
            agrees &= amended.stored(edge, &mut |edge| edges.push(edge)).is_ok();
        }
        agrees &= amended.finish(&mut |edge| edges.push(edge)).is_ok();
        if !agrees {
            violations.push(undecodable(&id.delta_key(position)));
            return Ok(None);
        }
        if !edges.is_empty() {
            slots.insert(position, edges);
        }
    }
    canonical &= !slots.is_empty();
    if !canonical {
        violations.push(IntegrityViolation::NonCanonicalAdjacency(*id));
    }
    Ok(Some(slots.into_iter().collect()))
}

pub(super) fn check_properties(properties: &Properties, check_named: &mut impl FnMut(u8, u32)) {
    for key in properties.keys() {
        check_named(PropertyKey::TAG, key.id());
    }
}

pub(super) fn check_columns(
    entries: BTreeMap<Vec<u8>, Vec<u8>>,
    live: &BTreeMap<NodeId, LabelSetId>,
    violations: &mut Vec<IntegrityViolation>,
) -> Result<BTreeMap<NodeId, Properties>, GraphError> {
    let mut base: BTreeMap<columns::ColumnId, BTreeMap<usize, PropertyValue>> = BTreeMap::new();
    let mut segments: BTreeMap<(u64, Token<PropertyKey>, usize), StoredSegment> = BTreeMap::new();
    let mut deltas: BTreeMap<u64, Vec<StoredDelta>> = BTreeMap::new();
    let mut groups = BTreeSet::new();
    let mut marked = BTreeSet::new();
    let mut chunks = columns::Chunks::default();
    let short = |chunks: &mut columns::Chunks,
                 segments: &mut BTreeMap<(u64, Token<PropertyKey>, usize), StoredSegment>,
                 violations: &mut Vec<IntegrityViolation>| {
        if let Some(key) = chunks.pending().map(<[u8]>::to_vec) {
            if let Ok(columns::ColumnKey::Segment {
                group,
                token,
                segment,
                ..
            }) = columns::parse_key(&key)
            {
                segments
                    .entry((group, token, segment))
                    .or_default()
                    .unreadable = true;
            }
            violations.push(IntegrityViolation::Undecodable {
                table: Table::NodeColumns,
                key,
            });
        }
        *chunks = columns::Chunks::default();
    };
    for (key, value) in entries {
        match columns::parse_key(&key) {
            Ok(
                columns::ColumnKey::Segment {
                    group,
                    token,
                    segment,
                    ..
                }
                | columns::ColumnKey::Chunk {
                    group,
                    token,
                    segment,
                    ..
                },
            ) => {
                groups.insert(group);
                let chunk = matches!(
                    columns::parse_key(&key),
                    Ok(columns::ColumnKey::Chunk { .. })
                );
                if !chunk {
                    short(&mut chunks, &mut segments, violations);
                }
                let stored = segments.entry((group, token, segment)).or_default();
                let (key, value) = match chunks.take(&key, &value) {
                    Ok(None) => continue,
                    Ok(Some(whole)) => (whole.key().to_vec(), whole.bytes().to_vec()),
                    Err(_) => {
                        stored.unreadable = true;
                        violations.push(IntegrityViolation::Undecodable {
                            table: Table::NodeColumns,
                            key,
                        });
                        chunks = columns::Chunks::default();
                        continue;
                    }
                };
                match check_part(&key, &value) {
                    Ok(cells) => {
                        let column = base.entry((group, token)).or_default();
                        for (at, value) in &cells {
                            column.insert(segment * columns::SEGMENT_SLOTS + at, value.clone());
                        }
                        stored.cells.extend(cells);
                    }
                    Err(_) => {
                        stored.unreadable = true;
                        violations.push(IntegrityViolation::Undecodable {
                            table: Table::NodeColumns,
                            key: key.clone(),
                        });
                    }
                }
                stored.parts.push((key, value));
            }
            Ok(columns::ColumnKey::Delta { group, slot }) => {
                short(&mut chunks, &mut segments, violations);
                groups.insert(group);
                deltas.entry(group).or_default().push((slot, key, value));
            }
            Ok(columns::ColumnKey::Erase { group }) => {
                short(&mut chunks, &mut segments, violations);
                groups.insert(group);
                if columns::parse_erase_mark(&key, &value).is_ok() {
                    marked.insert(group);
                } else {
                    violations.push(IntegrityViolation::Undecodable {
                        table: Table::NodeColumns,
                        key,
                    });
                }
            }
            Err(_) => violations.push(IntegrityViolation::Undecodable {
                table: Table::NodeColumns,
                key,
            }),
        }
    }
    short(&mut chunks, &mut segments, violations);
    let held: BTreeSet<u64> = live.keys().map(|node| meta::row_group(*node)).collect();
    violations.extend(
        groups
            .difference(&held)
            .map(|group| IntegrityViolation::OrphanColumns(*group)),
    );
    for ((group, token, segment), stored) in segments {
        if stored.unreadable {
            continue;
        }
        let cells: Vec<(usize, columns::Cell<'_>)> = stored
            .cells
            .iter()
            .map(|(at, value)| (*at, columns::Cell::of(value)))
            .collect();
        let canonical = columns::encode_segment(group, token, segment, &cells)?
            .into_iter()
            .map(|(key, bytes)| (key.to_vec(), bytes))
            .eq(stored.parts);
        if !canonical {
            violations.push(IntegrityViolation::NonCanonicalColumn {
                group,
                key: token.id(),
            });
        }
    }
    let mut changes: Vec<(columns::ColumnId, usize, Option<PropertyValue>)> = Vec::new();
    for (group, stored) in deltas {
        if stored.len() > columns::MAX_DELTAS {
            violations.push(IntegrityViolation::TooManyColumnDeltas(group));
        }
        for (slot, key, bytes) in stored {
            let Ok(entries) = decode_delta(&key, &bytes) else {
                violations.push(IntegrityViolation::Undecodable {
                    table: Table::NodeColumns,
                    key,
                });
                continue;
            };
            let encoded = columns::encode_delta(
                &columns::delta_key(group, slot),
                entries
                    .iter()
                    .map(|(token, value)| (*token, value.as_ref().map(columns::Cell::of))),
            );
            let mut canonical = encoded == bytes;
            for (token, after) in entries {
                let before = base
                    .get(&(group, token))
                    .and_then(|column| column.get(&slot))
                    .map(columns::Cell::of);
                canonical &= !columns::same_state(before, after.as_ref().map(columns::Cell::of));
                changes.push(((group, token), slot, after));
            }
            if !canonical {
                violations.push(IntegrityViolation::NonCanonicalColumnDelta(meta::node_at(
                    group, slot,
                )));
            }
        }
    }
    for (id, slot, after) in changes {
        let column = base.entry(id).or_default();
        match after {
            Some(value) => column.insert(slot, value),
            None => column.remove(&slot),
        };
    }
    let mut properties: BTreeMap<NodeId, Properties> = BTreeMap::new();
    for ((group, token), column) in base {
        for (slot, value) in column {
            let node = meta::node_at(group, slot);
            if live.contains_key(&node) {
                properties.entry(node).or_default().insert(token, value);
            } else if !marked.contains(&group) {
                violations.push(IntegrityViolation::PropertyOfMissingNode {
                    node,
                    key: token.id(),
                });
            }
        }
    }
    Ok(properties)
}

type StoredCount = Option<(u32, u64)>;

const BATCH: usize = 256;
const HELD_GROUPS: usize = 4;
const HELD_CHUNKS: usize = 64;
const HELD_EDGES: usize = HELD_CHUNKS * relationships::CHUNK_SLOTS;
const HELD_LOOKUPS: usize = HELD_GROUPS * meta::SLOTS;
const HELD_LIVE: usize = 1024;
const HELD_IRREGULAR: usize = HELD_SEGMENTS;
const HELD_SLOTS: usize = adjacency::SEGMENT_SLOTS;
const HELD_SEGMENTS: usize = 64;
const HELD_NAMES: usize = 1024;
const SET_WINDOW: usize = 1 << 14;
const FAR: [u8; 64] = [0xff; 64];

// ast-grep-ignore
// The relationship chunks the bounded checks on this thread decoded, which tests read.
#[cfg(test)]
thread_local! {
    pub(crate) static DECODED_CHUNKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// ast-grep-ignore
// The row groups, adjacency segments, and row groups' live slots the bounded checks on this thread loaded, which tests read.
#[cfg(test)]
thread_local! {
    pub(crate) static LOADED_GROUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static LOADED_SEGMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static LOADED_LIVE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static READ_SLOTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The row groups, relationship chunks, and adjacency segments, among other parts, that a
/// bounded check holds at most at once, so its working set does not grow with the graph,
/// besides the edges of the adjacency parts and slots it holds, which a hub makes as many as
/// its relationships, since a single adjacency part is held whole and each held part or slot
/// counts as one.
#[cfg(test)]
pub(crate) const HELD_PARTS: usize = HELD_GROUPS * meta::SLOTS
    + HELD_CHUNKS * relationships::CHUNK_SLOTS
    + HELD_SEGMENTS
    + HELD_EDGES
    + HELD_LOOKUPS
    + HELD_LIVE
    + HELD_IRREGULAR
    + HELD_SLOTS
    + 2 * HELD_NAMES
    + 3 * SET_WINDOW
    + 2 * BATCH
    + 128;

enum Stop {
    Full,
    Found(u64),
    Failed(GraphError),
}

impl From<StorageError> for Stop {
    fn from(error: StorageError) -> Self {
        Self::Failed(GraphError::from(error))
    }
}

fn stopped(result: Result<(), Stop>) -> Result<Option<u64>, GraphError> {
    match result {
        Ok(()) | Err(Stop::Full) => Ok(None),
        Err(Stop::Found(found)) => Ok(Some(found)),
        Err(Stop::Failed(error)) => Err(error),
    }
}

struct Lru<K, V> {
    held: usize,
    tick: u64,
    entries: HashMap<K, (u64, V)>,
    order: BTreeMap<u64, K>,
}

impl<K: Hash + Eq + Clone, V: Clone> Lru<K, V> {
    fn new(held: usize) -> Self {
        Self {
            held,
            tick: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
        }
    }

    fn get(&mut self, key: &K) -> Option<V> {
        let (tick, value) = self.entries.get_mut(key)?;
        self.order.remove(tick);
        self.tick += 1;
        *tick = self.tick;
        self.order.insert(self.tick, key.clone());
        Some(value.clone())
    }

    fn put(&mut self, key: K, value: V) {
        if self.entries.len() >= self.held
            && let Some((_, oldest)) = self.order.pop_first()
        {
            self.entries.remove(&oldest);
        }
        self.tick += 1;
        self.order.insert(self.tick, key.clone());
        self.entries.insert(key, (self.tick, value));
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Default)]
struct Group {
    live: BTreeMap<NodeId, LabelSetId>,
    records: BTreeMap<NodeId, NodeRecord>,
}

type Records = Option<BTreeMap<RelationshipId, RelationshipRecord>>;

type LabelSets = BTreeMap<LabelSetId, Option<Arc<[Token<Label>]>>>;

// ast-grep-ignore
// The far node of each relationship a segment lists, by its position in the segment and its ID, the last edge winning where a damaged slot lists one twice.
type FarNodes = BTreeMap<(usize, RelationshipId), NodeId>;

type PendingBlocks = BTreeMap<(usize, String), Block>;

type SlotFar = BTreeMap<RelationshipId, NodeId>;

// ast-grep-ignore
// A relationship's endpoint or adjacency entry that waits to be looked up: the violation index it reports at, the relationship, and what to look up.
type PendingLookup = (usize, RelationshipId, Lookup);

#[derive(Clone, Copy)]
enum Lookup {
    Endpoint(NodeId),
    Adjacency {
        side: Side,
        owner: NodeId,
        other: NodeId,
        rel_type: u32,
    },
}

// ast-grep-ignore
// An adjacency edge that waits for its relationship to be read: the violation index it reports at, its side, the node and the far node its segment names, and its relationship type.
type PendingEdge = (usize, Side, NodeId, adjacency::Edge, u32);

type Visit<'a, S> = &'a mut dyn FnMut(&mut S, Vec<u8>, Vec<u8>) -> Result<(), GraphError>;

struct Bounded<'a, T: ReadTransaction> {
    tx: &'a GraphTx<T>,
    violations: Vec<IntegrityViolation>,
    indexes: Vec<Index>,
    names: Lru<(u8, u32), bool>,
    sets: Lru<LabelSetId, Option<Arc<[Token<Label>]>>>,
    groups: Lru<u64, Rc<Group>>,
    live: Lru<u64, Rc<[u64]>>,
    irregular: Option<BTreeSet<SegmentId>>,
    slots: Lru<(SegmentId, usize), Rc<SlotFar>>,
    last_slot: Option<(SegmentId, usize)>,
    chunks: Lru<u64, Rc<Records>>,
    segments: Lru<SegmentId, Rc<Option<FarNodes>>>,
    pending: PendingBlocks,
    pending_block: Option<u64>,
    totals: Vec<(u64, u64)>,
    expected: BTreeMap<Table, u64>,
    missing: BTreeMap<Table, u64>,
    shared: BTreeSet<u32>,
    reported: BTreeSet<(Table, Vec<u8>)>,
    segment: Option<(SegmentId, Vec<adjacency::Stored>)>,
    edges: Vec<PendingEdge>,
    lookups: Vec<PendingLookup>,
    highest_node: Option<u64>,
    highest_relationship: Option<u64>,
    peak: usize,
}

/// The IDs that more than one index of `indexes` takes. The integrity checks judge an index
/// entry under such an ID only by whether it is there, since the indexes that share the ID each
/// build their own value for it.
pub(super) fn shared_ids(indexes: &[Index]) -> BTreeSet<u32> {
    let mut seen = BTreeSet::new();
    indexes
        .iter()
        .filter(|index| !seen.insert(index.id))
        .map(|index| index.id)
        .collect()
}

/// The ID of the index an entry of an index table belongs to, which leads its key.
pub(super) fn index_id_of(key: &[u8]) -> Option<u32> {
    key.first_chunk::<4>().map(|id| u32::from_be_bytes(*id))
}

fn first_found<T: ReadTransaction>(
    transaction: &T,
    table: Table,
    start: &[u8],
    end: &[u8],
    found: impl Fn(&[u8]) -> Option<u64>,
) -> Result<Option<u64>, GraphError> {
    stopped(
        transaction.visit_range(table, start, end, |key, _| match found(key) {
            Some(at) => Err(Stop::Found(at)),
            None => Ok(()),
        }),
    )
}

impl<'a, T: ReadTransaction> Bounded<'a, T> {
    fn new(tx: &'a GraphTx<T>) -> Self {
        Self {
            tx,
            violations: Vec::new(),
            indexes: Vec::new(),
            names: Lru::new(HELD_NAMES),
            sets: Lru::new(HELD_NAMES),
            groups: Lru::new(HELD_GROUPS),
            live: Lru::new(HELD_LIVE),
            irregular: None,
            slots: Lru::new(HELD_SLOTS),
            last_slot: None,
            chunks: Lru::new(HELD_CHUNKS),
            segments: Lru::new(HELD_SEGMENTS),
            pending: BTreeMap::new(),
            pending_block: None,
            totals: Vec::new(),
            expected: BTreeMap::new(),
            missing: BTreeMap::new(),
            shared: BTreeSet::new(),
            reported: BTreeSet::new(),
            segment: None,
            edges: Vec::new(),
            lookups: Vec::new(),
            highest_node: None,
            highest_relationship: None,
            peak: 0,
        }
    }

    fn note(&mut self, extra: usize) {
        let held = self.names.len()
            + self.sets.len()
            + self.groups.len() * meta::SLOTS
            + self.chunks.len() * relationships::CHUNK_SLOTS
            + self.segments.len()
            + self.pending.len()
            + self.edges.len()
            + self.lookups.len()
            + self.live.len()
            + self.irregular.as_ref().map_or(0, BTreeSet::len)
            + self.slots.len()
            + extra;
        self.peak = self.peak.max(held);
    }

    fn scan(
        &mut self,
        table: Table,
        prefix: &[u8],
        each: Visit<'_, Self>,
    ) -> Result<(), GraphError> {
        let mut start = prefix.to_vec();
        let mut far = prefix.to_vec();
        far.extend_from_slice(&FAR);
        loop {
            let mut batch = Vec::with_capacity(BATCH);
            stopped(
                self.tx
                    .transaction
                    .visit_range(table, &start, &far, |key, value| {
                        batch.push((key.to_vec(), value.to_vec()));
                        if batch.len() == BATCH {
                            return Err(Stop::Full);
                        }
                        Ok(())
                    }),
            )?;
            let full = batch.len() == BATCH;
            let last = batch.last().map(|(key, _)| key.clone());
            self.note(batch.len());
            for (key, value) in batch {
                each(self, key, value)?;
            }
            match (full, last) {
                (true, Some(mut key)) => {
                    key.push(0);
                    start = key;
                }
                _ => break,
            }
        }
        let beyond = stopped(
            self.tx
                .transaction
                .visit_prefix(table, &far, |_, _| Err(Stop::Found(0))),
        )?;
        if beyond.is_some() {
            self.scan(table, &far, each)?;
        }
        Ok(())
    }

    fn named(&mut self, tag: u8, id: u32) -> Result<bool, GraphError> {
        if let Some(named) = self.names.get(&(tag, id)) {
            return Ok(named);
        }
        let mut key = vec![tag];
        key.extend_from_slice(&id.to_be_bytes());
        let named = self
            .tx
            .transaction
            .get(Table::TokenById, &key)?
            .is_some_and(|name| String::from_utf8(name).is_ok());
        self.names.put((tag, id), named);
        Ok(named)
    }

    fn check_named(&mut self, tag: u8, id: u32) -> Result<(), GraphError> {
        if !self.named(tag, id)? {
            self.violations
                .push(IntegrityViolation::UnnamedToken { tag, id });
        }
        Ok(())
    }

    fn check_record_names(&mut self, properties: &Properties) -> Result<(), GraphError> {
        let mut keys = Vec::new();
        check_properties(properties, &mut |tag, id| keys.push((tag, id)));
        for (tag, id) in keys {
            self.check_named(tag, id)?;
        }
        Ok(())
    }

    fn label_set(&mut self, set: LabelSetId) -> Result<Option<Arc<[Token<Label>]>>, GraphError> {
        if set == LabelSetId::EMPTY {
            return Ok(Some(Arc::from([])));
        }
        if let Some(labels) = self.sets.get(&set) {
            return Ok(labels);
        }
        let labels = self
            .tx
            .transaction
            .get(Table::LabelSets, &set.0.to_be_bytes())?
            .and_then(|bytes| meta::parse_label_set(&bytes).ok());
        self.sets.put(set, labels.clone());
        Ok(labels)
    }

    fn check_tokens(&mut self) -> Result<(BTreeSet<u8>, BTreeMap<u8, u64>), GraphError> {
        let mut tags = BTreeSet::new();
        let mut highest: BTreeMap<u8, u64> = BTreeMap::new();
        self.scan(Table::TokenByName, &[], &mut |this, key, value| {
            let parsed = key
                .split_first()
                .and_then(|(tag, name)| Some((*tag, String::from_utf8(name.to_vec()).ok()?)))
                .zip(decode_u32(&value).ok());
            let Some(((tag, name), id)) = parsed else {
                this.violations.push(IntegrityViolation::Undecodable {
                    table: Table::TokenByName,
                    key,
                });
                return Ok(());
            };
            tags.insert(tag);
            let mut id_key = vec![tag];
            id_key.extend_from_slice(&id.to_be_bytes());
            let agrees = this
                .tx
                .transaction
                .get(Table::TokenById, &id_key)?
                .and_then(|stored| String::from_utf8(stored).ok())
                == Some(name);
            if !agrees {
                this.violations
                    .push(IntegrityViolation::TokenTablesDisagree { tag, id });
            }
            Ok(())
        })?;
        self.scan(Table::TokenById, &[], &mut |this, key, value| {
            let parsed = <[u8; 5]>::try_from(key.as_slice())
                .ok()
                .map(|bytes| {
                    let id = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
                    (bytes[0], id)
                })
                .zip(String::from_utf8(value).ok());
            let Some(((tag, id), name)) = parsed else {
                this.violations.push(IntegrityViolation::Undecodable {
                    table: Table::TokenById,
                    key,
                });
                return Ok(());
            };
            tags.insert(tag);
            let held = highest.entry(tag).or_default();
            *held = (*held).max(u64::from(id));
            let mut name_key = vec![tag];
            name_key.extend_from_slice(name.as_bytes());
            let agrees = this
                .tx
                .transaction
                .get(Table::TokenByName, &name_key)?
                .and_then(|stored| decode_u32(&stored).ok())
                == Some(id);
            if !agrees {
                this.violations
                    .push(IntegrityViolation::TokenTablesDisagree { tag, id });
            }
            Ok(())
        })?;
        for tag in tags.iter().filter(|tag| !TOKEN_TAGS.contains(tag)) {
            self.violations
                .push(IntegrityViolation::UnknownTokenTag(*tag));
        }
        Ok((tags, highest))
    }

    fn check_label_sets(&mut self) -> Result<Option<u64>, GraphError> {
        let mut highest = None;
        self.scan(Table::LabelSets, &[], &mut |this, key, value| {
            let parsed = <[u8; 4]>::try_from(key.as_slice())
                .ok()
                .map(u32::from_be_bytes)
                .filter(|id| *id != LabelSetId::EMPTY.0)
                .zip(meta::parse_label_set(&value).ok());
            let Some((id, labels)) = parsed else {
                this.violations.push(IntegrityViolation::Undecodable {
                    table: Table::LabelSets,
                    key,
                });
                return Ok(());
            };
            highest = highest.max(Some(u64::from(id)));
            for label in labels.iter() {
                this.check_named(Label::TAG, label.id())?;
            }
            let by_key = this
                .tx
                .transaction
                .get(Table::LabelSetByTokens, &meta::label_set_key(&labels))?
                .and_then(|stored| meta::parse_set_uses(&stored).ok())
                .map(|(set, _)| set.0);
            if by_key != Some(id) {
                this.violations
                    .push(IntegrityViolation::LabelSetTablesDisagree(id));
            }
            Ok(())
        })?;
        self.scan(Table::LabelSetByTokens, &[], &mut |this, key, value| {
            let (Ok(_), Ok((set, _))) = (meta::parse_label_set(&key), meta::parse_set_uses(&value))
            else {
                this.violations.push(IntegrityViolation::Undecodable {
                    table: Table::LabelSetByTokens,
                    key,
                });
                return Ok(());
            };
            let agrees = set != LabelSetId::EMPTY
                && this
                    .tx
                    .transaction
                    .get(Table::LabelSets, &set.0.to_be_bytes())?
                    .and_then(|stored| meta::parse_label_set(&stored).ok())
                    .is_some_and(|labels| meta::label_set_key(&labels) == key);
            if !agrees {
                this.violations
                    .push(IntegrityViolation::LabelSetTablesDisagree(set.0));
            }
            Ok(())
        })?;
        Ok(highest)
    }

    fn group_names(
        &mut self,
        each: &mut dyn FnMut(&mut Self, LabelSetId) -> Result<(), GraphError>,
    ) -> Result<(), GraphError> {
        let mut current: Option<(u64, BTreeSet<LabelSetId>)> = None;
        let finish = |this: &mut Self,
                      current: &mut Option<(u64, BTreeSet<LabelSetId>)>,
                      each: &mut dyn FnMut(&mut Self, LabelSetId) -> Result<(), GraphError>|
         -> Result<(), GraphError> {
            if let Some((_, mut sets)) = current.take() {
                sets.remove(&LabelSetId::EMPTY);
                for set in sets {
                    each(this, set)?;
                }
            }
            Ok(())
        };
        self.scan(Table::NodeChunks, &[], &mut |this, key, value| {
            let Ok(Some((group, part))) = meta::parse_key(&key) else {
                return Ok(());
            };
            if current.as_ref().map(|(held, _)| *held) != Some(group) {
                finish(this, &mut current, each)?;
                current = Some((group, BTreeSet::new()));
            }
            let Some((_, sets)) = current.as_mut() else {
                return Ok(());
            };
            match part {
                Part::Chunk => {
                    if let Ok(chunk) = MetaBytes::parse(group, &value) {
                        sets.extend(chunk.head().dictionary());
                    }
                }
                Part::Delta(_) => {
                    if let Some(after) = Delta::parse(&key, &value)
                        .ok()
                        .and_then(|delta| delta.after)
                    {
                        sets.insert(after);
                    }
                }
            }
            Ok(())
        })?;
        finish(self, &mut current, each)
    }

    fn check_label_set_uses(&mut self) -> Result<(), GraphError> {
        let mut low = 0u32;
        loop {
            let mut window: BTreeSet<u32> = BTreeSet::new();
            let admit = |window: &mut BTreeSet<u32>, set: u32| {
                if set >= low {
                    window.insert(set);
                    if window.len() > SET_WINDOW {
                        window.pop_last();
                    }
                }
            };
            self.scan(Table::LabelSetByTokens, &[], &mut |_, _, value| {
                if let Ok((set, _)) = meta::parse_set_uses(&value) {
                    admit(&mut window, set.0);
                }
                Ok(())
            })?;
            self.group_names(&mut |_, set| {
                admit(&mut window, set.0);
                Ok(())
            })?;
            let Some(&last) = window.last() else {
                return Ok(());
            };
            let high = if window.len() == SET_WINDOW {
                last
            } else {
                u32::MAX
            };
            drop(window);
            let within = |set: LabelSetId| (low..=high).contains(&set.0);
            let mut stored: BTreeMap<LabelSetId, i64> = BTreeMap::new();
            self.scan(Table::LabelSetByTokens, &[], &mut |_, _, value| {
                if let Ok((set, groups)) = meta::parse_set_uses(&value)
                    && within(set)
                {
                    stored.insert(set, i64::try_from(groups).unwrap_or(i64::MAX));
                }
                Ok(())
            })?;
            let mut named: BTreeMap<LabelSetId, u64> = BTreeMap::new();
            self.group_names(&mut |_, set| {
                if within(set) {
                    *named.entry(set).or_default() += 1;
                }
                Ok(())
            })?;
            let sets: BTreeSet<LabelSetId> = stored.keys().chain(named.keys()).copied().collect();
            self.note(stored.len() + named.len() + sets.len());
            for set in sets {
                let unnamed = stored.get(&set) == Some(&0);
                let stored = stored.get(&set).copied().unwrap_or_default();
                let actual = named.get(&set).copied().unwrap_or_default();
                if unnamed || stored != i64::try_from(actual).unwrap_or(i64::MAX) {
                    self.violations.push(IntegrityViolation::LabelSetUses {
                        set: set.0,
                        stored: u64::try_from(stored).unwrap_or_default(),
                        actual,
                    });
                }
            }
            if high == u32::MAX {
                return Ok(());
            }
            low = high + 1;
        }
    }

    fn relationship_types(&mut self, each: &mut dyn FnMut(u32)) -> Result<(), GraphError> {
        self.scan(Table::RelationshipChunks, &[], &mut |this, key, value| {
            let Ok(chunk) = relationships::parse_key(&key) else {
                return Ok(());
            };
            if let Some(records) = decode_chunk(chunk, &key, &value) {
                this.note(records.len());
                for record in records.values() {
                    each(record.rel_type.id());
                }
            }
            Ok(())
        })
    }

    fn stored_relationship_counts(
        &mut self,
        each: &mut dyn FnMut(&mut Self, Vec<u8>, StoredCount),
    ) -> Result<(), GraphError> {
        self.scan(
            Table::Metadata,
            keys::RELATIONSHIP_COUNT_PREFIX,
            &mut |this, key, value| {
                let count = decode_u64(&value)
                    .ok()
                    .filter(|count| i64::try_from(*count).is_ok());
                let stored = keys::parse_relationship_count_key(&key).zip(count);
                each(this, key, stored);
                Ok(())
            },
        )
    }

    // ast-grep-ignore
    // Compares the count of each relationship type with the relationships of that type, over windows of a fixed number of types, so how many types the graph has does not change what the check holds.
    fn check_relationship_counts(&mut self) -> Result<(), GraphError> {
        self.stored_relationship_counts(&mut |this, key, stored| {
            if stored.is_none() {
                this.violations.push(IntegrityViolation::Undecodable {
                    table: Table::Metadata,
                    key,
                });
            }
        })?;
        let mut low = 0u32;
        loop {
            let mut window: BTreeSet<u32> = BTreeSet::new();
            let admit = |window: &mut BTreeSet<u32>, rel_type: u32| {
                if rel_type >= low {
                    window.insert(rel_type);
                    if window.len() > SET_WINDOW {
                        window.pop_last();
                    }
                }
            };
            self.stored_relationship_counts(&mut |_, _, stored| {
                if let Some((rel_type, _)) = stored {
                    admit(&mut window, rel_type);
                }
            })?;
            self.relationship_types(&mut |rel_type| admit(&mut window, rel_type))?;
            let Some(&last) = window.last() else {
                return Ok(());
            };
            let high = if window.len() == SET_WINDOW {
                last
            } else {
                u32::MAX
            };
            drop(window);
            let within = |rel_type: u32| (low..=high).contains(&rel_type);
            let mut stored: BTreeMap<u32, u64> = BTreeMap::new();
            self.stored_relationship_counts(&mut |_, _, held| {
                if let Some((rel_type, count)) = held
                    && within(rel_type)
                {
                    stored.insert(rel_type, count);
                }
            })?;
            let mut actual: BTreeMap<u32, u64> = BTreeMap::new();
            self.relationship_types(&mut |rel_type| {
                if within(rel_type) {
                    *actual.entry(rel_type).or_default() += 1;
                }
            })?;
            let types: BTreeSet<u32> = stored.keys().chain(actual.keys()).copied().collect();
            self.note(stored.len() + actual.len() + types.len());
            for rel_type in types {
                let held = stored.get(&rel_type).copied();
                let found = actual.get(&rel_type).copied().unwrap_or_default();
                if held == Some(0) || held.unwrap_or_default() != found {
                    self.violations.push(IntegrityViolation::RelationshipCount {
                        rel_type,
                        stored: held.unwrap_or_default(),
                        actual: found,
                    });
                }
            }
            if high == u32::MAX {
                return Ok(());
            }
            low = high + 1;
        }
    }

    fn load_live(
        &mut self,
        group: u64,
        violations: &mut Vec<IntegrityViolation>,
    ) -> Result<(BTreeMap<NodeId, LabelSetId>, LabelSets), GraphError> {
        let mut stored = StoredGroup::default();
        for (key, value) in self
            .tx
            .transaction
            .scan_prefix(Table::NodeChunks, &meta::group_prefix(group))?
        {
            match meta::parse_key(&key) {
                Ok(Some((held, Part::Chunk))) if held == group => stored.chunk = Some(value),
                Ok(Some((held, Part::Delta(_)))) if held == group => {
                    stored.deltas.push((key, value));
                }
                _ => {}
            }
        }
        let mut sets: LabelSets = BTreeMap::new();
        let mut wanted: BTreeSet<LabelSetId> = BTreeSet::new();
        if let Some(chunk) = stored.chunk.as_deref()
            && let Ok(bytes) = MetaBytes::parse(group, chunk)
        {
            wanted.extend(bytes.head().dictionary());
        }
        for (key, value) in &stored.deltas {
            if let Ok(delta) = Delta::parse(key, value) {
                wanted.extend(delta.before);
                wanted.extend(delta.after);
            }
        }
        if let Some(chunk) = stored.chunk.as_deref()
            && let Ok(edit) = MetaBytes::parse(group, chunk).and_then(MetaBytes::to_edit)
        {
            wanted.extend(edit.live().map(|(_, set)| set));
        }
        for set in wanted {
            let labels = self.label_set(set)?;
            sets.insert(set, labels);
        }
        let resolve = |set: LabelSetId| match sets.get(&set) {
            Some(labels) => labels.clone(),
            None if set == LabelSetId::EMPTY => Some(Arc::from([])),
            None => None,
        };
        let mut live = BTreeMap::new();
        if let Some(edit) = check_group(group, stored, &resolve, violations)? {
            for (slot, set) in edit.live() {
                let node = meta::node_at(group, slot);
                if resolve(set).is_none() {
                    violations.push(IntegrityViolation::UnknownLabelSet { node, set: set.0 });
                }
                live.insert(node, set);
            }
        }
        Ok((live, sets))
    }

    fn load_group(
        &mut self,
        group: u64,
        violations: &mut Vec<IntegrityViolation>,
    ) -> Result<Group, GraphError> {
        let (live, sets) = self.load_live(group, violations)?;
        let resolve = |set: LabelSetId| match sets.get(&set) {
            Some(labels) => labels.clone(),
            None if set == LabelSetId::EMPTY => Some(Arc::from([])),
            None => None,
        };
        let mut entries = BTreeMap::new();
        for (key, value) in self
            .tx
            .transaction
            .scan_prefix(Table::NodeColumns, &columns::deltas_prefix(group))?
            .into_iter()
            .chain(
                self.tx
                    .transaction
                    .scan_prefix(Table::NodeColumns, &columns::segments_start(group))?,
            )
        {
            let held = match columns::parse_key(&key) {
                Ok(
                    columns::ColumnKey::Delta { group, .. }
                    | columns::ColumnKey::Erase { group }
                    | columns::ColumnKey::Segment { group, .. }
                    | columns::ColumnKey::Chunk { group, .. },
                ) => group,
                Err(_) => continue,
            };
            if held == group {
                entries.insert(key, value);
            }
        }
        let mut properties = check_columns(entries, &live, violations)?;
        let mut records = BTreeMap::new();
        for (node, set) in &live {
            let labels = resolve(*set)
                .map(|labels| labels.iter().copied().collect())
                .unwrap_or_default();
            let properties = properties.remove(node).unwrap_or_default();
            records.insert(*node, NodeRecord { labels, properties });
        }
        Ok(Group { live, records })
    }

    fn group(&mut self, group: u64) -> Result<Rc<Group>, GraphError> {
        if let Some(held) = self.groups.get(&group) {
            return Ok(held);
        }
        #[cfg(test)]
        LOADED_GROUPS.with(|loaded| loaded.set(loaded.get() + 1));
        let loaded = Rc::new(self.load_group(group, &mut Vec::new())?);
        self.groups.put(group, Rc::clone(&loaded));
        self.note(0);
        Ok(loaded)
    }

    fn node_live(&mut self, node: NodeId) -> Result<bool, GraphError> {
        let (group, slot) = meta::locate(node);
        if let Some(held) = self.groups.get(&group) {
            return Ok(held.live.contains_key(&node));
        }
        let live = match self.live.get(&group) {
            Some(live) => live,
            None => {
                #[cfg(test)]
                LOADED_LIVE.with(|loaded| loaded.set(loaded.get() + 1));
                let mut bits = vec![0u64; meta::SLOTS.div_ceil(64)];
                for (node, _) in self.load_live(group, &mut Vec::new())?.0 {
                    let (_, at) = meta::locate(node);
                    bits[at / 64] |= 1 << (at % 64);
                }
                let live: Rc<[u64]> = Rc::from(bits);
                self.live.put(group, Rc::clone(&live));
                self.note(0);
                live
            }
        };
        Ok(live[slot / 64] & (1 << (slot % 64)) != 0)
    }

    fn node_record(&mut self, node: NodeId) -> Result<Option<NodeRecord>, GraphError> {
        Ok(self
            .group(meta::row_group(node))?
            .records
            .get(&node)
            .cloned())
    }

    fn chunk(&mut self, chunk: u64) -> Result<Rc<Records>, GraphError> {
        if let Some(held) = self.chunks.get(&chunk) {
            return Ok(held);
        }
        #[cfg(test)]
        DECODED_CHUNKS.with(|decoded| decoded.set(decoded.get() + 1));
        let key = relationships::chunk_key(chunk);
        let records = match self.tx.transaction.get(Table::RelationshipChunks, &key)? {
            Some(value) => decode_chunk(chunk, &key, &value),
            None => Some(BTreeMap::new()),
        };
        let records = Rc::new(records);
        self.chunks.put(chunk, Rc::clone(&records));
        self.note(0);
        Ok(records)
    }

    fn relationship(
        &mut self,
        id: RelationshipId,
    ) -> Result<Option<RelationshipRecord>, GraphError> {
        let chunk = self.chunk(relationships::locate(id).0)?;
        Ok(chunk
            .as_ref()
            .as_ref()
            .and_then(|records| records.get(&id).cloned()))
    }

    fn adjacency(
        &mut self,
        side: Side,
        owner: NodeId,
        rel_type: u32,
        relationship: RelationshipId,
    ) -> Result<Option<NodeId>, GraphError> {
        let (id, position) = adjacency::locate(side, owner, rel_type);
        if self
            .irregular
            .as_ref()
            .is_some_and(|irregular| !irregular.contains(&id))
        {
            return self.slot_far(&id, position, relationship);
        }
        let slots = match self.segments.get(&id) {
            Some(slots) => slots,
            None => {
                #[cfg(test)]
                LOADED_SEGMENTS.with(|loaded| loaded.set(loaded.get() + 1));
                let stored: Vec<adjacency::Stored> = self
                    .tx
                    .transaction
                    .scan_prefix(Table::Adjacency, &id.prefix())?
                    .into_iter()
                    .filter(
                        |(key, _)| matches!(adjacency::parse_key(key), Ok((held, _)) if held == id),
                    )
                    .collect();
                let slots = if stored.is_empty() {
                    None
                } else {
                    check_segment(&id, &stored, &mut Vec::new())?.map(|slots| {
                        slots
                            .into_iter()
                            .flat_map(|(at, edges)| {
                                edges
                                    .into_iter()
                                    .map(move |edge| ((at, edge.relationship), edge.other))
                            })
                            .collect()
                    })
                };
                let slots = Rc::new(slots);
                self.segments.put(id, Rc::clone(&slots));
                self.note(0);
                slots
            }
        };
        Ok(slots
            .as_ref()
            .as_ref()
            .and_then(|far| far.get(&(position, relationship)).copied()))
    }

    fn compare_rows(
        &mut self,
        rows: BTreeMap<(Table, Vec<u8>), Vec<u8>>,
    ) -> Result<(), GraphError> {
        for ((table, key), value) in rows {
            *self.expected.entry(table).or_default() += 1;
            let shared = index_id_of(&key).is_some_and(|id| self.shared.contains(&id));
            match self.tx.transaction.get(table, &key)? {
                None => {
                    *self.missing.entry(table).or_default() += 1;
                    if shared && !self.reported.insert((table, key.clone())) {
                        continue;
                    }
                    self.violations
                        .push(IntegrityViolation::MissingIndexEntry { table, key });
                }
                Some(stored) if stored != value && !shared => {
                    self.violations
                        .push(IntegrityViolation::WrongIndexEntry { table, key });
                }
                Some(_) => {}
            }
        }
        Ok(())
    }

    fn flush_blocks(&mut self) -> Result<(), GraphError> {
        let Some(block) = self.pending_block.take() else {
            return Ok(());
        };
        let mut rows = BTreeMap::new();
        for ((at, term), held) in std::mem::take(&mut self.pending) {
            if let Some(bytes) = held.bytes() {
                let mut key = Vec::new();
                keys::put_posting_key(&mut key, self.indexes[at].id, &term, block);
                rows.insert((Table::KeywordPostings, key), bytes.to_vec());
            }
        }
        self.compare_rows(rows)
    }

    fn index_element(&mut self, element: u64, record: Element<'_>) -> Result<(), GraphError> {
        if self.indexes.is_empty() {
            return Ok(());
        }
        let block = postings::block_of(element);
        if self.pending_block.is_some_and(|held| held != block) {
            self.flush_blocks()?;
        }
        let mut rows = BTreeMap::new();
        for at in 0..self.indexes.len() {
            let Some(entry) = self.indexes[at].definition.entry(record) else {
                continue;
            };
            if let Entry::Keyword(document) = &entry {
                let terms = document_length(document);
                self.totals[at].0 += 1;
                self.totals[at].1 += u64::from(terms);
                self.pending_block = Some(block);
                for (term, positions) in document.iter() {
                    self.pending
                        .entry((at, term.to_owned()))
                        .or_default()
                        .insert(block, element, positions, terms)?;
                }
            }
            for (table, key, value) in self.indexes[at].rows(element, &entry) {
                rows.insert((table, key), value);
            }
        }
        self.note(rows.len());
        self.compare_rows(rows)
    }

    fn check_nodes(&mut self) -> Result<(), GraphError> {
        self.scan(Table::NodeChunks, &[], &mut |this, key, _| {
            if !matches!(meta::parse_key(&key), Ok(Some(_))) {
                this.violations.push(IntegrityViolation::Undecodable {
                    table: Table::NodeChunks,
                    key,
                });
            }
            Ok(())
        })?;
        self.scan(Table::NodeColumns, &[], &mut |this, key, _| {
            if columns::parse_key(&key).is_err() {
                this.violations.push(IntegrityViolation::Undecodable {
                    table: Table::NodeColumns,
                    key,
                });
            }
            Ok(())
        })?;
        let mut from = 0u64;
        loop {
            let transaction = &self.tx.transaction;
            let in_meta = first_found(
                transaction,
                Table::NodeChunks,
                &from.to_be_bytes(),
                &FAR,
                |key| meta::parse_key(key).ok().flatten().map(|(group, _)| group),
            )?;
            let column_group = |key: &[u8]| match columns::parse_key(key) {
                Ok(
                    columns::ColumnKey::Delta { group, .. }
                    | columns::ColumnKey::Erase { group }
                    | columns::ColumnKey::Segment { group, .. }
                    | columns::ColumnKey::Chunk { group, .. },
                ) => Some(group),
                Err(_) => None,
            };
            let in_deltas = first_found(
                transaction,
                Table::NodeColumns,
                &columns::deltas_prefix(from),
                &[1],
                column_group,
            )?;
            let in_segments = first_found(
                transaction,
                Table::NodeColumns,
                &columns::segments_start(from),
                &[2],
                column_group,
            )?;
            let Some(group) = [in_meta, in_deltas, in_segments]
                .into_iter()
                .flatten()
                .min()
            else {
                break;
            };
            let mut violations = Vec::new();
            let loaded = self.load_group(group, &mut violations)?;
            self.violations.extend(violations);
            self.note(loaded.records.len());
            for (node, record) in &loaded.records {
                self.highest_node = Some(node.0);
                self.check_record_names(&record.properties)?;
                self.index_element(node.0, Element::Node(record))?;
            }
            self.groups.put(group, Rc::new(loaded));
            match group.checked_add(1) {
                Some(next) => from = next,
                None => break,
            }
        }
        self.flush_blocks()
    }

    // ast-grep-ignore
    // Finds the adjacency segments a lookup must check whole, those whose check reports a violation, so a lookup reads only one slot of any other; and none, so every lookup checks its segment whole, once more of them than the check holds turn up.
    fn find_irregular(&mut self) -> Result<(), GraphError> {
        self.irregular = Some(BTreeSet::new());
        self.scan(Table::Adjacency, &[], &mut |this, key, _| {
            let Ok((id, _)) = adjacency::parse_key(&key) else {
                return Ok(());
            };
            if this.segment.as_ref().map(|(held, _)| held) != Some(&id) {
                this.judge_segment()?;
                this.segment = Some((id, Vec::new()));
            }
            Ok(())
        })?;
        self.judge_segment()
    }

    fn judge_segment(&mut self) -> Result<(), GraphError> {
        let Some((id, _)) = self.segment.take() else {
            return Ok(());
        };
        if self.irregular.is_none() {
            return Ok(());
        }
        let stored = self.segment_entries(&id)?;
        let mut found = Vec::new();
        if stored.is_empty()
            || check_segment(&id, &stored, &mut found)?.is_none()
            || !found.is_empty()
        {
            let full = self.irregular.as_mut().is_some_and(|irregular| {
                irregular.insert(id);
                irregular.len() > HELD_IRREGULAR
            });
            if full {
                self.irregular = None;
            }
        }
        self.note(stored.len());
        Ok(())
    }

    fn segment_entries(&self, id: &SegmentId) -> Result<Vec<adjacency::Stored>, GraphError> {
        Ok(self
            .tx
            .transaction
            .scan_prefix(Table::Adjacency, &id.prefix())?
            .into_iter()
            .filter(|(key, _)| matches!(adjacency::parse_key(key), Ok((held, _)) if held == *id))
            .collect())
    }

    // ast-grep-ignore
    // The far node of `relationship` in the slot at `position` of a segment whose check reports no violation, reading only the entries that hold that slot, as the whole segment's check would find it. A slot asked for twice in a row, as a hub's is, is held whole so that it is read once for all its relationships.
    fn slot_far(
        &mut self,
        id: &SegmentId,
        position: usize,
        relationship: RelationshipId,
    ) -> Result<Option<NodeId>, GraphError> {
        let key = (*id, position);
        if let Some(slot) = self.slots.get(&key) {
            return Ok(slot.get(&relationship).copied());
        }
        if self.last_slot.replace(key) != Some(key) {
            let mut found = None;
            self.read_slot(id, position, |edge| {
                if edge.relationship == relationship {
                    found = Some(edge.other);
                }
            })?;
            return Ok(found);
        }
        let mut far = SlotFar::new();
        self.read_slot(id, position, |edge| {
            far.insert(edge.relationship, edge.other);
        })?;
        let found = far.get(&relationship).copied();
        self.note(far.len());
        self.slots.put(key, Rc::new(far));
        Ok(found)
    }

    fn read_slot(
        &self,
        id: &SegmentId,
        position: usize,
        mut each: impl FnMut(adjacency::Edge),
    ) -> Result<(), GraphError> {
        #[cfg(test)]
        READ_SLOTS.with(|read| read.set(read.get() + 1));
        let (start, end) = id.range();
        let mut read = adjacency::SlotRead::default();
        self.tx
            .transaction
            .visit_range(Table::Adjacency, &start, &end, |key, value| {
                let Ok((held, entry)) = adjacency::parse_key(key) else {
                    return Ok(());
                };
                if held == *id {
                    read.visit(entry, position, (key, value, &mut None), &mut each)?;
                }
                Ok::<(), GraphError>(())
            })?;
        read.finish(&mut each)
    }

    fn check_relationships(&mut self) -> Result<(), GraphError> {
        self.find_irregular()?;
        self.scan(Table::RelationshipChunks, &[], &mut |this, key, value| {
            let Ok(chunk) = relationships::parse_key(&key) else {
                this.violations.push(IntegrityViolation::Undecodable {
                    table: Table::RelationshipChunks,
                    key,
                });
                return Ok(());
            };
            let Some(records) = decode_chunk(chunk, &key, &value) else {
                this.violations.push(IntegrityViolation::Undecodable {
                    table: Table::RelationshipChunks,
                    key,
                });
                return Ok(());
            };
            this.note(records.len());
            for (id, record) in &records {
                this.highest_relationship = Some(id.0);
                this.check_record_names(&record.properties)?;
                this.check_named(RelationshipType::TAG, record.rel_type.id())?;
                let at = this.violations.len();
                for node in [record.source, record.target] {
                    this.lookups.push((at, *id, Lookup::Endpoint(node)));
                }
                let expected = [
                    (Side::Outgoing, record.source, record.target),
                    (Side::Incoming, record.target, record.source),
                ];
                for (side, owner, other) in expected {
                    this.lookups.push((
                        at,
                        *id,
                        Lookup::Adjacency {
                            side,
                            owner,
                            other,
                            rel_type: record.rel_type.id(),
                        },
                    ));
                }
                this.index_element(id.0, Element::Relationship(record))?;
            }
            this.note(0);
            if this.lookups.len() >= HELD_LOOKUPS {
                this.check_lookups()?;
            }
            Ok(())
        })?;
        self.check_lookups()?;
        self.irregular = None;
        self.slots = Lru::new(HELD_SLOTS);
        self.last_slot = None;
        self.flush_blocks()
    }

    // ast-grep-ignore
    // Looks up the pending endpoints in the order of their row groups, so each group's live slots load once per batch however the relationships scatter them, and the pending adjacency entries one slot each in the order of their segments' keys and slots, so the lookups of one hub follow each other however its relationships interleave with another's, and reports each that fails where its relationship's violations began, in the order the relationships listed them.
    fn check_lookups(&mut self) -> Result<(), GraphError> {
        let lookups = std::mem::take(&mut self.lookups);
        let mut order: Vec<(u128, usize)> = lookups
            .iter()
            .enumerate()
            .map(|(index, (_, _, lookup))| match *lookup {
                Lookup::Endpoint(node) => (u128::from(meta::row_group(node)), index),
                Lookup::Adjacency {
                    side,
                    owner,
                    rel_type,
                    ..
                } => {
                    let (id, position) = adjacency::locate(side, owner, rel_type);
                    let side = u128::from(matches!(id.side, Side::Incoming));
                    let key = 1 << 120
                        | side << 112
                        | u128::from(id.group) << 44
                        | u128::from(id.segment) << 36
                        | u128::from(id.rel_type) << 4
                        | position as u128;
                    (key, index)
                }
            })
            .collect();
        order.sort_unstable();
        let mut failed = vec![false; lookups.len()];
        for (_, index) in order {
            let (_, relationship, lookup) = lookups[index];
            failed[index] = match lookup {
                Lookup::Endpoint(node) => !self.node_live(node)?,
                Lookup::Adjacency {
                    side,
                    owner,
                    other,
                    rel_type,
                } => self.adjacency(side, owner, rel_type, relationship)? != Some(other),
            };
        }
        for (index, (at, relationship, lookup)) in lookups.into_iter().enumerate().rev() {
            if failed[index] {
                let violation = match lookup {
                    Lookup::Endpoint(node) => {
                        IntegrityViolation::DanglingEndpoint { relationship, node }
                    }
                    Lookup::Adjacency { side, .. } => {
                        IntegrityViolation::MissingAdjacency { side, relationship }
                    }
                };
                self.violations.insert(at, violation);
            }
        }
        Ok(())
    }

    fn finish_segment(&mut self) -> Result<(), GraphError> {
        let Some((id, stored)) = self.segment.take() else {
            return Ok(());
        };
        self.note(stored.len());
        let Some(slots) = check_segment(&id, &stored, &mut self.violations)? else {
            return Ok(());
        };
        let at = self.violations.len();
        for (position, edges) in slots {
            let node = id.node_at(position);
            for edge in edges {
                self.edges.push((at, id.side, node, edge, id.rel_type));
            }
        }
        self.note(0);
        if self.edges.len() >= HELD_EDGES {
            self.check_edges()?;
        }
        Ok(())
    }

    // ast-grep-ignore
    // Reads the relationships of the pending edges in the order of their IDs, so each chunk is decoded once per batch however the segments interleave them, and reports each edge that its relationship does not hold where its segment's violations end, in the order the segments listed them.
    fn check_edges(&mut self) -> Result<(), GraphError> {
        let mut edges = std::mem::take(&mut self.edges);
        let mut by_id: Vec<usize> = (0..edges.len()).collect();
        by_id.sort_by_key(|&index| edges[index].3.relationship);
        let mut orphan = vec![false; edges.len()];
        for index in by_id {
            let (_, side, node, edge, rel_type) = &edges[index];
            let matches = self.relationship(edge.relationship)?.is_some_and(|record| {
                let (owner, far) = match side {
                    Side::Outgoing => (record.source, record.target),
                    Side::Incoming => (record.target, record.source),
                };
                owner == *node && far == edge.other && record.rel_type.id() == *rel_type
            });
            orphan[index] = !matches;
        }
        for (index, (at, side, node, edge, _)) in edges.drain(..).enumerate().rev() {
            if orphan[index] {
                self.violations.insert(
                    at,
                    IntegrityViolation::OrphanAdjacency {
                        side,
                        node,
                        relationship: edge.relationship,
                    },
                );
            }
        }
        self.edges = edges;
        Ok(())
    }

    fn check_adjacency(&mut self) -> Result<(), GraphError> {
        self.scan(Table::Adjacency, &[], &mut |this, key, value| {
            let Ok((id, _)) = adjacency::parse_key(&key) else {
                this.violations.push(IntegrityViolation::Undecodable {
                    table: Table::Adjacency,
                    key,
                });
                return Ok(());
            };
            if this.segment.as_ref().map(|(held, _)| held) != Some(&id) {
                this.finish_segment()?;
                this.segment = Some((id, Vec::new()));
            }
            if let Some((_, stored)) = this.segment.as_mut() {
                stored.push((key, value));
            }
            Ok(())
        })?;
        self.finish_segment()?;
        self.check_edges()
    }

    fn expected_entry(&mut self, table: Table, key: &[u8]) -> Result<bool, GraphError> {
        let Some(id) = index_id_of(key) else {
            return Ok(false);
        };
        let held: Vec<usize> = (0..self.indexes.len())
            .filter(|at| self.indexes[*at].id == id)
            .collect();
        if table == Table::KeywordTotals {
            return Ok(held.iter().any(|at| {
                matches!(self.indexes[*at].definition.kind, IndexKind::Keyword { .. })
                    && keys::index_prefix(id).as_slice() == key
            }));
        }
        if table == Table::KeywordPostings {
            let (Ok(term), Ok(block)) = (
                keys::parse_posting_term(key),
                keys::parse_posting_block(key),
            ) else {
                return Ok(false);
            };
            let mut canonical = Vec::new();
            keys::put_posting_key(&mut canonical, id, term, block);
            if canonical != key {
                return Ok(false);
            }
            let term = term.to_owned();
            let Some(first) = block.checked_mul(128) else {
                return Ok(false);
            };
            for at in held {
                let mut built = Block::default();
                for element in first..first.saturating_add(128) {
                    let Some(entry) = self.entry_of(at, element)? else {
                        continue;
                    };
                    if let Entry::Keyword(document) = &entry
                        && let Some(positions) = document.get(&term)
                    {
                        built.insert(block, element, positions, document_length(document))?;
                    }
                }
                if built.bytes().is_some() {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        let element = match table {
            Table::PropertyEntries => keys::parse_property_entry_element(key),
            _ => keys::parse_index_entry_key(key),
        };
        let Ok(element) = element else {
            return Ok(false);
        };
        for at in held {
            if let Some(entry) = self.entry_of(at, element)?
                && self.indexes[at]
                    .rows(element, &entry)
                    .iter()
                    .any(|(held_table, held_key, _)| *held_table == table && held_key == key)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn entry_of(&mut self, at: usize, element: u64) -> Result<Option<Entry>, GraphError> {
        match self.indexes[at].definition.target {
            Target::Label(_) => {
                let record = self.node_record(NodeId(element))?;
                Ok(record
                    .and_then(|record| self.indexes[at].definition.entry(Element::Node(&record))))
            }
            Target::RelationshipType(_) => {
                let record = self.relationship(RelationshipId(element))?;
                Ok(record.and_then(|record| {
                    self.indexes[at]
                        .definition
                        .entry(Element::Relationship(&record))
                }))
            }
        }
    }

    fn check_unexpected_entries(&mut self) -> Result<(), GraphError> {
        for table in ENTRY_TABLES {
            let mut stored = 0u64;
            stopped(self.tx.transaction.visit_prefix_peek(table, &[], |_, _| {
                stored += 1;
                Ok(())
            }))?;
            let expected = self.expected.get(&table).copied().unwrap_or_default();
            let missing = self.missing.get(&table).copied().unwrap_or_default();
            if self.shared.is_empty() && stored == expected - missing {
                continue;
            }
            self.scan(table, &[], &mut |this, key, _| {
                if !this.expected_entry(table, &key)? {
                    this.violations
                        .push(IntegrityViolation::UnexpectedIndexEntry { table, key });
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn check_counter(
        &mut self,
        counter: Counter,
        key: &[u8],
        highest: Option<u64>,
    ) -> Result<(), GraphError> {
        let next = match self.tx.transaction.get(Table::Metadata, key)? {
            Some(bytes) => match decode_u64(&bytes) {
                Ok(next) => next,
                Err(_) => {
                    self.violations.push(IntegrityViolation::Undecodable {
                        table: Table::Metadata,
                        key: key.to_vec(),
                    });
                    return Ok(());
                }
            },
            None => 0,
        };
        if let Some(highest) = highest.filter(|highest| next <= *highest) {
            self.violations
                .push(IntegrityViolation::CounterNotAboveAllocated { counter, highest });
        }
        Ok(())
    }

    fn run(mut self) -> Result<(Vec<IntegrityViolation>, usize), GraphError> {
        self.tx.check_format_version(&mut self.violations)?;
        let (_, highest_tokens) = self.check_tokens()?;
        let highest_set = self.check_label_sets()?;
        self.check_label_set_uses()?;
        self.indexes = self.tx.load_indexes(&mut self.violations)?;
        self.shared = shared_ids(&self.indexes);
        self.totals = vec![(0, 0); self.indexes.len()];
        let targets: Vec<(u8, u32)> = self
            .indexes
            .iter()
            .flat_map(|index| {
                let target = match index.definition.target {
                    Target::Label(label) => (Label::TAG, label.id()),
                    Target::RelationshipType(rel_type) => (RelationshipType::TAG, rel_type.id()),
                };
                std::iter::once(target).chain(
                    index
                        .definition
                        .kind
                        .properties()
                        .iter()
                        .map(|property| (PropertyKey::TAG, property.id())),
                )
            })
            .collect();
        for (tag, id) in targets {
            self.check_named(tag, id)?;
        }
        self.check_nodes()?;
        self.check_relationships()?;
        self.check_relationship_counts()?;
        self.check_adjacency()?;
        let mut totals = BTreeMap::new();
        for (at, index) in self.indexes.iter().enumerate() {
            if matches!(index.definition.kind, IndexKind::Keyword { .. }) {
                let (documents, length) = self.totals[at];
                totals.insert(
                    (Table::KeywordTotals, keys::index_prefix(index.id).to_vec()),
                    encode_totals(documents, length),
                );
            }
        }
        self.compare_rows(totals)?;
        self.check_unexpected_entries()?;
        for index in &self.indexes {
            if matches!(
                index.definition.kind,
                IndexKind::Property { unique: true, .. }
            ) && let Some(elements) = self.tx.first_shared_value(index.id)?
            {
                self.violations.push(IntegrityViolation::SharedUniqueValue {
                    index: index.id,
                    elements,
                });
            }
        }
        let highest_index = self.indexes.iter().map(|index| u64::from(index.id)).max();
        self.check_counter(Counter::NodeId, keys::NEXT_NODE_ID_KEY, self.highest_node)?;
        self.check_counter(
            Counter::RelationshipId,
            keys::NEXT_RELATIONSHIP_ID_KEY,
            self.highest_relationship,
        )?;
        self.check_counter(Counter::IndexId, keys::NEXT_INDEX_ID_KEY, highest_index)?;
        self.check_counter(Counter::LabelSetId, keys::NEXT_LABEL_SET_KEY, highest_set)?;
        for tag in TOKEN_TAGS {
            let highest = highest_tokens.get(&tag).copied();
            self.check_counter(Counter::Token(tag), &keys::next_token_key(tag), highest)?;
        }
        Ok((self.violations, self.peak))
    }
}

fn decode_chunk(chunk: u64, key: &[u8], value: &[u8]) -> Records {
    ChunkRef::parse(key, value)
        .and_then(|stored| {
            stored
                .entries()
                .map(|entry| {
                    let (slot, record) = entry?;
                    Ok((
                        relationships::relationship_at(chunk, slot),
                        RelationshipRecord::decode(&record)?,
                    ))
                })
                .collect::<Result<BTreeMap<_, _>, GraphError>>()
        })
        .ok()
}

impl<T: ReadTransaction> GraphTx<T> {
    /// Checks the committed graph against every invariant
    /// [`check_integrity`](GraphTx::check_integrity) checks and reports the same violations,
    /// holding at most a fixed number of row groups, relationship chunks, adjacency segments,
    /// names, and label sets at once, so its memory does not grow with the graph. It reads
    /// only what is committed, so it runs in a read transaction. Also returns the most parts it
    /// held at once.
    pub(crate) fn check_bounded(&self) -> Result<(Vec<IntegrityViolation>, usize), GraphError> {
        Bounded::new(self).run()
    }

    pub(super) fn check_format_version(
        &self,
        violations: &mut Vec<IntegrityViolation>,
    ) -> Result<(), GraphError> {
        match self
            .transaction
            .get(Table::Metadata, keys::FORMAT_VERSION_KEY)?
        {
            None => violations.push(IntegrityViolation::FormatVersionMissing),
            Some(bytes) => match decode_u32(&bytes) {
                Ok(FORMAT_VERSION) => {}
                Ok(found) => violations.push(IntegrityViolation::FormatVersionMismatch(found)),
                Err(_) => violations.push(IntegrityViolation::Undecodable {
                    table: Table::Metadata,
                    key: keys::FORMAT_VERSION_KEY.to_vec(),
                }),
            },
        }
        let tokenizer = self.transaction.get(Table::Metadata, keys::TOKENIZER_KEY)?;
        if tokenizer.as_deref() != Some(tokenize::fingerprint()) {
            violations.push(IntegrityViolation::TokenizerMismatch);
        }
        Ok(())
    }

    pub(super) fn load_indexes(
        &self,
        violations: &mut Vec<IntegrityViolation>,
    ) -> Result<Vec<Index>, GraphError> {
        let mut indexes: Vec<Index> = Vec::new();
        for (key, value) in self.transaction.scan_prefix(Table::Indexes, &[])? {
            match (String::from_utf8(key.clone()), Index::decode(&value)) {
                (Ok(_), Ok(index)) => {
                    if indexes.iter().any(|held| held.id == index.id) {
                        violations.push(IntegrityViolation::DuplicateIndexId(index.id));
                    }
                    indexes.push(index);
                }
                _ => violations.push(IntegrityViolation::Undecodable {
                    table: Table::Indexes,
                    key,
                }),
            }
        }
        Ok(indexes)
    }
}

#[cfg(test)]
#[path = "check.test.rs"]
mod tests;
