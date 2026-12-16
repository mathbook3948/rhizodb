use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use crate::storage::Peek;
use crate::storage::ReadTransaction;
use crate::storage::StorageError;
use crate::storage::Table;
use crate::storage::WriteTransaction;
use crate::value::PropertyValue;

use super::CheckedPart;
use super::GraphError;
use super::GraphTx;
use super::LabelReader;
use super::NodeId;
use super::PartId;
use super::Properties;
use super::columns;
use super::columns::CachedDeltas;
use super::columns::Cell;
use super::columns::Changes;
use super::columns::Chunks;
use super::columns::Column;
use super::columns::ColumnId;
use super::columns::ColumnKey;
use super::columns::ColumnReader;
use super::columns::ColumnsEdit;
use super::columns::Delta;
use super::columns::DeltaRef;
use super::columns::Deltas;
use super::columns::IndexedColumn;
use super::columns::Mark;
use super::columns::PART_BYTES;
use super::columns::Probes;
use super::columns::Quick;
use super::columns::SEGMENT_SLOTS;
use super::columns::Segment;
use super::columns::SegmentRef;
use super::ids::PropertyKey;
use super::ids::Token;
use super::lock;
use super::meta;
use super::upgrade;
use super::upgrade::UpgradeBudget;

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

const DELTA_UNCOUNTED: GraphError =
    GraphError::Corrupt("a property column delta is missing from the count of its group");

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

fn delta_changes(key: &[u8], bytes: &[u8]) -> Result<Changes, GraphError> {
    DeltaRef::parse(key, bytes)?
        .entries()
        .map(|entry| {
            let (token, cell) = entry?;
            Ok((token, cell.map(Cell::to_value).transpose()?))
        })
        .collect()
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
    /// The row groups, from the delta key `cursor` on, whose deltas `folding` picks, as many as
    /// `budget` allows by the bytes of their deltas, and the key to go on from when it stopped
    /// early. A group whose deltas hold a value too large to share a part is found by the length
    /// or the bytes the store holds at hand for each delta, never by reading a value stored apart.
    pub(crate) fn delta_groups(
        &self,
        cursor: Option<&[u8]>,
        budget: &mut UpgradeBudget,
        folding: Folding,
    ) -> Result<(Vec<u64>, Option<Vec<u8>>), GraphError> {
        let (start, end) = columns::all_deltas_range();
        let mut groups: Vec<u64> = Vec::new();
        let mut next = None;
        let complete = upgrade::finished(self.transaction.visit_range_peek(
            Table::NodeColumns,
            cursor.unwrap_or(&start),
            &end,
            |key, peek| {
                let (group, erase) = match columns::parse_key(key)? {
                    ColumnKey::Delta { group, .. } => (group, false),
                    ColumnKey::Erase { group } => (group, true),
                    _ => {
                        return Err(GraphError::Corrupt(
                            "a property column segment lies among deltas",
                        )
                        .into());
                    }
                };
                let length = match peek {
                    Peek::Apart(length) => length,
                    Peek::Bytes(bytes) => bytes.len(),
                };
                if groups.last() == Some(&group) {
                    budget.spend(length);
                    return Ok(());
                }
                let picked = match peek {
                    _ if folding == Folding::Every => true,
                    _ if erase => false,
                    Peek::Apart(length) if length <= PART_BYTES => false,
                    Peek::Apart(_) => match self.transaction.get(Table::NodeColumns, key) {
                        Ok(Some(bytes)) => holds_alone(DeltaRef::parse(key, &bytes)?)?,
                        Ok(None) => {
                            return Err(
                                GraphError::Corrupt("a delta vanished as it was read").into()
                            );
                        }
                        Err(error) => return Err(GraphError::from(error).into()),
                    },
                    Peek::Bytes(bytes) => holds_alone(DeltaRef::parse(key, bytes)?)?,
                };
                if picked {
                    if budget.full() {
                        next = Some(columns::delta_key(group, 0).to_vec());
                        return Err(upgrade::Scan::Full);
                    }
                    budget.spend(length);
                    groups.push(group);
                }
                Ok(())
            },
        ))?;
        Ok((groups, if complete { None } else { next }))
    }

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

    fn load_deltas(&self, group: u64) -> Result<(Deltas, u16), GraphError> {
        let mut deltas = Deltas::new();
        let mut dead = 0;
        self.transaction.visit_prefix(
            Table::NodeColumns,
            &columns::deltas_prefix(group),
            |key, value| {
                match columns::parse_key(key)? {
                    ColumnKey::Delta { slot, .. } => deltas.push((slot, Delta::load(key, value)?)),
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

    fn load_slot_deltas(&self, group: u64, from: usize, to: usize) -> Result<Deltas, GraphError> {
        let mut deltas = Deltas::new();
        self.transaction.visit_range(
            Table::NodeColumns,
            &columns::delta_key(group, from),
            &columns::delta_key(group, to),
            |key, value| {
                let ColumnKey::Delta { slot, .. } = columns::parse_key(key)? else {
                    return Err(GraphError::Corrupt(
                        "a property column segment lies among deltas",
                    ));
                };
                deltas.push((slot, Delta::load(key, value)?));
                Ok::<(), GraphError>(())
            },
        )?;
        Ok(deltas)
    }

    fn probe_delta(&self, group: u64, slot: usize) -> Result<Option<Delta>, GraphError> {
        let key = columns::delta_key(group, slot);
        self.transaction
            .get_with(Table::NodeColumns, &key, |bytes| Delta::load(&key, bytes))
    }

    pub(crate) fn committed_groups(&self) -> Option<(u64, &super::SharedGroupStates)> {
        if !T::SEES_ONLY_COMMITTED {
            return None;
        }
        Some((self.transaction.position()?, self.committed.as_deref()?))
    }

    fn learned_deltas(&self, group: u64) -> Result<CachedDeltas, GraphError> {
        let (deltas, dead) = self.load_deltas(group)?;
        if let Some((at, states)) = self.committed_groups()
            && let Ok(mut states) = states.try_lock()
        {
            states.learn(group, at, deltas.len(), dead);
        }
        Ok(CachedDeltas::Loaded {
            deltas,
            mark: Mark::of(dead),
        })
    }

    fn stored_delta<'r>(
        &self,
        reader: &'r mut ColumnReader,
        group: u64,
        slot: usize,
    ) -> Result<Option<&'r Delta>, GraphError> {
        Ok(self.marked_delta(reader, group, slot)?.0)
    }

    fn marked_delta<'r>(
        &self,
        reader: &'r mut ColumnReader,
        group: u64,
        slot: usize,
    ) -> Result<(Option<&'r Delta>, bool), GraphError> {
        let read = match reader.deltas.get(&group) {
            Some(CachedDeltas::Probed { slot: probed, .. }) if usize::from(*probed) != slot => {
                Some(self.learned_deltas(group)?)
            }
            Some(_) => None,
            None => match self.committed_groups() {
                Some((at, states)) => {
                    let known = states
                        .try_lock()
                        .ok()
                        .and_then(|states| states.at(group, at));
                    match known {
                        Some((0, dead)) => Some(CachedDeltas::Loaded {
                            deltas: Deltas::new(),
                            mark: Mark::of(dead),
                        }),
                        Some((_, dead)) => Some(self.probed(group, slot, Mark::of(dead))?),
                        None => Some(self.learned_deltas(group)?),
                    }
                }
                None => Some(self.probed(group, slot, Mark::Unknown)?),
            },
        };
        let cached = match read {
            Some(read) => Some(reader.deltas.insert(group, read)),
            None => reader.deltas.get(&group),
        };
        Ok(match cached {
            Some(CachedDeltas::Probed { delta, mark, .. }) => {
                (delta.as_ref(), *mark != Mark::Unmarked)
            }
            Some(CachedDeltas::Loaded { deltas, mark }) => {
                (columns::find_delta(deltas, slot), *mark != Mark::Unmarked)
            }
            None => (None, true),
        })
    }

    fn probed(&self, group: u64, slot: usize, mark: Mark) -> Result<CachedDeltas, GraphError> {
        Ok(CachedDeltas::Probed {
            slot: u16::try_from(slot).map_err(|_| GraphError::Corrupt("a slot past its group"))?,
            mark,
            delta: self.probe_delta(group, slot)?,
        })
    }

    #[cold]
    fn erase_marked(&self, reader: &mut ColumnReader, group: u64) -> Result<bool, GraphError> {
        let held = match reader.deltas.get(&group) {
            Some(CachedDeltas::Probed { mark, .. } | CachedDeltas::Loaded { mark, .. }) => *mark,
            None => Mark::Unknown,
        };
        if held != Mark::Unknown {
            return Ok(held == Mark::Marked);
        }
        let dead = match self.columns.get(&group) {
            Some(edit) => edit.stored_dead(),
            None => {
                let key = columns::erase_key(group);
                match self.transaction.get(Table::NodeColumns, &key)? {
                    Some(bytes) => columns::parse_erase_mark(&key, &bytes)?,
                    None => 0,
                }
            }
        };
        if let Some(CachedDeltas::Probed { mark, .. } | CachedDeltas::Loaded { mark, .. }) =
            reader.deltas.get(&group)
        {
            *mark = Mark::of(dead);
        }
        Ok(dead > 0)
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

    fn fold(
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

const STRAY_READ: GraphError = GraphError::Corrupt("a property column part is short of its chunks");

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

enum SlotChanges<'h> {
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
        self.columns_edit(group)?.create(slot, values)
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Erasing {
    /// It keeps them, and the group's erase mark with them.
    Kept,
    /// It erases them when the group's erase mark says there may be some, and drops the mark.
    Marked,
    /// It erases them, and drops the group's erase mark if there is one.
    Now,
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

fn holds_alone(created: DeltaRef<'_>) -> Result<bool, GraphError> {
    for entry in created.entries() {
        let (_, cell) = entry?;
        if cell.as_ref().is_some_and(columns::stands_alone) {
            return Ok(true);
        }
    }
    Ok(false)
}
