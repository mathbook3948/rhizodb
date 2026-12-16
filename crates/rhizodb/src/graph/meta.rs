use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::hash::Hasher;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::RwLock;

use crate::value::DecodeError;

use super::GraphError;
use super::budget::Budgeted;
use super::budget::Weigh;
use super::ids::Label;
use super::ids::NodeId;
use super::ids::Token;

const GROUP_SHIFT: u32 = 12;
/// How many consecutive node IDs one row group covers.
pub(crate) const SLOTS: usize = 1 << GROUP_SHIFT;
const WORDS: usize = SLOTS / 64;
const BITMAP_BYTES: usize = SLOTS / 8;
const LAYOUT_VERSION: u8 = 1;
const META_KIND: u8 = 0;
const HEAD_CHECKSUM: usize = 1;
const BODY_CHECKSUM: usize = 5;
const GROUP_AT: usize = 9;
const LIVE: usize = 17;
const DICTIONARY: usize = 19;
const KEY: usize = 13;
const STATE: usize = 5;
const DELTA: usize = 2 * STATE + 4;
/// The most deltas a group keeps beside its chunk. A commit that would leave more rewrites
/// the chunk and drops them.
pub(crate) const MAX_DELTAS: usize = 64;

const CHECKSUM_MISMATCH: GraphError =
    GraphError::Corrupt("a node meta entry does not match its checksum");
const CODE_OUTSIDE: GraphError = GraphError::Corrupt("a node meta code is outside its dictionary");
const DELTA_WITHOUT_CHUNK: GraphError = GraphError::Corrupt("a node meta delta has no chunk");
const DELTA_DISAGREES: GraphError =
    GraphError::Corrupt("a node meta delta does not amend its chunk");

/// The row group holding `node` and the node's slot in it.
/// The row group that holds `node`.
pub(crate) fn row_group(node: NodeId) -> u64 {
    locate(node).0
}

/// The ID of the first node slot of row group `group`.
pub(crate) fn first_node(group: u64) -> NodeId {
    NodeId(group.saturating_mul(SLOTS as u64))
}

pub(crate) fn locate(node: NodeId) -> (u64, usize) {
    (
        node.0 >> GROUP_SHIFT,
        (node.0 & (SLOTS as u64 - 1)) as usize,
    )
}

pub(crate) fn node_at(group: u64, slot: usize) -> NodeId {
    NodeId((group << GROUP_SHIFT) | slot as u64)
}

fn key(group: u64, part: u32) -> [u8; KEY] {
    let mut key = [0u8; KEY];
    key[..8].copy_from_slice(&group.to_be_bytes());
    key[8] = META_KIND;
    key[9..].copy_from_slice(&part.to_be_bytes());
    key
}

/// The key of a row group's node meta chunk: the group, the chunk kind, and part 0.
pub(crate) fn meta_key(group: u64) -> [u8; KEY] {
    key(group, 0)
}

/// The key of the delta that amends the chunk of `group` at `slot`: part `1 + slot`, so a
/// group's deltas follow its chunk in slot order.
pub(crate) fn delta_key(group: u64, slot: usize) -> [u8; KEY] {
    key(group, 1 + slot as u32)
}

/// The prefix of every node meta entry of `group`.
pub(crate) fn group_prefix(group: u64) -> [u8; 9] {
    let mut prefix = [0u8; 9];
    prefix.copy_from_slice(&key(group, 0)[..9]);
    prefix
}

/// The row group whose node meta a key holds a chunk or a delta of, or `None` for an entry of
/// another kind.
pub(crate) fn group_of_key(key: &[u8]) -> Option<u64> {
    if key.len() != KEY || key[8] != META_KIND {
        return None;
    }
    let mut group = [0u8; 8];
    group.copy_from_slice(&key[..8]);
    Some(u64::from_be_bytes(group))
}

/// What a node meta key names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    Chunk,
    Delta(usize),
}

/// The group and part of a node meta key, or `None` for an entry of another kind.
pub(crate) fn parse_key(key: &[u8]) -> Result<Option<(u64, Part)>, GraphError> {
    let key = <[u8; KEY]>::try_from(key).map_err(|_| DecodeError::UnexpectedEnd)?;
    if key[8] != META_KIND {
        return Ok(None);
    }
    let mut group = [0u8; 8];
    group.copy_from_slice(&key[..8]);
    let group = u64::from_be_bytes(group);
    let part = u32::from_be_bytes([key[9], key[10], key[11], key[12]]) as usize;
    match part {
        0 => Ok(Some((group, Part::Chunk))),
        1..=SLOTS => Ok(Some((group, Part::Delta(part - 1)))),
        _ => Err(GraphError::Corrupt("a node meta key names no part")),
    }
}

fn checksum(key: &[u8], parts: &[&[u8]]) -> u32 {
    let mut hasher = super::checksum::hasher();
    hasher.update(key);
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize()
}

fn stored_checksum(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// An interned set of labels. ID 0 is the empty set, which has no stored entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct LabelSetId(pub(crate) u32);

impl LabelSetId {
    pub(crate) const EMPTY: Self = Self(0);
}

/// The labels of a label set, ascending, as the key of the label set table.
pub(crate) fn label_set_key(labels: &[Token<Label>]) -> Vec<u8> {
    labels
        .iter()
        .flat_map(|label| label.id().to_be_bytes())
        .collect()
}

/// The labels a label set key or value holds, which must ascend without repeats.
pub(crate) fn parse_label_set(bytes: &[u8]) -> Result<Arc<[Token<Label>]>, GraphError> {
    let (words, rest) = bytes.as_chunks::<4>();
    if !rest.is_empty() {
        return Err(DecodeError::UnexpectedEnd.into());
    }
    let labels: Arc<[Token<Label>]> = words
        .iter()
        .map(|word| Token::new(u32::from_be_bytes(*word)))
        .collect();
    if labels.is_empty() || !labels.is_sorted_by(|a, b| a < b) {
        return Err(GraphError::Corrupt("a label set is not ascending"));
    }
    Ok(labels)
}

/// The value of a label set's entry by its labels: the set's ID and how many live nodes have it.
pub(crate) fn encode_set_uses(set: LabelSetId, uses: u64) -> [u8; 12] {
    let mut bytes = [0u8; 12];
    bytes[..4].copy_from_slice(&set.0.to_be_bytes());
    bytes[4..].copy_from_slice(&uses.to_be_bytes());
    bytes
}

/// The ID and the live node count that a label set's entry by its labels holds.
pub(crate) fn parse_set_uses(bytes: &[u8]) -> Result<(LabelSetId, u64), GraphError> {
    let bytes: &[u8; 12] = bytes.try_into().map_err(|_| DecodeError::UnexpectedEnd)?;
    let (set, uses) = bytes.split_at(4);
    let set = u32::from_be_bytes(set.try_into().map_err(|_| DecodeError::UnexpectedEnd)?);
    let uses = u64::from_be_bytes(uses.try_into().map_err(|_| DecodeError::UnexpectedEnd)?);
    Ok((LabelSetId(set), uses))
}

/// Label sets by ID and by key. A label set ID never names other labels once interned, so the
/// committed ones can be shared by every transaction, though a writer checks by key that a set
/// is still stored, since a set no node has is deleted.
#[derive(Debug, Default)]
pub(crate) struct LabelSetCache {
    by_id: RwLock<SetsById>,
    by_key: RwLock<HashMap<Vec<u8>, u32>>,
}

type SetsById = HashMap<u32, Arc<[Token<Label>]>, BuildHasherDefault<SetIdHasher>>;

#[derive(Clone, Copy, Debug, Default)]
struct SetIdHasher(u64);

impl Hasher for SetIdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(*byte)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    fn write_u32(&mut self, value: u32) {
        self.0 = (self.0 ^ u64::from(value)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

impl LabelSetCache {
    pub(crate) fn labels(&self, set: LabelSetId) -> Option<Arc<[Token<Label>]>> {
        let by_id = self.by_id.read().unwrap_or_else(PoisonError::into_inner);
        by_id.get(&set.0).cloned()
    }

    pub(crate) fn id(&self, key: &[u8]) -> Option<LabelSetId> {
        let by_key = self.by_key.read().unwrap_or_else(PoisonError::into_inner);
        by_key.get(key).copied().map(LabelSetId)
    }

    pub(crate) fn insert(&self, set: LabelSetId, labels: Arc<[Token<Label>]>) {
        let key = label_set_key(&labels);
        self.by_id
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(set.0, labels);
        self.by_key
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, set.0);
    }
}

/// A slot's state: the label set of its live node, or `None` when the slot holds no node.
pub(crate) type Slot = Option<LabelSetId>;

fn encode_state(state: Slot) -> [u8; STATE] {
    let mut bytes = [0u8; STATE];
    if let Some(set) = state {
        bytes[0] = 1;
        bytes[1..].copy_from_slice(&set.0.to_be_bytes());
    }
    bytes
}

fn parse_state(bytes: &[u8]) -> Result<Slot, GraphError> {
    let set = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
    match (bytes[0], set) {
        (0, 0) => Ok(None),
        (1, set) => Ok(Some(LabelSetId(set))),
        _ => Err(GraphError::Corrupt("a node meta delta holds no slot state")),
    }
}

/// A change to one slot of a group that its stored chunk does not hold yet. `before` is the
/// slot as the chunk holds it, so a reader can apply the delta without the chunk at hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Delta {
    pub(crate) slot: usize,
    pub(crate) before: Slot,
    pub(crate) after: Slot,
}

impl Delta {
    pub(crate) fn encode(&self, group: u64) -> [u8; DELTA] {
        let key = delta_key(group, self.slot);
        let before = encode_state(self.before);
        let after = encode_state(self.after);
        let mut bytes = [0u8; DELTA];
        bytes[..STATE].copy_from_slice(&before);
        bytes[STATE..2 * STATE].copy_from_slice(&after);
        bytes[2 * STATE..].copy_from_slice(&checksum(&key, &[&before, &after]).to_le_bytes());
        bytes
    }

    /// The delta stored under `key`, which must name a delta, checked against its checksum.
    pub(crate) fn parse(key: &[u8], bytes: &[u8]) -> Result<Self, GraphError> {
        let Some((_, Part::Delta(slot))) = parse_key(key)? else {
            return Err(GraphError::Corrupt("a node meta key names no delta"));
        };
        if bytes.len() != DELTA {
            return Err(DecodeError::UnexpectedEnd.into());
        }
        if checksum(key, &[&bytes[..2 * STATE]]) != stored_checksum(bytes, 2 * STATE) {
            return Err(CHECKSUM_MISMATCH);
        }
        Ok(Self {
            slot,
            before: parse_state(&bytes[..STATE])?,
            after: parse_state(&bytes[STATE..2 * STATE])?,
        })
    }
}

/// The node meta of one row group in a form a write edits: which slots hold a live node, each
/// live node's label set, and how many live nodes use each label set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MetaEdit {
    alive: [u64; WORDS],
    sets: Vec<LabelSetId>,
    uses: BTreeMap<LabelSetId, u32>,
}

impl Default for MetaEdit {
    fn default() -> Self {
        Self {
            alive: [0; WORDS],
            sets: vec![LabelSetId::EMPTY; SLOTS],
            uses: BTreeMap::new(),
        }
    }
}

impl MetaEdit {
    pub(crate) fn label_set(&self, slot: usize) -> Option<LabelSetId> {
        if self.alive[slot / 64] & (1 << (slot % 64)) == 0 {
            return None;
        }
        self.sets.get(slot).copied()
    }

    /// Marks the slot live with the label set `set`.
    pub(crate) fn put(&mut self, slot: usize, set: LabelSetId) {
        self.remove(slot);
        self.alive[slot / 64] |= 1 << (slot % 64);
        self.sets[slot] = set;
        *self.uses.entry(set).or_insert(0) += 1;
    }

    pub(crate) fn remove(&mut self, slot: usize) {
        if let Some(set) = self.label_set(slot)
            && let Some(uses) = self.uses.get_mut(&set)
        {
            *uses -= 1;
            if *uses == 0 {
                self.uses.remove(&set);
            }
        }
        self.alive[slot / 64] &= !(1 << (slot % 64));
        self.sets[slot] = LabelSetId::EMPTY;
    }

    /// Each label set a live node of the group has, with how many live nodes have it.
    pub(crate) fn uses(&self) -> impl Iterator<Item = (LabelSetId, u32)> + '_ {
        self.uses.iter().map(|(set, uses)| (*set, *uses))
    }

    pub(crate) fn set(&mut self, slot: usize, state: Slot) {
        match state {
            Some(set) => self.put(slot, set),
            None => self.remove(slot),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.alive.iter().all(|word| *word == 0)
    }

    pub(crate) fn live(&self) -> impl Iterator<Item = (usize, LabelSetId)> + '_ {
        ones(self.alive).map(|slot| (slot, self.sets[slot]))
    }

    /// The stored chunk of `group`, or `None` when no slot is live and the group has no chunk.
    /// `labels` gives the labels of each label set the group uses.
    pub(crate) fn encode(
        &self,
        group: u64,
        mut labels: impl FnMut(LabelSetId) -> Result<Arc<[Token<Label>]>, GraphError>,
    ) -> Result<Option<Vec<u8>>, GraphError> {
        let mut uses: Vec<(LabelSetId, u16)> = Vec::new();
        let mut last = 0;
        for (_, set) in self.live() {
            if uses.get(last).is_none_or(|(held, _)| *held != set) {
                last = match uses.iter().position(|(held, _)| *held == set) {
                    Some(found) => found,
                    None => {
                        uses.push((set, 0));
                        uses.len() - 1
                    }
                };
            }
            if let Some((_, used)) = uses.get_mut(last) {
                *used += 1;
            }
        }
        if uses.is_empty() {
            return Ok(None);
        }
        uses.sort_unstable();
        let live: u16 = uses.iter().map(|(_, used)| *used).sum();
        let dictionary: Vec<LabelSetId> = uses.iter().map(|(set, _)| *set).collect();
        let width = code_width(dictionary.len());
        let mut counts: BTreeMap<Token<Label>, u16> = BTreeMap::new();
        for (set, used) in uses {
            for label in labels(set)?.iter() {
                *counts.entry(*label).or_default() += used;
            }
        }
        let body_start = DICTIONARY + 2 + 4 * dictionary.len() + 4 + 6 * counts.len();
        let mut out = Vec::with_capacity(body_start + BITMAP_BYTES + width * SLOTS);
        out.push(LAYOUT_VERSION);
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&group.to_be_bytes());
        out.extend_from_slice(&live.to_be_bytes());
        out.extend_from_slice(&(dictionary.len() as u16).to_be_bytes());
        for set in &dictionary {
            out.extend_from_slice(&set.0.to_be_bytes());
        }
        out.extend_from_slice(&(counts.len() as u32).to_be_bytes());
        for (label, count) in counts {
            out.extend_from_slice(&label.id().to_be_bytes());
            out.extend_from_slice(&count.to_be_bytes());
        }
        for word in self.alive {
            out.extend_from_slice(&word.to_le_bytes());
        }
        if width > 0 {
            let start = out.len();
            out.resize(start + width * SLOTS, 0);
            for (slot, set) in self.live() {
                let code = dictionary.binary_search(&set).unwrap_or_default() as u16;
                let at = start + width * slot;
                out[at..at + width].copy_from_slice(&code.to_be_bytes()[2 - width..]);
            }
        }
        seal(&mut out, body_start);
        Ok(Some(out))
    }
}

fn ones(words: [u64; WORDS]) -> impl Iterator<Item = usize> {
    words.into_iter().enumerate().flat_map(|(index, word)| {
        let mut rest = word;
        std::iter::from_fn(move || {
            if rest == 0 {
                return None;
            }
            let bit = rest.trailing_zeros() as usize;
            rest &= rest - 1;
            Some(index * 64 + bit)
        })
    })
}

fn code_width(dictionary: usize) -> usize {
    match dictionary {
        0 | 1 => 0,
        2..=256 => 1,
        _ => 2,
    }
}

#[derive(Clone, Copy, Debug)]
struct Layout {
    dictionary: usize,
    width: usize,
    counts: usize,
    labels: usize,
    body: usize,
}

impl Layout {
    fn of(bytes: &[u8]) -> Result<Self, GraphError> {
        if bytes.first() != Some(&LAYOUT_VERSION) || bytes.len() < DICTIONARY + 2 {
            return Err(GraphError::Corrupt(
                "a node meta chunk has an unknown layout",
            ));
        }
        let dictionary = usize::from(u16::from_be_bytes([
            bytes[DICTIONARY],
            bytes[DICTIONARY + 1],
        ]));
        let width = code_width(dictionary);
        let counts = DICTIONARY + 2 + 4 * dictionary;
        let labels = bytes
            .get(counts..counts + 4)
            .map(|count| u32::from_be_bytes([count[0], count[1], count[2], count[3]]))
            .ok_or(DecodeError::UnexpectedEnd)?;
        let labels = usize::try_from(labels).map_err(|_| DecodeError::LengthOverflow)?;
        let body = labels
            .checked_mul(6)
            .and_then(|size| size.checked_add(counts + 4))
            .ok_or(DecodeError::LengthOverflow)?;
        let end = body + BITMAP_BYTES + width * SLOTS;
        match end.cmp(&bytes.len()) {
            std::cmp::Ordering::Less => Err(DecodeError::TrailingBytes.into()),
            std::cmp::Ordering::Greater => Err(DecodeError::UnexpectedEnd.into()),
            std::cmp::Ordering::Equal => Ok(Self {
                dictionary,
                width,
                counts,
                labels,
                body,
            }),
        }
    }
}

/// The head of a stored node meta chunk, checked against its own checksum only: enough to
/// read the label counts and the dictionary.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MetaHead<'a> {
    bytes: &'a [u8],
    layout: Layout,
}

impl<'a> MetaHead<'a> {
    pub(crate) fn parse(group: u64, bytes: &'a [u8]) -> Result<Self, GraphError> {
        let layout = Layout::of(bytes)?;
        if super::checksum::hash(&bytes[BODY_CHECKSUM..layout.body])
            != stored_checksum(bytes, HEAD_CHECKSUM)
        {
            return Err(CHECKSUM_MISMATCH);
        }
        let mut stored = [0u8; 8];
        stored.copy_from_slice(&bytes[GROUP_AT..LIVE]);
        if u64::from_be_bytes(stored) != group {
            return Err(GraphError::Corrupt(
                "a node meta chunk is stored under the key of another group",
            ));
        }
        Ok(Self { bytes, layout })
    }

    /// How many live nodes the group holds, as the chunk holds it.
    pub(crate) fn live(&self) -> u64 {
        u64::from(u16::from_be_bytes([self.bytes[LIVE], self.bytes[LIVE + 1]]))
    }

    /// The label sets the group uses, in code order.
    pub(crate) fn dictionary(&self) -> impl Iterator<Item = LabelSetId> + use<'a> {
        let bytes = self.bytes;
        (0..self.layout.dictionary).map(move |index| {
            let at = DICTIONARY + 2 + 4 * index;
            LabelSetId(u32::from_be_bytes([
                bytes[at],
                bytes[at + 1],
                bytes[at + 2],
                bytes[at + 3],
            ]))
        })
    }

    /// How many live nodes of the group carry `label`, as the chunk holds it.
    pub(crate) fn label_count(&self, label: Token<Label>) -> u64 {
        let start = self.layout.counts + 4;
        let entry = |index: usize| {
            let at = start + 6 * index;
            let id = u32::from_be_bytes([
                self.bytes[at],
                self.bytes[at + 1],
                self.bytes[at + 2],
                self.bytes[at + 3],
            ]);
            let count = u16::from_be_bytes([self.bytes[at + 4], self.bytes[at + 5]]);
            (id, count)
        };
        let (mut low, mut high) = (0, self.layout.labels);
        while low < high {
            let middle = low + (high - low) / 2;
            let (id, count) = entry(middle);
            match id.cmp(&label.id()) {
                std::cmp::Ordering::Equal => return u64::from(count),
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
            }
        }
        0
    }
}

/// A stored node meta chunk, read in place, with its head and body both checked.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MetaBytes<'a> {
    head: MetaHead<'a>,
}

impl<'a> MetaBytes<'a> {
    pub(crate) fn parse(group: u64, bytes: &'a [u8]) -> Result<Self, GraphError> {
        let head = MetaHead::parse(group, bytes)?;
        if super::checksum::hash(&bytes[head.layout.body..])
            != stored_checksum(bytes, BODY_CHECKSUM)
        {
            return Err(CHECKSUM_MISMATCH);
        }
        Ok(Self { head })
    }

    /// A chunk whose checksums were already checked, read without checking them again.
    pub(crate) fn trusted(bytes: &'a [u8]) -> Result<Self, GraphError> {
        Ok(Self {
            head: MetaHead {
                bytes,
                layout: Layout::of(bytes)?,
            },
        })
    }

    pub(crate) fn head(&self) -> MetaHead<'a> {
        self.head
    }

    /// The bitmap of live slots, 64 slots a word, lowest slot in the lowest bit.
    pub(crate) fn alive_words(&self) -> [u64; WORDS] {
        let start = self.head.layout.body;
        let mut words = [0u64; WORDS];
        for (index, word) in words.iter_mut().enumerate() {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&self.head.bytes[start + 8 * index..start + 8 + 8 * index]);
            *word = u64::from_le_bytes(bytes);
        }
        words
    }

    /// Each live slot with the position of its label set in the dictionary, in slot order.
    pub(crate) fn live_codes(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        ones(self.alive_words()).map(|slot| (slot, self.code_at(slot)))
    }

    fn code_at(&self, slot: usize) -> usize {
        let layout = self.head.layout;
        let at = layout.body + BITMAP_BYTES + layout.width * slot;
        let bytes = self.head.bytes;
        match layout.width {
            0 => 0,
            1 => usize::from(bytes[at]),
            _ => usize::from(u16::from_be_bytes([bytes[at], bytes[at + 1]])),
        }
    }

    /// The position in the dictionary of the label set of the node in `slot`, if it is live.
    pub(crate) fn code(&self, slot: usize) -> Option<usize> {
        let alive = self.head.bytes[self.head.layout.body + slot / 8] & (1 << (slot % 8)) != 0;
        alive.then(|| self.code_at(slot))
    }

    pub(crate) fn label_set(&self, slot: usize) -> Result<Slot, GraphError> {
        let Some(code) = self.code(slot) else {
            return Ok(None);
        };
        self.head
            .dictionary()
            .nth(code)
            .map(Some)
            .ok_or(CODE_OUTSIDE)
    }

    pub(crate) fn to_edit(self) -> Result<MetaEdit, GraphError> {
        let dictionary: Vec<LabelSetId> = self.head.dictionary().collect();
        let mut edit = MetaEdit::default();
        for (slot, code) in self.live_codes() {
            edit.put(slot, *dictionary.get(code).ok_or(CODE_OUTSIDE)?);
        }
        Ok(edit)
    }
}

/// A group's node meta as stored: its chunk, whose checksums were checked, and its deltas in
/// slot order, each of which amends the chunk. A commit leaves the stored form of every group it
/// edited for the next writer, which then edits the group without reading it again.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StoredMeta {
    chunk: Arc<[u8]>,
    live: u64,
    deltas: Vec<Delta>,
}

/// A group's stored node meta, or `None` when the group stores no chunk.
pub(crate) type Stored = Option<Arc<StoredMeta>>;

impl Weigh for Stored {
    fn weight(&self) -> usize {
        self.as_ref().map_or(0, |stored| {
            stored.chunk.len() + stored.deltas.capacity() * size_of::<Delta>()
        })
    }
}

impl StoredMeta {
    /// The group as read from storage: its chunk, whose checksums were checked, if any, and its
    /// deltas, which must amend the chunk.
    pub(crate) fn load(
        chunk: Option<Box<[u8]>>,
        mut deltas: Vec<Delta>,
    ) -> Result<Stored, GraphError> {
        let Some(chunk) = chunk else {
            return match deltas.is_empty() {
                true => Ok(None),
                false => Err(DELTA_WITHOUT_CHUNK),
            };
        };
        let bytes = MetaBytes::trusted(&chunk)?;
        let mut live = bytes.head().live();
        deltas.sort_unstable_by_key(|delta| delta.slot);
        for delta in &deltas {
            if bytes.label_set(delta.slot)? != delta.before {
                return Err(DELTA_DISAGREES);
            }
            live = counted(live, delta.before, delta.after)?;
        }
        Ok(Some(Arc::new(Self {
            chunk: chunk.into(),
            live,
            deltas,
        })))
    }

    /// The group as stored once a commit rewrote it as `chunk`, or deleted its chunk.
    pub(crate) fn rewritten(chunk: Option<Vec<u8>>) -> Result<Stored, GraphError> {
        let Some(chunk) = chunk else {
            return Ok(None);
        };
        let live = MetaBytes::trusted(&chunk)?.head().live();
        Ok(Some(Arc::new(Self {
            chunk: chunk.into(),
            live,
            deltas: Vec::new(),
        })))
    }

    fn bytes(&self) -> Result<MetaBytes<'_>, GraphError> {
        MetaBytes::trusted(&self.chunk)
    }

    fn delta(&self, slot: usize) -> Option<&Delta> {
        self.deltas
            .binary_search_by_key(&slot, |delta| delta.slot)
            .ok()
            .and_then(|at| self.deltas.get(at))
    }

    fn chunk_state(&self, slot: usize) -> Result<Slot, GraphError> {
        self.bytes()?.label_set(slot)
    }

    fn label_set(&self, slot: usize) -> Result<Slot, GraphError> {
        match self.delta(slot) {
            Some(delta) => Ok(delta.after),
            None => self.chunk_state(slot),
        }
    }

    fn dictionary(&self) -> Result<impl Iterator<Item = LabelSetId> + '_, GraphError> {
        Ok(self.bytes()?.head().dictionary())
    }
}

/// The node meta of one group in a write transaction: the group as stored, the slots this
/// transaction changed, and what commit needs to store the group as a rewritten chunk or as
/// deltas beside the stored one. The whole group is decoded only when a read needs every slot or
/// commit rewrites the chunk.
#[derive(Clone, Debug)]
pub(crate) struct GroupEdit {
    stored: Stored,
    live: u64,
    current: BTreeMap<usize, Slot>,
    fresh: usize,
    rewrite: bool,
    full: Option<MetaEdit>,
    view: OnceLock<MetaEdit>,
}

/// The label sets one edited group starts and stops naming in its chunk's dictionary or its
/// deltas at its commit, so commit counts the groups that name each label set.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct References {
    pub(crate) added: Vec<LabelSetId>,
    pub(crate) removed: Vec<LabelSetId>,
}

impl References {
    fn between(before: &BTreeSet<LabelSetId>, after: &BTreeSet<LabelSetId>) -> Self {
        Self {
            added: after.difference(before).copied().collect(),
            removed: before.difference(after).copied().collect(),
        }
    }
}

/// What commit writes for one edited group.
#[derive(Debug)]
pub(crate) enum Flush {
    /// Store the group as this chunk, or delete its chunk when no slot is live, and delete
    /// the deltas at `stale`.
    Rewrite {
        view: Box<MetaEdit>,
        stale: Vec<usize>,
    },
    /// Keep the chunk, store the deltas `put`, and delete the deltas at `delete`, which leaves
    /// the group stored as `stored`.
    Deltas {
        put: Vec<Delta>,
        delete: Vec<usize>,
        stored: Arc<StoredMeta>,
    },
}

fn decode(stored: &Stored, current: &BTreeMap<usize, Slot>) -> Result<MetaEdit, GraphError> {
    let mut edit = match stored {
        Some(stored) => {
            let mut edit = stored.bytes()?.to_edit()?;
            for delta in &stored.deltas {
                edit.set(delta.slot, delta.after);
            }
            edit
        }
        None => MetaEdit::default(),
    };
    for (slot, state) in current {
        edit.set(*slot, *state);
    }
    Ok(edit)
}

fn counted(live: u64, was: Slot, is: Slot) -> Result<u64, GraphError> {
    (live + u64::from(is.is_some()))
        .checked_sub(u64::from(was.is_some()))
        .ok_or(DELTA_DISAGREES)
}

impl GroupEdit {
    /// An edit of the group as `stored` holds it.
    pub(crate) fn load(stored: Stored) -> Self {
        Self {
            live: stored.as_ref().map_or(0, |stored| stored.live),
            rewrite: stored.is_none(),
            stored,
            current: BTreeMap::new(),
            fresh: 0,
            full: None,
            view: OnceLock::new(),
        }
    }

    /// How many live nodes the group holds as the transaction sees it.
    pub(crate) fn live(&self) -> u64 {
        self.live
    }

    fn stored_deltas(&self) -> &[Delta] {
        self.stored
            .as_ref()
            .map_or(&[][..], |stored| &stored.deltas)
    }

    /// The label set of the node in `slot` as the transaction sees it, if the slot is live.
    pub(crate) fn label_set(&self, slot: usize) -> Result<Slot, GraphError> {
        if let Some(full) = &self.full {
            return Ok(full.label_set(slot));
        }
        match (self.current.get(&slot), &self.stored) {
            (Some(state), _) => Ok(*state),
            (None, Some(stored)) => stored.label_set(slot),
            (None, None) => Ok(None),
        }
    }

    fn build(&self) -> Result<MetaEdit, GraphError> {
        match &self.full {
            Some(full) => Ok(full.clone()),
            None => decode(&self.stored, &self.current),
        }
    }

    /// Every slot of the group as the transaction sees it.
    pub(crate) fn view(&self) -> Result<&MetaEdit, GraphError> {
        if let Some(full) = &self.full {
            return Ok(full);
        }
        if let Some(view) = self.view.get() {
            return Ok(view);
        }
        let view = self.build()?;
        Ok(self.view.get_or_init(|| view))
    }

    /// Sets the slot to `state`, and rewrites the chunk at commit once the group would keep
    /// more than `MAX_DELTAS` deltas.
    pub(crate) fn set(&mut self, slot: usize, state: Slot) -> Result<(), GraphError> {
        let now = self.label_set(slot)?;
        if !self.rewrite && !self.current.contains_key(&slot) {
            if self
                .stored
                .as_ref()
                .and_then(|stored| stored.delta(slot))
                .is_none()
            {
                self.fresh += 1;
            }
            self.rewrite = self.stored_deltas().len() + self.fresh > MAX_DELTAS;
        }
        self.live = counted(self.live, now, state)?;
        if self.rewrite {
            if self.full.is_none() {
                self.full = Some(self.build()?);
                self.current.clear();
                self.view = OnceLock::new();
            }
            if let Some(full) = &mut self.full {
                full.set(slot, state);
            }
            return Ok(());
        }
        self.current.insert(slot, state);
        self.view = OnceLock::new();
        Ok(())
    }

    fn stored_references(&self) -> Result<BTreeSet<LabelSetId>, GraphError> {
        let mut sets: BTreeSet<LabelSetId> = match &self.stored {
            Some(stored) => stored.dictionary()?.collect(),
            None => BTreeSet::new(),
        };
        sets.extend(self.stored_deltas().iter().filter_map(|delta| delta.after));
        sets.remove(&LabelSetId::EMPTY);
        Ok(sets)
    }

    /// What commit writes for the group, with the label sets the group names before and after.
    pub(crate) fn flush(self) -> Result<(Flush, References), GraphError> {
        let stored = match &self.stored {
            Some(stored) if !self.rewrite && self.live > 0 => Arc::clone(stored),
            _ => {
                let before = self.stored_references()?;
                let stale = self
                    .stored_deltas()
                    .iter()
                    .map(|delta| delta.slot)
                    .collect();
                let view = match (self.full, self.view.into_inner()) {
                    (Some(full), _) => full,
                    (None, Some(view)) => view,
                    (None, None) => decode(&self.stored, &self.current)?,
                };
                let mut after: BTreeSet<LabelSetId> = view.uses().map(|(set, _)| set).collect();
                after.remove(&LabelSetId::EMPTY);
                return Ok((
                    Flush::Rewrite {
                        view: Box::new(view),
                        stale,
                    },
                    References::between(&before, &after),
                ));
            }
        };
        let mut put = Vec::new();
        let mut delete = Vec::new();
        for (slot, after) in &self.current {
            let before = stored.chunk_state(*slot)?;
            if *after != before {
                put.push(Delta {
                    slot: *slot,
                    before,
                    after: *after,
                });
            } else if stored.delta(*slot).is_some() {
                delete.push(*slot);
            }
        }
        let references = self.delta_references(&stored, &put)?;
        let kept = stored
            .deltas
            .iter()
            .filter(|delta| !self.current.contains_key(&delta.slot));
        let mut deltas: Vec<Delta> = kept.chain(&put).copied().collect();
        deltas.sort_unstable_by_key(|delta| delta.slot);
        #[cfg(debug_assertions)]
        {
            let mut after: BTreeSet<LabelSetId> = stored.dictionary()?.collect();
            after.extend(deltas.iter().filter_map(|delta| delta.after));
            after.remove(&LabelSetId::EMPTY);
            debug_assert_eq!(
                references,
                References::between(&self.stored_references()?, &after),
                "the label sets a group's deltas name change as a full comparison finds"
            );
        }
        let stored = Arc::new(StoredMeta {
            chunk: Arc::clone(&stored.chunk),
            live: self.live,
            deltas,
        });
        Ok((
            Flush::Deltas {
                put,
                delete,
                stored,
            },
            references,
        ))
    }

    fn delta_references(
        &self,
        stored: &StoredMeta,
        put: &[Delta],
    ) -> Result<References, GraphError> {
        let dictionary: Vec<LabelSetId> = stored.dictionary()?.collect();
        let mut candidates: Vec<LabelSetId> = self
            .current
            .keys()
            .filter_map(|slot| stored.delta(*slot).and_then(|delta| delta.after))
            .chain(put.iter().filter_map(|delta| delta.after))
            .filter(|set| *set != LabelSetId::EMPTY && !dictionary.contains(set))
            .collect();
        candidates.sort_unstable();
        candidates.dedup();
        let mut references = References::default();
        for set in candidates {
            let before = stored.deltas.iter().any(|delta| delta.after == Some(set));
            let after = put.iter().any(|delta| delta.after == Some(set))
                || stored.deltas.iter().any(|delta| {
                    delta.after == Some(set) && !self.current.contains_key(&delta.slot)
                });
            match (before, after) {
                (false, true) => references.added.push(set),
                (true, false) => references.removed.push(set),
                _ => {}
            }
        }
        Ok(references)
    }
}

/// One entry of node meta as a read streams it, in key order: a group's stored chunk is
/// followed by its deltas, and a group the write transaction edited comes whole instead.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Meta<'a> {
    Chunk { group: u64, bytes: &'a [u8] },
    Delta { group: u64, delta: Delta },
    Edited { group: u64, edit: &'a MetaEdit },
}

/// A stored node meta chunk, checked, with the labels of each set in its dictionary, and the
/// slots its deltas change with the labels each now holds.
#[derive(Debug)]
pub(crate) struct CachedMeta {
    bytes: Box<[u8]>,
    sets: Vec<Arc<[Token<Label>]>>,
    deltas: Vec<SlotLabels>,
}

impl CachedMeta {
    pub(crate) fn new(
        bytes: Box<[u8]>,
        sets: Vec<Arc<[Token<Label>]>>,
        deltas: Vec<SlotLabels>,
    ) -> Self {
        Self {
            bytes,
            sets,
            deltas,
        }
    }
}

/// The node meta of a row group as one snapshot reads it, shared by the readers that hold it,
/// or `None` when the group holds no node.
pub(crate) type Loaded = Option<Arc<CachedMeta>>;

impl Weigh for Loaded {
    fn weight(&self) -> usize {
        let labels = |set: &Arc<[Token<Label>]>| 2 * size_of::<usize>() + size_of_val(&**set);
        self.as_ref().map_or(0, |cached| {
            cached.bytes.len()
                + cached.sets.capacity() * size_of::<Arc<[Token<Label>]>>()
                + cached.sets.iter().map(labels).sum::<usize>()
                + cached.deltas.capacity() * size_of::<SlotLabels>()
                + cached
                    .deltas
                    .iter()
                    .filter_map(|(_, set)| set.as_ref().map(labels))
                    .sum::<usize>()
        })
    }
}

/// The node meta chunks one query read so far, up to a budget of bytes, so testing a node's
/// labels reads storage once per group. A group the budget dropped is read in place from then
/// on, since loading it again would copy its chunk on almost every test when a traversal in
/// random group order reaches more groups than the budget holds.
#[derive(Debug, Default)]
pub(crate) struct LabelReader {
    groups: Budgeted<u64, Loaded>,
    loaded: Budgeted<u64, ()>,
}

impl Weigh for () {
    fn weight(&self) -> usize {
        0
    }
}

/// A slot a delta changes, with the labels of its node now, or `None` when it holds no node.
pub(crate) type SlotLabels = (usize, Option<Arc<[Token<Label>]>>);

/// The stored chunk of a group and the deltas beside it.
pub(crate) type StoredGroup = (Box<[u8]>, Vec<Delta>);

impl LabelReader {
    /// A reader whose node meta chunks hold about `bytes` bytes.
    #[cfg(test)]
    pub(crate) fn with_budget(bytes: usize) -> Self {
        Self {
            groups: Budgeted::new(bytes),
            loaded: Budgeted::default(),
        }
    }

    /// How many groups the reader holds loaded.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.groups.values().count()
    }

    /// Calls `read` with the labels of the node in `slot` of `group`, if it is live, loading
    /// the group with `load` on a miss, or reading the node's labels with `in_place` once the
    /// budget dropped the group.
    pub(crate) fn with_labels<R>(
        &mut self,
        group: u64,
        slot: usize,
        load: impl FnOnce() -> Result<Loaded, GraphError>,
        in_place: impl FnOnce() -> Result<Option<Arc<[Token<Label>]>>, GraphError>,
        read: impl FnOnce(&[Token<Label>]) -> R,
    ) -> Result<Option<R>, GraphError> {
        let cached = match self.groups.get(&group) {
            Some(cached) => cached,
            None if self.loaded.get(&group).is_some() => {
                return Ok(in_place()?.map(|labels| read(&labels)));
            }
            None => {
                let loaded = load()?;
                self.loaded.insert(group, ());
                self.groups.insert(group, loaded)
            }
        };
        let Some(cached) = cached else {
            return Ok(None);
        };
        if let Ok(found) = cached.deltas.binary_search_by_key(&slot, |(held, _)| *held) {
            return Ok(cached.deltas[found].1.as_deref().map(read));
        }
        match MetaBytes::trusted(&cached.bytes)?.code(slot) {
            None => Ok(None),
            Some(code) => cached
                .sets
                .get(code)
                .map(|labels| read(labels))
                .ok_or(CODE_OUTSIDE)
                .map(Some),
        }
    }
}

/// Adds one to the first label count of a stored chunk and seals it again, so the
/// chunk passes its checksums but disagrees with its own slots.
#[cfg(test)]
pub(crate) fn miscount_first_label(chunk: &mut [u8]) {
    if let Ok(layout) = Layout::of(chunk) {
        let at = layout.counts + 4 + 5;
        if layout.labels > 0 {
            chunk[at] = chunk[at].wrapping_add(1);
        }
        seal(chunk, layout.body);
    }
}

fn seal(chunk: &mut [u8], body_start: usize) {
    let body = super::checksum::hash(&chunk[body_start..]);
    chunk[BODY_CHECKSUM..GROUP_AT].copy_from_slice(&body.to_le_bytes());
    let head = super::checksum::hash(&chunk[BODY_CHECKSUM..body_start]);
    chunk[HEAD_CHECKSUM..BODY_CHECKSUM].copy_from_slice(&head.to_le_bytes());
}

/// Writes the checksums of a chunk or delta stored under `key` again over whatever its bytes now
/// hold, so a fuzzer's damage reaches the parser behind the check. A chunk whose layout no
/// longer frames keeps its checksums, since the parser refuses it before reading them.
#[cfg(any(test, fuzzing))]
pub(crate) fn reseal_for_fuzzing(key: &[u8], bytes: &mut [u8]) {
    match parse_key(key) {
        Ok(Some((_, Part::Chunk))) => {
            if let Ok(layout) = Layout::of(bytes) {
                seal(bytes, layout.body);
            }
        }
        Ok(Some((_, Part::Delta(_)))) if bytes.len() == DELTA => {
            let sum = checksum(key, &[&bytes[..2 * STATE]]);
            bytes[2 * STATE..].copy_from_slice(&sum.to_le_bytes());
        }
        _ => {}
    }
}

#[cfg(test)]
#[path = "meta.test.rs"]
mod tests;
