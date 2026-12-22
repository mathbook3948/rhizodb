use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::ops::RangeInclusive;

use crate::storage::Peek;
use crate::value::DecodeError;

use super::Adjacent;
use super::GraphError;
use super::budget::KeyHasher;
use super::ids::NodeId;
use super::ids::RelationshipId;
use super::ids::Token;
use super::meta;

const LAYOUT_VERSION: u8 = 1;
/// How many consecutive slots of a row group one adjacency segment covers.
pub(crate) const SEGMENT_SLOTS: usize = 16;
const SEGMENT_SHIFT: u32 = 4;
const DELTA_KIND: u8 = 0;
const PART_KIND: u8 = 1;
const SIDE_AT: usize = 0;
const GROUP_AT: usize = 1;
const SEGMENT_AT: usize = 9;
const TYPE_AT: usize = 10;
const KIND_AT: usize = 14;
/// The length of the prefix every entry of one segment of one relationship type shares.
pub(crate) const TYPED_PREFIX: usize = 14;
const DELTA_KEY: usize = 16;
const PART_KEY: usize = 17;
const CHECKSUM_AT: usize = 1;
const FLAGS_AT: usize = 5;
const OFFSETS_AT: usize = 6;
const WIDE_OFFSETS: u8 = 1;
/// The size a part stays within unless one slot alone holds more, so the storage engine packs
/// several parts with their keys into one page.
pub(crate) const PART_BYTES: usize = super::columns::PART_BYTES;
/// The most deltas one segment of one relationship type keeps beside its parts.
pub(crate) const MAX_DELTAS: usize = 4;
/// The largest delta a commit writes for a slot that shares its part. A commit whose delta would
/// be larger rewrites the segment.
pub(crate) const DELTA_BYTES: usize = PART_BYTES / 2;

const CHECKSUM_MISMATCH: GraphError =
    GraphError::Corrupt("an adjacency entry does not match its checksum");
const UNKNOWN_LAYOUT: GraphError = GraphError::Corrupt("an adjacency entry has an unknown layout");
const NOT_CANONICAL: GraphError = GraphError::Corrupt("an adjacency entry is not canonical");
const SPANS_DISAGREE: GraphError =
    GraphError::Corrupt("the parts of an adjacency segment disagree on their span");
const DELTA_WITHOUT_PARTS: GraphError = GraphError::Corrupt("an adjacency delta has no segment");
const DELTA_DISAGREES: GraphError =
    GraphError::Corrupt("an adjacency delta does not amend its segment");
const BAD_KEY: GraphError = GraphError::Corrupt("an adjacency key names no entry");

/// A stored adjacency entry: its key and its bytes.
pub(crate) type Stored = (Vec<u8>, Vec<u8>);

/// The slots of a segment that hold relationships, ascending, each with its relationships.
pub(crate) type Slots = Vec<(usize, Vec<Edge>)>;

/// A stored adjacency value that a reader or an edit holds: its bytes, or only its length when it
/// is larger than a part may be, so a read or a commit that does not need the one slot such a
/// part holds never reads it.
#[derive(Clone, Debug)]
pub(crate) enum Lazy {
    Bytes(Box<[u8]>),
    Apart(usize),
}

impl Lazy {
    pub(crate) fn of(peek: Peek<'_>) -> Self {
        match peek {
            Peek::Bytes(bytes) if bytes.len() <= PART_BYTES => Lazy::Bytes(bytes.into()),
            Peek::Bytes(bytes) => Lazy::Apart(bytes.len()),
            Peek::Apart(length) => Lazy::Apart(length),
        }
    }
}

/// Reads the stored value under an adjacency key that a scan left unread.
pub(crate) type Fetch<'a> = &'a dyn Fn(&[u8]) -> Result<Box<[u8]>, GraphError>;

/// The largest delta a commit writes for a slot stored in a part of `length` bytes: half a part,
/// or, for a slot far larger than a part, the square root of eight times the part's length, which
/// balances the delta a hub gaining one relationship a commit rewrites at every commit against
/// the part it rewrites once the delta outgrows this bound.
pub(crate) fn delta_bound(length: usize) -> usize {
    DELTA_BYTES.max((8 * length).isqrt())
}

/// Which end of its relationships a node's adjacency lists: the relationships it is the source
/// of, or the ones it is the target of.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Side {
    Outgoing,
    Incoming,
}

impl Side {
    fn byte(self) -> u8 {
        match self {
            Side::Outgoing => 0,
            Side::Incoming => 1,
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Side::Outgoing),
            1 => Some(Side::Incoming),
            _ => None,
        }
    }
}

/// One segment of one relationship type on one side of a row group: the unit adjacency is
/// stored, edited, and checked in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct SegmentId {
    pub(crate) side: Side,
    pub(crate) group: u64,
    pub(crate) segment: u8,
    pub(crate) rel_type: u32,
}

/// The segment that lists `node`'s relationships of `rel_type` on `side`, and the node's
/// position in it.
pub(crate) fn locate(side: Side, node: NodeId, rel_type: u32) -> (SegmentId, usize) {
    let (group, slot) = meta::locate(node);
    let segment = SegmentId {
        side,
        group,
        segment: (slot >> SEGMENT_SHIFT) as u8,
        rel_type,
    };
    (segment, slot % SEGMENT_SLOTS)
}

impl SegmentId {
    /// The node at `position` of the segment.
    pub(crate) fn node_at(&self, position: usize) -> NodeId {
        meta::node_at(
            self.group,
            (usize::from(self.segment) << SEGMENT_SHIFT) | position,
        )
    }

    /// The prefix every entry of the segment shares.
    pub(crate) fn prefix(&self) -> [u8; TYPED_PREFIX] {
        let mut key = [0u8; TYPED_PREFIX];
        key[..TYPE_AT].copy_from_slice(&segment_prefix(self.side, self.group, self.segment));
        key[TYPE_AT..].copy_from_slice(&self.rel_type.to_be_bytes());
        key
    }

    /// The bounds of the keys of every entry of the segment.
    pub(crate) fn range(&self) -> ([u8; TYPED_PREFIX + 1], [u8; TYPED_PREFIX + 1]) {
        let mut start = [0u8; TYPED_PREFIX + 1];
        start[..TYPED_PREFIX].copy_from_slice(&self.prefix());
        let mut end = start;
        start[KIND_AT] = DELTA_KIND;
        end[KIND_AT] = PART_KIND + 1;
        (start, end)
    }

    pub(crate) fn delta_key(&self, position: usize) -> [u8; DELTA_KEY] {
        let mut key = [0u8; DELTA_KEY];
        key[..TYPED_PREFIX].copy_from_slice(&self.prefix());
        key[KIND_AT] = DELTA_KIND;
        key[KIND_AT + 1] = position as u8;
        key
    }

    pub(crate) fn part_key(&self, span: usize, index: usize) -> [u8; PART_KEY] {
        let mut key = [0u8; PART_KEY];
        key[..TYPED_PREFIX].copy_from_slice(&self.prefix());
        key[KIND_AT] = PART_KIND;
        key[KIND_AT + 1] = span as u8;
        key[KIND_AT + 2] = index as u8;
        key
    }
}

/// The prefix of every entry of one segment on one side of a group, of every relationship type.
pub(crate) fn segment_prefix(side: Side, group: u64, segment: u8) -> [u8; TYPE_AT] {
    let mut key = [0u8; TYPE_AT];
    key[SIDE_AT] = side.byte();
    key[GROUP_AT..SEGMENT_AT].copy_from_slice(&group.to_be_bytes());
    key[SEGMENT_AT] = segment;
    key
}

/// What an adjacency key names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    /// The delta of the slot at this position.
    Delta(usize),
    /// Part `index` of a segment split into parts of `span` positions.
    Part { span: usize, index: usize },
}

impl Entry {
    /// Whether the entry holds the slot at `position`.
    pub(crate) fn covers(self, position: usize) -> bool {
        match self {
            Entry::Delta(at) => at == position,
            Entry::Part { span, index } => position / span == index,
        }
    }
}

/// The segment and entry an adjacency key names.
pub(crate) fn parse_key(key: &[u8]) -> Result<(SegmentId, Entry), GraphError> {
    if key.len() != DELTA_KEY && key.len() != PART_KEY {
        return Err(BAD_KEY);
    }
    let Some(side) = Side::from_byte(key[SIDE_AT]) else {
        return Err(BAD_KEY);
    };
    let mut group = [0u8; 8];
    group.copy_from_slice(&key[GROUP_AT..SEGMENT_AT]);
    let segment = key[SEGMENT_AT];
    let rel_type = u32::from_be_bytes([
        key[TYPE_AT],
        key[TYPE_AT + 1],
        key[TYPE_AT + 2],
        key[TYPE_AT + 3],
    ]);
    let id = SegmentId {
        side,
        group: u64::from_be_bytes(group),
        segment,
        rel_type,
    };
    let entry = match (key[KIND_AT], key.len()) {
        (DELTA_KIND, DELTA_KEY) => {
            let position = usize::from(key[KIND_AT + 1]);
            if position >= SEGMENT_SLOTS {
                return Err(BAD_KEY);
            }
            Entry::Delta(position)
        }
        (PART_KIND, PART_KEY) => {
            let span = usize::from(key[KIND_AT + 1]);
            let index = usize::from(key[KIND_AT + 2]);
            if span == 0 || span > SEGMENT_SLOTS || index >= SEGMENT_SLOTS.div_ceil(span) {
                return Err(BAD_KEY);
            }
            Entry::Part { span, index }
        }
        _ => return Err(BAD_KEY),
    };
    Ok((id, entry))
}

/// One relationship in a node's adjacency: its ID and the node at its other end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Edge {
    pub(crate) relationship: RelationshipId,
    pub(crate) other: NodeId,
}

fn put_varint(out: &mut Vec<u8>, value: u64) {
    let mut rest = value;
    while rest >= 0x80 {
        out.push((rest & 0x7f) as u8 | 0x80);
        rest >>= 7;
    }
    out.push(rest as u8);
}

fn varint_len(value: u64) -> usize {
    (64 - value.leading_zeros() as usize).div_ceil(7).max(1)
}

#[derive(Debug)]
struct Varints<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Varints<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn is_done(&self) -> bool {
        self.at == self.bytes.len()
    }

    fn next(&mut self) -> Result<u64, GraphError> {
        if let Some(byte) = self.bytes.get(self.at).copied()
            && byte < 0x80
        {
            self.at += 1;
            return Ok(u64::from(byte));
        }
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let Some(byte) = self.bytes.get(self.at).copied() else {
                return Err(DecodeError::UnexpectedEnd.into());
            };
            self.at += 1;
            let bits = u64::from(byte & 0x7f);
            if bits << shift >> shift != bits {
                return Err(DecodeError::LengthOverflow.into());
            }
            value |= bits << shift;
            if byte & 0x80 == 0 {
                if byte == 0 && shift > 0 {
                    return Err(NOT_CANONICAL);
                }
                return Ok(value);
            }
        }
        Err(DecodeError::LengthOverflow.into())
    }

    fn count(&mut self) -> Result<usize, GraphError> {
        let count = usize::try_from(self.next()?).map_err(|_| DecodeError::LengthOverflow)?;
        if count > self.bytes.len() - self.at {
            return Err(DecodeError::UnexpectedEnd.into());
        }
        Ok(count)
    }

    fn finish(&self) -> Result<(), GraphError> {
        if self.is_done() {
            Ok(())
        } else {
            Err(DecodeError::TrailingBytes.into())
        }
    }
}

#[derive(Debug, Default)]
struct Ascending {
    last: Option<u64>,
}

impl Ascending {
    fn put(&mut self, out: &mut Vec<u8>, relationship: RelationshipId) {
        let gap = match self.last {
            Some(last) => relationship.0 - last,
            None => relationship.0,
        };
        self.last = Some(relationship.0);
        put_varint(out, gap);
    }

    fn len(&mut self, relationship: RelationshipId) -> usize {
        let gap = match self.last {
            Some(last) => relationship.0 - last,
            None => relationship.0,
        };
        self.last = Some(relationship.0);
        varint_len(gap)
    }

    fn next(&mut self, varints: &mut Varints<'_>) -> Result<RelationshipId, GraphError> {
        let gap = varints.next()?;
        let relationship = match self.last {
            None => gap,
            Some(_) if gap == 0 => return Err(NOT_CANONICAL),
            Some(last) => last.checked_add(gap).ok_or(DecodeError::LengthOverflow)?,
        };
        self.last = Some(relationship);
        Ok(RelationshipId(relationship))
    }
}

fn edges_len<'e>(edges: impl IntoIterator<Item = &'e Edge>) -> usize {
    let mut ascending = Ascending::default();
    edges
        .into_iter()
        .map(|edge| ascending.len(edge.relationship) + varint_len(edge.other.0))
        .sum()
}

fn put_edges<'e>(out: &mut Vec<u8>, edges: impl IntoIterator<Item = &'e Edge>) {
    let mut ascending = Ascending::default();
    for edge in edges {
        ascending.put(out, edge.relationship);
        put_varint(out, edge.other.0);
    }
}

fn edge_count(bytes: &[u8]) -> usize {
    bytes.iter().filter(|byte| **byte < 0x80).count() / 2
}

fn visit_edges(
    bytes: &[u8],
    mut visit: impl FnMut(Edge) -> Result<(), GraphError>,
) -> Result<(), GraphError> {
    let mut varints = Varints::new(bytes);
    let mut ascending = Ascending::default();
    while !varints.is_done() {
        #[cfg(test)]
        super::tests::note(super::tests::Read::AdjacencyDecode);
        let relationship = ascending.next(&mut varints)?;
        let other = NodeId(varints.next()?);
        visit(Edge {
            relationship,
            other,
        })?;
    }
    Ok(())
}

fn crc(key: &[u8], body: &[u8]) -> u32 {
    let mut hasher = super::checksum::hasher();
    hasher.update(key);
    hasher.update(body);
    hasher.finalize()
}

fn seal(key: &[u8], bytes: &mut [u8]) {
    let sum = crc(key, &bytes[FLAGS_AT..]);
    bytes[CHECKSUM_AT..FLAGS_AT].copy_from_slice(&sum.to_le_bytes());
}

/// Writes the checksum of a part or delta stored under `key` again over whatever its bytes now
/// hold, so a fuzzer's damage reaches the parser behind the check.
#[cfg(any(test, fuzzing))]
pub(crate) fn reseal_for_fuzzing(key: &[u8], bytes: &mut [u8]) {
    if bytes.len() >= FLAGS_AT {
        seal(key, bytes);
    }
}

fn checked(key: &[u8], bytes: &[u8]) -> Result<(), GraphError> {
    if bytes.len() < FLAGS_AT || bytes[0] != LAYOUT_VERSION {
        return Err(UNKNOWN_LAYOUT);
    }
    let stored = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
    if crc(key, &bytes[FLAGS_AT..]) != stored {
        return Err(CHECKSUM_MISMATCH);
    }
    Ok(())
}

fn run_of(span: usize, index: usize) -> usize {
    span.min(SEGMENT_SLOTS - index * span)
}

fn offset_width(data: usize) -> usize {
    if data > usize::from(u16::MAX) { 4 } else { 2 }
}

fn part_len(run: usize, data: usize) -> usize {
    OFFSETS_AT + offset_width(data) * (run - 1) + data
}

/// The stored parts of one segment: each part's key and bytes. `slots` holds the positions that
/// have relationships, ascending, each with its relationships, ascending by ID. Every part
/// covers the same number of positions, its span, except that the last ends with the segment.
/// The span is the largest under which every part fits `PART_BYTES`, or 1 when none does. A
/// part that would hold no relationship is not stored.
pub(crate) fn encode_segment(
    id: &SegmentId,
    slots: &[(usize, &[Edge])],
) -> Result<Vec<Stored>, GraphError> {
    let encoded = encode_slots(slots)?;
    let borrowed: Vec<(usize, &[u8])> = encoded
        .iter()
        .map(|(position, bytes)| (*position, bytes.as_slice()))
        .collect();
    Ok(lay_out(id, &borrowed, None))
}

fn encode_slots(slots: &[(usize, &[Edge])]) -> Result<Vec<(usize, Vec<u8>)>, GraphError> {
    let mut last = None;
    let mut out = Vec::with_capacity(slots.len());
    for (position, edges) in slots {
        if *position >= SEGMENT_SLOTS || last.is_some_and(|last| last >= *position) {
            return Err(GraphError::Corrupt(
                "an adjacency segment takes its slots out of order",
            ));
        }
        if !edges.is_sorted_by(|left, right| left.relationship < right.relationship) {
            return Err(GraphError::Corrupt(
                "an adjacency slot takes its relationships out of order",
            ));
        }
        last = Some(*position);
        let mut bytes = Vec::with_capacity(edges_len(edges.iter()));
        put_edges(&mut bytes, edges.iter());
        out.push((*position, bytes));
    }
    Ok(out)
}

/// The parts of a segment split by `span`, which need not be the span its slots call for.
#[cfg(test)]
pub(crate) fn encode_segment_by(
    id: &SegmentId,
    slots: &[(usize, &[Edge])],
    span: usize,
) -> Vec<Stored> {
    let encoded = encode_slots(slots).unwrap_or_default();
    let borrowed: Vec<(usize, &[u8])> = encoded
        .iter()
        .map(|(position, bytes)| (*position, bytes.as_slice()))
        .collect();
    lay_out(id, &borrowed, Some(span))
}

fn lay_out(id: &SegmentId, slots: &[(usize, &[u8])], span: Option<usize>) -> Vec<Stored> {
    let mut sizes = [0usize; SEGMENT_SLOTS];
    for (position, bytes) in slots {
        sizes[*position] = bytes.len();
    }
    let fits = |span: usize| {
        (0..SEGMENT_SLOTS.div_ceil(span)).all(|index| {
            let start = index * span;
            let run = run_of(span, index);
            let data: usize = sizes[start..start + run].iter().sum();
            data == 0 || part_len(run, data) <= PART_BYTES
        })
    };
    let span = span.unwrap_or_else(|| {
        (2..=SEGMENT_SLOTS)
            .rev()
            .find(|span| fits(*span))
            .unwrap_or(1)
    });
    let mut out = Vec::new();
    let mut rest = slots;
    for index in 0..SEGMENT_SLOTS.div_ceil(span) {
        let start = index * span;
        let run = run_of(span, index);
        let split = rest
            .iter()
            .position(|(position, _)| *position >= start + run)
            .unwrap_or(rest.len());
        let (held, after) = rest.split_at(split);
        rest = after;
        let data: usize = sizes[start..start + run].iter().sum();
        if data == 0 {
            continue;
        }
        let key = id.part_key(span, index);
        let width = offset_width(data);
        let mut bytes = Vec::with_capacity(part_len(run, data));
        bytes.push(LAYOUT_VERSION);
        bytes.extend_from_slice(&[0; 4]);
        bytes.push(if width == 4 { WIDE_OFFSETS } else { 0 });
        let mut end = 0;
        for size in &sizes[start..start + run - 1] {
            end += size;
            bytes.extend_from_slice(&(end as u32).to_le_bytes()[..width]);
        }
        for (_, slot) in held {
            bytes.extend_from_slice(slot);
        }
        seal(&key, &mut bytes);
        out.push((key.to_vec(), bytes));
    }
    out
}

/// The layout of a part whose checksum and offsets a read checked, so a reader that holds the
/// part reads it again without parsing it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Checked {
    span: usize,
    index: usize,
    width: usize,
    data: usize,
}

/// A stored part of a segment, read in place.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PartRef<'a> {
    bytes: &'a [u8],
    span: usize,
    index: usize,
    width: usize,
    data: usize,
}

impl<'a> PartRef<'a> {
    /// The part stored under `key`, checked against its checksum.
    pub(crate) fn parse(key: &[u8], bytes: &'a [u8]) -> Result<Self, GraphError> {
        checked(key, bytes)?;
        Self::trusted(key, bytes)
    }

    /// A part whose checksum was already checked, read without checking it again.
    pub(crate) fn trusted(key: &[u8], bytes: &'a [u8]) -> Result<Self, GraphError> {
        let part = Self::laid_out(key, bytes)?;
        let mut end = 0;
        for at in 0..run_of(part.span, part.index) - 1 {
            let next = part.offset(at);
            if next < end || next > bytes.len() - part.data {
                return Err(DecodeError::UnexpectedEnd.into());
            }
            end = next;
        }
        Ok(part)
    }

    fn checked(bytes: &'a [u8], checked: Checked) -> Self {
        Self {
            bytes,
            span: checked.span,
            index: checked.index,
            width: checked.width,
            data: checked.data,
        }
    }

    fn layout(&self) -> Checked {
        Checked {
            span: self.span,
            index: self.index,
            width: self.width,
            data: self.data,
        }
    }

    fn laid_out(key: &[u8], bytes: &'a [u8]) -> Result<Self, GraphError> {
        let (_, Entry::Part { span, index }) = parse_key(key)? else {
            return Err(BAD_KEY);
        };
        let Some(flags) = bytes.get(FLAGS_AT).copied() else {
            return Err(UNKNOWN_LAYOUT);
        };
        let width = match flags {
            0 => 2,
            WIDE_OFFSETS => 4,
            _ => return Err(UNKNOWN_LAYOUT),
        };
        let run = run_of(span, index);
        let data = OFFSETS_AT + width * (run - 1);
        if bytes.len() <= data {
            return Err(DecodeError::UnexpectedEnd.into());
        }
        if offset_width(bytes.len() - data) != width {
            return Err(NOT_CANONICAL);
        }
        Ok(Self {
            bytes,
            span,
            index,
            width,
            data,
        })
    }

    #[inline]
    fn offset(&self, at: usize) -> usize {
        let start = OFFSETS_AT + self.width * at;
        match self.bytes.get(start..start + self.width) {
            Some(&[a, b]) => usize::from(u16::from_le_bytes([a, b])),
            Some(&[a, b, c, d]) => u32::from_le_bytes([a, b, c, d]) as usize,
            _ => 0,
        }
    }

    fn slot_bytes(&self, at: usize) -> &'a [u8] {
        let run = run_of(self.span, self.index);
        let start = if at == 0 { 0 } else { self.offset(at - 1) };
        let end = if at + 1 == run {
            self.bytes.len() - self.data
        } else {
            self.offset(at)
        };
        &self.bytes[self.data + start..self.data + end]
    }

    fn encoded(&self, position: usize) -> &'a [u8] {
        self.slot_bytes(position - self.index * self.span)
    }

    /// The positions the part covers whose slots hold relationships.
    pub(crate) fn held(&self) -> impl Iterator<Item = usize> + '_ {
        let start = self.index * self.span;
        (0..run_of(self.span, self.index))
            .filter(|at| !self.slot_bytes(*at).is_empty())
            .map(move |at| start + at)
    }

    /// Calls `visit` with each relationship of the slot at `position`, which the part covers,
    /// ascending by ID.
    pub(crate) fn visit_slot(
        &self,
        position: usize,
        visit: impl FnMut(Edge) -> Result<(), GraphError>,
    ) -> Result<(), GraphError> {
        visit_edges(self.slot_bytes(position - self.index * self.span), visit)
    }

    pub(crate) fn slot(&self, position: usize) -> Result<Vec<Edge>, GraphError> {
        let mut edges = Vec::new();
        self.visit_slot(position, |edge| {
            edges.push(edge);
            Ok(())
        })?;
        Ok(edges)
    }

    /// Each position the part covers with its relationships, for the positions that have some.
    pub(crate) fn slots(&self) -> Result<Slots, GraphError> {
        let start = self.index * self.span;
        let mut out = Vec::new();
        for position in start..start + run_of(self.span, self.index) {
            let edges = self.slot(position)?;
            if !edges.is_empty() {
                out.push((position, edges));
            }
        }
        Ok(out)
    }
}

/// What a delta changes in one slot: the relationships of the stored parts it drops, and the
/// ones it adds, both ascending by ID, kept in ordered collections so that a transaction that
/// adds or drops many relationships of one node spends logarithmic time on each.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Change {
    pub(crate) removed: BTreeSet<RelationshipId>,
    pub(crate) added: AddedEdges,
}

const FIRST_ADDED: usize = 16;

/// The relationships a change adds to a slot, ascending by ID. They stay in a vector while
/// each one comes after the last, as a transaction's new relationships do, since a
/// transaction takes IDs in order, and move to an ordered map the first time one comes out of
/// order or a held one other than the last is taken back, so that taking many back stays
/// logarithmic each.
#[derive(Clone, Debug)]
pub(crate) enum AddedEdges {
    Ascending(Vec<Edge>),
    Ordered(BTreeMap<RelationshipId, Edge>),
}

impl Default for AddedEdges {
    fn default() -> Self {
        Self::Ascending(Vec::new())
    }
}

impl PartialEq for AddedEdges {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.values().eq(other.values())
    }
}

impl Eq for AddedEdges {}

impl FromIterator<(RelationshipId, Edge)> for AddedEdges {
    fn from_iter<I: IntoIterator<Item = (RelationshipId, Edge)>>(edges: I) -> Self {
        Self::Ordered(edges.into_iter().collect())
    }
}

impl AddedEdges {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Ascending(edges) => edges.len(),
            Self::Ordered(edges) => edges.len(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn values(&self) -> AddedIter<'_> {
        match self {
            Self::Ascending(edges) => AddedIter::Ascending(edges.iter()),
            Self::Ordered(edges) => AddedIter::Ordered(edges.values()),
        }
    }

    pub(crate) fn insert(&mut self, edge: Edge) {
        if let Self::Ascending(edges) = self {
            match edges.last() {
                Some(last) if last.relationship >= edge.relationship => {}
                Some(_) => return edges.push(edge),
                None => {
                    edges.reserve(FIRST_ADDED);
                    return edges.push(edge);
                }
            }
        }
        self.ordered().insert(edge.relationship, edge);
    }

    pub(crate) fn remove(&mut self, relationship: RelationshipId) -> Option<Edge> {
        if let Self::Ascending(edges) = self {
            match edges.binary_search_by_key(&relationship, |edge| edge.relationship) {
                Err(_) => return None,
                Ok(at) if at + 1 == edges.len() => return edges.pop(),
                Ok(_) => {}
            }
        }
        self.ordered().remove(&relationship)
    }

    fn ordered(&mut self) -> &mut BTreeMap<RelationshipId, Edge> {
        if let Self::Ascending(edges) = self {
            let edges = std::mem::take(edges);
            *self = Self::Ordered(
                edges
                    .into_iter()
                    .map(|edge| (edge.relationship, edge))
                    .collect(),
            );
        }
        match self {
            Self::Ordered(edges) => edges,
            Self::Ascending(_) => unreachable!("the edges were just ordered"),
        }
    }
}

/// The edges of an [`AddedEdges`], ascending by ID.
#[derive(Clone, Debug)]
pub(crate) enum AddedIter<'c> {
    Ascending(std::slice::Iter<'c, Edge>),
    Ordered(std::collections::btree_map::Values<'c, RelationshipId, Edge>),
}

impl<'c> Iterator for AddedIter<'c> {
    type Item = &'c Edge;

    fn next(&mut self) -> Option<&'c Edge> {
        match self {
            Self::Ascending(edges) => edges.next(),
            Self::Ordered(edges) => edges.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Ascending(edges) => edges.size_hint(),
            Self::Ordered(edges) => edges.size_hint(),
        }
    }
}

impl ExactSizeIterator for AddedIter<'_> {}

impl Change {
    pub(crate) fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.added.is_empty()
    }

    fn encoded_len(&self) -> usize {
        let mut ascending = Ascending::default();
        let removed: usize = self
            .removed
            .iter()
            .map(|relationship| ascending.len(*relationship))
            .sum();
        FLAGS_AT
            + varint_len(self.removed.len() as u64)
            + removed
            + varint_len(self.added.len() as u64)
            + edges_len(self.added.values())
    }

    /// The delta stored under `key`.
    pub(crate) fn encode(&self, key: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.encoded_len());
        bytes.push(LAYOUT_VERSION);
        bytes.extend_from_slice(&[0; 4]);
        put_varint(&mut bytes, self.removed.len() as u64);
        let mut ascending = Ascending::default();
        for relationship in &self.removed {
            ascending.put(&mut bytes, *relationship);
        }
        put_varint(&mut bytes, self.added.len() as u64);
        put_edges(&mut bytes, self.added.values());
        seal(key, &mut bytes);
        bytes
    }

    /// The delta stored under `key`, checked against its checksum. A stored delta changes
    /// something.
    pub(crate) fn parse(key: &[u8], bytes: &[u8]) -> Result<Self, GraphError> {
        checked(key, bytes)?;
        let mut varints = Varints::new(&bytes[FLAGS_AT..]);
        let count = varints.count()?;
        let mut removed = BTreeSet::new();
        let mut ascending = Ascending::default();
        for _ in 0..count {
            removed.insert(ascending.next(&mut varints)?);
        }
        let count = varints.count()?;
        let mut added = Vec::with_capacity(count.min(bytes.len()));
        let mut ascending = Ascending::default();
        for _ in 0..count {
            added.push(Edge {
                relationship: ascending.next(&mut varints)?,
                other: NodeId(varints.next()?),
            });
        }
        let added = AddedEdges::Ascending(added);
        varints.finish()?;
        let change = Self { removed, added };
        if change.is_empty() {
            return Err(NOT_CANONICAL);
        }
        Ok(change)
    }
}

enum Laid<'a> {
    Stored(&'a [u8]),
    Encoded(std::ops::Range<usize>),
}

impl Laid<'_> {
    fn is_empty(&self) -> bool {
        match self {
            Laid::Stored(bytes) => bytes.is_empty(),
            Laid::Encoded(range) => range.is_empty(),
        }
    }
}

/// Streams the stored relationships of one slot, dropping the ones `change` removes and adding
/// the ones it adds, ascending by ID. Each relationship `change` removes must be stored, and
/// none it adds may be.
pub(crate) struct Amended<R, A: Iterator> {
    removed: R,
    next_removed: Option<RelationshipId>,
    added: std::iter::Peekable<A>,
}

static UNCHANGED: Change = Change {
    removed: BTreeSet::new(),
    added: AddedEdges::Ascending(Vec::new()),
};

type Removed<'c> = std::collections::btree_set::Iter<'c, RelationshipId>;
type Added<'c> = AddedIter<'c>;

impl<'c> Amended<Removed<'c>, Added<'c>> {
    pub(crate) fn new(change: Option<&'c Change>) -> Self {
        let change = change.unwrap_or(&UNCHANGED);
        Amended::over(change.removed.iter(), change.added.values())
    }
}

impl<'c, R, A> Amended<R, A>
where
    R: Iterator<Item = &'c RelationshipId>,
    A: Iterator<Item = &'c Edge>,
{
    fn over(mut removed: R, added: A) -> Self {
        let next_removed = removed.next().copied();
        Self {
            removed,
            next_removed,
            added: added.peekable(),
        }
    }

    /// Takes the next stored relationship and emits the added ones before it.
    pub(crate) fn stored(
        &mut self,
        edge: Edge,
        emit: &mut impl FnMut(Edge),
    ) -> Result<(), GraphError> {
        while let Some(added) = self
            .added
            .next_if(|added| added.relationship <= edge.relationship)
        {
            if added.relationship == edge.relationship {
                return Err(DELTA_DISAGREES);
            }
            emit(*added);
        }
        match self.next_removed {
            Some(removed) if removed == edge.relationship => {
                self.next_removed = self.removed.next().copied();
            }
            Some(removed) if removed < edge.relationship => return Err(DELTA_DISAGREES),
            _ => emit(edge),
        }
        Ok(())
    }

    /// Emits the added relationships after the last stored one, and fails when the change
    /// removes one that is not stored.
    pub(crate) fn finish(self, emit: &mut impl FnMut(Edge)) -> Result<(), GraphError> {
        if self.next_removed.is_some() {
            return Err(DELTA_DISAGREES);
        }
        for added in self.added {
            emit(*added);
        }
        Ok(())
    }
}

/// The relationships of `position` as stored under one segment, merged with its delta, while
/// a read visits the segment's entries in key order: the slot's delta before the parts.
#[derive(Debug, Default)]
pub(crate) struct SlotRead {
    change: Option<Change>,
    parts: bool,
    covered: bool,
}

impl SlotRead {
    /// Reads the entry under `key` if it holds `position`, emitting the slot's relationships
    /// once its part is read.
    /// `checked` holds the entry's layout once a read checked it, and is set once this read
    /// checks it.
    pub(crate) fn visit<F: Found>(
        &mut self,
        entry: Entry,
        position: usize,
        (key, value, checked): (&[u8], &[u8], &mut Option<Checked>),
        found: &mut F,
    ) -> Result<(), GraphError> {
        match entry {
            Entry::Delta(at) if at == position => {
                if self.parts {
                    return Err(GraphError::Corrupt(
                        "an adjacency delta sorts after its segment",
                    ));
                }
                self.change = Some(Change::parse(key, value)?);
            }
            Entry::Delta(_) => {}
            Entry::Part { .. } => {
                self.parts = true;
                if entry.covers(position) {
                    if self.covered {
                        return Err(SPANS_DISAGREE);
                    }
                    self.covered = true;
                    let part = match *checked {
                        Some(layout) => PartRef::checked(value, layout),
                        None => {
                            let part = PartRef::parse(key, value)?;
                            *checked = Some(part.layout());
                            part
                        }
                    };
                    let encoded = part.encoded(position);
                    if !F::KEEPS_ENCODED {
                        found.expect(edge_count(encoded));
                    }
                    match &self.change {
                        change if F::KEEPS_ENCODED => found.stored(encoded, change.as_ref())?,
                        None => visit_edges(encoded, |edge| {
                            found.edge(edge);
                            Ok(())
                        })?,
                        Some(change) => {
                            let emit = &mut |edge| found.edge(edge);
                            let mut amended = Amended::new(Some(change));
                            visit_edges(encoded, |edge| amended.stored(edge, emit))?;
                            amended.finish(emit)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Ends the segment, giving what its delta adds when no part covers the slot.
    pub(crate) fn finish(self, found: &mut impl Found) -> Result<(), GraphError> {
        match (&self.change, self.parts, self.covered) {
            (Some(_), false, _) => Err(DELTA_WITHOUT_PARTS),
            (Some(change), true, false) => Amended::new(Some(change)).finish(&mut |edge| {
                found.edge(edge);
            }),
            _ => Ok(()),
        }
    }
}

/// Takes the relationships a read of one slot finds, one at a time or as the encoded
/// relationships of a stored part.
pub(crate) trait Found {
    /// Whether a read hands a stored slot to [`Found::stored`] whole, rather than decode it
    /// and give its relationships one at a time.
    const KEEPS_ENCODED: bool = false;

    fn edge(&mut self, edge: Edge);

    /// Learns that about `edges` relationships follow, decoded one at a time.
    fn expect(&mut self, _edges: usize) {}

    /// Takes the relationships `encoded` holds, amended by `change`.
    fn stored(&mut self, encoded: &[u8], change: Option<&Change>) -> Result<(), GraphError> {
        visit_amended(encoded, change, &mut |edge| self.edge(edge))
    }
}

impl<F: FnMut(Edge)> Found for F {
    fn edge(&mut self, edge: Edge) {
        self(edge);
    }
}

pub(crate) fn visit_amended(
    encoded: &[u8],
    change: Option<&Change>,
    emit: &mut impl FnMut(Edge),
) -> Result<(), GraphError> {
    let Some(change) = change else {
        return visit_edges(encoded, |edge| {
            emit(edge);
            Ok(())
        });
    };
    let mut amended = Amended::new(Some(change));
    visit_edges(encoded, |edge| amended.stored(edge, emit))?;
    amended.finish(emit)
}

/// The encoded relationships of one stored slot of one relationship type, with the change
/// that amends them, as a read of a node's adjacency finds them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StoredSlot<'a> {
    pub(crate) rel_type: u32,
    /// The far node whose relationships the read leaves out, so a read of both sides reports
    /// a self-loop once.
    pub(crate) skip: Option<NodeId>,
    pub(crate) encoded: &'a [u8],
    pub(crate) change: Option<&'a Change>,
}

impl StoredSlot<'_> {
    fn adjacent(&self, edge: Edge) -> Option<Adjacent> {
        (self.skip != Some(edge.other)).then_some(Adjacent {
            relationship: edge.relationship,
            rel_type: Token::new(self.rel_type),
            other: edge.other,
        })
    }
}

/// Takes the relationships a read of a node's adjacency finds, in the order it finds them.
pub(crate) trait FoundAdjacent {
    /// Whether [`FoundAdjacent::slot`] keeps a slot encoded, rather than decode it as a read
    /// finds it.
    const KEEPS_ENCODED: bool = false;

    fn adjacent(&mut self, adjacent: Adjacent);

    /// Learns that about `adjacents` relationships follow.
    fn expect(&mut self, _adjacents: usize) {}

    /// Takes the relationships of a stored slot, decoding them as it finds them unless
    /// [`FoundAdjacent::KEEPS_ENCODED`] says otherwise.
    fn slot(&mut self, slot: StoredSlot<'_>) -> Result<(), GraphError> {
        visit_amended(slot.encoded, slot.change, &mut |edge| {
            if let Some(adjacent) = slot.adjacent(edge) {
                self.adjacent(adjacent);
            }
        })
    }
}

impl FoundAdjacent for Vec<Adjacent> {
    #[inline]
    fn adjacent(&mut self, adjacent: Adjacent) {
        self.push(adjacent);
    }

    fn expect(&mut self, adjacents: usize) {
        self.reserve(adjacents);
    }
}

const DECODED_AT_ONCE: usize = 256;

/// The relationships a read of a node's adjacency finds, decoded only as a reader takes
/// them: the relationships of a stored slot longer than a few dozen are kept encoded, with
/// the change that amends them, until the reader reaches them.
#[derive(Debug, Default)]
pub(crate) struct Adjacents {
    ready: Vec<Adjacent>,
    taken: usize,
    stored: Option<Box<Runs>>,
}

#[derive(Debug, Default)]
struct Runs {
    runs: Vec<Run>,
    encoded: Vec<u8>,
    removed: Vec<RelationshipId>,
    added: Vec<Edge>,
    run: usize,
    reading: Option<Reading>,
    spare: Vec<Adjacent>,
}

#[derive(Debug)]
struct Run {
    after: usize,
    rel_type: u32,
    skip: Option<NodeId>,
    encoded: std::ops::Range<usize>,
    removed: std::ops::Range<usize>,
    added: std::ops::Range<usize>,
}

impl Run {
    #[inline]
    fn adjacent(&self, edge: Edge) -> Option<Adjacent> {
        (self.skip != Some(edge.other)).then_some(Adjacent {
            relationship: edge.relationship,
            rel_type: Token::new(self.rel_type),
            other: edge.other,
        })
    }
}

#[derive(Debug)]
struct Reading {
    at: usize,
    last: Option<u64>,
    stored: Option<Edge>,
    removed: usize,
    added: usize,
}

impl Reading {
    fn of(run: &Run) -> Self {
        Self {
            at: 0,
            last: None,
            stored: None,
            removed: run.removed.start,
            added: run.added.start,
        }
    }

    fn next(
        &mut self,
        run: &Run,
        encoded: &[u8],
        (removed, added): (&[RelationshipId], &[Edge]),
    ) -> Result<Option<Edge>, GraphError> {
        let encoded = &encoded[run.encoded.clone()];
        if run.removed.is_empty() && run.added.is_empty() {
            return self.decode(encoded);
        }
        loop {
            if self.stored.is_none() {
                self.stored = self.decode(encoded)?;
            }
            let next_added = added[self.added..run.added.end].first();
            let Some(stored) = self.stored else {
                if let Some(next_added) = next_added {
                    self.added += 1;
                    return Ok(Some(*next_added));
                }
                if self.removed < run.removed.end {
                    return Err(DELTA_DISAGREES);
                }
                return Ok(None);
            };
            if let Some(next_added) = next_added {
                if next_added.relationship == stored.relationship {
                    return Err(DELTA_DISAGREES);
                }
                if next_added.relationship < stored.relationship {
                    self.added += 1;
                    return Ok(Some(*next_added));
                }
            }
            self.stored = None;
            match removed[self.removed..run.removed.end].first() {
                Some(next_removed) if *next_removed == stored.relationship => self.removed += 1,
                Some(next_removed) if *next_removed < stored.relationship => {
                    return Err(DELTA_DISAGREES);
                }
                _ => return Ok(Some(stored)),
            }
        }
    }

    fn decode(&mut self, encoded: &[u8]) -> Result<Option<Edge>, GraphError> {
        if self.at == encoded.len() {
            return Ok(None);
        }
        #[cfg(test)]
        super::tests::note(super::tests::Read::AdjacencyDecode);
        let mut varints = Varints {
            bytes: encoded,
            at: self.at,
        };
        let mut ascending = Ascending { last: self.last };
        let relationship = ascending.next(&mut varints)?;
        let other = NodeId(varints.next()?);
        self.at = varints.at;
        self.last = ascending.last;
        Ok(Some(Edge {
            relationship,
            other,
        }))
    }
}

impl Adjacents {
    /// About how much there is to read: the relationships decoded already, and the bytes of
    /// those still encoded, each of which takes at least one.
    pub(crate) fn weight(&self) -> usize {
        self.ready.len()
            + self
                .stored
                .as_deref()
                .map_or(0, |stored| stored.encoded.len())
    }

    /// The next relationship, or `None` once every relationship was taken.
    pub(crate) fn next(&mut self) -> Result<Option<Adjacent>, GraphError> {
        let Some(stored) = self
            .stored
            .as_deref_mut()
            .filter(|stored| !stored.runs.is_empty())
        else {
            let next = self.ready.get(self.taken).copied();
            self.taken += usize::from(next.is_some());
            return Ok(next);
        };
        loop {
            let run = stored.runs.get(stored.run);
            if self.taken < run.map_or(self.ready.len(), |run| run.after) {
                self.taken += 1;
                return Ok(Some(self.ready[self.taken - 1]));
            }
            let Some(run) = run else {
                return Ok(None);
            };
            let reading = stored.reading.get_or_insert_with(|| Reading::of(run));
            match reading.next(run, &stored.encoded, (&stored.removed, &stored.added))? {
                Some(edge) => {
                    if let Some(adjacent) = run.adjacent(edge) {
                        return Ok(Some(adjacent));
                    }
                }
                None => {
                    stored.run += 1;
                    stored.reading = None;
                }
            }
        }
    }

    /// Every relationship not taken yet, decoded, in order.
    pub(crate) fn rest(&mut self) -> Result<&mut [Adjacent], GraphError> {
        let Some(stored) = self
            .stored
            .as_deref_mut()
            .filter(|stored| !stored.runs.is_empty())
        else {
            return Ok(&mut self.ready[self.taken..]);
        };
        let mut rest = std::mem::take(&mut stored.spare);
        let decoded = stored.decode_rest((&self.ready, self.taken), &mut rest);
        self.clear();
        let old = std::mem::replace(&mut self.ready, rest);
        if let Some(stored) = &mut self.stored {
            stored.spare = old;
        }
        decoded?;
        Ok(&mut self.ready)
    }

    /// Drops every relationship, keeping the memory for the next read.
    pub(crate) fn clear(&mut self) {
        self.ready.clear();
        self.taken = 0;
        if let Some(stored) = &mut self.stored {
            stored.runs.clear();
            stored.encoded.clear();
            stored.removed.clear();
            stored.added.clear();
            stored.run = 0;
            stored.reading = None;
        }
    }
}

impl Runs {
    fn decode_rest(
        &mut self,
        (ready, mut taken): (&[Adjacent], usize),
        rest: &mut Vec<Adjacent>,
    ) -> Result<(), GraphError> {
        if let Some(mut reading) = self.reading.take() {
            let run = &self.runs[self.run];
            while let Some(edge) = reading.next(run, &self.encoded, (&self.removed, &self.added))? {
                rest.extend(run.adjacent(edge));
            }
            self.run += 1;
        }
        for run in &self.runs[self.run..] {
            rest.extend_from_slice(&ready[taken..run.after]);
            taken = run.after;
            let emit = &mut |edge| rest.extend(run.adjacent(edge));
            let encoded = &self.encoded[run.encoded.clone()];
            let (removed, added) = (
                &self.removed[run.removed.clone()],
                &self.added[run.added.clone()],
            );
            if removed.is_empty() && added.is_empty() {
                visit_edges(encoded, |edge| {
                    emit(edge);
                    Ok(())
                })?;
            } else {
                let mut amended = Amended::over(removed.iter(), added.iter());
                visit_edges(encoded, |edge| amended.stored(edge, emit))?;
                amended.finish(emit)?;
            }
        }
        rest.extend_from_slice(&ready[taken..]);
        Ok(())
    }
}

impl FoundAdjacent for Adjacents {
    const KEEPS_ENCODED: bool = true;

    fn adjacent(&mut self, adjacent: Adjacent) {
        self.ready.push(adjacent);
    }

    fn slot(&mut self, slot: StoredSlot<'_>) -> Result<(), GraphError> {
        if slot.encoded.len() <= DECODED_AT_ONCE {
            return FoundAdjacent::slot(&mut self.ready, slot);
        }
        let stored = self.stored.get_or_insert_default();
        let (removed, added) = (stored.removed.len(), stored.added.len());
        if let Some(change) = slot.change {
            stored.removed.extend(&change.removed);
            stored.added.extend(change.added.values());
        }
        let encoded = stored.encoded.len();
        stored.encoded.extend_from_slice(slot.encoded);
        stored.runs.push(Run {
            after: self.ready.len(),
            rel_type: slot.rel_type,
            skip: slot.skip,
            encoded: encoded..stored.encoded.len(),
            removed: removed..stored.removed.len(),
            added: added..stored.added.len(),
        });
        Ok(())
    }
}

/// The segments a write transaction edits. A relationship it creates or deletes finds the
/// edits of its two ends by hash, since a bulk load edits thousands of segments and finds one
/// twice per relationship, and only reads of a node's segments and the commit walk them in order.
#[derive(Debug, Default)]
pub(crate) struct SegmentEdits {
    at: HashMap<SegmentId, usize, BuildHasherDefault<KeyHasher>>,
    ordered: BTreeMap<SegmentId, usize>,
    edits: Vec<(SegmentId, SegmentEdit)>,
}

impl SegmentEdits {
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn contains_key(&self, id: &SegmentId) -> bool {
        self.at.contains_key(id)
    }

    pub(crate) fn get(&self, id: &SegmentId) -> Option<&SegmentEdit> {
        self.at.get(id).map(|at| &self.edits[*at].1)
    }

    /// The edit of `id`, made by `load` when the transaction has not edited it yet.
    pub(crate) fn get_or_load<E>(
        &mut self,
        id: SegmentId,
        load: impl FnOnce() -> Result<SegmentEdit, E>,
    ) -> Result<&mut SegmentEdit, E> {
        let at = match self.at.get(&id) {
            Some(at) => *at,
            None => {
                let at = self.edits.len();
                self.edits.push((id, load()?));
                self.at.insert(id, at);
                self.ordered.insert(id, at);
                at
            }
        };
        Ok(&mut self.edits[at].1)
    }

    /// The edits of the segments in `range`, in order.
    pub(crate) fn range(
        &self,
        range: RangeInclusive<SegmentId>,
    ) -> impl Iterator<Item = (&SegmentId, &SegmentEdit)> {
        self.ordered
            .range(range)
            .map(|(id, at)| (id, &self.edits[*at].1))
    }

    #[cfg(test)]
    /// Every edit, in segment order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&SegmentId, &SegmentEdit)> {
        self.ordered.iter().map(|(id, at)| (id, &self.edits[*at].1))
    }

    /// Takes every edit, in segment order, and leaves none.
    pub(crate) fn take(&mut self) -> Vec<(SegmentId, SegmentEdit)> {
        self.at.clear();
        self.ordered.clear();
        let mut edits = std::mem::take(&mut self.edits);
        edits.sort_unstable_by_key(|(id, _)| *id);
        edits
    }
}

/// One segment of one relationship type in a write transaction: its stored parts and deltas,
/// and what this transaction changed, kept as each slot's change against the stored parts. A part
/// larger than a part may be holds one slot, and the edit reads it only when it needs that slot.
#[derive(Clone, Debug, Default)]
pub(crate) struct SegmentEdit {
    parts: Vec<(Box<[u8]>, Lazy)>,
    part_at: Vec<u8>,
    span: usize,
    changes: [Change; SEGMENT_SLOTS],
    stored_deltas: SlotSet,
    touched: SlotSet,
}

/// A set of the slots of one segment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SlotSet(u16);

const _: () = assert!(SEGMENT_SLOTS <= u16::BITS as usize);

impl SlotSet {
    fn insert(&mut self, position: usize) {
        self.0 |= 1 << position;
    }

    fn contains(self, position: usize) -> bool {
        self.0 & (1 << position) != 0
    }

    fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    fn and(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    fn iter(self) -> impl Iterator<Item = usize> {
        (0..SEGMENT_SLOTS).filter(move |position| self.contains(*position))
    }
}

/// What commit writes for one edited segment: the entries to store and the keys to delete.
#[derive(Debug, Default)]
pub(crate) struct Flush {
    pub(crate) put: Vec<Stored>,
    pub(crate) delete: Vec<Vec<u8>>,
}

#[derive(Debug, PartialEq)]
struct Layout {
    parts: Vec<Stored>,
    retained: SlotSet,
}

impl SegmentEdit {
    /// The segment as stored, from its entries in key order, each checked against its checksum
    /// unless it is a part the edit has not read. Every delta must amend the parts, which must
    /// agree on their span.
    pub(crate) fn load(
        id: &SegmentId,
        entries: Vec<(Box<[u8]>, Lazy)>,
        fetch: Fetch<'_>,
    ) -> Result<Self, GraphError> {
        let mut edit = Self::default();
        for (key, value) in entries {
            let (held, entry) = parse_key(&key)?;
            if held != *id {
                return Err(BAD_KEY);
            }
            match entry {
                Entry::Delta(position) => {
                    if !edit.parts.is_empty() {
                        return Err(GraphError::Corrupt(
                            "an adjacency delta sorts after its segment",
                        ));
                    }
                    let bytes = match value {
                        Lazy::Bytes(bytes) => bytes,
                        Lazy::Apart(_) => fetch(&key)?,
                    };
                    edit.changes[position] = Change::parse(&key, &bytes)?;
                    edit.stored_deltas.insert(position);
                }
                Entry::Part { span, index } => {
                    let value = match value {
                        Lazy::Apart(_) if span > 1 => Lazy::Bytes(fetch(&key)?),
                        value => value,
                    };
                    if let Lazy::Bytes(bytes) = &value {
                        PartRef::parse(&key, bytes)?;
                    }
                    if edit.span != 0 && edit.span != span {
                        return Err(SPANS_DISAGREE);
                    }
                    edit.span = span;
                    edit.part_at.resize(SEGMENT_SLOTS, u8::MAX);
                    edit.part_at[index] = edit.parts.len() as u8;
                    edit.parts.push((key, value));
                }
            }
        }
        if edit.parts.is_empty() && !edit.stored_deltas.is_empty() {
            return Err(DELTA_WITHOUT_PARTS);
        }
        for position in edit.stored_deltas.iter() {
            if !edit.is_apart(position) {
                edit.visit(position, &mut |_| {}, fetch)?;
            }
        }
        Ok(edit)
    }

    fn change(&self, position: usize) -> Option<&Change> {
        Some(&self.changes[position]).filter(|change| !change.is_empty())
    }

    fn changed(&self) -> impl Iterator<Item = (usize, &Change)> {
        self.changes
            .iter()
            .enumerate()
            .filter(|(_, change)| !change.is_empty())
    }

    fn part_of(&self, position: usize) -> Option<(&[u8], &Lazy)> {
        let index = position.checked_div(self.span)?;
        let at = self.part_at.get(index)?;
        let (key, value) = self.parts.get(usize::from(*at))?;
        Some((key, value))
    }

    fn is_apart(&self, position: usize) -> bool {
        matches!(self.part_of(position), Some((_, Lazy::Apart(_))))
    }

    fn with_part<T>(
        &self,
        position: usize,
        fetch: Fetch<'_>,
        read: impl FnOnce(PartRef<'_>) -> Result<T, GraphError>,
    ) -> Result<Option<T>, GraphError> {
        match self.part_of(position) {
            None => Ok(None),
            Some((key, Lazy::Bytes(bytes))) => read(PartRef::trusted(key, bytes)?).map(Some),
            Some((key, Lazy::Apart(_))) => {
                let bytes = fetch(key)?;
                read(PartRef::parse(key, &bytes)?).map(Some)
            }
        }
    }

    fn held(&self) -> Result<Vec<usize>, GraphError> {
        let mut positions = Vec::new();
        for (key, value) in &self.parts {
            match value {
                Lazy::Bytes(bytes) => positions.extend(PartRef::trusted(key, bytes)?.held()),
                Lazy::Apart(_) => {
                    if let (_, Entry::Part { span, index }) = parse_key(key)? {
                        positions.push(span * index);
                    }
                }
            }
        }
        Ok(positions)
    }

    fn delta_bound(&self, position: usize) -> usize {
        match self.part_of(position) {
            Some((_, Lazy::Apart(length))) => delta_bound(*length),
            _ => DELTA_BYTES,
        }
    }

    /// Calls `emit` with each relationship of `position` as the transaction sees it, ascending
    /// by ID.
    pub(crate) fn visit(
        &self,
        position: usize,
        found: &mut impl Found,
        fetch: Fetch<'_>,
    ) -> Result<(), GraphError> {
        let change = self.change(position);
        let read = self.with_part(position, fetch, |part| {
            found.stored(part.encoded(position), change)
        })?;
        if read.is_some() {
            return Ok(());
        }
        Amended::new(change).finish(&mut |edge| found.edge(edge))
    }

    pub(crate) fn add(&mut self, position: usize, edge: Edge) {
        self.touched.insert(position);
        self.changes[position].added.insert(edge);
    }

    /// Drops relationship `relationship` from `position`, which must hold it. A relationship
    /// that the stored slot does not hold fails as corruption once the slot is read or the
    /// segment is flushed, which decode the slot anyway.
    pub(crate) fn remove(
        &mut self,
        position: usize,
        relationship: RelationshipId,
    ) -> Result<(), GraphError> {
        self.touched.insert(position);
        let change = &mut self.changes[position];
        if change.added.remove(relationship).is_some() || change.removed.insert(relationship) {
            return Ok(());
        }
        Err(GraphError::Corrupt(
            "a relationship is missing from the adjacency of its node",
        ))
    }

    fn check_removed(&self, position: usize, fetch: Fetch<'_>) -> Result<(), GraphError> {
        self.is_emptied(position, fetch).map(drop)
    }

    fn is_emptied(&self, position: usize, fetch: Fetch<'_>) -> Result<bool, GraphError> {
        match self.change(position) {
            Some(change) if !change.removed.is_empty() => {
                let mut left = false;
                self.visit(position, &mut |_| left = true, fetch)?;
                Ok(!left)
            }
            _ => Ok(false),
        }
    }

    fn emptying_apart_deltas(&self) -> impl Iterator<Item = usize> + '_ {
        self.stored_deltas.iter().filter(|position| {
            self.is_apart(*position)
                && self
                    .change(*position)
                    .is_some_and(|change| change.added.is_empty())
        })
    }

    /// Whether a stored delta removes every relationship of a slot whose part is larger than a
    /// part may be, which a release that kept such a delta beside its part stored and no commit
    /// stores now. Asked of a segment as loaded, it reads only the parts of the slots whose
    /// stored delta adds nothing.
    pub(crate) fn holds_an_emptied_part(&self, fetch: Fetch<'_>) -> Result<bool, GraphError> {
        for position in self.emptying_apart_deltas() {
            if self.is_emptied(position, fetch)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Counts the stored deltas that [`Self::holds_an_emptied_part`] reads as changed by this
    /// transaction, so its commit lays the segment out again without the slots they emptied.
    pub(crate) fn drop_emptied_parts(&mut self) {
        let emptying: Vec<usize> = self.emptying_apart_deltas().collect();
        for position in emptying {
            self.touched.insert(position);
        }
    }

    #[cfg(test)]
    /// Every slot of the segment as the transaction sees it, for the positions that have
    /// relationships.
    pub(crate) fn slots(&self, fetch: Fetch<'_>) -> Result<Slots, GraphError> {
        let mut positions: Vec<usize> = self.changed().map(|(position, _)| position).collect();
        positions.extend(self.held()?);
        positions.sort_unstable();
        positions.dedup();
        let mut out = Vec::with_capacity(positions.len());
        for position in positions {
            let mut edges = Vec::new();
            self.visit(position, &mut |edge| edges.push(edge), fetch)?;
            if !edges.is_empty() {
                out.push((position, edges));
            }
        }
        Ok(out)
    }

    fn may_be_emptied(&self) -> Result<bool, GraphError> {
        if self.changes.iter().any(|change| !change.added.is_empty()) {
            return Ok(false);
        }
        Ok(self
            .held()?
            .iter()
            .all(|position| self.change(*position).is_some()))
    }

    /// What commit stores: deltas beside the stored parts when the segment has parts that keep
    /// a relationship and at most `MAX_DELTAS` deltas, none over its bound. Otherwise the
    /// segment is laid out again, with the slots no change touched copied as they are stored,
    /// and only the parts that differ from the stored ones are written. Up to `MAX_DELTAS` slots
    /// whose part is larger than a part may be, the largest first, keep a delta within its bound
    /// through that, and their parts stay as stored, unread, so a commit beside a hub never
    /// folds the hub's delta. No other slot fits a part beside such a part, so every part then
    /// covers one slot. A delta this commit changed never stays beside such a part once it
    /// removes every relationship of it: the segment is laid out again without that slot, so no
    /// part outlives its relationships unread and no stored segment is left without any.
    pub(crate) fn flush(self, id: &SegmentId, fetch: Fetch<'_>) -> Result<Flush, GraphError> {
        let kept = self.kept_deltas();
        let mut emptied = SlotSet::default();
        for position in kept.and(self.touched).iter() {
            if self.is_emptied(position, fetch)? {
                emptied.insert(position);
            }
        }
        let kept = kept.without(emptied);
        let lay_out = self.parts.is_empty()
            || !emptied.is_empty()
            || self.changed().count() > MAX_DELTAS
            || self.touched.iter().any(|position| {
                self.change(position)
                    .is_some_and(|change| change.encoded_len() > self.delta_bound(position))
            });
        if lay_out {
            let layout = self.lay_out_again(id, kept, fetch)?;
            return Ok(self.replace(id, layout, kept));
        }
        if self.may_be_emptied()? {
            let layout = self.lay_out_again(id, SlotSet::default(), fetch)?;
            if layout.parts.is_empty() && layout.retained.is_empty() {
                return Ok(self.replace(id, layout, SlotSet::default()));
            }
        }
        let mut flush = Flush::default();
        for position in self.touched.iter() {
            if !kept.contains(position) {
                self.check_removed(position, fetch)?;
            }
            let key = id.delta_key(position);
            match self.change(position) {
                Some(change) => flush.put.push((key.to_vec(), change.encode(&key))),
                None if self.stored_deltas.contains(position) => flush.delete.push(key.to_vec()),
                None => {}
            }
        }
        Ok(flush)
    }

    fn kept_deltas(&self) -> SlotSet {
        let mut kept: Vec<(usize, usize)> = self
            .changed()
            .filter_map(|(position, change)| match self.part_of(position) {
                Some((_, Lazy::Apart(length))) if change.encoded_len() <= delta_bound(*length) => {
                    Some((*length, position))
                }
                _ => None,
            })
            .collect();
        kept.sort_unstable_by(|left, right| right.cmp(left));
        let mut set = SlotSet::default();
        for (_, position) in kept.into_iter().take(MAX_DELTAS) {
            set.insert(position);
        }
        set
    }

    #[cfg(test)]
    fn laid_out_slot_by_slot(
        &self,
        id: &SegmentId,
        kept: SlotSet,
        fetch: Fetch<'_>,
    ) -> Result<Layout, GraphError> {
        let mut positions: Vec<usize> = self.changed().map(|(position, _)| position).collect();
        positions.extend(self.held()?);
        positions.sort_unstable();
        positions.dedup();
        let mut retained = SlotSet::default();
        let mut slots: Vec<(usize, std::borrow::Cow<'_, [u8]>)> = Vec::new();
        for position in positions {
            let change = self.change(position);
            if self.is_apart(position) && (kept.contains(position) || change.is_none()) {
                retained.insert(position);
                continue;
            }
            let bytes = match (change, self.part_of(position)) {
                (None, Some((key, Lazy::Bytes(bytes)))) => {
                    std::borrow::Cow::Borrowed(PartRef::trusted(key, bytes)?.encoded(position))
                }
                _ => {
                    let mut edges = Vec::new();
                    self.visit(position, &mut |edge| edges.push(edge), fetch)?;
                    let mut bytes = Vec::with_capacity(edges_len(&edges));
                    put_edges(&mut bytes, &edges);
                    std::borrow::Cow::Owned(bytes)
                }
            };
            if !bytes.is_empty() {
                slots.push((position, bytes));
            }
        }
        let borrowed: Vec<(usize, &[u8])> = slots
            .iter()
            .map(|(position, bytes)| (*position, bytes.as_ref()))
            .collect();
        let span = (!retained.is_empty()).then_some(1);
        Ok(Layout {
            parts: lay_out(id, &borrowed, span),
            retained,
        })
    }

    fn lay_out_again(
        &self,
        id: &SegmentId,
        kept: SlotSet,
        fetch: Fetch<'_>,
    ) -> Result<Layout, GraphError> {
        let mut positions: Vec<usize> = self.changed().map(|(position, _)| position).collect();
        positions.extend(self.held()?);
        positions.sort_unstable();
        positions.dedup();
        let mut retained = SlotSet::default();
        let mut encoded = Vec::new();
        let mut slots: Vec<(usize, Laid<'_>)> = Vec::with_capacity(positions.len());
        for position in positions {
            let change = self.change(position);
            if self.is_apart(position) && (kept.contains(position) || change.is_none()) {
                retained.insert(position);
                continue;
            }
            let laid = match (change, self.part_of(position)) {
                (None, Some((key, Lazy::Bytes(bytes)))) => {
                    Laid::Stored(PartRef::trusted(key, bytes)?.encoded(position))
                }
                _ => {
                    let start = encoded.len();
                    let mut ascending = Ascending::default();
                    self.visit(
                        position,
                        &mut |edge: Edge| {
                            ascending.put(&mut encoded, edge.relationship);
                            put_varint(&mut encoded, edge.other.0);
                        },
                        fetch,
                    )?;
                    Laid::Encoded(start..encoded.len())
                }
            };
            if !laid.is_empty() {
                slots.push((position, laid));
            }
        }
        let borrowed: Vec<(usize, &[u8])> = slots
            .iter()
            .map(|(position, laid)| {
                let bytes = match laid {
                    Laid::Stored(bytes) => bytes,
                    Laid::Encoded(range) => &encoded[range.clone()],
                };
                (*position, bytes)
            })
            .collect();
        let span = (!retained.is_empty()).then_some(1);
        Ok(Layout {
            parts: lay_out(id, &borrowed, span),
            retained,
        })
    }

    fn replace(&self, id: &SegmentId, layout: Layout, kept: SlotSet) -> Flush {
        let mut flush = Flush::default();
        for position in self.stored_deltas.without(kept).iter() {
            flush.delete.push(id.delta_key(position).to_vec());
        }
        for position in kept.and(self.touched).iter() {
            if let Some(change) = self.change(position) {
                let key = id.delta_key(position);
                flush.put.push((key.to_vec(), change.encode(&key)));
            }
        }
        let retained: Vec<[u8; PART_KEY]> = layout
            .retained
            .iter()
            .map(|position| id.part_key(1, position))
            .collect();
        for (key, _) in &self.parts {
            let laid_out = layout
                .parts
                .iter()
                .any(|(new, _)| new.as_slice() == key.as_ref());
            if !laid_out && !retained.iter().any(|held| held.as_slice() == key.as_ref()) {
                flush.delete.push(key.to_vec());
            }
        }
        for (key, bytes) in layout.parts {
            let same = self.parts.iter().any(|(held, stored)| {
                held.as_ref() == key.as_slice()
                    && matches!(stored, Lazy::Bytes(stored) if stored.as_ref() == bytes.as_slice())
            });
            if !same {
                flush.put.push((key, bytes));
            }
        }
        flush
    }
}

/// The stored entries of the adjacency segments a query read last, one per side, so a scan that
/// expands consecutive nodes reads storage once per window of segments instead of once per node.
/// A window of segments is held once a segment is read twice in a row, or when it follows the
/// segment read before it, as in a scan, and the window doubles while the scan goes on.
#[derive(Debug, Default)]
pub(crate) struct AdjacencyReader {
    sides: [Recent; 2],
}

#[derive(Debug, Default)]
struct Recent {
    prefix: Vec<u8>,
    window: Option<Window>,
    entries: Vec<Verified>,
    bounds: Vec<usize>,
    run: u8,
}

/// A stored entry a reader holds, and its layout once a read checked it.
pub(crate) type Verified = (Box<[u8]>, Lazy, Option<Checked>);

/// The segments to read in one pass: those of one side, group, and relationship type, or of
/// every type, from the segment of `first` up to `segments` segments on.
#[derive(Clone, Debug)]
pub(crate) struct Window {
    first: Vec<u8>,
    segments: u8,
}

const WINDOW_SEGMENTS: u8 = 16;

impl Window {
    fn of(prefix: &[u8], segments: u8) -> Option<Self> {
        let segment = *prefix.get(SEGMENT_AT)?;
        Some(Self {
            first: prefix.to_vec(),
            segments: (u8::MAX - segment).min(segments - 1) + 1,
        })
    }

    fn segment(&self, offset: u8) -> u8 {
        self.first.get(SEGMENT_AT).copied().unwrap_or_default() + offset
    }

    fn offset(&self, prefix: &[u8]) -> usize {
        match (self.first.get(SEGMENT_AT), prefix.get(SEGMENT_AT)) {
            (Some(first), Some(segment)) => usize::from(segment.wrapping_sub(*first)),
            _ => 0,
        }
    }

    fn covers(&self, prefix: &[u8]) -> bool {
        let (Some(first), Some(segment)) = (self.first.get(SEGMENT_AT), prefix.get(SEGMENT_AT))
        else {
            return false;
        };
        self.first.len() == prefix.len()
            && self.first.get(..SEGMENT_AT) == prefix.get(..SEGMENT_AT)
            && self.first.get(TYPE_AT..) == prefix.get(TYPE_AT..)
            && segment.wrapping_sub(*first) < self.segments
    }

    /// The first key the window holds.
    pub(crate) fn start(&self) -> &[u8] {
        &self.first
    }

    /// A key above every key the window holds.
    pub(crate) fn end(&self) -> Vec<u8> {
        let mut end = self.first.get(..TYPE_AT).unwrap_or_default().to_vec();
        if let Some(segment) = end.get_mut(SEGMENT_AT) {
            *segment += self.segments - 1;
        }
        end.extend_from_slice(&[u8::MAX; PART_KEY - TYPE_AT]);
        end
    }

    /// Whether the window holds the entry under `key`, which lies between its bounds.
    pub(crate) fn holds(&self, key: &[u8]) -> bool {
        match self.first.get(TYPE_AT..) {
            Some(rel_type) if !rel_type.is_empty() => {
                key.get(TYPE_AT..TYPED_PREFIX) == Some(rel_type)
            }
            _ => true,
        }
    }
}

/// What [`AdjacencyReader::entries`] gives for one read of a prefix.
pub(crate) enum Entries<'r> {
    /// The prefix lies in the window read before, so its entries are held.
    Held(&'r mut [Verified]),
    /// The prefix was not read just before, so it is read from storage in place.
    Stored,
}

impl AdjacencyReader {
    /// The entries of `prefix` on `side`, held once the prefix is read twice in a row or right
    /// after the prefix of the segment before it. `load` reads the entries of a window, in key
    /// order, from storage.
    pub(crate) fn entries<E>(
        &mut self,
        side: Side,
        prefix: &[u8],
        load: impl FnOnce(&Window) -> Result<Vec<Verified>, E>,
    ) -> Result<Entries<'_>, E> {
        let recent = &mut self.sides[usize::from(side.byte())];
        let covered = recent
            .window
            .as_ref()
            .is_some_and(|window| window.covers(prefix));
        let scanning = recent.prefix == prefix || follows(&recent.prefix, prefix);
        recent.prefix.clear();
        recent.prefix.extend_from_slice(prefix);
        if !covered {
            recent.window = None;
            if !scanning {
                recent.run = 0;
                return Ok(Entries::Stored);
            }
            recent.run = (recent.run * 2).clamp(1, WINDOW_SEGMENTS);
            let Some(window) = Window::of(prefix, recent.run) else {
                return Ok(Entries::Stored);
            };
            recent.entries = load(&window)?;
            recent.bounds.clear();
            let mut at = 0;
            for offset in 0..window.segments {
                let segment = window.segment(offset);
                at += recent.entries[at..]
                    .partition_point(|(key, _, _)| key.get(SEGMENT_AT) <= Some(&segment));
                recent.bounds.push(at);
            }
            recent.window = Some(window);
        }
        let offset = recent
            .window
            .as_ref()
            .map_or(0, |window| window.offset(prefix));
        let start = match offset.checked_sub(1) {
            Some(before) => recent.bounds.get(before).copied().unwrap_or_default(),
            None => 0,
        };
        let end = recent.bounds.get(offset).copied().unwrap_or(start);
        let entries = &mut recent.entries;
        Ok(Entries::Held(&mut entries[start..end]))
    }
}

fn follows(previous: &[u8], next: &[u8]) -> bool {
    let position = |prefix: &[u8]| {
        prefix.get(GROUP_AT..=SEGMENT_AT).map(|bytes| {
            bytes
                .iter()
                .fold(0u128, |at, byte| at << 8 | u128::from(*byte))
        })
    };
    previous.len() == next.len()
        && previous.get(SIDE_AT) == next.get(SIDE_AT)
        && previous.get(TYPE_AT..) == next.get(TYPE_AT..)
        && matches!((position(previous), position(next)), (Some(at), Some(after)) if at + 1 == after)
}

#[cfg(test)]
#[path = "adjacency.test.rs"]
mod tests;
