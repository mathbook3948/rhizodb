use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use crate::storage::ReadTransaction;
use crate::storage::Table;

use super::FORMAT_VERSION;
use super::GraphError;
use super::GraphTx;
use super::NodeId;
use super::NodeRecord;
use super::RelationshipId;
use super::RelationshipRecord;
use super::adjacency;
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
use super::meta::Flush;
use super::meta::LabelSetId;
use super::meta::MetaBytes;
use super::meta::Part;
use super::postings;
use super::postings::Block;
use super::properties::ColumnWrite;
use super::records::Properties;
use super::relationships;
use super::relationships::ChunkRef;

use super::check::*;

type LabelSets = BTreeMap<LabelSetId, Arc<[Token<Label>]>>;

type Adjacency = BTreeMap<(Side, NodeId, u32, RelationshipId), NodeId>;

impl<T: ReadTransaction> GraphTx<T> {
    /// Checks every invariant the key layout implies and returns all violations found. An empty list means the graph is consistent.
    pub(crate) fn check_integrity(&self) -> Result<Vec<IntegrityViolation>, GraphError> {
        let mut violations = Vec::new();
        self.check_format_version(&mut violations)?;
        let named = self.check_tokens(&mut violations)?;
        let label_sets = self.load_label_sets(&mut violations)?;
        let mut groups_naming = BTreeMap::new();
        let nodes = self.load_nodes(&label_sets, &mut groups_naming, &mut violations)?;
        self.check_label_set_uses(&groups_naming, &mut violations)?;
        let relationships = self.load_relationships(&mut violations)?;
        self.check_relationship_counts(&relationships, &mut violations)?;
        let adjacency = self.load_adjacency(&mut violations)?;
        let indexes = self.load_indexes(&mut violations)?;

        let mut check_named = |tag: u8, id: u32| {
            if !named.contains(&(tag, id)) {
                violations.push(IntegrityViolation::UnnamedToken { tag, id });
            }
        };
        let property_sets = nodes
            .values()
            .map(|record| &record.properties)
            .chain(relationships.values().map(|record| &record.properties));
        for properties in property_sets {
            check_properties(properties, &mut check_named);
        }
        for labels in label_sets.values() {
            for label in labels.iter() {
                check_named(Label::TAG, label.id());
            }
        }
        for record in relationships.values() {
            check_named(RelationshipType::TAG, record.rel_type.id());
        }
        for index in &indexes {
            match index.definition.target {
                Target::Label(label) => check_named(Label::TAG, label.id()),
                Target::RelationshipType(rel_type) => {
                    check_named(RelationshipType::TAG, rel_type.id());
                }
            }
            for property in index.definition.kind.properties() {
                check_named(PropertyKey::TAG, property.id());
            }
        }

        for (id, record) in &relationships {
            for node in [record.source, record.target] {
                if !nodes.contains_key(&node) {
                    violations.push(IntegrityViolation::DanglingEndpoint {
                        relationship: *id,
                        node,
                    });
                }
            }
            let expected = [
                (Side::Outgoing, record.source, record.target),
                (Side::Incoming, record.target, record.source),
            ];
            for (side, owner, other) in expected {
                if adjacency.get(&(side, owner, record.rel_type.id(), *id)) != Some(&other) {
                    violations.push(IntegrityViolation::MissingAdjacency {
                        side,
                        relationship: *id,
                    });
                }
            }
        }
        for ((side, node, rel_type, relationship), other) in &adjacency {
            let matches = relationships.get(relationship).is_some_and(|record| {
                let (owner, far) = match side {
                    Side::Outgoing => (record.source, record.target),
                    Side::Incoming => (record.target, record.source),
                };
                owner == *node && far == *other && record.rel_type.id() == *rel_type
            });
            if !matches {
                violations.push(IntegrityViolation::OrphanAdjacency {
                    side: *side,
                    node: *node,
                    relationship: *relationship,
                });
            }
        }

        self.check_index_entries(&indexes, &nodes, &relationships, &mut violations)?;

        self.check_counters(
            &nodes,
            &relationships,
            &named,
            &indexes,
            &label_sets,
            &mut violations,
        )?;
        let committed = self.meta.is_empty()
            && self.columns.is_empty()
            && self.adjacency.is_empty()
            && self.relationship_chunks.is_empty()
            && self.postings.under(&[]).next().is_none()
            && self.counters.is_empty()
            && self.relationship_counts.is_empty()
            && self.new_label_sets.is_empty();
        if committed {
            let listed = |violations: &[IntegrityViolation]| {
                let mut listed: Vec<String> = violations
                    .iter()
                    .map(|violation| format!("{violation:?}"))
                    .collect();
                listed.sort();
                listed
            };
            assert_eq!(
                listed(&self.check_bounded()?.0),
                listed(&violations),
                "the bounded check disagrees with the integrity check"
            );
        }
        Ok(violations)
    }

    fn check_tokens(
        &self,
        violations: &mut Vec<IntegrityViolation>,
    ) -> Result<BTreeSet<(u8, u32)>, GraphError> {
        let mut by_name = BTreeMap::new();
        for (key, value) in self.transaction.scan_prefix(Table::TokenByName, &[])? {
            let parsed = key
                .split_first()
                .and_then(|(tag, name)| Some((*tag, String::from_utf8(name.to_vec()).ok()?)))
                .zip(decode_u32(&value).ok());
            match parsed {
                Some((token, id)) => {
                    by_name.insert(token, id);
                }
                None => violations.push(IntegrityViolation::Undecodable {
                    table: Table::TokenByName,
                    key,
                }),
            }
        }
        let mut by_id = BTreeMap::new();
        for (key, value) in self.transaction.scan_prefix(Table::TokenById, &[])? {
            let parsed = <[u8; 5]>::try_from(key.as_slice())
                .ok()
                .map(|bytes| {
                    let id = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
                    (bytes[0], id)
                })
                .zip(String::from_utf8(value).ok());
            match parsed {
                Some((token, name)) => {
                    by_id.insert(token, name);
                }
                None => violations.push(IntegrityViolation::Undecodable {
                    table: Table::TokenById,
                    key,
                }),
            }
        }
        let tags: BTreeSet<u8> = by_name
            .keys()
            .map(|(tag, _)| *tag)
            .chain(by_id.keys().map(|(tag, _)| *tag))
            .collect();
        for tag in tags.iter().filter(|tag| !TOKEN_TAGS.contains(tag)) {
            violations.push(IntegrityViolation::UnknownTokenTag(*tag));
        }
        for ((tag, name), id) in &by_name {
            if by_id.get(&(*tag, *id)) != Some(name) {
                violations.push(IntegrityViolation::TokenTablesDisagree { tag: *tag, id: *id });
            }
        }
        for ((tag, id), name) in &by_id {
            if by_name.get(&(*tag, name.clone())) != Some(id) {
                violations.push(IntegrityViolation::TokenTablesDisagree { tag: *tag, id: *id });
            }
        }
        Ok(by_id.into_keys().collect())
    }

    fn load_label_sets(
        &self,
        violations: &mut Vec<IntegrityViolation>,
    ) -> Result<LabelSets, GraphError> {
        let mut by_id = BTreeMap::new();
        for (key, value) in self.transaction.scan_prefix(Table::LabelSets, &[])? {
            let parsed = <[u8; 4]>::try_from(key.as_slice())
                .ok()
                .map(u32::from_be_bytes)
                .filter(|id| *id != LabelSetId::EMPTY.0)
                .zip(meta::parse_label_set(&value).ok());
            match parsed {
                Some((id, labels)) => {
                    by_id.insert(LabelSetId(id), labels);
                }
                None => violations.push(IntegrityViolation::Undecodable {
                    table: Table::LabelSets,
                    key,
                }),
            }
        }
        let mut by_key = BTreeMap::new();
        for (key, value) in self.transaction.scan_prefix(Table::LabelSetByTokens, &[])? {
            match (meta::parse_label_set(&key), meta::parse_set_uses(&value)) {
                (Ok(_), Ok((set, _))) => {
                    by_key.insert(key, set.0);
                }
                _ => violations.push(IntegrityViolation::Undecodable {
                    table: Table::LabelSetByTokens,
                    key,
                }),
            }
        }
        for (id, labels) in &by_id {
            if by_key.get(&meta::label_set_key(labels)) != Some(&id.0) {
                violations.push(IntegrityViolation::LabelSetTablesDisagree(id.0));
            }
        }
        for (key, id) in &by_key {
            let agrees = by_id
                .get(&LabelSetId(*id))
                .is_some_and(|labels| meta::label_set_key(labels) == *key);
            if !agrees {
                violations.push(IntegrityViolation::LabelSetTablesDisagree(*id));
            }
        }
        by_id.insert(LabelSetId::EMPTY, Arc::from([]));
        for (set, key) in &self.new_label_sets {
            by_id.insert(*set, meta::parse_label_set(key)?);
        }
        Ok(by_id)
    }

    fn check_label_set_uses(
        &self,
        named: &BTreeMap<LabelSetId, u64>,
        violations: &mut Vec<IntegrityViolation>,
    ) -> Result<(), GraphError> {
        let mut pending: BTreeMap<LabelSetId, i64> = BTreeMap::new();
        for edit in self.meta.values() {
            let (_, references) = edit.clone().flush()?;
            for set in &references.added {
                *pending.entry(*set).or_default() += 1;
            }
            for set in &references.removed {
                *pending.entry(*set).or_default() -= 1;
            }
        }
        let mut stored: BTreeMap<LabelSetId, i64> = BTreeMap::new();
        for (_, value) in self.transaction.scan_prefix(Table::LabelSetByTokens, &[])? {
            if let Ok((set, groups)) = meta::parse_set_uses(&value) {
                stored.insert(set, i64::try_from(groups).unwrap_or(i64::MAX));
            }
        }
        let unnamed: BTreeSet<LabelSetId> = stored
            .iter()
            .filter(|(set, groups)| **groups == 0 && pending.get(*set).is_none_or(|n| *n == 0))
            .map(|(set, _)| *set)
            .collect();
        for (set, change) in pending {
            *stored.entry(set).or_default() += change;
        }
        let sets: BTreeSet<LabelSetId> = stored.keys().chain(named.keys()).copied().collect();
        for set in sets {
            let stored = stored.get(&set).copied().unwrap_or_default();
            let actual = named.get(&set).copied().unwrap_or_default();
            if unnamed.contains(&set) || stored != i64::try_from(actual).unwrap_or(i64::MAX) {
                violations.push(IntegrityViolation::LabelSetUses {
                    set: set.0,
                    stored: u64::try_from(stored).unwrap_or_default(),
                    actual,
                });
            }
        }
        Ok(())
    }

    fn load_nodes(
        &self,
        label_sets: &LabelSets,
        named: &mut BTreeMap<LabelSetId, u64>,
        violations: &mut Vec<IntegrityViolation>,
    ) -> Result<BTreeMap<NodeId, NodeRecord>, GraphError> {
        let mut entries: BTreeMap<Vec<u8>, Vec<u8>> = self
            .transaction
            .scan_prefix(Table::NodeChunks, &[])?
            .into_iter()
            .collect();
        for (group, edit) in &self.meta {
            match edit.clone().flush()?.0 {
                Flush::Rewrite { view, stale } => {
                    let key = meta::meta_key(*group).to_vec();
                    match view.encode(*group, |set| self.label_set(set))? {
                        Some(value) => entries.insert(key, value),
                        None => entries.remove(&key),
                    };
                    for slot in stale {
                        entries.remove(meta::delta_key(*group, slot).as_slice());
                    }
                }
                Flush::Deltas { put, delete, .. } => {
                    for delta in put {
                        entries.insert(
                            meta::delta_key(*group, delta.slot).to_vec(),
                            delta.encode(*group).to_vec(),
                        );
                    }
                    for slot in delete {
                        entries.remove(meta::delta_key(*group, slot).as_slice());
                    }
                }
            }
        }
        let mut groups: BTreeMap<u64, StoredGroup> = BTreeMap::new();
        for (key, value) in entries {
            match meta::parse_key(&key) {
                Ok(Some((group, Part::Chunk))) => {
                    groups.entry(group).or_default().chunk = Some(value);
                }
                Ok(Some((group, Part::Delta(_)))) => {
                    groups.entry(group).or_default().deltas.push((key, value));
                }
                Ok(None) | Err(_) => violations.push(IntegrityViolation::Undecodable {
                    table: Table::NodeChunks,
                    key,
                }),
            }
        }
        for (group, stored) in &groups {
            let mut sets: BTreeSet<LabelSetId> = stored
                .chunk
                .as_deref()
                .and_then(|chunk| MetaBytes::parse(*group, chunk).ok())
                .map(|chunk| chunk.head().dictionary().collect())
                .unwrap_or_default();
            sets.extend(
                stored
                    .deltas
                    .iter()
                    .filter_map(|(key, value)| Delta::parse(key, value).ok())
                    .filter_map(|delta| delta.after),
            );
            sets.remove(&LabelSetId::EMPTY);
            for set in sets {
                *named.entry(set).or_default() += 1;
            }
        }
        let mut live = BTreeMap::new();
        for (group, stored) in groups {
            let resolve = |set: LabelSetId| label_sets.get(&set).cloned();
            let Some(edit) = check_group(group, stored, &resolve, violations)? else {
                continue;
            };
            for (slot, set) in edit.live() {
                let node = meta::node_at(group, slot);
                if !label_sets.contains_key(&set) {
                    violations.push(IntegrityViolation::UnknownLabelSet { node, set: set.0 });
                }
                live.insert(node, set);
            }
        }
        let properties = self.load_columns(&live, violations)?;
        let mut nodes = BTreeMap::new();
        for (node, set) in live {
            let labels = label_sets
                .get(&set)
                .map(|labels| labels.iter().copied().collect())
                .unwrap_or_default();
            let properties = properties.get(&node).cloned().unwrap_or_default();
            nodes.insert(node, NodeRecord { labels, properties });
        }
        Ok(nodes)
    }

    fn load_columns(
        &self,
        live: &BTreeMap<NodeId, LabelSetId>,
        violations: &mut Vec<IntegrityViolation>,
    ) -> Result<BTreeMap<NodeId, Properties>, GraphError> {
        let mut entries: BTreeMap<Vec<u8>, Vec<u8>> = self
            .transaction
            .scan_prefix(Table::NodeColumns, &[])?
            .into_iter()
            .collect();
        for (id, edit) in &self.columns {
            for write in self.column_writes(*id, edit.clone())?.0 {
                match write {
                    ColumnWrite::Put(key, value) => {
                        entries.insert(key.to_vec(), value);
                    }
                    ColumnWrite::Delete(key) => {
                        entries.remove(key.as_slice());
                    }
                    ColumnWrite::DeleteDeltas(group) => {
                        let (start, end) = columns::deltas_range(group);
                        let doomed: Vec<Vec<u8>> = entries
                            .range(start.to_vec()..end.to_vec())
                            .map(|(key, _)| key.clone())
                            .collect();
                        for key in doomed {
                            entries.remove(&key);
                        }
                    }
                }
            }
        }
        for (group, edit) in &self.meta {
            if let Flush::Rewrite { view, .. } = edit.clone().flush()?.0
                && view.encode(*group, |set| self.label_set(set))?.is_none()
            {
                entries.remove(columns::erase_key(*group).as_slice());
                let (start, end) = columns::deltas_range(*group);
                let segments = (
                    columns::segments_start(*group).to_vec(),
                    columns::segments_end(*group).to_vec(),
                );
                let doomed: Vec<Vec<u8>> = entries
                    .range(start.to_vec()..end.to_vec())
                    .chain(entries.range(segments.0..segments.1))
                    .map(|(key, _)| key.clone())
                    .collect();
                for key in doomed {
                    entries.remove(&key);
                }
            }
        }
        check_columns(entries, live, violations)
    }

    fn load_relationships(
        &self,
        violations: &mut Vec<IntegrityViolation>,
    ) -> Result<BTreeMap<RelationshipId, RelationshipRecord>, GraphError> {
        let mut relationships = BTreeMap::new();
        for (key, value) in self
            .transaction
            .scan_prefix(Table::RelationshipChunks, &[])?
        {
            let chunk = match relationships::parse_key(&key) {
                Ok(chunk) if !self.relationship_chunks.contains_key(&chunk) => chunk,
                Ok(_) => continue,
                Err(_) => {
                    violations.push(IntegrityViolation::Undecodable {
                        table: Table::RelationshipChunks,
                        key,
                    });
                    continue;
                }
            };
            let decoded: Result<Vec<_>, GraphError> =
                ChunkRef::parse(&key, &value).and_then(|stored| {
                    stored
                        .entries()
                        .map(|entry| {
                            let (slot, record) = entry?;
                            Ok((
                                relationships::relationship_at(chunk, slot),
                                RelationshipRecord::decode(&record)?,
                            ))
                        })
                        .collect()
                });
            match decoded {
                Ok(records) => relationships.extend(records),
                Err(_) => violations.push(IntegrityViolation::Undecodable {
                    table: Table::RelationshipChunks,
                    key,
                }),
            }
        }
        for (&chunk, edit) in &self.relationship_chunks {
            for (slot, record) in edit.entries()? {
                relationships.insert(
                    relationships::relationship_at(chunk, slot),
                    RelationshipRecord::decode(&record)?,
                );
            }
        }
        Ok(relationships)
    }

    fn check_relationship_counts(
        &self,
        relationships: &BTreeMap<RelationshipId, RelationshipRecord>,
        violations: &mut Vec<IntegrityViolation>,
    ) -> Result<(), GraphError> {
        let mut actual: BTreeMap<u32, u64> = BTreeMap::new();
        for record in relationships.values() {
            *actual.entry(record.rel_type.id()).or_default() += 1;
        }
        let mut stored: BTreeMap<u32, i64> = BTreeMap::new();
        let mut zero = BTreeSet::new();
        for (key, value) in self
            .transaction
            .scan_prefix(Table::Metadata, keys::RELATIONSHIP_COUNT_PREFIX)?
        {
            let count = decode_u64(&value)
                .ok()
                .and_then(|count| i64::try_from(count).ok());
            match (keys::parse_relationship_count_key(&key), count) {
                (Some(rel_type), Some(count)) => {
                    if count == 0 {
                        zero.insert(rel_type);
                    }
                    stored.insert(rel_type, count);
                }
                _ => violations.push(IntegrityViolation::Undecodable {
                    table: Table::Metadata,
                    key,
                }),
            }
        }
        for (rel_type, change) in &self.relationship_counts {
            *stored.entry(*rel_type).or_default() += change;
        }
        let types: BTreeSet<u32> = stored.keys().chain(actual.keys()).copied().collect();
        for rel_type in types {
            let held = stored.get(&rel_type).copied().unwrap_or_default();
            let found = actual.get(&rel_type).copied().unwrap_or_default();
            if zero.contains(&rel_type) || i64::try_from(found).ok() != Some(held) {
                violations.push(IntegrityViolation::RelationshipCount {
                    rel_type,
                    stored: u64::try_from(held).unwrap_or_default(),
                    actual: found,
                });
            }
        }
        Ok(())
    }

    fn load_adjacency(
        &self,
        violations: &mut Vec<IntegrityViolation>,
    ) -> Result<Adjacency, GraphError> {
        let mut segments: BTreeMap<SegmentId, Vec<adjacency::Stored>> = BTreeMap::new();
        for (key, value) in self.transaction.scan_prefix(Table::Adjacency, &[])? {
            match adjacency::parse_key(&key) {
                Ok((id, _)) => segments.entry(id).or_default().push((key, value)),
                Err(_) => violations.push(IntegrityViolation::Undecodable {
                    table: Table::Adjacency,
                    key,
                }),
            }
        }
        let mut entries = Adjacency::new();
        for (id, stored) in segments {
            let checked = check_segment(&id, &stored, violations)?;
            if self.adjacency.contains_key(&id) {
                continue;
            }
            let Some(slots) = checked else {
                continue;
            };
            for (position, edges) in slots {
                for edge in edges {
                    entries.insert(
                        (
                            id.side,
                            id.node_at(position),
                            id.rel_type,
                            edge.relationship,
                        ),
                        edge.other,
                    );
                }
            }
        }
        for (id, edit) in self.adjacency.iter() {
            for (position, edges) in
                edit.slots(&|key| super::relationship_ops::fetch_adjacency(&self.transaction, key))?
            {
                for edge in edges {
                    entries.insert(
                        (
                            id.side,
                            id.node_at(position),
                            id.rel_type,
                            edge.relationship,
                        ),
                        edge.other,
                    );
                }
            }
        }
        Ok(entries)
    }

    fn check_index_entries(
        &self,
        indexes: &[Index],
        nodes: &BTreeMap<NodeId, NodeRecord>,
        relationships: &BTreeMap<RelationshipId, RelationshipRecord>,
        violations: &mut Vec<IntegrityViolation>,
    ) -> Result<(), GraphError> {
        let mut expected = BTreeMap::new();
        for index in indexes {
            let mut documents = 0u64;
            let mut length = 0u64;
            let elements = nodes
                .iter()
                .map(|(id, record)| (id.0, Element::Node(record)))
                .chain(
                    relationships
                        .iter()
                        .map(|(id, record)| (id.0, Element::Relationship(record))),
                );
            let mut blocks: BTreeMap<Vec<u8>, Block> = BTreeMap::new();
            for (element, record) in elements {
                let Some(entry) = index.definition.entry(record) else {
                    continue;
                };
                if let Entry::Keyword(document) = &entry {
                    documents += 1;
                    let terms = document_length(document);
                    length += u64::from(terms);
                    let block = postings::block_of(element);
                    for (term, positions) in document.iter() {
                        blocks
                            .entry(keys::posting_key(index.id, term, block))
                            .or_default()
                            .insert(block, element, positions, terms)?;
                    }
                }
                for (table, key, value) in index.rows(element, &entry) {
                    expected.insert((table, key), value);
                }
            }
            for (key, block) in blocks {
                if let Some(bytes) = block.bytes() {
                    expected.insert((Table::KeywordPostings, key), bytes.to_vec());
                }
            }
            if matches!(index.definition.kind, IndexKind::Keyword { .. }) {
                expected.insert(
                    (Table::KeywordTotals, keys::index_prefix(index.id).to_vec()),
                    encode_totals(documents, length),
                );
            }
        }
        let mut actual = BTreeMap::new();
        for table in ENTRY_TABLES {
            for (key, value) in self.transaction.scan_prefix(table, &[])? {
                actual.insert((table, key), value);
            }
        }
        for (key, block) in self.postings.under(&[]) {
            let at = (Table::KeywordPostings, key);
            match block.bytes() {
                Some(bytes) => actual.insert(at, bytes.to_vec()),
                None => actual.remove(&at),
            };
        }
        for index in indexes {
            if !matches!(
                index.definition.kind,
                IndexKind::Property { unique: true, .. }
            ) {
                continue;
            }
            let prefix = keys::index_prefix(index.id);
            let mut last: Option<(&[u8], u64)> = None;
            for (_, key) in actual
                .range((Table::PropertyEntries, prefix.to_vec())..)
                .map(|(at, _)| at)
                .take_while(|(table, key)| {
                    *table == Table::PropertyEntries && key.starts_with(&prefix)
                })
            {
                let Ok(element) = keys::parse_property_entry_element(key) else {
                    continue;
                };
                let value = &key[..key.len() - 8];
                if let Some((held, first)) = last
                    && held == value
                {
                    violations.push(IntegrityViolation::SharedUniqueValue {
                        index: index.id,
                        elements: (first, element),
                    });
                    break;
                }
                last = Some((value, element));
            }
        }
        let shared = super::check::shared_ids(indexes);
        for ((table, key), value) in &expected {
            match actual.get(&(*table, key.clone())) {
                None => violations.push(IntegrityViolation::MissingIndexEntry {
                    table: *table,
                    key: key.clone(),
                }),
                Some(stored)
                    if stored != value
                        && !super::check::index_id_of(key)
                            .is_some_and(|id| shared.contains(&id)) =>
                {
                    violations.push(IntegrityViolation::WrongIndexEntry {
                        table: *table,
                        key: key.clone(),
                    });
                }
                Some(_) => {}
            }
        }
        for (table, key) in actual.keys() {
            if !expected.contains_key(&(*table, key.clone())) {
                violations.push(IntegrityViolation::UnexpectedIndexEntry {
                    table: *table,
                    key: key.clone(),
                });
            }
        }
        Ok(())
    }

    fn check_counters(
        &self,
        nodes: &BTreeMap<NodeId, NodeRecord>,
        relationships: &BTreeMap<RelationshipId, RelationshipRecord>,
        named: &BTreeSet<(u8, u32)>,
        indexes: &[Index],
        label_sets: &LabelSets,
        violations: &mut Vec<IntegrityViolation>,
    ) -> Result<(), GraphError> {
        let mut check = |counter: Counter, key: &[u8], highest: Option<u64>| {
            let pending = self.counters.iter().find(|(held, _)| held == key);
            let stored = match pending {
                Some((_, next)) => Some(next.to_be_bytes().to_vec()),
                None => self.transaction.get(Table::Metadata, key)?,
            };
            let next = match stored {
                Some(bytes) => match decode_u64(&bytes) {
                    Ok(next) => next,
                    Err(_) => {
                        violations.push(IntegrityViolation::Undecodable {
                            table: Table::Metadata,
                            key: key.to_vec(),
                        });
                        return Ok(());
                    }
                },
                None => 0,
            };
            if let Some(highest) = highest.filter(|highest| next <= *highest) {
                violations.push(IntegrityViolation::CounterNotAboveAllocated { counter, highest });
            }
            Ok::<(), GraphError>(())
        };
        check(
            Counter::NodeId,
            keys::NEXT_NODE_ID_KEY,
            nodes.keys().next_back().map(|id| id.0),
        )?;
        check(
            Counter::RelationshipId,
            keys::NEXT_RELATIONSHIP_ID_KEY,
            relationships.keys().next_back().map(|id| id.0),
        )?;
        check(
            Counter::IndexId,
            keys::NEXT_INDEX_ID_KEY,
            indexes.iter().map(|index| u64::from(index.id)).max(),
        )?;
        check(
            Counter::LabelSetId,
            keys::NEXT_LABEL_SET_KEY,
            label_sets
                .keys()
                .next_back()
                .filter(|set| **set != LabelSetId::EMPTY)
                .map(|set| u64::from(set.0)),
        )?;
        for tag in TOKEN_TAGS {
            let highest = named
                .iter()
                .filter(|(held, _)| *held == tag)
                .map(|(_, id)| u64::from(*id))
                .max();
            check(Counter::Token(tag), &keys::next_token_key(tag), highest)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "integrity.test.rs"]
mod tests;
