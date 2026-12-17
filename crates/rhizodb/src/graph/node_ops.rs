use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use crate::storage::ReadTransaction;
use crate::storage::StorageError;
use crate::storage::Table;
use crate::storage::WriteTransaction;
use crate::value::PropertyValue;

use super::ELEMENT_ID_END;
use super::Flow;
use super::GraphError;
use super::GraphTx;
use super::LABEL_SET_MISSING;
use super::ids::Label;
use super::ids::NodeId;
use super::ids::PropertyKey;
use super::ids::Token;
use super::index::Element;
use super::keys;
use super::lock;
use super::meta;
use super::meta::Delta;
use super::meta::GroupEdit;
use super::meta::LabelReader;
use super::meta::LabelSetId;
use super::meta::Meta;
use super::meta::MetaBytes;
use super::meta::MetaHead;
use super::meta::Part;
use super::meta::Slot;
use super::meta::Stored;
use super::meta::StoredMeta;
use super::meta::row_group;
use super::records::NodeRecord;
use super::records::Properties;

fn live_entry(entry: Meta<'_>, ids: &mut Vec<NodeId>) -> Result<(), GraphError> {
    match entry {
        Meta::Chunk { group, bytes } => ids.extend(
            MetaBytes::parse(group, bytes)?
                .live_codes()
                .map(|(slot, _)| meta::node_at(group, slot)),
        ),
        Meta::Delta { group, delta } => amend(
            ids,
            meta::node_at(group, delta.slot),
            delta.before.is_some(),
            delta.after.is_some(),
        )?,
        Meta::Edited { group, edit } => {
            ids.extend(edit.live().map(|(slot, _)| meta::node_at(group, slot)));
        }
    }
    Ok(())
}

fn amend(ids: &mut Vec<NodeId>, node: NodeId, was: bool, is: bool) -> Result<(), GraphError> {
    match (ids.binary_search(&node), was, is) {
        (Ok(at), true, false) => {
            ids.remove(at);
        }
        (Err(at), false, true) => ids.insert(at, node),
        (Ok(_), true, true) | (Err(_), false, false) => {}
        _ => {
            return Err(GraphError::Corrupt(
                "a node meta delta does not amend its chunk",
            ));
        }
    }
    Ok(())
}

impl<T: ReadTransaction> GraphTx<T> {
    #[cfg(test)]
    /// How many row groups each stored label set counts, by label set ID.
    pub(crate) fn label_set_uses(&self) -> Result<Vec<(u32, u64)>, GraphError> {
        self.transaction
            .scan_prefix(Table::LabelSetByTokens, &[])?
            .into_iter()
            .map(|(_, value)| meta::parse_set_uses(&value).map(|(set, uses)| (set.0, uses)))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn node(&self, id: NodeId) -> Result<Option<NodeRecord>, GraphError> {
        let Some(labels) = self.node_labels(id)? else {
            return Ok(None);
        };
        let properties = self.live_node_properties(&mut super::ColumnReader::default(), id)?;
        Ok(Some(NodeRecord {
            labels: labels.iter().copied().collect(),
            properties,
        }))
    }

    /// The labels of the label set `set`.
    pub(crate) fn label_set(&self, set: LabelSetId) -> Result<Arc<[Token<Label>]>, GraphError> {
        if set == LabelSetId::EMPTY {
            return Ok(Arc::from([]));
        }
        if let Some(labels) = self
            .label_sets
            .labels(set)
            .or_else(|| self.own_label_sets.labels(set))
        {
            return Ok(labels);
        }
        let labels = self
            .transaction
            .get_with(
                Table::LabelSets,
                &set.0.to_be_bytes(),
                meta::parse_label_set,
            )?
            .ok_or(GraphError::Corrupt(
                "a node has a label set that does not exist",
            ))?;
        if T::SEES_ONLY_COMMITTED {
            self.label_sets.insert(set, Arc::clone(&labels));
        } else {
            self.own_label_sets.insert(set, Arc::clone(&labels));
        }
        Ok(labels)
    }

    fn visit_meta(
        &self,
        check_deltas: bool,
        visit: impl FnMut(Meta<'_>) -> Result<(), GraphError>,
    ) -> Result<(), GraphError> {
        self.visit_meta_from(check_deltas, 0, visit)
    }

    /// [`visit_meta`](Self::visit_meta) over the row groups from `from` on.
    pub(crate) fn visit_meta_from<E: From<GraphError> + From<StorageError>>(
        &self,
        check_deltas: bool,
        from: u64,
        mut visit: impl FnMut(Meta<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut edits = self.meta.range(from..).peekable();
        let mut edited_group = None;
        let mut chunk_group = None;
        let mut chunk = Vec::new();
        self.transaction.visit_range(
            Table::NodeChunks,
            &from.to_be_bytes(),
            &u64::MAX.to_be_bytes(),
            |key, value| {
                let Some((group, part)) = meta::parse_key(key)? else {
                    return Ok(());
                };
                if group < from {
                    return Err(GraphError::Corrupt(
                        "a node meta entry lies before the group its scan began at",
                    )
                    .into());
                }
                if edited_group == Some(group) {
                    return Ok(());
                }
                while let Some((edited, edit)) = edits.next_if(|(edited, _)| **edited < group) {
                    visit(Meta::Edited {
                        group: *edited,
                        edit: edit.view()?,
                    })?;
                }
                if let Some((_, edit)) = edits.next_if(|(edited, _)| **edited == group) {
                    edited_group = Some(group);
                    return visit(Meta::Edited {
                        group,
                        edit: edit.view()?,
                    });
                }
                match part {
                    Part::Chunk => {
                        chunk_group = Some(group);
                        if check_deltas {
                            chunk.clear();
                            chunk.extend_from_slice(value);
                        }
                        visit(Meta::Chunk {
                            group,
                            bytes: value,
                        })
                    }
                    Part::Delta(slot) if chunk_group == Some(group) => {
                        let delta = Delta::parse(key, value)?;
                        if check_deltas
                            && MetaBytes::trusted(&chunk)?.label_set(slot)? != delta.before
                        {
                            return Err(GraphError::Corrupt(
                                "a node meta delta does not amend its chunk",
                            )
                            .into());
                        }
                        visit(Meta::Delta { group, delta })
                    }
                    Part::Delta(_) => {
                        Err(GraphError::Corrupt("a node meta delta has no chunk").into())
                    }
                }
            },
        )?;
        for (group, edit) in edits {
            visit(Meta::Edited {
                group: *group,
                edit: edit.view()?,
            })?;
        }
        Ok(())
    }

    /// The label set of the node with ID `id`, or `None` when there is no such node.
    pub(crate) fn node_label_set(&self, id: NodeId) -> Result<Option<LabelSetId>, GraphError> {
        let (group, slot) = meta::locate(id);
        if let Some(edit) = self.meta.get(&group) {
            return edit.label_set(slot);
        }
        let key = meta::delta_key(group, slot);
        let delta = self
            .transaction
            .get_with(Table::NodeChunks, &key, |bytes| Delta::parse(&key, bytes))?;
        let chunk =
            self.transaction
                .get_with(Table::NodeChunks, &meta::meta_key(group), |bytes| {
                    MetaBytes::parse(group, bytes)?.label_set(slot)
                })?;
        match (chunk, delta) {
            (Some(state), None) => Ok(state),
            (Some(state), Some(delta)) if delta.before == state => Ok(delta.after),
            (Some(_), Some(_)) => Err(GraphError::Corrupt(
                "a node meta delta does not amend its chunk",
            )),
            (None, Some(_)) => Err(GraphError::Corrupt("a node meta delta has no chunk")),
            (None, None) => {
                let mut stray = false;
                self.transaction.visit_prefix(
                    Table::NodeChunks,
                    &meta::group_prefix(group),
                    |_, _| {
                        stray = true;
                        Ok::<(), GraphError>(())
                    },
                )?;
                if stray {
                    return Err(GraphError::Corrupt("a node meta delta has no chunk"));
                }
                Ok(None)
            }
        }
    }

    pub(crate) fn node_labels(
        &self,
        id: NodeId,
    ) -> Result<Option<Arc<[Token<Label>]>>, GraphError> {
        self.node_label_set(id)?
            .map(|set| self.label_set(set))
            .transpose()
    }

    /// Calls `read` with the labels of the node with ID `id`, if there is such a node, reading
    /// its group's node meta through `reader`.
    pub(crate) fn with_labels<R>(
        &self,
        reader: &mut LabelReader,
        id: NodeId,
        read: impl FnOnce(&[Token<Label>]) -> R,
    ) -> Result<Option<R>, GraphError> {
        let (group, slot) = meta::locate(id);
        if self.meta.contains_key(&group) {
            return Ok(self.node_labels(id)?.map(|labels| read(&labels)));
        }
        reader.with_labels(
            group,
            slot,
            || self.load_meta(group),
            || self.node_labels(id),
            read,
        )
    }

    pub(super) fn stored_group(&self, group: u64) -> Result<Option<meta::StoredGroup>, GraphError> {
        let mut chunk: Option<Box<[u8]>> = None;
        let mut deltas = Vec::new();
        self.transaction.visit_prefix(
            Table::NodeChunks,
            &meta::group_prefix(group),
            |key, value| {
                match meta::parse_key(key)? {
                    Some((_, Part::Chunk)) => {
                        MetaBytes::parse(group, value)?;
                        chunk = Some(value.into());
                    }
                    Some((_, Part::Delta(_))) => {
                        let delta = Delta::parse(key, value)?;
                        let Some(bytes) = &chunk else {
                            return Err(GraphError::Corrupt("a node meta delta has no chunk"));
                        };
                        if MetaBytes::trusted(bytes)?.label_set(delta.slot)? != delta.before {
                            return Err(GraphError::Corrupt(
                                "a node meta delta does not amend its chunk",
                            ));
                        }
                        deltas.push(delta);
                    }
                    None => {}
                }
                Ok::<(), GraphError>(())
            },
        )?;
        Ok(chunk.map(|chunk| (chunk, deltas)))
    }

    fn stored_meta(&self, group: u64) -> Result<Stored, GraphError> {
        match self.stored_group(group)? {
            Some((chunk, deltas)) => StoredMeta::load(Some(chunk), deltas),
            None => Ok(None),
        }
    }

    fn load_meta(&self, group: u64) -> Result<meta::Loaded, GraphError> {
        let committed = self.committed_groups();
        if let Some((at, states)) = committed
            && let Ok(mut states) = states.try_lock()
            && let Some(meta) = states.meta_at(group, at)
        {
            return Ok(meta);
        }
        let meta = self.read_meta(group)?;
        if let Some((at, states)) = committed
            && let Ok(mut states) = states.try_lock()
        {
            states.learn_meta(group, at, &meta);
        }
        Ok(meta)
    }

    fn read_meta(&self, group: u64) -> Result<meta::Loaded, GraphError> {
        #[cfg(test)]
        super::tests::note(super::tests::Read::MetaLoad);
        let Some((bytes, deltas)) = self.stored_group(group)? else {
            return Ok(None);
        };
        let sets = MetaBytes::trusted(&bytes)?
            .head()
            .dictionary()
            .map(|set| self.label_set(set))
            .collect::<Result<_, _>>()?;
        let deltas = deltas
            .into_iter()
            .map(|delta| {
                let labels = delta.after.map(|set| self.label_set(set)).transpose()?;
                Ok((delta.slot, labels))
            })
            .collect::<Result<_, GraphError>>()?;
        Ok(Some(Arc::new(meta::CachedMeta::new(bytes, sets, deltas))))
    }

    fn carries(&self, state: Slot, label: Token<Label>) -> Result<bool, GraphError> {
        match state {
            None => Ok(false),
            Some(set) => Ok(self.label_set(set)?.binary_search(&label).is_ok()),
        }
    }

    pub(crate) fn node_ids(&self) -> Result<Vec<NodeId>, GraphError> {
        self.node_ids_reserving(None, 0)
    }

    /// The nodes that carry `label`, in ascending ID order.
    pub(crate) fn node_ids_with_label(
        &self,
        label: Token<Label>,
    ) -> Result<Vec<NodeId>, GraphError> {
        self.node_ids_reserving(Some(label), 0)
    }

    /// The nodes that carry `label`, or every node when it is none, in ascending ID order, in a
    /// list made for `expected` nodes up front when that much memory is at hand.
    pub(crate) fn node_ids_reserving(
        &self,
        label: Option<Token<Label>>,
        expected: usize,
    ) -> Result<Vec<NodeId>, GraphError> {
        let mut ids = Vec::new();
        let _ = ids.try_reserve_exact(expected);
        self.visit_node_groups(0, label, |_, group| {
            ids.extend_from_slice(group);
            Ok::<_, GraphError>(true)
        })?;
        Ok(ids)
    }

    /// The first row group from `from` on that holds a live node, one that carries `label` when
    /// it is given, with those nodes in ascending ID order.
    pub(crate) fn node_group(
        &self,
        from: u64,
        label: Option<Token<Label>>,
    ) -> Result<Option<(u64, Vec<NodeId>)>, GraphError> {
        let mut found = None;
        self.visit_node_groups(from, label, |group, ids| {
            found = Some((group, std::mem::take(ids)));
            Ok::<_, GraphError>(false)
        })?;
        Ok(found)
    }

    /// Calls `visit` with each row group from `from` on that holds a live node, one that
    /// carries `label` when it is given, and those nodes in ascending ID order, until it
    /// returns false. `visit` may take the nodes.
    pub(crate) fn visit_node_groups<E: From<GraphError>>(
        &self,
        from: u64,
        label: Option<Token<Label>>,
        mut visit: impl FnMut(u64, &mut Vec<NodeId>) -> Result<bool, E>,
    ) -> Result<(), E> {
        let mut ids = Vec::new();
        let mut current = None;
        let visited = self.visit_meta_from(true, from, |entry| {
            let at = match &entry {
                Meta::Chunk { group, .. }
                | Meta::Delta { group, .. }
                | Meta::Edited { group, .. } => *group,
            };
            if current != Some(at) {
                if let Some(done) = current
                    && !ids.is_empty()
                    && !visit(done, &mut ids).map_err(Flow::Failed)?
                {
                    return Err(Flow::Stop);
                }
                ids.clear();
                current = Some(at);
            }
            match label {
                Some(label) => self.labelled_entry(entry, label, &mut ids),
                None => live_entry(entry, &mut ids),
            }
            .map_err(|error| Flow::Failed(error.into()))
        });
        match visited {
            Ok(()) => {}
            Err(Flow::Stop) => return Ok(()),
            Err(Flow::Failed(error)) => return Err(error),
        }
        if let Some(done) = current
            && !ids.is_empty()
        {
            visit(done, &mut ids)?;
        }
        Ok(())
    }

    fn labelled_entry(
        &self,
        entry: Meta<'_>,
        label: Token<Label>,
        ids: &mut Vec<NodeId>,
    ) -> Result<(), GraphError> {
        match entry {
            Meta::Chunk { group, bytes } => {
                let stored = MetaBytes::parse(group, bytes)?;
                if stored.head().label_count(label) == 0 {
                    return Ok(());
                }
                let carries = stored
                    .head()
                    .dictionary()
                    .map(|set| self.carries(Some(set), label))
                    .collect::<Result<Vec<bool>, GraphError>>()?;
                if let [true] = carries.as_slice() {
                    ids.reserve(stored.head().live() as usize);
                    for (index, word) in stored.alive_words().into_iter().enumerate() {
                        let mut rest = word;
                        while rest != 0 {
                            let slot = index * 64 + rest.trailing_zeros() as usize;
                            rest &= rest - 1;
                            ids.push(meta::node_at(group, slot));
                        }
                    }
                    return Ok(());
                }
                for (slot, code) in stored.live_codes() {
                    match carries.get(code) {
                        Some(true) => ids.push(meta::node_at(group, slot)),
                        Some(false) => {}
                        None => {
                            return Err(GraphError::Corrupt(
                                "a node meta code is outside its dictionary",
                            ));
                        }
                    }
                }
            }
            Meta::Delta { group, delta } => amend(
                ids,
                meta::node_at(group, delta.slot),
                self.carries(delta.before, label)?,
                self.carries(delta.after, label)?,
            )?,
            Meta::Edited { group, edit } => {
                let mut carrying = BTreeSet::new();
                for (set, _) in edit.uses() {
                    if self.carries(Some(set), label)? {
                        carrying.insert(set);
                    }
                }
                if carrying.is_empty() {
                    return Ok(());
                }
                for (slot, set) in edit.live() {
                    if carrying.contains(&set) {
                        ids.push(meta::node_at(group, slot));
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether a row group that holds IDs from `node` on keeps node meta. When none does, no node
    /// has an ID of `node` or above.
    pub(crate) fn may_hold_from(&self, node: NodeId) -> Result<bool, GraphError> {
        match self.visit_meta_from(false, row_group(node), |_| Err(Flow::<GraphError>::Stop)) {
            Ok(()) => Ok(false),
            Err(Flow::Stop) => Ok(true),
            Err(Flow::Failed(error)) => Err(error),
        }
    }

    /// How many nodes there are, from the live count each group keeps. Like a label count, it
    /// checks only the head of each chunk and trusts each delta's state in the chunk.
    pub(crate) fn count_nodes(&self) -> Result<u64, GraphError> {
        let mut count = 0u64;
        self.visit_meta(false, |entry| {
            count = match entry {
                Meta::Chunk { group, bytes } => count + MetaHead::parse(group, bytes)?.live(),
                Meta::Delta { delta, .. } => (count + u64::from(delta.after.is_some()))
                    .checked_sub(u64::from(delta.before.is_some()))
                    .ok_or(GraphError::Corrupt(
                        "a node meta delta does not amend its chunk",
                    ))?,
                Meta::Edited { edit, .. } => count + edit.live().count() as u64,
            };
            Ok(())
        })?;
        Ok(count)
    }

    /// The labels that at least one node carries, from the label counts each group keeps,
    /// ascending by token.
    pub(crate) fn labels_in_use(&self) -> Result<Vec<Token<Label>>, GraphError> {
        let mut counts: BTreeMap<Token<Label>, i64> = BTreeMap::new();
        let mut add = |labels: &[Token<Label>], change: i64| {
            for label in labels {
                *counts.entry(*label).or_default() += change;
            }
        };
        self.visit_meta(false, |entry| {
            match entry {
                Meta::Chunk { group, bytes } => {
                    let head = MetaHead::parse(group, bytes)?;
                    let mut labels = BTreeSet::new();
                    for set in head.dictionary() {
                        labels.extend(self.label_set(set)?.iter().copied());
                    }
                    for label in labels {
                        let count = i64::try_from(head.label_count(label)).unwrap_or(i64::MAX);
                        add(&[label], count);
                    }
                }
                Meta::Delta { delta, .. } => {
                    for (state, change) in [(delta.after, 1), (delta.before, -1)] {
                        if let Some(set) = state {
                            add(&self.label_set(set)?, change);
                        }
                    }
                }
                Meta::Edited { edit, .. } => {
                    for (set, uses) in edit.uses() {
                        add(&self.label_set(set)?, i64::from(uses));
                    }
                }
            }
            Ok(())
        })?;
        Ok(counts
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .map(|(label, _)| label)
            .collect())
    }

    /// How many nodes carry `label`, from the label counts each group keeps. A count checks only
    /// the head of each chunk and trusts each delta's state in the chunk.
    pub(crate) fn count_nodes_with_label(&self, label: Token<Label>) -> Result<u64, GraphError> {
        let mut count = 0u64;
        self.visit_meta(false, |entry| {
            count = match entry {
                Meta::Chunk { group, bytes } => {
                    count + MetaHead::parse(group, bytes)?.label_count(label)
                }
                Meta::Delta { delta, .. } => (count + u64::from(self.carries(delta.after, label)?))
                    .checked_sub(u64::from(self.carries(delta.before, label)?))
                    .ok_or(GraphError::Corrupt(
                        "a node meta delta does not amend its chunk",
                    ))?,
                Meta::Edited { edit, .. } => {
                    let mut carrying = count;
                    for (set, uses) in edit.uses() {
                        if self.carries(Some(set), label)? {
                            carrying += u64::from(uses);
                        }
                    }
                    carrying
                }
            };
            Ok(())
        })?;
        Ok(count)
    }
}

impl<T: WriteTransaction> GraphTx<T> {
    fn meta_edit(&mut self, group: u64) -> Result<&mut GroupEdit, GraphError> {
        if !self.meta.contains_key(&group) {
            let newest = self
                .committed
                .as_ref()
                .and_then(|states| lock(states).newest_meta(group));
            let stored = match newest {
                Some(stored) => {
                    debug_assert_eq!(
                        stored,
                        self.stored_meta(group)?,
                        "the node meta the last commit left is the group as stored"
                    );
                    stored
                }
                None => {
                    #[cfg(test)]
                    super::tests::note(super::tests::Read::WriterMetaLoad);
                    self.stored_meta(group)?
                }
            };
            self.meta.insert(group, GroupEdit::load(stored));
        }
        self.meta
            .get_mut(&group)
            .ok_or(GraphError::Corrupt("a node meta edit vanished"))
    }

    fn intern_label_set(
        &mut self,
        labels: &BTreeSet<Token<Label>>,
    ) -> Result<LabelSetId, GraphError> {
        if labels.is_empty() {
            return Ok(LabelSetId::EMPTY);
        }
        let labels: Arc<[Token<Label>]> = labels.iter().copied().collect();
        let key = meta::label_set_key(&labels);
        if let Some(set) = self.own_label_sets.id(&key) {
            return Ok(set);
        }
        let stored = self
            .transaction
            .get(Table::LabelSetByTokens, &key)?
            .map(|bytes| meta::parse_set_uses(&bytes))
            .transpose()?;
        let set = match stored {
            Some((set, _)) => set,
            None => {
                let mut id = self.next_counter(keys::NEXT_LABEL_SET_KEY)?;
                if id == u64::from(LabelSetId::EMPTY.0) {
                    id = self.next_counter(keys::NEXT_LABEL_SET_KEY)?;
                }
                let id = u32::try_from(id).map_err(|_| GraphError::IdSpaceExhausted)?;
                let set = LabelSetId(id);
                self.new_label_sets.insert(set, key);
                set
            }
        };
        self.own_label_sets.insert(set, labels);
        Ok(set)
    }

    fn set_node_label_set(
        &mut self,
        group: u64,
        slot: usize,
        state: Option<LabelSetId>,
    ) -> Result<(), GraphError> {
        if state.is_none() {
            self.node_deaths.0 += 1;
        }
        let edit = self.meta_edit(group)?;
        edit.set(slot, state)
    }

    pub(super) fn flush_label_sets(
        &mut self,
        changes: BTreeMap<LabelSetId, i64>,
    ) -> Result<(), GraphError> {
        for (set, change) in changes {
            if change == 0 {
                continue;
            }
            let (key, stored) = match self.new_label_sets.remove(&set) {
                Some(key) => (key, 0),
                None => {
                    let key = meta::label_set_key(&self.label_set(set)?);
                    let (found, uses) = self
                        .transaction
                        .get(Table::LabelSetByTokens, &key)?
                        .map(|bytes| meta::parse_set_uses(&bytes))
                        .transpose()?
                        .ok_or(LABEL_SET_MISSING)?;
                    if found != set {
                        return Err(LABEL_SET_MISSING);
                    }
                    (key, uses)
                }
            };
            let uses = i64::try_from(stored)
                .ok()
                .and_then(|stored| stored.checked_add(change))
                .and_then(|uses| u64::try_from(uses).ok())
                .ok_or(GraphError::Corrupt(
                    "a label set is named by fewer groups than stop naming it",
                ))?;
            if uses == 0 {
                self.transaction
                    .delete(Table::LabelSets, &set.0.to_be_bytes())?;
                self.transaction.delete(Table::LabelSetByTokens, &key)?;
                continue;
            }
            if stored == 0 {
                self.transaction
                    .put(Table::LabelSets, &set.0.to_be_bytes(), &key)?;
            }
            self.transaction.put(
                Table::LabelSetByTokens,
                &key,
                &meta::encode_set_uses(set, uses),
            )?;
        }
        self.new_label_sets.clear();
        Ok(())
    }

    pub(crate) fn create_node(&mut self, record: NodeRecord) -> Result<NodeId, GraphError> {
        let id = NodeId(self.next_counter_below(keys::NEXT_NODE_ID_KEY, ELEMENT_ID_END)?);
        let set = self.intern_label_set(&record.labels)?;
        let (group, slot) = meta::locate(id);
        self.set_node_label_set(group, slot, Some(set))?;
        self.reindex(id.0, None, Some(Element::Node(&record)))?;
        self.create_column_node(group, slot, record.properties)?;
        Ok(id)
    }

    pub(crate) fn set_node_property(
        &mut self,
        node: NodeId,
        key: Token<PropertyKey>,
        value: PropertyValue,
    ) -> Result<(), GraphError> {
        self.write_node_property(node, key, Some(value))
    }

    pub(crate) fn remove_node_property(
        &mut self,
        node: NodeId,
        key: Token<PropertyKey>,
    ) -> Result<(), GraphError> {
        self.write_node_property(node, key, None)
    }

    #[cfg(test)]
    pub(crate) fn add_label(
        &mut self,
        node: NodeId,
        label: Token<Label>,
    ) -> Result<(), GraphError> {
        self.relabel(node, &[label], true)
    }

    /// Adds every label of `labels` to the node, interning only the label set it ends with.
    pub(crate) fn add_labels(
        &mut self,
        node: NodeId,
        labels: &[Token<Label>],
    ) -> Result<(), GraphError> {
        self.relabel(node, labels, true)
    }

    /// Removes every label of `labels` from the node, interning only the label set it ends with.
    pub(crate) fn remove_labels(
        &mut self,
        node: NodeId,
        labels: &[Token<Label>],
    ) -> Result<(), GraphError> {
        self.relabel(node, labels, false)
    }

    #[cfg(test)]
    pub(crate) fn remove_label(
        &mut self,
        node: NodeId,
        label: Token<Label>,
    ) -> Result<(), GraphError> {
        self.relabel(node, &[label], false)
    }

    /// Removes the node with its label and property index entries and returns its record, or
    /// returns `None` when it does not exist. Relationships that touch it are left alone, so the
    /// caller must delete them or reject the transaction, which `ensure_detached` checks.
    pub(crate) fn delete_node(&mut self, id: NodeId) -> Result<Option<NodeRecord>, GraphError> {
        let Some(labels) = self.node_labels(id)? else {
            return Ok(None);
        };
        let properties = self.with_reader(|tx, reader| tx.live_node_properties(reader, id))?;
        let record = NodeRecord {
            labels: labels.iter().copied().collect(),
            properties,
        };
        self.unlink_node(id, &record)?;
        Ok(Some(record))
    }

    /// Removes the node as [`delete_node`](Self::delete_node) does, and returns whether it
    /// existed. It reads only the properties that an index on one of its labels covers.
    pub(crate) fn remove_node(&mut self, id: NodeId) -> Result<bool, GraphError> {
        let Some(labels) = self.read_labels(id)? else {
            return Ok(false);
        };
        let indexed = self.node_index_keys(|label, _| labels.contains(&label))?;
        let record = self.partial_record(id, &labels, &indexed)?;
        self.unlink_node(id, &record)?;
        Ok(true)
    }

    fn unlink_node(&mut self, id: NodeId, record: &NodeRecord) -> Result<(), GraphError> {
        self.reindex(id.0, Some(Element::Node(record)), None)?;
        let (group, slot) = meta::locate(id);
        self.delete_column_node(group, slot)?;
        self.set_node_label_set(group, slot, None)
    }

    pub(super) fn require_node(&mut self, id: NodeId) -> Result<(), GraphError> {
        let (group, _) = meta::locate(id);
        let found = if self.meta.contains_key(&group) {
            self.node_label_set(id)?.is_some()
        } else {
            let mut reader = std::mem::take(&mut self.labels);
            let found = self.with_labels(&mut reader, id, |_| ());
            self.labels = reader;
            found?.is_some()
        };
        if found {
            Ok(())
        } else {
            Err(GraphError::NodeNotFound(id))
        }
    }

    fn partial_record(
        &mut self,
        id: NodeId,
        labels: &[Token<Label>],
        keys: &BTreeSet<Token<PropertyKey>>,
    ) -> Result<NodeRecord, GraphError> {
        let (group, slot) = meta::locate(id);
        let mut properties = Properties::new();
        for key in keys {
            if let Some(value) =
                self.with_reader(|tx, reader| tx.column_value(reader, group, slot, *key))?
            {
                properties.insert(*key, value);
            }
        }
        Ok(NodeRecord {
            labels: labels.iter().copied().collect(),
            properties,
        })
    }

    fn read_labels(&mut self, id: NodeId) -> Result<Option<Arc<[Token<Label>]>>, GraphError> {
        let mut reader = std::mem::take(&mut self.labels);
        let labels = self.with_labels(&mut reader, id, |labels| Arc::from(labels));
        self.labels = reader;
        labels
    }

    fn write_node_property(
        &mut self,
        id: NodeId,
        key: Token<PropertyKey>,
        value: Option<PropertyValue>,
    ) -> Result<(), GraphError> {
        let labels = self.read_labels(id)?.ok_or(GraphError::NodeNotFound(id))?;
        let indexed =
            self.node_index_keys(|label, keys| labels.contains(&label) && keys.contains(&key))?;
        let (group, slot) = meta::locate(id);
        if !indexed.is_empty() {
            let before = self.partial_record(id, &labels, &indexed)?;
            let mut after = before.clone();
            match &value {
                Some(value) => after.properties.insert(key, value.clone()),
                None => after.properties.remove(&key),
            };
            self.reindex(
                id.0,
                Some(Element::Node(&before)),
                Some(Element::Node(&after)),
            )?;
        } else if value.is_none()
            && self
                .with_reader(|tx, reader| tx.column_value(reader, group, slot, key))?
                .is_none()
        {
            return Ok(());
        }
        self.set_column_value((group, key), slot, value)
    }

    fn relabel(
        &mut self,
        id: NodeId,
        labels: &[Token<Label>],
        add: bool,
    ) -> Result<(), GraphError> {
        let current = self.read_labels(id)?.ok_or(GraphError::NodeNotFound(id))?;
        let changed: BTreeSet<Token<Label>> = labels
            .iter()
            .copied()
            .filter(|label| current.binary_search(label).is_ok() != add)
            .collect();
        if changed.is_empty() {
            return Ok(());
        }
        let indexed = self.node_index_keys(|covered, _| changed.contains(&covered))?;
        let before = self.partial_record(id, &current, &indexed)?;
        let mut after = before.clone();
        for label in &changed {
            if add {
                after.labels.insert(*label);
            } else {
                after.labels.remove(label);
            }
        }
        let set = self.intern_label_set(&after.labels)?;
        let (group, slot) = meta::locate(id);
        self.set_node_label_set(group, slot, Some(set))?;
        if !indexed.is_empty() {
            self.reindex(
                id.0,
                Some(Element::Node(&before)),
                Some(Element::Node(&after)),
            )?;
        }
        Ok(())
    }
}
