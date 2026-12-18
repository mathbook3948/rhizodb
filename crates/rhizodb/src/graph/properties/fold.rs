use crate::graph::GraphError;
use crate::graph::GraphTx;
use crate::graph::columns;
use crate::graph::columns::Cell;
use crate::graph::columns::Changes;
use crate::graph::columns::ColumnKey;
use crate::graph::columns::ColumnsEdit;
use crate::graph::columns::DeltaRef;
use crate::graph::columns::PART_BYTES;
use crate::graph::columns::SEGMENT_SLOTS;
use crate::graph::columns::SegmentRef;
use crate::graph::ids::PropertyKey;
use crate::graph::ids::Token;
use crate::graph::meta;
use crate::storage::Peek;
use crate::storage::ReadTransaction;
use crate::storage::Table;
use crate::value::PropertyValue;

use super::ColumnWrite;
use super::STRAY_READ;
use super::Visit;

const DELTA_UNCOUNTED: GraphError =
    GraphError::Corrupt("a property column delta is missing from the count of its group");

fn delta_changes(key: &[u8], bytes: &[u8]) -> Result<Changes, GraphError> {
    DeltaRef::parse(key, bytes)?
        .entries()
        .map(|entry| {
            let (token, cell) = entry?;
            Ok((token, cell.map(Cell::to_value).transpose()?))
        })
        .collect()
}

fn put_part(writes: &mut Vec<ColumnWrite>, held: Option<&StoredPart>, key: &[u8], bytes: Vec<u8>) {
    if held.is_some_and(|part| part.bytes.as_ref() == Some(&bytes)) {
        return;
    }
    let entries = columns::stored_entries(key, bytes);
    if let Some(part) = held {
        for stale in &part.entries {
            if !entries.iter().any(|(entry, _)| entry == stale) {
                writes.push(ColumnWrite::Delete(stale.clone()));
            }
        }
    }
    writes.extend(
        entries
            .into_iter()
            .map(|(entry, bytes)| ColumnWrite::Put(entry, bytes)),
    );
}

struct StoredPart {
    key: Vec<u8>,
    length: usize,
    bytes: Option<Vec<u8>>,
    entries: Vec<Vec<u8>>,
    count: usize,
}

impl StoredPart {
    fn delete(&self, writes: &mut Vec<ColumnWrite>) {
        writes.extend(self.entries.iter().cloned().map(ColumnWrite::Delete));
    }
}

type SegmentChanges<'a> = Vec<(usize, Option<Cell<'a>>)>;

fn overlaid(mut changes: Changes, values: Changes) -> Changes {
    for (token, value) in values {
        columns::put_change(&mut changes, token, value);
    }
    changes
}

type SlotCells<'a> = Vec<(usize, Option<Cell<'a>>)>;

type Merged<'h> = Vec<(usize, (SlotChanges<'h>, Option<Vec<u8>>))>;

pub(super) enum SlotChanges<'h> {
    Owned(Changes),
    Packed(DeltaRef<'h>),
}

impl SlotChanges<'_> {
    fn is_empty(&self) -> bool {
        match self {
            SlotChanges::Owned(changes) => changes.is_empty(),
            SlotChanges::Packed(created) => created.is_empty(),
        }
    }

    fn push_cells<'s>(
        &'s self,
        out: &mut Vec<(Token<PropertyKey>, Option<Cell<'s>>)>,
    ) -> Result<(), GraphError> {
        match self {
            SlotChanges::Owned(changes) => out.extend(
                changes
                    .iter()
                    .map(|(token, value)| (*token, value.as_ref().map(Cell::of))),
            ),
            SlotChanges::Packed(created) => {
                for entry in created.entries() {
                    out.push(entry?);
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Erasing {
    /// It keeps them, and the group's erase mark with them.
    Kept,
    /// It erases them when the group's erase mark says there may be some, and drops the mark.
    Marked,
    /// It erases them, and drops the group's erase mark if there is one.
    Now,
}

pub(super) fn holds_alone(created: DeltaRef<'_>) -> Result<bool, GraphError> {
    for entry in created.entries() {
        let (_, cell) = entry?;
        if cell.as_ref().is_some_and(columns::stands_alone) {
            return Ok(true);
        }
    }
    Ok(false)
}

impl<T: ReadTransaction> GraphTx<T> {
    fn changes_over(
        &self,
        group: u64,
        slot: usize,
        mut changes: Changes,
        values: Changes,
        direct: &mut Vec<(usize, Token<PropertyKey>, Option<PropertyValue>)>,
    ) -> Result<Changes, GraphError> {
        for (token, value) in values {
            let new = value.as_ref().map(Cell::of);
            let (holds, alone) = self.segment_cell((group, token), slot, |cell| {
                Ok((
                    columns::same_state(cell, new),
                    cell.as_ref().is_some_and(columns::stands_alone)
                        || new.as_ref().is_some_and(columns::stands_alone),
                ))
            })?;
            if holds || alone {
                if let Ok(index) = changes.binary_search_by_key(&token, |(held, _)| *held) {
                    changes.remove(index);
                }
                if !holds {
                    direct.push((slot, token, value));
                }
            } else {
                columns::put_change(&mut changes, token, value);
            }
        }
        Ok(changes)
    }

    fn write_direct(
        &self,
        group: u64,
        mut direct: Vec<(usize, Token<PropertyKey>, Option<PropertyValue>)>,
        writes: &mut Vec<ColumnWrite>,
    ) -> Result<(), GraphError> {
        direct.sort_by_key(|(slot, token, _)| (*token, *slot));
        let mut changes: SegmentChanges<'_> = Vec::new();
        for run in direct.chunk_by(|(left, held, _), (right, token, _)| {
            held == token && left / SEGMENT_SLOTS == right / SEGMENT_SLOTS
        }) {
            let Some((first, token, _)) = run.first() else {
                continue;
            };
            changes.clear();
            changes.extend(
                run.iter()
                    .map(|(slot, _, value)| (slot % SEGMENT_SLOTS, value.as_ref().map(Cell::of))),
            );
            self.rewrite_segment(group, *token, first / SEGMENT_SLOTS, &changes, writes)?;
        }
        Ok(())
    }

    /// What commit writes for the property columns of one group: a delta for each changed node
    /// that differs from the segments, with each value that stands alone in its part, or that
    /// replaces one, written straight to its segment instead, or, once the group's stored deltas
    /// and changed nodes together exceed `MAX_DELTAS`, the segments its deltas and changes
    /// touch, rewritten.
    pub(crate) fn column_writes(
        &self,
        group: u64,
        edit: ColumnsEdit,
    ) -> Result<(Vec<ColumnWrite>, (usize, u16)), GraphError> {
        let stored_dead = edit.stored_dead();
        let (stored, slots, heap, deleted) = edit.into_slots();
        let mark = match deleted {
            0 => Some(Some(stored_dead)),
            _ => self.erase_mark_after(group, stored_dead, deleted)?,
        };
        let dead = mark.flatten().unwrap_or(0);
        let erases = mark == Some(None);
        let folds = erases || stored + slots.len() > columns::MAX_DELTAS;
        let mut merged: Merged<'_> = Vec::with_capacity(slots.len());
        let mut kept = stored;
        let mut direct = Vec::new();
        for (slot, edit) in slots {
            let key = columns::delta_key(group, slot);
            let before = match edit.fresh || stored == 0 {
                true => None,
                false => self.transaction.get(Table::NodeColumns, &key)?,
            };
            let changes = match &before {
                Some(bytes) => {
                    kept = kept.checked_sub(1).ok_or(DELTA_UNCOUNTED)?;
                    let changes = delta_changes(&key, bytes)?;
                    SlotChanges::Owned(match folds {
                        true => overlaid(changes, edit.values),
                        false => {
                            self.changes_over(group, slot, changes, edit.values, &mut direct)?
                        }
                    })
                }
                None if edit.fresh => match edit.created(&heap) {
                    Some(created)
                        if edit.values.is_empty() && (folds || !holds_alone(created)?) =>
                    {
                        SlotChanges::Packed(created)
                    }
                    _ => {
                        let mut values = edit.into_changes(&heap)?;
                        values.retain(|(_, value)| value.is_some());
                        if !folds {
                            values.retain(|(token, value)| {
                                let alone = value
                                    .as_ref()
                                    .is_some_and(|value| columns::stands_alone(&Cell::of(value)));
                                if alone {
                                    direct.push((slot, *token, value.clone()));
                                }
                                !alone
                            });
                        }
                        SlotChanges::Owned(values)
                    }
                },
                None if folds => SlotChanges::Owned(edit.values),
                None => SlotChanges::Owned(self.changes_over(
                    group,
                    slot,
                    Changes::new(),
                    edit.values,
                    &mut direct,
                )?),
            };
            kept += usize::from(!changes.is_empty());
            merged.push((slot, (changes, before)));
        }
        let mut writes = Vec::new();
        if deleted > 0 && dead > 0 {
            writes.push(ColumnWrite::Put(
                columns::erase_key(group).to_vec(),
                columns::erase_mark(group, dead).to_vec(),
            ));
        }
        if folds {
            let erasing = match erases {
                true => Erasing::Now,
                false => Erasing::Kept,
            };
            writes.extend(self.fold(group, merged, erasing)?);
            return Ok((writes, (0, dead)));
        }
        for (slot, (changes, before)) in merged {
            let key = columns::delta_key(group, slot);
            if changes.is_empty() {
                if before.is_some() {
                    writes.push(ColumnWrite::Delete(key.to_vec()));
                }
                continue;
            }
            let bytes = match &changes {
                SlotChanges::Packed(created) => columns::encode_created_delta(&key, *created),
                SlotChanges::Owned(changes) => columns::encode_delta(
                    &key,
                    changes
                        .iter()
                        .map(|(token, value)| (*token, value.as_ref().map(Cell::of))),
                ),
            };
            if before.as_ref() != Some(&bytes) {
                writes.push(ColumnWrite::Put(key.to_vec(), bytes));
            }
        }
        self.write_direct(group, direct, &mut writes)?;
        Ok((writes, (kept, dead)))
    }

    fn erase_mark_after(
        &self,
        group: u64,
        stored_dead: u16,
        deleted: u16,
    ) -> Result<Option<Option<u16>>, GraphError> {
        let live = match self.meta.get(&group) {
            Some(edit) => edit.live(),
            None => {
                return Err(GraphError::Corrupt(
                    "a transaction deleted a node of a group whose node meta it did not change",
                ));
            }
        };
        if live == 0 {
            return Ok(None);
        }
        let dead = stored_dead.saturating_add(deleted);
        Ok(Some((u64::from(dead) <= live).then_some(dead)))
    }

    pub(super) fn fold(
        &self,
        group: u64,
        merged: Merged<'_>,
        erase: Erasing,
    ) -> Result<Vec<ColumnWrite>, GraphError> {
        let mut others: Vec<(usize, Vec<u8>, Vec<u8>)> = Vec::new();
        let mut stored = false;
        let mut marked = false;
        self.transaction.visit_prefix(
            Table::NodeColumns,
            &columns::deltas_prefix(group),
            |key, bytes| {
                let slot = match columns::parse_key(key)? {
                    ColumnKey::Delta { slot, .. } => slot,
                    ColumnKey::Erase { .. } => {
                        columns::parse_erase_mark(key, bytes)?;
                        marked = true;
                        return Ok(());
                    }
                    _ => {
                        return Err(GraphError::Corrupt(
                            "a property column segment lies among deltas",
                        ));
                    }
                };
                stored = true;
                if merged
                    .binary_search_by_key(&slot, |(held, _)| *held)
                    .is_err()
                {
                    others.push((slot, key.to_vec(), bytes.to_vec()));
                }
                Ok::<(), GraphError>(())
            },
        )?;
        let mut columns: Vec<(Token<PropertyKey>, SlotCells<'_>)> = Vec::new();
        let mut cells = Vec::new();
        let mut others = others.iter().peekable();
        let mut merged = merged.iter().peekable();
        loop {
            let slot = match (others.peek(), merged.peek()) {
                (Some((other, ..)), Some((changed, _))) if other < changed => others
                    .next()
                    .map(|(slot, key, bytes)| (*slot, Ok((key, bytes)))),
                (_, Some(_)) => merged
                    .next()
                    .map(|(slot, (changes, _))| (*slot, Err(changes))),
                (Some(_), None) => others
                    .next()
                    .map(|(slot, key, bytes)| (*slot, Ok((key, bytes)))),
                (None, None) => None,
            };
            let Some((slot, source)) = slot else {
                break;
            };
            cells.clear();
            match source {
                Ok((key, bytes)) => {
                    for entry in DeltaRef::parse(key, bytes)?.entries() {
                        cells.push(entry?);
                    }
                }
                Err(changes) => changes.push_cells(&mut cells)?,
            }
            for (token, cell) in cells.drain(..) {
                let index = match columns.binary_search_by_key(&token, |(held, _)| *held) {
                    Ok(index) => index,
                    Err(index) => {
                        columns.insert(index, (token, Vec::new()));
                        index
                    }
                };
                if let Some((_, column)) = columns.get_mut(index) {
                    column.push((slot, cell));
                }
            }
        }
        let mut writes = Vec::new();
        if erase == Erasing::Now || erase == Erasing::Marked && marked {
            self.erase_dead(group, &mut columns)?;
        }
        if erase != Erasing::Kept && marked {
            writes.push(ColumnWrite::Delete(columns::erase_key(group).to_vec()));
        }
        let mut changes: SegmentChanges<'_> = Vec::with_capacity(SEGMENT_SLOTS);
        for (token, column) in &columns {
            for run in column
                .chunk_by(|(left, _), (right, _)| left / SEGMENT_SLOTS == right / SEGMENT_SLOTS)
            {
                let Some((first, _)) = run.first() else {
                    continue;
                };
                changes.clear();
                changes.extend(run.iter().map(|(slot, cell)| (slot % SEGMENT_SLOTS, *cell)));
                self.rewrite_segment(group, *token, first / SEGMENT_SLOTS, &changes, &mut writes)?;
            }
        }
        if stored {
            writes.push(ColumnWrite::DeleteDeltas(group));
        }
        Ok(writes)
    }

    fn erase_dead(
        &self,
        group: u64,
        columns: &mut Vec<(Token<PropertyKey>, SlotCells<'_>)>,
    ) -> Result<(), GraphError> {
        let mut live = [false; meta::SLOTS];
        if let Some((found, nodes)) = self.node_group(group, None)?
            && found == group
        {
            for node in nodes {
                live[meta::locate(node).1] = true;
            }
        }
        for token in self.stored_keys(group)? {
            if let Err(index) = columns.binary_search_by_key(&token, |(held, _)| *held) {
                columns.insert(index, (token, Vec::new()));
            }
        }
        for (_, column) in columns.iter_mut() {
            column.retain(|(slot, _)| live[*slot]);
            column.extend(
                (0..meta::SLOTS)
                    .filter(|slot| !live[*slot])
                    .map(|slot| (slot, None)),
            );
            column.sort_by_key(|(slot, _)| *slot);
        }
        Ok(())
    }

    fn stored_part(&self, key: &[u8]) -> Result<Option<StoredPart>, GraphError> {
        let first = self
            .transaction
            .get_with(Table::NodeColumns, key, |bytes| {
                Ok::<_, GraphError>(match columns::chunks_of(bytes)? {
                    None => (1, bytes.to_vec()),
                    Some(count) => (count, bytes[columns::CHUNK_HEAD..].to_vec()),
                })
            })?;
        let Some((count, mut bytes)) = first else {
            return Ok(None);
        };
        let mut entries = vec![key.to_vec()];
        if count > 1 {
            self.transaction.visit_range(
                Table::NodeColumns,
                &columns::chunk_key(key, 1),
                &columns::chunk_key(key, count),
                |chunk, held| {
                    if chunk.len() != key.len() + 1
                        || usize::from(chunk[key.len()]) != entries.len()
                    {
                        return Err(STRAY_READ);
                    }
                    entries.push(chunk.to_vec());
                    bytes.extend_from_slice(held);
                    Ok(())
                },
            )?;
            if entries.len() != count {
                return Err(STRAY_READ);
            }
        }
        Ok(Some(StoredPart {
            key: key.to_vec(),
            length: bytes.len(),
            bytes: Some(bytes),
            entries,
            count,
        }))
    }

    fn holds_large_besides(
        &self,
        group: u64,
        token: Token<PropertyKey>,
        segment: usize,
        changed: &impl Fn(&[u8]) -> bool,
    ) -> Result<bool, GraphError> {
        let found = self.transaction.visit_prefix_peek(
            Table::NodeColumns,
            &columns::parts_prefix(group, token, segment),
            |key, peek| {
                let large = match peek {
                    Peek::Apart(length) => length > PART_BYTES,
                    Peek::Bytes(bytes) => {
                        bytes.len() > PART_BYTES || matches!(columns::chunks_of(bytes), Ok(Some(_)))
                    }
                };
                if large
                    && matches!(columns::parse_key(key), Ok(ColumnKey::Segment { .. }))
                    && !changed(key)
                {
                    return Err(Visit::Stop);
                }
                Ok(())
            },
        );
        match found {
            Ok(()) => Ok(false),
            Err(Visit::Stop) => Ok(true),
            Err(Visit::Failed(error)) => Err(error),
        }
    }

    fn stored_parts(
        &self,
        group: u64,
        token: Token<PropertyKey>,
        segment: usize,
        wanted: impl Fn(&[u8]) -> bool,
    ) -> Result<Vec<StoredPart>, GraphError> {
        let mut stored: Vec<StoredPart> = Vec::new();
        let mut owed = 0;
        self.transaction.visit_prefix_peek(
            Table::NodeColumns,
            &columns::parts_prefix(group, token, segment),
            |key, peek| {
                match columns::parse_key(key)? {
                    ColumnKey::Chunk { .. } => {
                        let part = stored.last_mut().filter(|_| owed > 0).ok_or(STRAY_READ)?;
                        if !key.starts_with(&part.key) || part.entries.len() + owed != part.count {
                            return Err(STRAY_READ);
                        }
                        owed -= 1;
                        part.entries.push(key.to_vec());
                        let Peek::Bytes(bytes) = peek else {
                            return Err(STRAY_READ);
                        };
                        part.length += bytes.len();
                        if let Some(held) = part.bytes.as_mut() {
                            held.extend_from_slice(bytes);
                        }
                    }
                    _ => {
                        if owed > 0 {
                            return Err(STRAY_READ);
                        }
                        let (count, length, bytes) = match peek {
                            Peek::Apart(length) => (1, length, None),
                            Peek::Bytes(bytes) => match columns::chunks_of(bytes)? {
                                None => (1, bytes.len(), wanted(key).then(|| bytes.to_vec())),
                                Some(count) => {
                                    let body = &bytes[columns::CHUNK_HEAD..];
                                    (count, body.len(), wanted(key).then(|| body.to_vec()))
                                }
                            },
                        };
                        owed = count - 1;
                        stored.push(StoredPart {
                            key: key.to_vec(),
                            length,
                            bytes,
                            entries: vec![key.to_vec()],
                            count,
                        });
                    }
                }
                Ok::<(), GraphError>(())
            },
        )?;
        if owed > 0 {
            return Err(STRAY_READ);
        }
        Ok(stored)
    }

    fn rewrite_segment(
        &self,
        group: u64,
        token: Token<PropertyKey>,
        segment: usize,
        changes: &SegmentChanges<'_>,
        writes: &mut Vec<ColumnWrite>,
    ) -> Result<(), GraphError> {
        let changed = |key: &[u8]| {
            let at = columns::part_of_key(key);
            changes.binary_search_by_key(&at, |(held, _)| *held).is_ok()
        };
        let first_key = columns::segment_key(group, token, segment, 0);
        let first = self
            .transaction
            .get_with(Table::NodeColumns, &first_key, |bytes| {
                Ok::<_, GraphError>(match columns::chunks_of(bytes)? {
                    None if SegmentRef::parse(&first_key, bytes)?.span() == SEGMENT_SLOTS => {
                        Some(bytes.to_vec())
                    }
                    _ => None,
                })
            })?;
        match first {
            None => return self.merge_segment(group, token, segment, changes, Vec::new(), writes),
            Some(Some(bytes)) => {
                let whole = StoredPart {
                    key: first_key.to_vec(),
                    length: bytes.len(),
                    bytes: Some(bytes),
                    entries: vec![first_key.to_vec()],
                    count: 1,
                };
                return self.merge_segment(group, token, segment, changes, vec![whole], writes);
            }
            Some(None) => {}
        }
        let mut alone = false;
        self.transaction.visit_range_peek(
            Table::NodeColumns,
            &first_key,
            &columns::chunk_key(&first_key, 0),
            |key, peek| {
                alone = match peek {
                    Peek::Apart(length) if length > PART_BYTES => true,
                    Peek::Apart(_) => self
                        .with_part(key, |bytes| Ok(SegmentRef::parse(key, bytes)?.span() == 1))?
                        .unwrap_or(false),
                    Peek::Bytes(bytes) => match columns::chunks_of(bytes)? {
                        Some(_) => true,
                        None => SegmentRef::parse(key, bytes)?.span() == 1,
                    },
                };
                Ok::<(), GraphError>(())
            },
        )?;
        if alone
            && (changes
                .iter()
                .any(|(_, cell)| cell.as_ref().is_some_and(columns::stands_alone))
                || self.holds_large_besides(group, token, segment, &changed)?)
        {
            for (at, cell) in changes {
                let key = columns::segment_key(group, token, segment, *at);
                let held = self.stored_part(&key)?;
                let held = held.as_ref();
                let bytes = match cell {
                    Some(cell) => columns::encode_part(&key, 1, &[(*at, *cell)])?,
                    None if *at == 0 => columns::encode_part(&key, 1, &[])?,
                    None => {
                        if let Some(part) = held {
                            part.delete(writes);
                        }
                        continue;
                    }
                };
                put_part(writes, held, &key, bytes);
            }
            return Ok(());
        }
        let mut stored =
            self.stored_parts(group, token, segment, |key| !(alone && changed(key)))?;
        for part in &mut stored {
            if part.bytes.is_none() && !(alone && changed(&part.key)) {
                part.bytes = Some(
                    self.with_part(&part.key, |bytes| Ok(bytes.to_vec()))?
                        .ok_or(GraphError::Corrupt("a property column part vanished"))?,
                );
            }
        }
        if alone {
            for part in &mut stored {
                if changed(&part.key) {
                    part.bytes = None;
                }
            }
        }
        self.merge_segment(group, token, segment, changes, stored, writes)
    }

    fn merge_segment(
        &self,
        group: u64,
        token: Token<PropertyKey>,
        segment: usize,
        changes: &SegmentChanges<'_>,
        stored: Vec<StoredPart>,
        writes: &mut Vec<ColumnWrite>,
    ) -> Result<(), GraphError> {
        let mut cells = Vec::new();
        for part in &stored {
            if let Some(bytes) = &part.bytes {
                for cell in SegmentRef::parse(&part.key, bytes)?.cells() {
                    cells.push(cell?);
                }
            }
        }
        let parts = columns::encode_segment(
            group,
            token,
            segment,
            &columns::merged(cells.into_iter().map(Ok), changes)?,
        )?;
        for part in &stored {
            if !parts.iter().any(|(key, _)| **key == *part.key) {
                part.delete(writes);
            }
        }
        for (key, bytes) in parts {
            let held = stored.iter().find(|part| *part.key == *key);
            put_part(writes, held, &key, bytes);
        }
        Ok(())
    }
}
