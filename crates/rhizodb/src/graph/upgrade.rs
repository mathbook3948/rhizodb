use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use crate::storage::ReadTransaction;
use crate::storage::Storage;
use crate::storage::StorageError;
use crate::storage::Table;
use crate::storage::WriteTransaction;

use super::FORMAT_VERSION;
use super::Graph;
use super::GraphError;
use super::GraphTx;
use super::columns;
use super::decode_u32;
use super::decode_u64;
use super::ids::RelationshipId;
use super::keys;
use super::meta;
use super::meta::LabelSetId;
use super::meta::MetaBytes;
use super::meta::Part;
use super::properties::Folding;
use super::records::RelationshipRecord;
use super::relationships;
use super::relationships::ChunkEdit;
use super::relationships::ChunkRef;

#[cfg(not(test))]
pub(crate) const UPGRADE_BATCH_BYTES: usize = 16 << 20;
#[cfg(test)]
pub(crate) const UPGRADE_BATCH_BYTES: usize = 64 << 10;

/// How many bytes one commit of an upgrade may still write.
#[derive(Debug)]
pub(crate) struct UpgradeBudget {
    spent: usize,
    limit: usize,
}

impl UpgradeBudget {
    pub(crate) fn new(limit: usize) -> Self {
        Self { spent: 0, limit }
    }

    /// Counts `bytes` that a step wrote or holds for the commit.
    pub(crate) fn spend(&mut self, bytes: usize) {
        self.spent = self.spent.saturating_add(bytes);
    }

    /// Whether the step should end its commit after the unit it is in.
    pub(crate) fn full(&self) -> bool {
        self.spent >= self.limit
    }
}

/// A step of an upgrade, run in commits of bounded size from a cursor the step chooses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UpgradeStep {
    RelationshipChunks,
    PostingBlocks,
    Tokenizer,
    RelationshipChecksums,
    RelationshipColumns,
    OrphanColumns,
    LabelSetUses,
    LargeDeltas,
    SingleVectors,
    RelationshipCounts,
}

impl UpgradeStep {
    pub(crate) fn code(self) -> u8 {
        match self {
            Self::RelationshipChunks => 1,
            Self::PostingBlocks => 2,
            Self::Tokenizer => 3,
            Self::RelationshipChecksums => 4,
            Self::RelationshipColumns => 5,
            Self::OrphanColumns => 6,
            Self::LabelSetUses => 7,
            Self::LargeDeltas => 8,
            Self::SingleVectors => 9,
            Self::RelationshipCounts => 10,
        }
    }

    pub(crate) fn of_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::RelationshipChunks),
            2 => Some(Self::PostingBlocks),
            3 => Some(Self::Tokenizer),
            4 => Some(Self::RelationshipChecksums),
            5 => Some(Self::RelationshipColumns),
            6 => Some(Self::OrphanColumns),
            7 => Some(Self::LabelSetUses),
            8 => Some(Self::LargeDeltas),
            9 => Some(Self::SingleVectors),
            10 => Some(Self::RelationshipCounts),
            _ => None,
        }
    }
}

/// Why a scan of an upgrade step stopped before the end of its range.
pub(crate) enum Scan {
    Full,
    Failed(GraphError),
}

impl From<StorageError> for Scan {
    fn from(error: StorageError) -> Self {
        Self::Failed(GraphError::from(error))
    }
}

impl From<GraphError> for Scan {
    fn from(error: GraphError) -> Self {
        Self::Failed(error)
    }
}

impl From<crate::value::DecodeError> for Scan {
    fn from(error: crate::value::DecodeError) -> Self {
        Self::Failed(GraphError::from(error))
    }
}

/// The outcome of a scan that a step may stop once its commit is full.
pub(crate) fn finished(scanned: Result<(), Scan>) -> Result<bool, GraphError> {
    match scanned {
        Ok(()) => Ok(true),
        Err(Scan::Full) => Ok(false),
        Err(Scan::Failed(error)) => Err(error),
    }
}

/// The cursor a key-ordered step returned, refused unless it lies after the one the step began
/// at: a step that went back on damaged pages would repeat its commits forever.
pub(crate) fn advanced(
    cursor: Option<&[u8]>,
    next: Option<Vec<u8>>,
) -> Result<Option<Vec<u8>>, GraphError> {
    match (cursor, &next) {
        (Some(cursor), Some(next)) if next.as_slice() <= cursor => Err(GraphError::Corrupt(
            "an upgrade step stopped at a key that does not follow the one it began at",
        )),
        _ => Ok(next),
    }
}

#[cfg(test)]
#[path = "upgrade.test.rs"]
mod tests;

enum Upgrade {
    Current,
    Unrecorded,
    Steps {
        from: u32,
        plan: Vec<UpgradeStep>,
        at: (usize, Option<Vec<u8>>),
    },
}

pub(super) const UPGRADING: u32 = 1 << 31;

pub(super) const OLDEST_FORMAT_VERSION: u32 = 11;

const RELATIONSHIP_CHUNKS_FORMAT_VERSION: u32 = 12;

const POSTING_BLOCKS_FORMAT_VERSION: u32 = 14;

const RELATIONSHIP_CHECKSUMS_FORMAT_VERSION: u32 = 15;

const RELATIONSHIP_COLUMNS_FORMAT_VERSION: u32 = 16;

const LABEL_SET_USES_FORMAT_VERSION: u32 = 17;

const SINGLE_VECTORS_FORMAT_VERSION: u32 = 18;

const RELATIONSHIP_COUNTS_FORMAT_VERSION: u32 = 21;

const UPGRADE_STEPS: [(u32, UpgradeStep); 9] = [
    (
        RELATIONSHIP_CHUNKS_FORMAT_VERSION,
        UpgradeStep::RelationshipChunks,
    ),
    (POSTING_BLOCKS_FORMAT_VERSION, UpgradeStep::PostingBlocks),
    (
        RELATIONSHIP_CHECKSUMS_FORMAT_VERSION,
        UpgradeStep::RelationshipChecksums,
    ),
    (
        RELATIONSHIP_COLUMNS_FORMAT_VERSION,
        UpgradeStep::RelationshipColumns,
    ),
    (LABEL_SET_USES_FORMAT_VERSION, UpgradeStep::OrphanColumns),
    (LABEL_SET_USES_FORMAT_VERSION, UpgradeStep::LabelSetUses),
    (LABEL_SET_USES_FORMAT_VERSION, UpgradeStep::LargeDeltas),
    (SINGLE_VECTORS_FORMAT_VERSION, UpgradeStep::SingleVectors),
    (
        RELATIONSHIP_COUNTS_FORMAT_VERSION,
        UpgradeStep::RelationshipCounts,
    ),
];

impl<S: Storage> Graph<S> {
    pub(super) fn stored_format(
        tx: &GraphTx<impl ReadTransaction>,
    ) -> Result<Option<(u32, bool)>, GraphError> {
        let found = match tx
            .transaction
            .get(Table::Metadata, keys::FORMAT_VERSION_KEY)?
        {
            None => return Ok(None),
            Some(bytes) => decode_u32(&bytes)?,
        };
        let (version, upgrading) = (found & !UPGRADING, found & UPGRADING != 0);
        if version != FORMAT_VERSION && !(OLDEST_FORMAT_VERSION..FORMAT_VERSION).contains(&version)
        {
            return Err(GraphError::UnsupportedFormatVersion(found));
        }
        Ok(Some((version, upgrading)))
    }

    pub(super) fn pending_format(storage: &S) -> Result<Option<u32>, GraphError> {
        Self::pending_in(&GraphTx::bare(storage.begin_read()?))
    }

    pub(super) fn pending_in(
        tx: &GraphTx<impl ReadTransaction>,
    ) -> Result<Option<u32>, GraphError> {
        let Some((found, upgrading)) = Self::stored_format(tx)? else {
            return Ok(None);
        };
        Ok((upgrading || found != FORMAT_VERSION || !tx.tokenizer_is_current()?).then_some(found))
    }

    pub(super) fn upgrade(storage: &S) -> Result<(), GraphError> {
        if let Upgrade::Current = Self::upgrade_from(&GraphTx::bare(storage.begin_read()?))? {
            return Ok(());
        }
        let mut upgraded = false;
        loop {
            let mut tx = GraphTx::bare(storage.begin_write()?);
            let (from, plan, at) = match Self::upgrade_from(&tx)? {
                Upgrade::Current => {
                    tx.rollback()?;
                    break;
                }
                Upgrade::Unrecorded => {
                    tx.transaction.put(
                        Table::Metadata,
                        keys::FORMAT_VERSION_KEY,
                        &FORMAT_VERSION.to_be_bytes(),
                    )?;
                    tx.record_current_tokenizer()?;
                    return tx.commit();
                }
                Upgrade::Steps { from, plan, at } => (from, plan, at),
            };
            let mut budget = UpgradeBudget::new(UPGRADE_BATCH_BYTES);
            let next = match plan.get(at.0) {
                Some(step) => tx.run_upgrade_step(*step, at.1.as_deref(), &mut budget)?,
                None => None,
            };
            let at = match next {
                Some(cursor) => (at.0, Some(cursor)),
                None => (at.0 + 1, None),
            };
            upgraded = true;
            match plan.get(at.0) {
                Some(step) => {
                    let mut progress = FORMAT_VERSION.to_be_bytes().to_vec();
                    progress.push(step.code());
                    if let Some(cursor) = &at.1 {
                        progress.push(1);
                        progress.extend_from_slice(cursor);
                    }
                    tx.transaction
                        .put(Table::Metadata, keys::UPGRADE_PROGRESS_KEY, &progress)?;
                    tx.transaction.put(
                        Table::Metadata,
                        keys::FORMAT_VERSION_KEY,
                        &(from | UPGRADING).to_be_bytes(),
                    )?;
                    tx.commit()?;
                }
                None => {
                    tx.transaction
                        .delete(Table::Metadata, keys::UPGRADE_PROGRESS_KEY)?;
                    tx.record_current_tokenizer()?;
                    tx.transaction.put(
                        Table::Metadata,
                        keys::FORMAT_VERSION_KEY,
                        &FORMAT_VERSION.to_be_bytes(),
                    )?;
                    tx.commit()?;
                    break;
                }
            }
        }
        if upgraded {
            storage.checkpoint()?;
        }
        Ok(())
    }

    fn upgrade_from(tx: &GraphTx<impl ReadTransaction>) -> Result<Upgrade, GraphError> {
        let Some((from, upgrading)) = Self::stored_format(tx)? else {
            return Ok(Upgrade::Unrecorded);
        };
        let tokenizer = !tx.tokenizer_is_current()?;
        if !upgrading && from == FORMAT_VERSION && !tokenizer {
            return Ok(Upgrade::Current);
        }
        let plan: Vec<UpgradeStep> = UPGRADE_STEPS
            .iter()
            .filter(|(below, _)| from < *below)
            .map(|(_, step)| *step)
            .chain(tokenizer.then_some(UpgradeStep::Tokenizer))
            .collect();
        let at = match tx
            .transaction
            .get(Table::Metadata, keys::UPGRADE_PROGRESS_KEY)?
        {
            Some(progress) if upgrading => {
                let (target, rest) = progress
                    .split_first_chunk::<4>()
                    .ok_or(GraphError::Corrupt("an upgrade's progress names no target"))?;
                let target = u32::from_be_bytes(*target);
                if target > FORMAT_VERSION {
                    return Err(GraphError::UnsupportedFormatVersion(target));
                }
                let (code, cursor) = rest
                    .split_first()
                    .ok_or(GraphError::Corrupt("an upgrade's progress names no step"))?;
                let index = UpgradeStep::of_code(*code)
                    .and_then(|step| plan.iter().position(|planned| *planned == step))
                    .ok_or(GraphError::Corrupt(
                        "an upgrade's progress names no planned step",
                    ))?;
                let unknown_to_target = plan.iter().position(|planned| {
                    UPGRADE_STEPS
                        .iter()
                        .any(|(below, step)| step == planned && *below > target)
                });
                match unknown_to_target {
                    Some(first) if first < index => (first, None),
                    _ => (index, (!cursor.is_empty()).then(|| cursor[1..].to_vec())),
                }
            }
            _ => (0, None),
        };
        Ok(Upgrade::Steps { from, plan, at })
    }

    pub(super) fn ready(&self) -> Result<(), GraphError> {
        match self.pending.load(Ordering::Acquire) {
            0 => Ok(()),
            found => Err(GraphError::UpgradePending(found)),
        }
    }

    /// Makes the graph wait for its writer's upgrade of the graph format `found` before it
    /// serves reads, ahead of changes that leave it in that format.
    ///
    /// It marks the graph pending before it counts the wait, both before the apply publishes the
    /// format, so a read that loads the count after it changed finds the graph pending at its
    /// first check, and a read that loaded it before finds it changed once its snapshot holds the
    /// format and checks that snapshot.
    pub(crate) fn wait_for_upgrade(&self, found: u32) {
        self.pending.store(found, Ordering::SeqCst);
        #[cfg(test)]
        self.reached(2);
        self.upgrades.fetch_add(1, Ordering::SeqCst);
    }

    /// Whether the graph waits for its writer's upgrade before it serves reads.
    pub(crate) fn upgrade_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire) != 0
    }

    /// Ends the wait for an upgrade once the file holds this build's format and tokenizer: as
    /// the writer it upgrades the graph itself, and otherwise it reads whether the writer's
    /// upgrade arrived. The index definitions are reloaded before any reader begins.
    pub(crate) fn finish_pending_upgrade(&self, as_writer: bool) -> Result<(), GraphError> {
        if !self.upgrade_pending() {
            return Ok(());
        }
        if as_writer {
            Self::upgrade(&self.storage)?;
        } else if let Some(found) = Self::pending_format(&self.storage)? {
            self.pending.store(found, Ordering::Release);
            return Ok(());
        }
        self.republish_index_definitions(|_| ())?;
        self.start_groups_over();
        self.pending.store(0, Ordering::Release);
        Ok(())
    }
}

impl<T: WriteTransaction> GraphTx<T> {
    pub(super) fn run_upgrade_step(
        &mut self,
        step: UpgradeStep,
        cursor: Option<&[u8]>,
        budget: &mut UpgradeBudget,
    ) -> Result<Option<Vec<u8>>, GraphError> {
        let next = match step {
            UpgradeStep::RelationshipChunks => {
                return self.move_relationships_to_chunks_from(budget);
            }
            UpgradeStep::Tokenizer => return self.rebuild_keyword_indexes_from(cursor, budget),
            UpgradeStep::PostingBlocks => self.move_postings_to_blocks_from(cursor, budget)?,
            UpgradeStep::RelationshipChecksums | UpgradeStep::RelationshipColumns => {
                self.upgrade_relationship_chunks_from(cursor, budget)?
            }
            UpgradeStep::OrphanColumns => self.drop_orphan_columns_from(cursor, budget)?,
            UpgradeStep::LabelSetUses => self.count_label_set_uses_from(cursor, budget)?,
            UpgradeStep::LargeDeltas => self.fold_deltas_from(cursor, budget, Folding::Large)?,
            UpgradeStep::SingleVectors => self.narrow_vectors_from(cursor, budget)?,
            UpgradeStep::RelationshipCounts => self.count_relationships_from(cursor, budget)?,
        };
        advanced(cursor, next)
    }

    fn move_relationships_to_chunks_from(
        &mut self,
        budget: &mut UpgradeBudget,
    ) -> Result<Option<Vec<u8>>, GraphError> {
        let mut chunks: BTreeMap<u64, ChunkEdit> = BTreeMap::new();
        let mut next = None;
        let complete = finished(self.transaction.visit_prefix(
            Table::Relationships,
            &[],
            |key, value| {
                let (chunk, slot) = relationships::locate(RelationshipId(decode_u64(key)?));
                if budget.full() && !chunks.contains_key(&chunk) {
                    next = Some(chunk);
                    return Err(Scan::Full);
                }
                budget.spend(key.len() + value.len());
                let record = RelationshipRecord::decode(value)?;
                chunks
                    .entry(chunk)
                    .or_default()
                    .set(slot, Some(&record.encode()))?;
                Ok(())
            },
        ))?;
        let Some(last) = chunks.keys().next_back().copied() else {
            return Ok(None);
        };
        for (chunk, edit) in chunks {
            let key = relationships::chunk_key(chunk);
            if let Some(bytes) = edit.encode(&key)? {
                self.transaction
                    .put(Table::RelationshipChunks, &key, &bytes)?;
            }
        }
        let end = last.checked_add(1).map_or([0xff; 9].to_vec(), |after| {
            keys::element_key(relationships::relationship_at(after, 0).0).to_vec()
        });
        self.transaction
            .delete_range(Table::Relationships, &[], &end)?;
        Ok((!complete).then(|| next.map_or_else(Vec::new, |chunk| chunk.to_be_bytes().to_vec())))
    }

    fn upgrade_relationship_chunks_from(
        &mut self,
        cursor: Option<&[u8]>,
        budget: &mut UpgradeBudget,
    ) -> Result<Option<Vec<u8>>, GraphError> {
        let mut upgraded = Vec::new();
        let mut next = None;
        let complete = finished(self.transaction.visit_range(
            Table::RelationshipChunks,
            cursor.unwrap_or_default(),
            &[0xff; 9],
            |key, value| {
                if budget.full() {
                    next = Some(key.to_vec());
                    return Err(Scan::Full);
                }
                if let Some(bytes) = relationships::upgrade(key, value)? {
                    budget.spend(key.len() + bytes.len());
                    upgraded.push((key.to_vec(), bytes));
                }
                Ok(())
            },
        ))?;
        for (key, bytes) in upgraded {
            self.transaction
                .put(Table::RelationshipChunks, &key, &bytes)?;
        }
        Ok(if complete { None } else { next })
    }

    pub(super) fn count_relationships_from(
        &mut self,
        cursor: Option<&[u8]>,
        budget: &mut UpgradeBudget,
    ) -> Result<Option<Vec<u8>>, GraphError> {
        if cursor.is_none() {
            self.transaction.delete_range(
                Table::Metadata,
                &keys::relationship_count_key(0),
                &[keys::RELATIONSHIP_COUNT_PREFIX, &[0xff; 5]].concat(),
            )?;
        }
        let mut counts: BTreeMap<u32, u64> = BTreeMap::new();
        let mut next = None;
        let complete = finished(self.transaction.visit_range(
            Table::RelationshipChunks,
            cursor.unwrap_or_default(),
            &[0xff; 9],
            |key, value| {
                if budget.full() {
                    next = Some(key.to_vec());
                    return Err(Scan::Full);
                }
                budget.spend(key.len() + value.len());
                for rel_type in ChunkRef::parse(key, value)?.rel_types() {
                    *counts.entry(rel_type?).or_default() += 1;
                }
                Ok(())
            },
        ))?;
        for (rel_type, count) in counts {
            let key = keys::relationship_count_key(rel_type);
            let count = self.stored_relationship_count(&key)? + count;
            self.transaction
                .put(Table::Metadata, &key, &count.to_be_bytes())?;
        }
        Ok(if complete { None } else { next })
    }

    fn drop_orphan_columns_from(
        &mut self,
        cursor: Option<&[u8]>,
        budget: &mut UpgradeBudget,
    ) -> Result<Option<Vec<u8>>, GraphError> {
        let mut orphans = Vec::new();
        let mut next = None;
        let mut seen: Option<(u64, bool)> = None;
        let transaction = &self.transaction;
        let complete = finished(transaction.visit_range_peek(
            Table::NodeColumns,
            cursor.unwrap_or_default(),
            &[0xff],
            |key, _| {
                let group = match columns::parse_key(key)? {
                    columns::ColumnKey::Segment { group, .. }
                    | columns::ColumnKey::Chunk { group, .. }
                    | columns::ColumnKey::Delta { group, .. }
                    | columns::ColumnKey::Erase { group } => group,
                };
                let orphan = match seen {
                    Some((known, orphan)) if known == group => orphan,
                    _ => {
                        let orphan = transaction
                            .get(Table::NodeChunks, &meta::meta_key(group))?
                            .is_none();
                        seen = Some((group, orphan));
                        orphan
                    }
                };
                if orphan {
                    if budget.full() {
                        next = Some(key.to_vec());
                        return Err(Scan::Full);
                    }
                    budget.spend(key.len());
                    orphans.push(key.to_vec());
                }
                Ok(())
            },
        ))?;
        for key in orphans {
            self.transaction.delete(Table::NodeColumns, &key)?;
        }
        Ok(if complete { None } else { next })
    }

    fn count_label_set_uses_from(
        &mut self,
        cursor: Option<&[u8]>,
        budget: &mut UpgradeBudget,
    ) -> Result<Option<Vec<u8>>, GraphError> {
        let mut groups = Vec::new();
        self.transaction
            .visit_prefix(Table::NodeChunks, &[], |key, _| {
                if let Some((group, Part::Chunk)) = meta::parse_key(key)? {
                    groups.push(group);
                }
                Ok::<(), GraphError>(())
            })?;
        let mut uses: BTreeMap<LabelSetId, u64> = BTreeMap::new();
        for group in groups {
            let Some((chunk, deltas)) = self.stored_group(group)? else {
                continue;
            };
            let mut named: BTreeSet<LabelSetId> =
                MetaBytes::trusted(&chunk)?.head().dictionary().collect();
            named.extend(deltas.iter().filter_map(|delta| delta.after));
            named.remove(&LabelSetId::EMPTY);
            for set in named {
                *uses.entry(set).or_default() += 1;
            }
        }
        let mut writes = Vec::new();
        let mut next = None;
        let complete = finished(self.transaction.visit_range(
            Table::LabelSetByTokens,
            cursor.unwrap_or_default(),
            &[0xff; 5],
            |key, value| {
                if budget.full() {
                    next = Some(key.to_vec());
                    return Err(Scan::Full);
                }
                let set = value
                    .first_chunk::<4>()
                    .map(|id| LabelSetId(u32::from_be_bytes(*id)))
                    .ok_or(GraphError::Corrupt("a label set entry names no ID"))?;
                budget.spend(key.len() + 12);
                writes.push((
                    key.to_vec(),
                    set,
                    uses.get(&set).copied().unwrap_or_default(),
                ));
                Ok(())
            },
        ))?;
        for (key, set, uses) in writes {
            if uses == 0 {
                self.transaction
                    .delete(Table::LabelSets, &set.0.to_be_bytes())?;
                self.transaction.delete(Table::LabelSetByTokens, &key)?;
            } else {
                self.transaction.put(
                    Table::LabelSetByTokens,
                    &key,
                    &meta::encode_set_uses(set, uses),
                )?;
            }
        }
        Ok(if complete { None } else { next })
    }
}
