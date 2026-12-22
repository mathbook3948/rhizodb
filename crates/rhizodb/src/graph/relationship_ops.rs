use std::collections::BTreeMap;
use std::collections::btree_map;

use crate::storage::Peek;
use crate::storage::ReadTransaction;
use crate::storage::StorageError;
use crate::storage::Table;
use crate::storage::WriteTransaction;
use crate::value::PropertyValue;

use super::Adjacent;
use super::Direction;
use super::ELEMENT_ID_END;
use super::ENTRIES_OUT_OF_ORDER;
use super::GraphError;
use super::GraphTx;
use super::HELD_RELATIONSHIP_BYTES;
use super::NodeDeaths;
use super::adjacency;
use super::adjacency::AdjacencyReader;
use super::adjacency::Edge;
use super::adjacency::Entries;
use super::adjacency::Entry;
use super::adjacency::FoundAdjacent;
use super::adjacency::Lazy;
use super::adjacency::SegmentEdit;
use super::adjacency::SegmentEdits;
use super::adjacency::SegmentId;
use super::adjacency::Side;
use super::adjacency::SlotRead;
use super::decode_u64;
use super::ids::NodeId;
use super::ids::PropertyKey;
use super::ids::RelationshipId;
use super::ids::RelationshipType;
use super::ids::Token;
use super::index::Element;
use super::keys;
use super::records::RelationshipRecord;
use super::relationships;
use super::relationships::Batch as RelationshipBatch;
use super::relationships::ChunkEdit;
use super::relationships::ChunkReader;
use super::relationships::ChunkRef;
use super::relationships::Ends;
use super::relationships::SCANNED_KEYS;

fn visit_held(
    chunk: u64,
    edit: &ChunkEdit,
    visit: &mut impl FnMut(RelationshipId, &[u8]) -> Result<(), GraphError>,
) -> Result<(), GraphError> {
    edit.entries()?
        .iter()
        .try_for_each(|(slot, record)| visit(relationships::relationship_at(chunk, *slot), record))
}

pub(super) fn fetch_adjacency(
    transaction: &impl ReadTransaction,
    key: &[u8],
) -> Result<Box<[u8]>, GraphError> {
    transaction
        .get_with(Table::Adjacency, key, |value| {
            Ok::<_, GraphError>(Box::from(value))
        })?
        .ok_or(GraphError::Corrupt("an adjacency entry a scan met is gone"))
}

fn adjacency_edit<'a>(
    adjacency: &'a mut SegmentEdits,
    transaction: &impl ReadTransaction,
    id: SegmentId,
) -> Result<&'a mut SegmentEdit, GraphError> {
    adjacency.get_or_load(id, || {
        let (start, end) = id.range();
        let mut entries = Vec::new();
        transaction.visit_range_peek(Table::Adjacency, &start, &end, |key, value| {
            entries.push((Box::from(key), Lazy::of(value)));
            Ok::<(), GraphError>(())
        })?;
        SegmentEdit::load(&id, entries, &|key| fetch_adjacency(transaction, key))
    })
}

struct Typed<'a, F, const SKIPS_SELF: bool> {
    rel_type: u32,
    node: NodeId,
    found: &'a mut F,
}

impl<'a, F, const SKIPS_SELF: bool> Typed<'a, F, SKIPS_SELF> {
    fn of(rel_type: u32, node: NodeId, found: &'a mut F) -> Self {
        Self {
            rel_type,
            node,
            found,
        }
    }
}

impl<F: FoundAdjacent, const SKIPS_SELF: bool> adjacency::Found for Typed<'_, F, SKIPS_SELF> {
    const KEEPS_ENCODED: bool = F::KEEPS_ENCODED;

    #[inline]
    fn edge(&mut self, edge: Edge) {
        if !(SKIPS_SELF && edge.other == self.node) {
            self.found.adjacent(Adjacent {
                relationship: edge.relationship,
                rel_type: Token::new(self.rel_type),
                other: edge.other,
            });
        }
    }

    fn expect(&mut self, edges: usize) {
        self.found.expect(edges);
    }

    fn stored(
        &mut self,
        encoded: &[u8],
        change: Option<&adjacency::Change>,
    ) -> Result<(), GraphError> {
        self.found.slot(adjacency::StoredSlot {
            rel_type: self.rel_type,
            skip: SKIPS_SELF.then_some(self.node),
            encoded,
            change,
        })
    }
}

impl<T: ReadTransaction> GraphTx<T> {
    /// The segments that [`SegmentEdit::holds_an_emptied_part`] is true of. It reads the keys of
    /// the whole table, the deltas, and the parts of the segments that have one.
    pub(super) fn segments_with_emptied_parts(&self) -> Result<Vec<SegmentId>, GraphError> {
        type Held = Option<(SegmentId, Vec<(Box<[u8]>, Lazy)>)>;
        let fetch = |key: &[u8]| fetch_adjacency(&self.transaction, key);
        let mut found = Vec::new();
        let mut settle = |held: Held| -> Result<(), GraphError> {
            if let Some((id, entries)) = held
                && SegmentEdit::load(&id, entries, &fetch)?.holds_an_emptied_part(&fetch)?
            {
                found.push(id);
            }
            Ok(())
        };
        let mut held: Held = None;
        self.transaction
            .visit_prefix_peek(Table::Adjacency, &[], |key, value| {
                let (id, entry) = adjacency::parse_key(key)?;
                if held.as_ref().is_some_and(|(segment, _)| *segment != id) {
                    settle(held.take())?;
                }
                match (&mut held, entry) {
                    (Some((_, entries)), _) => entries.push((Box::from(key), Lazy::of(value))),
                    (None, Entry::Delta(_)) => {
                        held = Some((id, vec![(Box::from(key), Lazy::of(value))]));
                    }
                    (None, Entry::Part { .. }) => {}
                }
                Ok::<(), GraphError>(())
            })?;
        settle(held)?;
        Ok(found)
    }

    /// One property of a relationship, decoding none of the others. The outer `None` means the
    /// relationship does not exist.
    pub(crate) fn relationship_property(
        &self,
        reader: &mut ChunkReader,
        id: RelationshipId,
        key: Token<PropertyKey>,
    ) -> Result<Option<Option<PropertyValue>>, GraphError> {
        self.read_relationship(
            Some(reader),
            id,
            |bytes| Ok(RelationshipRecord::property(bytes, key)?),
            |chunk, slot| chunk.property(slot, key.id()),
        )
    }

    /// The type of a relationship, decoding none of its properties. `None` means the
    /// relationship does not exist.
    pub(crate) fn relationship_type(
        &self,
        reader: &mut ChunkReader,
        id: RelationshipId,
    ) -> Result<Option<Token<RelationshipType>>, GraphError> {
        self.read_relationship(
            Some(reader),
            id,
            |bytes| Ok(RelationshipRecord::rel_type(bytes)?),
            |chunk, slot| Ok(chunk.rel_type(slot)?.map(Token::new)),
        )
    }

    /// The property keys of a relationship, ascending, decoding none of its values. `None`
    /// means the relationship does not exist.
    pub(crate) fn relationship_keys(
        &self,
        reader: &mut ChunkReader,
        id: RelationshipId,
    ) -> Result<Option<Vec<Token<PropertyKey>>>, GraphError> {
        self.read_relationship(
            Some(reader),
            id,
            |bytes| Ok(RelationshipRecord::keys(bytes)?),
            |chunk, slot| {
                Ok(chunk
                    .keys(slot)?
                    .map(|keys| keys.into_iter().map(Token::new).collect()))
            },
        )
    }

    pub(crate) fn relationship(
        &self,
        id: RelationshipId,
    ) -> Result<Option<RelationshipRecord>, GraphError> {
        #[cfg(test)]
        super::tests::note(super::tests::Read::RelationshipDecode);
        let (chunk, slot) = relationships::locate(id);
        if let Some(edit) = self.relationship_chunks.get(&chunk) {
            return edit.record(slot);
        }
        self.read_relationship(
            None,
            id,
            |bytes| Ok(RelationshipRecord::decode(bytes)?),
            |chunk, slot| chunk.record(slot),
        )
    }

    fn read_relationship<R>(
        &self,
        reader: Option<&mut ChunkReader>,
        id: RelationshipId,
        held: impl FnOnce(&[u8]) -> Result<R, GraphError>,
        stored: impl FnOnce(&ChunkRef<'_>, usize) -> Result<Option<R>, GraphError>,
    ) -> Result<Option<R>, GraphError> {
        let (chunk, slot) = relationships::locate(id);
        if let Some(edit) = self.relationship_chunks.get(&chunk) {
            return edit.get(slot)?.map(|record| held(&record)).transpose();
        }
        if let Some(kept) = reader
            .as_ref()
            .and_then(|reader| reader.held(chunk, self.chunk_writes))
        {
            return stored(&kept, slot);
        }
        let key = relationships::chunk_key(chunk);
        Ok(self
            .transaction
            .get_with(Table::RelationshipChunks, &key, |bytes| {
                let found = stored(&ChunkRef::parse(&key, bytes)?, slot)?;
                if let Some(reader) = reader {
                    reader.keep(chunk, self.chunk_writes, bytes);
                }
                Ok::<_, GraphError>(found)
            })?
            .flatten())
    }

    /// Calls `read` with the stored record of a relationship, if it exists.
    pub(crate) fn with_relationship<R>(
        &self,
        id: RelationshipId,
        read: impl FnOnce(&[u8]) -> Result<R, GraphError>,
    ) -> Result<Option<R>, GraphError> {
        let (chunk, slot) = relationships::locate(id);
        if let Some(edit) = self.relationship_chunks.get(&chunk) {
            return edit.get(slot)?.map(|record| read(&record)).transpose();
        }
        let key = relationships::chunk_key(chunk);
        Ok(self
            .transaction
            .get_with(Table::RelationshipChunks, &key, |bytes| {
                ChunkRef::parse(&key, bytes)?
                    .get(slot)?
                    .map(|record| read(&record))
                    .transpose()
            })?
            .flatten())
    }

    /// Calls `visit` with every relationship's ID and stored record, in ascending ID order, as
    /// this transaction has left them.
    pub(crate) fn visit_relationship_records(
        &self,
        mut visit: impl FnMut(RelationshipId, &[u8]) -> Result<(), GraphError>,
    ) -> Result<(), GraphError> {
        let mut held = self.relationship_chunks.iter().peekable();
        self.transaction
            .visit_prefix(Table::RelationshipChunks, &[], |key, value| {
                let chunk = relationships::parse_key(key)?;
                while let Some((&at, edit)) = held.next_if(|(at, _)| **at <= chunk) {
                    visit_held(at, edit, &mut visit)?;
                    if at == chunk {
                        return Ok(());
                    }
                }
                for entry in ChunkRef::parse(key, value)?.entries() {
                    let (slot, record) = entry?;
                    visit(relationships::relationship_at(chunk, slot), &record)?;
                }
                Ok::<(), GraphError>(())
            })?;
        held.try_for_each(|(&chunk, edit)| visit_held(chunk, edit, &mut visit))
    }

    /// Calls `visit` with a [`RelationshipBatch`] of the relationships of type `rel_type`, or of
    /// every type, of each chunk in ascending order, as this transaction has left them. A batch
    /// holds the ends of a relationship stored in the file only when `ends` asks for them, and
    /// the values of `keys`, which holds at most [`SCANNED_RELATIONSHIP_KEYS`]. A key of `None`
    /// reads as null.
    pub(crate) fn scan_relationships<E: From<GraphError> + From<StorageError>>(
        &self,
        rel_type: Option<Token<RelationshipType>>,
        ends: bool,
        keys: &[Option<Token<PropertyKey>>],
        mut visit: impl FnMut(&RelationshipBatch) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut batch = RelationshipBatch::default();
        let mut ids = [None; SCANNED_KEYS];
        for (id, key) in ids.iter_mut().zip(keys) {
            *id = key.map(Token::id);
        }
        let ids = &ids[..keys.len()];
        let rel_type = rel_type.map(Token::id);
        let mut held = self.relationship_chunks.iter().peekable();
        self.transaction
            .visit_prefix(Table::RelationshipChunks, &[], |key, value| {
                let chunk = relationships::parse_key(key).map_err(GraphError::from)?;
                while let Some((&at, edit)) = held.next_if(|(at, _)| **at <= chunk) {
                    batch.fill_held(
                        edit.entries()?
                            .iter()
                            .map(|(slot, record)| (*slot, &**record)),
                        rel_type,
                        ids,
                    )?;
                    visit(&batch)?;
                    if at == chunk {
                        return Ok(());
                    }
                }
                ChunkRef::parse(key, value)?.fill(rel_type, ends, ids, &mut batch)?;
                visit(&batch)
            })?;
        for (_, edit) in held {
            batch.fill_held(
                edit.entries()?
                    .iter()
                    .map(|(slot, record)| (*slot, &**record)),
                rel_type,
                ids,
            )?;
            visit(&batch)?;
        }
        Ok(())
    }

    /// Whether this transaction holds relationship edits of its own, which
    /// [`GraphTx::scan_stored_relationships`] does not see.
    pub(crate) fn holds_relationship_edits(&self) -> bool {
        !self.relationship_chunks.is_empty()
    }

    /// [`GraphTx::scan_relationships`] over the stored entries of the relationship chunk table
    /// whose keys are at least the key of chunk `from` and below the key of chunk `to`, where
    /// `None` leaves that side open, so splitting the chunks at a few boundaries visits each
    /// entry exactly once. It ignores the transaction's own edits.
    pub(crate) fn scan_stored_relationships<E: From<GraphError> + From<StorageError>>(
        &self,
        (from, to): (Option<u64>, Option<u64>),
        rel_type: Option<Token<RelationshipType>>,
        ends: bool,
        keys: &[Option<Token<PropertyKey>>],
        mut visit: impl FnMut(&RelationshipBatch) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut batch = RelationshipBatch::default();
        let mut ids = [None; SCANNED_KEYS];
        for (id, key) in ids.iter_mut().zip(keys) {
            *id = key.map(Token::id);
        }
        let ids = &ids[..keys.len()];
        let rel_type = rel_type.map(Token::id);
        let mut each = |key: &[u8], value: &[u8]| -> Result<(), E> {
            relationships::parse_key(key).map_err(GraphError::from)?;
            ChunkRef::parse(key, value)?.fill(rel_type, ends, ids, &mut batch)?;
            visit(&batch)
        };
        let start = from.map(relationships::chunk_key);
        let start: &[u8] = start.as_ref().map_or(&[], |start| start.as_slice());
        let last = relationships::chunk_key(u64::MAX);
        match to {
            Some(to) => self.transaction.visit_range(
                Table::RelationshipChunks,
                start,
                &relationships::chunk_key(to),
                &mut each,
            ),
            None => {
                self.transaction
                    .visit_range(Table::RelationshipChunks, start, &last, &mut each)?;
                self.transaction
                    .visit_prefix(Table::RelationshipChunks, &last, &mut each)
            }
        }
    }

    /// The relationship types that at least one relationship has, from the counts that commits
    /// keep with this transaction's own changes, ascending by token.
    pub(crate) fn relationship_types_in_use(
        &self,
    ) -> Result<Vec<Token<RelationshipType>>, GraphError> {
        let mut counts: BTreeMap<u32, i64> = BTreeMap::new();
        self.transaction.visit_prefix(
            Table::Metadata,
            keys::RELATIONSHIP_COUNT_PREFIX,
            |key, value| {
                let rel_type = keys::parse_relationship_count_key(key)
                    .ok_or(GraphError::Corrupt("a relationship count names no type"))?;
                let count = i64::try_from(decode_u64(value)?).unwrap_or(i64::MAX);
                counts.insert(rel_type, count);
                Ok::<(), GraphError>(())
            },
        )?;
        for (rel_type, change) in &self.relationship_counts {
            *counts.entry(*rel_type).or_default() += change;
        }
        Ok(counts
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .map(|(rel_type, _)| Token::new(rel_type))
            .collect())
    }

    /// How many relationships there are of `rel_type`, or of every type, from the count of each
    /// type that commits keep, with this transaction's own changes.
    pub(crate) fn count_relationships(
        &self,
        rel_type: Option<Token<RelationshipType>>,
    ) -> Result<u64, GraphError> {
        let total = match rel_type {
            Some(rel_type) => {
                let key = keys::relationship_count_key(rel_type.id());
                let own = self
                    .relationship_counts
                    .get(&rel_type.id())
                    .copied()
                    .unwrap_or_default();
                self.stored_relationship_count(&key)?
                    .checked_add_signed(own)
            }
            None => {
                let mut total = 0u64;
                self.transaction.visit_prefix(
                    Table::Metadata,
                    keys::RELATIONSHIP_COUNT_PREFIX,
                    |_, value| {
                        total = total.saturating_add(decode_u64(value)?);
                        Ok::<(), GraphError>(())
                    },
                )?;
                let own: i64 = self.relationship_counts.values().sum();
                total.checked_add_signed(own)
            }
        };
        total.ok_or(GraphError::Corrupt(
            "a relationship count does not cover the relationships a transaction deleted",
        ))
    }

    pub(super) fn stored_relationship_count(&self, key: &[u8]) -> Result<u64, GraphError> {
        match self.transaction.get(Table::Metadata, key)? {
            Some(bytes) => Ok(decode_u64(&bytes)?),
            None => Ok(0),
        }
    }

    /// Fails with `NodeHasRelationships` while any relationship still touches the node.
    pub(crate) fn ensure_detached(&self, node: NodeId) -> Result<(), GraphError> {
        if self.adjacent(node, Direction::Both, None)?.is_empty() {
            Ok(())
        } else {
            Err(GraphError::NodeHasRelationships(node))
        }
    }

    /// The relationships touching `node`, optionally of one type, outgoing ones first, each
    /// side by type and then by ID. A self-loop is reported once under `Both`.
    pub(crate) fn adjacent(
        &self,
        node: NodeId,
        direction: Direction,
        rel_type: Option<Token<RelationshipType>>,
    ) -> Result<Vec<Adjacent>, GraphError> {
        self.adjacent_with(&mut AdjacencyReader::default(), node, direction, rel_type)
    }

    /// [`adjacent`](Self::adjacent) through `reader`, which holds the segments a scan of
    /// consecutive nodes reads again.
    pub(crate) fn adjacent_with(
        &self,
        reader: &mut AdjacencyReader,
        node: NodeId,
        direction: Direction,
        rel_type: Option<Token<RelationshipType>>,
    ) -> Result<Vec<Adjacent>, GraphError> {
        let mut found = Vec::new();
        self.adjacent_into(reader, node, direction, rel_type, &mut found)?;
        Ok(found)
    }

    /// Gives `found` what [`GraphTx::adjacent_with`] returns.
    pub(crate) fn adjacent_into(
        &self,
        reader: &mut AdjacencyReader,
        node: NodeId,
        direction: Direction,
        rel_type: Option<Token<RelationshipType>>,
        found: &mut impl FoundAdjacent,
    ) -> Result<(), GraphError> {
        if direction != Direction::Incoming {
            self.visit_adjacency::<false>(reader, (Side::Outgoing, node), rel_type, found)?;
        }
        if direction == Direction::Both {
            self.visit_adjacency::<true>(reader, (Side::Incoming, node), rel_type, found)?;
        } else if direction == Direction::Incoming {
            self.visit_adjacency::<false>(reader, (Side::Incoming, node), rel_type, found)?;
        }
        Ok(())
    }

    fn visit_adjacency_prefix(
        &self,
        reader: &mut AdjacencyReader,
        side: Side,
        (prefix, position): (&[u8], usize),
        mut visit: impl FnMut(
            (&[u8], SegmentId, Entry),
            &[u8],
            &mut Option<adjacency::Checked>,
        ) -> Result<(), GraphError>,
    ) -> Result<(), GraphError> {
        let entries = reader.entries(side, prefix, |window| {
            let mut held = Vec::new();
            self.transaction.visit_range_peek(
                Table::Adjacency,
                window.start(),
                &window.end(),
                |key, value| {
                    if held
                        .last()
                        .is_some_and(|(last, _, _): &adjacency::Verified| **last >= *key)
                    {
                        return Err(ENTRIES_OUT_OF_ORDER);
                    }
                    if window.holds(key) {
                        held.push((key.into(), Lazy::of(value), None));
                    }
                    Ok::<(), GraphError>(())
                },
            )?;
            Ok::<_, GraphError>(held)
        })?;
        match entries {
            Entries::Held(entries) => {
                for (key, value, verified) in entries {
                    let (id, entry) = adjacency::parse_key(key)?;
                    if !entry.covers(position) {
                        visit((key, id, entry), &[], verified)?;
                        continue;
                    }
                    if let Lazy::Apart(_) = value {
                        *value = Lazy::Bytes(fetch_adjacency(&self.transaction, key)?);
                    }
                    if let Lazy::Bytes(bytes) = value {
                        visit((key, id, entry), bytes, verified)?;
                    }
                }
                Ok(())
            }
            Entries::Stored => {
                self.transaction
                    .visit_prefix_peek(Table::Adjacency, prefix, |key, value| {
                        let (id, entry) = adjacency::parse_key(key)?;
                        match value {
                            _ if !entry.covers(position) => visit((key, id, entry), &[], &mut None),
                            Peek::Bytes(bytes) => visit((key, id, entry), bytes, &mut None),
                            Peek::Apart(_) => {
                                let bytes = fetch_adjacency(&self.transaction, key)?;
                                visit((key, id, entry), &bytes, &mut None)
                            }
                        }
                    })
            }
        }
    }

    fn visit_adjacency<const SKIPS_SELF: bool>(
        &self,
        reader: &mut AdjacencyReader,
        (side, node): (Side, NodeId),
        rel_type: Option<Token<RelationshipType>>,
        found: &mut impl FoundAdjacent,
    ) -> Result<(), GraphError> {
        let (first, position) = adjacency::locate(side, node, 0);
        if let Some(rel_type) = rel_type {
            let id = SegmentId {
                rel_type: rel_type.id(),
                ..first
            };
            return self.visit_typed_adjacency::<SKIPS_SELF>(reader, &id, (position, node), found);
        }
        let last = SegmentId {
            rel_type: u32::MAX,
            ..first
        };
        let fetch = |key: &[u8]| fetch_adjacency(&self.transaction, key);
        let mut edits = self.adjacency.range(first..=last).peekable();
        let mut current: Option<(u32, SlotRead)> = None;
        let mut edited = None;
        self.visit_adjacency_prefix(
            reader,
            side,
            (
                &adjacency::segment_prefix(side, first.group, first.segment),
                position,
            ),
            |(key, id, entry), value, verified| {
                if edited == Some(id.rel_type) {
                    return Ok(());
                }
                if current
                    .as_ref()
                    .is_none_or(|(held, _)| *held != id.rel_type)
                {
                    if let Some((held, read)) = current.take() {
                        read.finish(&mut Typed::<_, SKIPS_SELF>::of(held, node, found))?;
                    }
                    while let Some((edit_id, edit)) =
                        edits.next_if(|(edit_id, _)| edit_id.rel_type <= id.rel_type)
                    {
                        edit.visit(
                            position,
                            &mut Typed::<_, SKIPS_SELF>::of(edit_id.rel_type, node, found),
                            &fetch,
                        )?;
                        if edit_id.rel_type == id.rel_type {
                            edited = Some(id.rel_type);
                            return Ok(());
                        }
                    }
                    current = Some((id.rel_type, SlotRead::default()));
                }
                match &mut current {
                    Some((held, read)) => read.visit(
                        entry,
                        position,
                        (key, value, verified),
                        &mut Typed::<_, SKIPS_SELF>::of(*held, node, found),
                    ),
                    None => Ok(()),
                }
            },
        )?;
        if let Some((held, read)) = current {
            read.finish(&mut Typed::<_, SKIPS_SELF>::of(held, node, found))?;
        }
        for (edit_id, edit) in edits {
            edit.visit(
                position,
                &mut Typed::<_, SKIPS_SELF>::of(edit_id.rel_type, node, found),
                &fetch,
            )?;
        }
        Ok(())
    }

    fn visit_typed_adjacency<const SKIPS_SELF: bool>(
        &self,
        reader: &mut AdjacencyReader,
        id: &SegmentId,
        (position, node): (usize, NodeId),
        found: &mut impl FoundAdjacent,
    ) -> Result<(), GraphError> {
        let mut found = Typed::<_, SKIPS_SELF>::of(id.rel_type, node, found);
        if let Some(edit) = self.adjacency.get(id) {
            return edit.visit(position, &mut found, &|key| {
                fetch_adjacency(&self.transaction, key)
            });
        }
        let mut read = SlotRead::default();
        self.visit_adjacency_prefix(
            reader,
            id.side,
            (&id.prefix(), position),
            |(key, _, entry), value, verified| {
                read.visit(entry, position, (key, value, verified), &mut found)
            },
        )?;
        read.finish(&mut found)
    }
}

impl<T: WriteTransaction> GraphTx<T> {
    /// Makes the commit lay segment `id` out again without the slots that
    /// [`SegmentEdit::holds_an_emptied_part`] finds in it.
    pub(super) fn drop_emptied_parts(&mut self, id: SegmentId) -> Result<(), GraphError> {
        adjacency_edit(&mut self.adjacency, &self.transaction, id)?.drop_emptied_parts();
        Ok(())
    }

    pub(super) fn flush_adjacency(&mut self) -> Result<(), GraphError> {
        self.expect_commit();
        for (id, edit) in self.adjacency.take() {
            let flush = edit.flush(&id, &|key| fetch_adjacency(&self.transaction, key))?;
            for key in flush.delete {
                self.transaction.delete(Table::Adjacency, &key)?;
            }
            for (key, bytes) in flush.put {
                self.transaction.put(Table::Adjacency, &key, &bytes)?;
            }
        }
        Ok(())
    }

    pub(super) fn flush_relationships(&mut self) -> Result<(), GraphError> {
        for (chunk, edit) in std::mem::take(&mut self.relationship_chunks) {
            let key = relationships::chunk_key(chunk);
            match edit.encode(&key)? {
                Some(bytes) => self
                    .transaction
                    .put(Table::RelationshipChunks, &key, &bytes)?,
                None => self.transaction.delete(Table::RelationshipChunks, &key)?,
            }
        }
        self.relationship_bytes = 0;
        self.chunk_writes += 1;
        Ok(())
    }

    fn store_relationship(
        &mut self,
        id: RelationshipId,
        record: Option<&RelationshipRecord>,
    ) -> Result<(), GraphError> {
        if let Some(record) = record {
            for value in record.properties.values() {
                self.note_kinds(value.kinds())?;
            }
        }
        let (chunk, slot) = relationships::locate(id);
        let ascending = self
            .relationship_chunks
            .last_key_value()
            .is_some_and(|(last, _)| *last == chunk);
        let entry = match ascending
            .then(|| self.relationship_chunks.last_entry())
            .flatten()
        {
            Some(last) => btree_map::Entry::Occupied(last),
            None => self.relationship_chunks.entry(chunk),
        };
        let edit = match entry {
            btree_map::Entry::Occupied(held) => held.into_mut(),
            btree_map::Entry::Vacant(vacant) => {
                let key = relationships::chunk_key(chunk);
                let edit = self
                    .transaction
                    .get_with(Table::RelationshipChunks, &key, |bytes| match record {
                        Some(_) => ChunkEdit::load_records(&key, bytes),
                        None => ChunkEdit::load(&key, bytes),
                    })?
                    .unwrap_or_default();
                self.relationship_bytes += edit.bytes();
                vacant.insert(edit)
            }
        };
        let before = edit.bytes();
        let encoded = record.map(|record| {
            self.record_buffer.clear();
            record.encode_into(&mut self.record_buffer);
            self.record_buffer.as_slice()
        });
        edit.set(slot, encoded)?;
        self.relationship_bytes = self.relationship_bytes - before + edit.bytes();
        if self.relationship_bytes > HELD_RELATIONSHIP_BYTES {
            self.flush_relationships()?;
        }
        Ok(())
    }

    pub(crate) fn create_relationship(
        &mut self,
        record: &RelationshipRecord,
    ) -> Result<RelationshipId, GraphError> {
        self.require_node(record.source)?;
        self.require_node(record.target)?;
        self.insert_relationship(record)
    }

    /// How many nodes the transaction has deleted so far.
    pub(crate) fn node_deaths(&self) -> NodeDeaths {
        self.node_deaths
    }

    /// [`GraphTx::create_relationship`] between two nodes that the caller found live when the
    /// transaction had deleted `seen` nodes, which are checked again only when it has deleted a
    /// node since.
    pub(crate) fn create_relationship_seen_live(
        &mut self,
        record: &RelationshipRecord,
        seen: NodeDeaths,
    ) -> Result<RelationshipId, GraphError> {
        if seen != self.node_deaths {
            return self.create_relationship(record);
        }
        self.insert_relationship(record)
    }

    fn insert_relationship(
        &mut self,
        record: &RelationshipRecord,
    ) -> Result<RelationshipId, GraphError> {
        let id = RelationshipId(
            self.next_counter_below(keys::NEXT_RELATIONSHIP_ID_KEY, ELEMENT_ID_END)?,
        );
        self.store_relationship(id, Some(record))?;
        self.count_relationship(record.rel_type, 1);
        for (side, node, other) in [
            (Side::Outgoing, record.source, record.target),
            (Side::Incoming, record.target, record.source),
        ] {
            let (segment, position) = adjacency::locate(side, node, record.rel_type.id());
            adjacency_edit(&mut self.adjacency, &self.transaction, segment)?.add(
                position,
                Edge {
                    relationship: id,
                    other,
                },
            );
        }
        self.reindex(id.0, None, Some(Element::Relationship(record)))?;
        Ok(id)
    }

    pub(crate) fn set_relationship_property(
        &mut self,
        relationship: RelationshipId,
        key: Token<PropertyKey>,
        value: PropertyValue,
    ) -> Result<(), GraphError> {
        self.edit_relationship(relationship, |record| {
            record.properties.insert(key, value);
        })
    }

    pub(crate) fn remove_relationship_property(
        &mut self,
        relationship: RelationshipId,
        key: Token<PropertyKey>,
    ) -> Result<(), GraphError> {
        self.edit_relationship(relationship, |record| {
            record.properties.remove(&key);
        })
    }

    /// Sets each property of `changes` on the relationship, or removes it with `None`, in one
    /// write of its record.
    pub(crate) fn set_relationship_properties(
        &mut self,
        relationship: RelationshipId,
        changes: Vec<(Token<PropertyKey>, Option<PropertyValue>)>,
    ) -> Result<(), GraphError> {
        self.edit_relationship(relationship, |record| {
            for (key, value) in changes {
                match value {
                    Some(value) => record.properties.insert(key, value),
                    None => record.properties.remove(&key),
                };
            }
        })
    }

    /// Removes the relationship and returns its record, or returns `None` when it does not exist.
    pub(crate) fn delete_relationship(
        &mut self,
        id: RelationshipId,
    ) -> Result<Option<RelationshipRecord>, GraphError> {
        let (chunk, slot) = relationships::locate(id);
        let Some(edit) = self.chunk_holding(chunk, slot)? else {
            return Ok(None);
        };
        let Some(record) = edit.record(slot)? else {
            return Ok(None);
        };
        let ends = Ends {
            rel_type: record.rel_type,
            source: record.source,
            target: record.target,
        };
        self.unlink_relationship(id, ends, Some(&record))?;
        Ok(Some(record))
    }

    /// Removes the relationship as [`delete_relationship`](Self::delete_relationship) does, and
    /// returns whether it existed. It reads only the relationship's type and nodes, unless an
    /// index covers its type.
    pub(crate) fn remove_relationship(&mut self, id: RelationshipId) -> Result<bool, GraphError> {
        let (chunk, slot) = relationships::locate(id);
        let Some(edit) = self.chunk_holding(chunk, slot)? else {
            return Ok(false);
        };
        let Some(ends) = edit.ends(slot)? else {
            return Ok(false);
        };
        if !self.relationship_type_indexed(ends.rel_type)? {
            self.unlink_relationship(id, ends, None)?;
            return Ok(true);
        }
        let record = self.relationship(id)?.ok_or(GraphError::Corrupt(
            "a relationship chunk lost a record it holds",
        ))?;
        self.unlink_relationship(id, ends, Some(&record))?;
        Ok(true)
    }

    fn chunk_holding(&mut self, chunk: u64, slot: usize) -> Result<Option<&ChunkEdit>, GraphError> {
        if self
            .relationship_chunks
            .last_key_value()
            .map(|(last, _)| *last)
            == Some(chunk)
        {
            return Ok(self
                .relationship_chunks
                .last_key_value()
                .map(|(_, edit)| edit));
        }
        if !self.relationship_chunks.contains_key(&chunk) {
            let key = relationships::chunk_key(chunk);
            let Some(edit) =
                self.transaction
                    .get_with(Table::RelationshipChunks, &key, |bytes| {
                        ChunkEdit::load(&key, bytes)
                    })?
            else {
                return Ok(None);
            };
            if !edit.holds(slot) {
                return Ok(None);
            }
            self.relationship_bytes += edit.bytes();
            self.relationship_chunks.insert(chunk, edit);
        }
        Ok(self.relationship_chunks.get(&chunk))
    }

    fn unlink_relationship(
        &mut self,
        id: RelationshipId,
        ends: Ends,
        record: Option<&RelationshipRecord>,
    ) -> Result<(), GraphError> {
        self.store_relationship(id, None)?;
        self.count_relationship(ends.rel_type, -1);
        for (side, node) in [(Side::Outgoing, ends.source), (Side::Incoming, ends.target)] {
            let (segment, position) = adjacency::locate(side, node, ends.rel_type.id());
            adjacency_edit(&mut self.adjacency, &self.transaction, segment)?
                .remove(position, id)?;
        }
        if let Some(record) = record {
            self.reindex(id.0, Some(Element::Relationship(record)), None)?;
        }
        Ok(())
    }

    fn edit_relationship<R>(
        &mut self,
        id: RelationshipId,
        edit: impl FnOnce(&mut RelationshipRecord) -> R,
    ) -> Result<R, GraphError> {
        let before = self
            .relationship(id)?
            .ok_or(GraphError::RelationshipNotFound(id))?;
        let mut record = before.clone();
        let result = edit(&mut record);
        self.store_relationship(id, Some(&record))?;
        self.reindex(
            id.0,
            Some(Element::Relationship(&before)),
            Some(Element::Relationship(&record)),
        )?;
        Ok(result)
    }

    fn count_relationship(&mut self, rel_type: Token<RelationshipType>, change: i64) {
        *self.relationship_counts.entry(rel_type.id()).or_default() += change;
    }
}
