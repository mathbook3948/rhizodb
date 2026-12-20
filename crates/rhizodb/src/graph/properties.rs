use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use crate::storage::ReadTransaction;
use crate::storage::StorageError;
use crate::storage::Table;
use crate::storage::WriteTransaction;
use crate::value::PropertyValue;
use crate::value::ValueKinds;

use super::CheckedPart;
use super::GraphError;
use super::GraphTx;
use super::LabelReader;
use super::NodeId;
use super::PartId;
use super::Properties;
use super::columns;
use super::columns::Cell;
use super::columns::Chunks;
use super::columns::Column;
use super::columns::ColumnId;
use super::columns::ColumnKey;
use super::columns::ColumnReader;
use super::columns::ColumnsEdit;
use super::columns::Delta;
use super::columns::Deltas;
use super::columns::IndexedColumn;
use super::columns::Probes;
use super::columns::Quick;
use super::columns::SEGMENT_SLOTS;
use super::columns::Segment;
use super::columns::SegmentRef;
use super::ids::PropertyKey;
use super::ids::Token;
use super::lock;
use super::meta;
use super::upgrade::UpgradeBudget;
use fold::Erasing;

mod deltas;
mod fold;

enum Visit {
    Stop,
    Failed(GraphError),
}

impl From<StorageError> for Visit {
    fn from(error: StorageError) -> Self {
        Visit::Failed(error.into())
    }
}

impl From<GraphError> for Visit {
    fn from(error: GraphError) -> Self {
        Visit::Failed(error)
    }
}

/// A write to the column table.
#[derive(Debug)]
pub(crate) enum ColumnWrite {
    /// Stores the value under the key.
    Put(Vec<u8>, Vec<u8>),
    /// Deletes the key.
    Delete(Vec<u8>),
    /// Deletes every delta of the group.
    DeleteDeltas(u64),
}

impl ColumnWrite {
    fn key(&self) -> Option<&[u8]> {
        match self {
            ColumnWrite::Put(key, _) | ColumnWrite::Delete(key) => Some(key),
            ColumnWrite::DeleteDeltas(_) => None,
        }
    }
}

fn state<R>(
    delta: &Delta,
    token: Token<PropertyKey>,
    read: impl Fn(Cell<'_>) -> Result<R, GraphError>,
) -> Result<Option<Option<R>>, GraphError> {
    delta
        .get(token)?
        .map(|cell| cell.map(read).transpose())
        .transpose()
}

/// Some columns of one row group read whole, which give the value of each as a transaction sees
/// it, in place.
#[derive(Debug)]
pub(crate) struct ScanGroup<'t> {
    edit: Option<&'t ColumnsEdit>,
    deltas: Deltas,
    columns: Vec<Option<(Token<PropertyKey>, IndexedColumn)>>,
}

impl ScanGroup<'_> {
    /// The value of column `column` of the live node `node` where it is absent or a stored
    /// integer, read without decoding.
    pub(crate) fn quick(&self, node: NodeId, column: usize) -> Quick {
        if self.edit.is_some() || !self.deltas.is_empty() {
            return Quick::Unknown;
        }
        match self.columns.get(column) {
            Some(Some((_, stored))) => stored.quick(meta::locate(node).1),
            _ => Quick::Absent,
        }
    }

    /// The value of column `column` of the live node `node`, which the group must hold.
    pub(crate) fn cell(&self, node: NodeId, column: usize) -> Result<Option<Cell<'_>>, GraphError> {
        let Some(Some((token, stored))) = self.columns.get(column) else {
            return Ok(None);
        };
        let (_, slot) = meta::locate(node);
        if let Some(edit) = self.edit
            && let Some(cell) = edit.current_cell(slot, *token)?
        {
            return Ok(cell);
        }
        if let Some(delta) = columns::find_delta(&self.deltas, slot)
            && let Some(cell) = delta.view().get(*token)?
        {
            return Ok(cell);
        }
        stored.cell_at(slot)
    }
}

impl<T: ReadTransaction> GraphTx<T> {
    fn load_column(&self, (group, token): ColumnId) -> Result<Column, GraphError> {
        self.load_segments((group, token), 0, columns::SEGMENTS)
    }

    fn load_segments(
        &self,
        (group, token): ColumnId,
        from: usize,
        to: usize,
    ) -> Result<Column, GraphError> {
        let mut column = Column::new();
        let mut chunks = Chunks::default();
        self.transaction.visit_range(
            Table::NodeColumns,
            &columns::segment_key(group, token, from, 0),
            &columns::segment_key(group, token, to, 0),
            |key, value| {
                let (segment, chunk) = match columns::parse_key(key)? {
                    ColumnKey::Segment { segment, .. } => (segment, None),
                    ColumnKey::Chunk { segment, chunk, .. } => (segment, Some(chunk)),
                    ColumnKey::Delta { .. } | ColumnKey::Erase { .. } => {
                        return Err(GraphError::Corrupt(
                            "a property column delta lies among segments",
                        ));
                    }
                };
                if let Some(whole) = chunks.take_parsed(chunk, key, value)? {
                    column.insert(segment, Segment::load(whole.key(), whole.bytes())?);
                }
                Ok::<(), GraphError>(())
            },
        )?;
        chunks.finish()?;
        Ok(column)
    }

    fn segment_cell<R>(
        &self,
        (group, token): ColumnId,
        slot: usize,
        read: impl Fn(Option<Cell<'_>>) -> Result<R, GraphError>,
    ) -> Result<R, GraphError> {
        let segment = slot / SEGMENT_SLOTS;
        let at = slot % SEGMENT_SLOTS;
        let first = self.with_segment_part((group, token, segment, 0), |part| {
            Ok::<_, GraphError>(match part.part_of(at) {
                0 => Ok(read(part.cell_at(at)?)?),
                other => Err(other),
            })
        })?;
        let part = match first {
            None => return read(None),
            Some(Ok(done)) => return Ok(done),
            Some(Err(part)) => part,
        };
        match self.with_segment_part((group, token, segment, part), |part| {
            read(part.cell_at(at)?)
        })? {
            Some(done) => Ok(done),
            None => read(None),
        }
    }

    fn with_segment_part<R>(
        &self,
        id: PartId,
        read: impl FnOnce(SegmentRef<'_>) -> Result<R, GraphError>,
    ) -> Result<Option<R>, GraphError> {
        let (group, token, segment, part) = id;
        let key = columns::segment_key(group, token, segment, part);
        let Some((at, states)) = self.committed_groups() else {
            return self.with_part(&key, |bytes| read(SegmentRef::parse(&key, bytes)?));
        };
        let shared = states
            .try_lock()
            .ok()
            .and_then(|mut states| states.part_at(id, at));
        let bytes = match shared {
            Some(bytes) => bytes,
            None => {
                #[cfg(test)]
                super::tests::note(super::tests::Read::PartLoad);
                let checked: CheckedPart = self.with_part(&key, |bytes| {
                    SegmentRef::parse(&key, bytes)?;
                    Ok::<_, GraphError>(Arc::from(bytes))
                })?;
                if let Ok(mut states) = states.try_lock() {
                    states.learn_part(id, at, &checked);
                }
                checked
            }
        };
        bytes
            .map(|bytes| read(SegmentRef::trusted(&key, &bytes)?))
            .transpose()
    }

    fn with_part<R>(
        &self,
        key: &[u8],
        read: impl FnOnce(&[u8]) -> Result<R, GraphError>,
    ) -> Result<Option<R>, GraphError> {
        let mut read = Some(read);
        let first = self
            .transaction
            .get_with(Table::NodeColumns, key, |bytes| {
                Ok::<_, GraphError>(match columns::chunks_of(bytes)? {
                    None => Ok(read.take().ok_or(STRAY_READ)?(bytes)?),
                    Some(_) => Err(bytes.to_vec()),
                })
            })?;
        let first = match first {
            None => return Ok(None),
            Some(Ok(done)) => return Ok(Some(done)),
            Some(Err(first)) => first,
        };
        let mut chunks = Chunks::default();
        chunks.take(key, &first)?;
        let mut whole = None;
        self.transaction.visit_range(
            Table::NodeColumns,
            &columns::chunk_key(key, 1),
            &columns::chunk_key(key, u8::MAX.into()),
            |chunk, bytes| {
                if let Some(part) = chunks.take(chunk, bytes)? {
                    whole = Some(part.bytes().to_vec());
                }
                Ok::<(), GraphError>(())
            },
        )?;
        chunks.finish()?;
        let whole = whole.ok_or(STRAY_READ)?;
        Ok(Some(read.take().ok_or(STRAY_READ)?(&whole)?))
    }

    fn segment_value<R>(
        &self,
        reader: &mut ColumnReader,
        id: ColumnId,
        slot: usize,
        read: impl Fn(Cell<'_>) -> Result<R, GraphError>,
    ) -> Result<Option<R>, GraphError> {
        self.segment_read(reader, id, slot, |cell| cell.map(&read).transpose())
    }

    fn segment_read<R>(
        &self,
        reader: &mut ColumnReader,
        id: ColumnId,
        slot: usize,
        read: impl Fn(Option<Cell<'_>>) -> Result<R, GraphError>,
    ) -> Result<R, GraphError> {
        if let Some(column) = reader.columns.get(&id) {
            return read(column.cell_at(slot)?);
        }
        let probes = match reader.probes.get(&id) {
            Some(probes) => probes,
            None => reader.probes.insert(id, Probes::Read(0)),
        };
        match probes {
            Probes::Read(reads) if *reads < columns::PROBES => {
                *reads += 1;
                return self.segment_cell(id, slot, read);
            }
            Probes::Read(_) => {}
            Probes::Loaded => return self.segment_cell(id, slot, read),
        }
        let column = self.load_column(id)?;
        *probes = Probes::Loaded;
        #[cfg(test)]
        {
            reader.loads += 1;
        }
        let value = column.cell_at(slot).and_then(read);
        reader.columns.insert(id, column);
        value
    }

    fn stored_value<R>(
        &self,
        reader: &mut ColumnReader,
        (group, token): ColumnId,
        slot: usize,
        read: impl Fn(Cell<'_>) -> Result<R, GraphError>,
    ) -> Result<Option<R>, GraphError> {
        if let Some(delta) = self.stored_delta(reader, group, slot)?
            && let Some(value) = state(delta, token, &read)?
        {
            return Ok(value);
        }
        self.segment_value(reader, (group, token), slot, read)
    }

    /// The value of the property `token` of the node in `slot` of `group` as the transaction
    /// sees it. A slot without a live node holds no value.
    pub(crate) fn column_value(
        &self,
        reader: &mut ColumnReader,
        group: u64,
        slot: usize,
        token: Token<PropertyKey>,
    ) -> Result<Option<PropertyValue>, GraphError> {
        self.column_read(reader, group, slot, token, |cell| cell.to_value())
    }

    fn column_read<R>(
        &self,
        reader: &mut ColumnReader,
        group: u64,
        slot: usize,
        token: Token<PropertyKey>,
        read: impl Fn(Cell<'_>) -> Result<R, GraphError>,
    ) -> Result<Option<R>, GraphError> {
        if let Some(edit) = self.columns.get(&group)
            && let Some(cell) = edit.current_cell(slot, token)?
        {
            return cell.map(read).transpose();
        }
        self.stored_value(reader, (group, token), slot, read)
    }

    /// Reads the columns `tokens` of the row group that holds `node` whole, for a scan of its
    /// nodes.
    pub(crate) fn scan_group(
        &self,
        node: NodeId,
        tokens: &[Option<Token<PropertyKey>>],
    ) -> Result<ScanGroup<'_>, GraphError> {
        let (group, _) = meta::locate(node);
        self.scan_slots(group, 0, meta::SLOTS, tokens)
    }

    /// Reads the columns `tokens` of the nodes from `first` to `last`, both in one row group,
    /// for a scan of those nodes: only the segments and deltas of their slots, so a scan of part
    /// of a group reads no more of it than that part.
    pub(crate) fn scan_nodes(
        &self,
        first: NodeId,
        last: NodeId,
        tokens: &[Option<Token<PropertyKey>>],
    ) -> Result<ScanGroup<'_>, GraphError> {
        let (group, from) = meta::locate(first);
        let (_, to) = meta::locate(last);
        self.scan_slots(group, from, to + 1, tokens)
    }

    fn scan_slots(
        &self,
        group: u64,
        from: usize,
        to: usize,
        tokens: &[Option<Token<PropertyKey>>],
    ) -> Result<ScanGroup<'_>, GraphError> {
        let segments = (
            from / columns::SEGMENT_SLOTS,
            to.div_ceil(columns::SEGMENT_SLOTS),
        );
        let columns = tokens
            .iter()
            .map(|token| {
                token
                    .map(|token| {
                        let column = self.load_segments((group, token), segments.0, segments.1)?;
                        Ok((token, IndexedColumn::new(column)))
                    })
                    .transpose()
            })
            .collect::<Result<_, GraphError>>()?;
        Ok(ScanGroup {
            edit: self.columns.get(&group),
            deltas: self.load_slot_deltas(group, from, to)?,
            columns,
        })
    }

    fn stored_keys(&self, group: u64) -> Result<Vec<Token<PropertyKey>>, GraphError> {
        let mut keys: Vec<Token<PropertyKey>> = Vec::new();
        let end = columns::segments_end(group);
        let mut next = Some(Token::<PropertyKey>::new(0));
        while let Some(from) = next.take() {
            let visited = self.transaction.visit_range(
                Table::NodeColumns,
                &columns::segment_key(group, from, 0, 0),
                &end,
                |key, _| match columns::parse_key(key)? {
                    ColumnKey::Segment { token, .. } | ColumnKey::Chunk { token, .. }
                        if token.id() < from.id() =>
                    {
                        Err(Visit::Failed(GraphError::Corrupt(
                            "a property column segment lies before the key its scan began at",
                        )))
                    }
                    ColumnKey::Segment { token, .. } | ColumnKey::Chunk { token, .. } => {
                        keys.push(token);
                        next = token.id().checked_add(1).map(Token::new);
                        Err(Visit::Stop)
                    }
                    ColumnKey::Delta { .. } | ColumnKey::Erase { .. } => Err(Visit::Failed(
                        GraphError::Corrupt("a property column delta lies among segments"),
                    )),
                },
            );
            if let Err(Visit::Failed(error)) = visited {
                return Err(error);
            }
        }
        Ok(keys)
    }

    fn node_keys(
        &self,
        reader: &mut ColumnReader,
        group: u64,
        slot: usize,
    ) -> Result<BTreeSet<Token<PropertyKey>>, GraphError> {
        let stored = match reader.keys.get(&group) {
            Some(stored) => stored,
            None => {
                let stored = self.stored_keys(group)?;
                reader.keys.insert(group, stored)
            }
        };
        let mut keys: BTreeSet<Token<PropertyKey>> = stored.iter().copied().collect();
        if let Some(delta) = self.stored_delta(reader, group, slot)? {
            for token in delta.view().tokens() {
                keys.insert(token?);
            }
        }
        if let Some(edit) = self.columns.get(&group) {
            keys.extend(edit.tokens(slot)?);
        }
        Ok(keys)
    }

    /// Every property of the node with ID `id`, which must be live.
    pub(crate) fn live_node_properties(
        &self,
        reader: &mut ColumnReader,
        id: NodeId,
    ) -> Result<Properties, GraphError> {
        let (group, slot) = meta::locate(id);
        let (mut edited, fresh) = match self.columns.get(&group) {
            Some(edit) => edit.current_all(slot)?,
            None => (BTreeMap::new(), false),
        };
        let mut stored = BTreeMap::new();
        if !fresh && let Some(delta) = self.stored_delta(reader, group, slot)? {
            for entry in delta.view().entries() {
                let (token, cell) = entry?;
                stored.insert(token, cell.map(Cell::to_value).transpose()?);
            }
        }
        let mut properties = Properties::new();
        for token in self.node_keys(reader, group, slot)? {
            let value = if let Some(value) = edited.remove(&token) {
                value
            } else if fresh {
                None
            } else if let Some(value) = stored.remove(&token) {
                value
            } else {
                self.segment_value(reader, (group, token), slot, |cell| cell.to_value())?
            };
            if let Some(value) = value {
                properties.insert(token, value);
            }
        }
        Ok(properties)
    }

    /// The keys of every property of the node with ID `id`, ascending, decoding none of the
    /// values. `None` means there is no such node.
    pub(crate) fn node_property_keys(
        &self,
        labels: &mut LabelReader,
        reader: &mut ColumnReader,
        id: NodeId,
    ) -> Result<Option<Vec<Token<PropertyKey>>>, GraphError> {
        if self.with_labels(labels, id, |_| ())?.is_none() {
            return Ok(None);
        }
        let (group, slot) = meta::locate(id);
        let edit = self.columns.get(&group);
        let mut keys = Vec::new();
        for token in self.node_keys(reader, group, slot)? {
            let held = if let Some(cell) = edit
                .map(|edit| edit.current_cell(slot, token))
                .transpose()?
                .flatten()
            {
                cell.is_some()
            } else if let Some(cell) = self
                .stored_delta(reader, group, slot)?
                .map(|delta| delta.get(token))
                .transpose()?
                .flatten()
            {
                cell.is_some()
            } else {
                self.segment_read(reader, (group, token), slot, |cell| Ok(cell.is_some()))?
            };
            if held {
                keys.push(token);
            }
        }
        Ok(Some(keys))
    }

    /// One property of the node with ID `id`. The outer `None` means there is no such node. A
    /// `key` of `None` names a property no node holds.
    /// The value is handed to `read` in place.
    /// A node deleted before this transaction may keep its values in storage only in a group
    /// with an erase mark, so a value found there is returned only once node meta says the node
    /// is live.
    pub(crate) fn node_property<R>(
        &self,
        labels: &mut LabelReader,
        columns: &mut ColumnReader,
        id: NodeId,
        key: Option<Token<PropertyKey>>,
        read: impl Fn(Cell<'_>) -> Result<R, GraphError>,
    ) -> Result<Option<Option<R>>, GraphError> {
        if let Some(key) = key {
            let (group, slot) = meta::locate(id);
            if let Some(edit) = self.columns.get(&group)
                && let Some(cell) = edit.current_cell(slot, key)?
            {
                if let Some(cell) = cell {
                    return Ok(Some(Some(read(cell)?)));
                }
            } else {
                let (delta, checks) = self.marked_delta(columns, group, slot)?;
                let value = if let Some(delta) = delta
                    && let Some(value) = state(delta, key, &read)?
                {
                    value
                } else {
                    self.segment_value(columns, (group, key), slot, read)?
                };
                if let Some(value) = value {
                    if !checks || !self.erase_marked(columns, group)? {
                        return Ok(Some(Some(value)));
                    }
                    return Ok(self.with_labels(labels, id, |_| ())?.map(|()| Some(value)));
                }
            }
        }
        Ok(self.with_labels(labels, id, |_| ())?.map(|()| None))
    }

    /// Every property of the node with ID `id`, or `None` when there is no such node.
    pub(crate) fn node_properties(
        &self,
        labels: &mut LabelReader,
        columns: &mut ColumnReader,
        id: NodeId,
    ) -> Result<Option<Properties>, GraphError> {
        if self.with_labels(labels, id, |_| ())?.is_none() {
            return Ok(None);
        }
        self.live_node_properties(columns, id).map(Some)
    }
}

const STRAY_READ: GraphError = GraphError::Corrupt("a property column part is short of its chunks");

impl<T: WriteTransaction> GraphTx<T> {
    /// Folds every delta of each row group, from the delta key `cursor` on, whose deltas
    /// `folding` picks into its segments, as many groups as `budget` allows, and gives the key to
    /// go on from.
    pub(crate) fn fold_deltas_from(
        &mut self,
        cursor: Option<&[u8]>,
        budget: &mut UpgradeBudget,
        folding: Folding,
    ) -> Result<Option<Vec<u8>>, GraphError> {
        let (groups, next) = self.delta_groups(cursor, budget, folding)?;
        for group in groups {
            self.fold_group_columns(group)?;
        }
        Ok(next)
    }

    fn fold_group_columns(&mut self, group: u64) -> Result<(), GraphError> {
        if self.columns.contains_key(&group) {
            return Err(GraphError::Corrupt(
                "a fold of a group's deltas met changes of its own transaction",
            ));
        }
        for write in self.fold(group, Vec::new(), Erasing::Marked)? {
            match write {
                ColumnWrite::Put(key, value) => {
                    self.transaction.put(Table::NodeColumns, &key, &value)?;
                }
                ColumnWrite::Delete(key) => self.transaction.delete(Table::NodeColumns, &key)?,
                ColumnWrite::DeleteDeltas(group) => {
                    let (start, end) = columns::deltas_range(group);
                    self.transaction
                        .delete_range(Table::NodeColumns, &start, &end)?;
                }
            }
        }
        self.own_column_deltas.insert(group, (0, 0));
        Ok(())
    }

    fn columns_edit(&mut self, group: u64) -> Result<&mut ColumnsEdit, GraphError> {
        if !self.columns.contains_key(&group) {
            let cached = self
                .committed
                .as_ref()
                .and_then(|states| lock(states).newest(group));
            let (deltas, dead) = match cached {
                Some(state) => state,
                None => self.count_deltas(group)?,
            };
            self.columns.insert(group, ColumnsEdit::load(deltas, dead));
        }
        self.columns
            .get_mut(&group)
            .ok_or(GraphError::Corrupt("a property column edit vanished"))
    }

    fn count_deltas(&self, group: u64) -> Result<(usize, u16), GraphError> {
        let mut deltas = 0;
        let mut dead = 0;
        self.transaction.visit_prefix(
            Table::NodeColumns,
            &columns::deltas_prefix(group),
            |key, value| {
                match columns::parse_key(key)? {
                    ColumnKey::Delta { .. } => deltas += 1,
                    ColumnKey::Erase { .. } => dead = columns::parse_erase_mark(key, value)?,
                    _ => {
                        return Err(GraphError::Corrupt(
                            "a property column segment lies among deltas",
                        ));
                    }
                }
                Ok::<(), GraphError>(())
            },
        )?;
        Ok((deltas, dead))
    }

    /// Sets the value of the property `token` of the node in `slot` of `group`, or removes it
    /// with `None`.
    pub(crate) fn set_column_value(
        &mut self,
        (group, token): ColumnId,
        slot: usize,
        value: Option<PropertyValue>,
    ) -> Result<(), GraphError> {
        if let Some(value) = &value {
            self.note_kinds(value.kinds())?;
        }
        self.columns_edit(group)?.set(slot, token, value);
        Ok(())
    }

    /// Records that the transaction deleted the node in `slot` of `group`.
    pub(crate) fn delete_column_node(&mut self, group: u64, slot: usize) -> Result<(), GraphError> {
        self.columns_edit(group)?.delete(slot);
        Ok(())
    }

    /// Records that the transaction created the node in `slot` of `group` with `values`,
    /// ascending by key, so the slot holds no stored value.
    pub(crate) fn create_column_node(
        &mut self,
        group: u64,
        slot: usize,
        values: impl IntoIterator<Item = (Token<PropertyKey>, PropertyValue)>,
    ) -> Result<(), GraphError> {
        let mut kinds = ValueKinds::NONE;
        let values = values
            .into_iter()
            .inspect(|(_, value)| kinds = kinds.union(value.kinds()));
        self.columns_edit(group)?.create(slot, values)?;
        self.note_kinds(kinds)
    }

    /// Reads through the write transaction's own reader, which keeps the stored columns it
    /// read for the rest of the transaction.
    pub(crate) fn with_reader<R>(
        &mut self,
        read: impl FnOnce(&Self, &mut ColumnReader) -> Result<R, GraphError>,
    ) -> Result<R, GraphError> {
        let mut reader = std::mem::take(&mut self.reader);
        let result = read(self, &mut reader);
        self.reader = reader;
        result
    }

    /// Deletes every property column entry of `group`, its segments and its deltas, once the
    /// group holds no node, so a group that loses its last node leaves nothing in the columns.
    /// Only [`GraphTx::commit`] calls it, after [`GraphTx::flush_columns`].
    pub(crate) fn drop_group_columns(&mut self, group: u64) -> Result<(), GraphError> {
        self.expect_commit();
        self.transaction.delete_range(
            Table::NodeColumns,
            &columns::segments_start(group),
            &columns::segments_end(group),
        )?;
        let (start, end) = columns::deltas_range(group);
        self.transaction
            .delete_range(Table::NodeColumns, &start, &end)?;
        self.transaction
            .delete(Table::NodeColumns, &columns::erase_key(group))?;
        self.own_column_deltas.insert(group, (0, 0));
        Ok(())
    }

    /// Writes the property columns this transaction changed into storage. Only
    /// [`GraphTx::commit`] calls it, as [`GraphTx::expect_commit`] checks.
    pub(crate) fn flush_columns(&mut self) -> Result<(), GraphError> {
        self.expect_commit();
        let mut all = Vec::new();
        for (group, edit) in std::mem::take(&mut self.columns) {
            let (writes, deltas) = self.column_writes(group, edit)?;
            self.own_column_deltas.insert(group, deltas);
            all.extend(writes);
        }
        all.sort_by(|left, right| left.key().cmp(&right.key()));
        for write in all {
            match write {
                ColumnWrite::Put(key, value) => {
                    self.transaction.put(Table::NodeColumns, &key, &value)?;
                }
                ColumnWrite::Delete(key) => self.transaction.delete(Table::NodeColumns, &key)?,
                ColumnWrite::DeleteDeltas(group) => {
                    let (start, end) = columns::deltas_range(group);
                    self.transaction
                        .delete_range(Table::NodeColumns, &start, &end)?;
                }
            }
        }
        Ok(())
    }
}

/// Which row groups a fold of deltas rewrites.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Folding {
    /// The groups whose deltas hold a value too large to share a part, so no read of their deltas
    /// loads such a value.
    Large,
    /// Every group that keeps a delta, so no segment keeps a value that a delta replaced or
    /// removed.
    Every,
}
