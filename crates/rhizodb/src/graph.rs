use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::btree_map;
use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread;
use std::thread::ThreadId;

use crate::storage::Peek;
use crate::storage::ReadTransaction;
use crate::storage::Storage;
use crate::storage::StorageError;
use crate::storage::Table;
use crate::storage::WriteTransaction;
use crate::value::DecodeError;
use crate::value::PropertyValue;
use crate::value::Reader;

mod adjacency;
mod budget;
mod check;
mod checksum;
mod columns;
mod dump;
#[cfg(any(test, fuzzing))]
pub(crate) mod fuzz;
mod ids;
mod index;
#[cfg(test)]
pub(crate) mod integrity;
mod keys;
mod meta;
mod postings;
mod properties;
mod records;
mod relationships;
mod tokenize;
mod upgrade;
mod value_key;
mod written;

pub(crate) use adjacency::AdjacencyReader;
pub(crate) use adjacency::Adjacents;
pub(crate) use adjacency::FoundAdjacent;
pub(crate) use budget::KeyHasher;
pub(crate) use columns::Cell;
pub(crate) use columns::ColumnReader;
pub(crate) use columns::Quick;
pub(crate) use columns::Text;
pub(crate) use ids::Label;
pub use ids::NodeId;
pub(crate) use ids::PropertyKey;
pub use ids::RelationshipId;
pub(crate) use ids::RelationshipType;
pub(crate) use ids::Token;
pub(crate) use ids::TokenKind;
pub(crate) use index::ElementKind;
pub(crate) use index::IndexDefinition;
pub use index::IndexDetails;
pub use index::IndexInfo;
pub(crate) use index::IndexKind;
pub use index::IndexTarget;
pub(crate) use index::Ranked;
pub(crate) use index::Target;
pub use index::VectorMetric;
pub(crate) use meta::LabelReader;
#[cfg(test)]
pub(crate) use meta::SLOTS;
pub(crate) use meta::row_group;
use properties::Folding;
pub(crate) use properties::ScanGroup;
pub(crate) use records::NodeRecord;
pub(crate) use records::Properties;
pub(crate) use records::RelationshipRecord;
pub(crate) use relationships::Batch as RelationshipBatch;
pub(crate) use relationships::CHUNK_SLOTS as RELATIONSHIP_CHUNK_SLOTS;
pub(crate) use relationships::ChunkReader;
pub(crate) use relationships::SCANNED_KEYS as SCANNED_RELATIONSHIP_KEYS;
pub(crate) use relationships::slots as relationship_slots;
pub(crate) use value_key::Bound;
pub(crate) use value_key::Compared;
pub(crate) use value_key::KeyRange;
pub(crate) use value_key::compared;

use adjacency::Edge;
use adjacency::Entries;
use adjacency::Entry;
use adjacency::Lazy;
use adjacency::SegmentEdit;
use adjacency::SegmentEdits;
use adjacency::SegmentId;
use adjacency::Side;
use adjacency::SlotRead;
use budget::Budgeted;
use budget::SHARED_META_BUDGET;
use budget::SHARED_PARTS_BUDGET;
use budget::Weigh;
use columns::ColumnsEdit;
use index::Element;
use meta::Delta;
use meta::Flush;
use meta::GroupEdit;
use meta::LabelSetCache;
use meta::LabelSetId;
use meta::Meta;
use meta::MetaBytes;
use meta::MetaHead;
use meta::Part;
use meta::Slot;
use meta::Stored;
use meta::StoredMeta;
use relationships::ChunkEdit;
use relationships::ChunkRef;
use relationships::Ends;
use relationships::SCANNED_KEYS;
use upgrade::UPGRADE_BATCH_BYTES;
use upgrade::UpgradeBudget;
use upgrade::UpgradeStep;
use written::Recorded;
use written::Written;

pub(crate) const FORMAT_VERSION: u32 = 21;

/// The node and relationship counters never pass this, so every ID and next ID that a query
/// returns or a dump writes fits a 64-bit signed integer, and the highest ID is one below it.
pub(crate) const ELEMENT_ID_END: u64 = i64::MAX as u64;

/// The graph format and keyword tokenizer of this build in one word, which every process of a
/// multi-process session must share.
pub(crate) fn build_identity() -> u64 {
    twox_hash::XxHash3_64::oneshot_with_seed(u64::from(FORMAT_VERSION), tokenize::fingerprint())
}

/// The graph format a write of `value` under `key` of the metadata table records, when it is
/// newer than this build reads.
pub(crate) fn newer_format_put(key: &[u8], value: &[u8]) -> Option<u32> {
    if key != keys::FORMAT_VERSION_KEY {
        return None;
    }
    let version = u32::from_be_bytes(value.try_into().ok()?);
    (version & UPGRADING == 0 && version > FORMAT_VERSION).then_some(version)
}

/// The graph format a write of `value` under `key` of the metadata table leaves for its writer
/// to upgrade: an older format version, an upgrade still under way, or this build's for another
/// tokenizer.
pub(crate) fn older_format_put(key: &[u8], value: &[u8]) -> Option<u32> {
    if key == keys::FORMAT_VERSION_KEY {
        let version = u32::from_be_bytes(value.try_into().ok()?);
        if version & UPGRADING != 0 {
            return Some(version & !UPGRADING);
        }
        return (version < FORMAT_VERSION).then_some(version);
    }
    (key == keys::TOKENIZER_KEY && value != tokenize::fingerprint()).then_some(FORMAT_VERSION)
}

enum Upgrade {
    Current,
    Unrecorded,
    Steps {
        from: u32,
        plan: Vec<UpgradeStep>,
        at: (usize, Option<Vec<u8>>),
    },
}

const UPGRADING: u32 = 1 << 31;
const OLDEST_FORMAT_VERSION: u32 = 11;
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
const HELD_RELATIONSHIP_BYTES: usize = 4 << 20;
const LABEL_SET_MISSING: GraphError =
    GraphError::Corrupt("a node has a label set that is not stored by its labels");
const ENTRIES_OUT_OF_ORDER: GraphError =
    GraphError::Corrupt("the adjacency entries of a segment are out of order");

#[derive(Debug)]
pub(crate) enum GraphError {
    Storage(StorageError),
    Decode(DecodeError),
    Corrupt(&'static str),
    UnsupportedFormatVersion(u32),
    UpgradePending(u32),
    IdSpaceExhausted,
    NodeNotFound(NodeId),
    RelationshipNotFound(RelationshipId),
    NodeHasRelationships(NodeId),
    WriterOnThisThread,
    IndexNotFound(String, &'static str),
    IndexExists(String),
    InvalidIndex(&'static str),
    UniqueViolation {
        index: String,
        property: String,
        element: ElementKind,
        elements: (u64, u64),
    },
    InvalidQueryVector(String),
    NotWriter(&'static str),
    ReadOnly(&'static str),
    ImportIncomplete,
}

/// What a graph may write as it opens its storage and afterwards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    /// Records the format version and upgrades an older format, and takes local writes.
    Writer,
    /// Refuses every local write, and so fails instead of writing an upgrade.
    Replica,
    /// Over storage that takes no write at all, which fails instead of writing an upgrade.
    ReadOnly,
}

impl fmt::Display for GraphError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(error) => write!(formatter, "{error}"),
            Self::Decode(error) => write!(formatter, "stored data is unreadable: {error}"),
            Self::Corrupt(what) => write!(formatter, "stored data is inconsistent: {what}"),
            Self::UnsupportedFormatVersion(found) => {
                write!(formatter, "unsupported database format version {found}")
            }
            Self::UpgradePending(found) if *found == FORMAT_VERSION => write!(
                formatter,
                "the database's keyword indexes follow another tokenizer, which this build reads \
                 only once the database's writer rebuilds them"
            ),
            Self::UpgradePending(found) => write!(
                formatter,
                "the database holds graph format {found}, which this build reads only once the \
                 database's writer upgrades it to format {FORMAT_VERSION}"
            ),
            Self::IdSpaceExhausted => write!(formatter, "no identifiers left to allocate"),
            Self::ImportIncomplete => write!(
                formatter,
                "an import into this database did not finish, so it holds only part of its \
                 dump: delete the file and import the dump into a new one"
            ),
            Self::NodeNotFound(node) => write!(formatter, "node {} does not exist", node.0),
            Self::RelationshipNotFound(relationship) => {
                write!(formatter, "relationship {} does not exist", relationship.0)
            }
            Self::NodeHasRelationships(node) => {
                write!(formatter, "node {} still has relationships", node.0)
            }
            Self::WriterOnThisThread => write!(
                formatter,
                "this thread already holds the open write transaction, so another would wait forever"
            ),
            Self::IndexNotFound(name, kind) => {
                write!(formatter, "there is no {kind} named `{name}`")
            }
            Self::IndexExists(name) => write!(
                formatter,
                "an index named `{name}` already exists with another definition"
            ),
            Self::InvalidIndex(reason) => write!(formatter, "invalid index: {reason}"),
            Self::UniqueViolation {
                index,
                property,
                element,
                elements: (first, second),
            } => {
                let (first_word, second_word) = match element {
                    ElementKind::Node => ("nodes", "node"),
                    ElementKind::Relationship => ("relationships", "relationship"),
                };
                write!(
                    formatter,
                    "{first_word} {first} and {second} hold the same `{property}`, which the \
                     unique index `{index}` allows only one {second_word} to hold"
                )
            }
            Self::InvalidQueryVector(reason) => write!(formatter, "invalid query vector: {reason}"),
            Self::NotWriter(what) => {
                write!(formatter, "a database that is not the writer cannot {what}")
            }
            Self::ReadOnly(what) => write!(
                formatter,
                "a database opened read-only cannot {what}; open it once for writing to do so"
            ),
        }
    }
}

impl Error for GraphError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::Decode(error) => Some(error),
            _ => None,
        }
    }
}

impl From<StorageError> for GraphError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<DecodeError> for GraphError {
    fn from(error: DecodeError) -> Self {
        Self::Decode(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Direction {
    Outgoing,
    Incoming,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Adjacent {
    pub(crate) relationship: RelationshipId,
    pub(crate) rel_type: Token<RelationshipType>,
    pub(crate) other: NodeId,
}

#[cfg(test)]
pub(crate) struct ReadHook(Option<Arc<dyn Fn(u8) + Send + Sync>>);

#[cfg(test)]
impl fmt::Debug for ReadHook {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ReadHook")
    }
}

#[derive(Debug)]
pub(crate) struct Graph<S> {
    storage: S,
    writers: Arc<Writers>,
    replica: AtomicBool,
    pending: AtomicU32,
    upgrades: AtomicU64,
    #[cfg(test)]
    read_hook: Mutex<ReadHook>,
    committed_index_definitions: Arc<CommittedCatalog>,
    committed_tokens: Arc<CommittedTokens>,
    committed_label_sets: Arc<LabelSetCache>,
    committed_groups: Arc<SharedGroupStates>,
    followed: AtomicU64,
}

pub(crate) type SharedGroupStates = Mutex<GroupStates>;

/// What this process knows of each row group as of the newest state it committed or caught up
/// with: how many property column deltas the group stores, and its node meta as a reader loaded
/// it lately. Every commit of this process that changed a group's deltas or its node meta since
/// `floor` is recorded at its position in the log, so a reader whose snapshot is at or past both
/// the floor and a group's last change reads the count recorded for it, and shares node meta
/// loaded in a snapshot also at or past that change. Catching up with another process, or
/// anything else that changes the file outside, starts over from the position the store reads
/// then.
///
/// For the writer it also keeps each group's node meta as the last commit of this process stored
/// it. The writer takes that without looking at positions, since only this process's commits put
/// it there and every change outside them starts the states over, which forgets it.
#[derive(Debug)]
pub(crate) struct GroupStates {
    floor: Option<u64>,
    groups: BTreeMap<u64, GroupState>,
    meta: Budgeted<u64, LoadedAt>,
    newest_meta: Budgeted<u64, Stored>,
    parts: Budgeted<PartId, PartAt>,
    outside: usize,
}

/// A part of a property column segment: its group, key, segment, and part.
pub(crate) type PartId = (u64, Token<PropertyKey>, usize, usize);

/// The bytes of a stored segment part, checked, or `None` when nothing is stored under its key.
pub(crate) type CheckedPart = Option<Arc<[u8]>>;

#[derive(Debug)]
struct PartAt {
    at: u64,
    bytes: CheckedPart,
}

impl Weigh for PartAt {
    fn weight(&self) -> usize {
        self.bytes.as_ref().map_or(0, |bytes| bytes.len())
    }
}

#[derive(Debug)]
struct LoadedAt {
    at: u64,
    meta: meta::Loaded,
}

impl Weigh for LoadedAt {
    fn weight(&self) -> usize {
        self.meta.weight()
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct GroupState {
    columns_changed: Change,
    deltas: Option<usize>,
    dead: Option<u16>,
    meta_changed: Change,
}

#[derive(Clone, Copy, Debug, Default)]
enum Change {
    #[default]
    Unrecorded,
    Unplaced,
    At(u64),
}

impl Change {
    fn of(at: Option<u64>) -> Self {
        at.map_or(Self::Unplaced, Self::At)
    }

    fn seen_by(self, at: u64) -> bool {
        match self {
            Self::Unrecorded => true,
            Self::Unplaced => false,
            Self::At(changed) => changed <= at,
        }
    }

    fn shares(self, at: u64, read: u64) -> bool {
        self.seen_by(at) && self.seen_by(read)
    }
}

impl GroupStates {
    pub(crate) fn starting_at(floor: Option<u64>) -> Self {
        Self {
            floor,
            groups: BTreeMap::new(),
            meta: Budgeted::new(SHARED_META_BUDGET),
            newest_meta: Budgeted::new(SHARED_META_BUDGET),
            parts: Budgeted::new(SHARED_PARTS_BUDGET),
            outside: 0,
        }
    }

    /// Forgets every count and all node meta, and records changes from `floor` on, or records
    /// nothing for a reader to trust when it is `None` or while work outside graph transactions
    /// runs.
    pub(crate) fn reset(&mut self, floor: Option<u64>) {
        self.floor = floor.filter(|_| self.outside == 0);
        self.groups.clear();
        self.meta = Budgeted::new(SHARED_META_BUDGET);
        self.newest_meta = Budgeted::new(SHARED_META_BUDGET);
        self.parts = Budgeted::new(SHARED_PARTS_BUDGET);
    }

    /// Forgets every count and leaves none for a reader to trust until each work outside graph
    /// transactions begun so far has ended.
    pub(crate) fn begin_outside(&mut self) {
        self.outside += 1;
        self.reset(None);
    }

    /// Ends one work outside graph transactions, and records changes from `floor` on once none
    /// is left running.
    pub(crate) fn end_outside(&mut self, floor: Option<u64>) {
        self.outside = self.outside.saturating_sub(1);
        self.reset(floor);
    }

    /// The deltas of `group` as the newest state holds them, for the writer, which reads it.
    /// With the count its erase mark holds, or 0 when it has none.
    pub(crate) fn newest(&self, group: u64) -> Option<(usize, u16)> {
        let state = self.groups.get(&group)?;
        Some((state.deltas?, state.dead?))
    }

    /// The node meta of `group` as the newest state stores it, for the writer, when a commit of
    /// this process left it.
    pub(crate) fn newest_meta(&mut self, group: u64) -> Option<Stored> {
        self.newest_meta.get(&group).cloned()
    }

    /// Records the groups whose columns or node meta a commit at position `at` wrote, the
    /// deltas each group holds after it, and the node meta it stores of each group it edited, or,
    /// when the commit has no position, forgets what a reader could trust. A commit that wrote a
    /// range spanning groups starts the states over from its position.
    pub(crate) fn committed(
        &mut self,
        at: Option<u64>,
        counts: BTreeMap<u64, (usize, u16)>,
        stored: BTreeMap<u64, Stored>,
        written: Written,
    ) {
        if written.spanning {
            self.reset(at);
            return;
        }
        if at.is_none() {
            self.floor = None;
        }
        for group in written.meta {
            self.groups.entry(group).or_default().meta_changed = Change::of(at);
            self.meta.remove(&group);
            self.newest_meta.remove(&group);
        }
        for (group, stored) in stored {
            self.newest_meta.insert(group, stored);
        }
        for group in written.columns {
            let state = self.groups.entry(group).or_default();
            state.columns_changed = Change::of(at);
            state.deltas = None;
            state.dead = None;
        }
        for (group, (deltas, dead)) in counts {
            let state = self.groups.entry(group).or_default();
            state.columns_changed = Change::of(at);
            state.deltas = Some(deltas);
            state.dead = Some(dead);
        }
    }

    fn columns_changed(&self, group: u64) -> Change {
        self.groups
            .get(&group)
            .map_or(Change::Unrecorded, |state| state.columns_changed)
    }

    fn meta_changed(&self, group: u64) -> Change {
        self.groups
            .get(&group)
            .map_or(Change::Unrecorded, |state| state.meta_changed)
    }

    /// The deltas of `group` in the snapshot at position `at`, with the count its erase mark
    /// holds, or 0 when it has none, when nothing this process does not know of changed them
    /// between the floor and `at`.
    pub(crate) fn at(&self, group: u64, at: u64) -> Option<(usize, u16)> {
        if self.floor.is_none_or(|floor| floor > at) {
            return None;
        }
        let state = self.groups.get(&group)?;
        match state.columns_changed {
            Change::At(changed) if changed <= at => Some((state.deltas?, state.dead?)),
            _ => None,
        }
    }

    /// Keeps `deltas` as the count of `group`, and `dead` as the count its erase mark holds, or
    /// 0 when it has none, read in the snapshot at position `at`, when that snapshot holds the
    /// group's newest deltas.
    pub(crate) fn learn(&mut self, group: u64, at: u64, deltas: usize, dead: u16) {
        if let Some(state) = self.newest_columns(group, at) {
            state.deltas = Some(deltas);
            state.dead = Some(dead);
        }
    }

    fn newest_columns(&mut self, group: u64, at: u64) -> Option<&mut GroupState> {
        let floor = self.floor.filter(|floor| *floor <= at)?;
        let state = self.groups.entry(group).or_default();
        if let Change::Unrecorded = state.columns_changed {
            state.columns_changed = Change::At(floor);
        }
        match state.columns_changed {
            Change::At(changed) if changed <= at => Some(state),
            _ => None,
        }
    }

    /// The node meta of `group` in the snapshot at position `at`, when a reader loaded it in a
    /// snapshot that holds the same node meta.
    pub(crate) fn meta_at(&mut self, group: u64, at: u64) -> Option<meta::Loaded> {
        if self.floor.is_none_or(|floor| floor > at) {
            return None;
        }
        let changed = self.meta_changed(group);
        let loaded = self.meta.get(&group)?;
        changed.shares(at, loaded.at).then(|| loaded.meta.clone())
    }

    /// The segment part `part` in the snapshot at position `at`, when a reader read it in a
    /// snapshot that holds the same columns of its group.
    pub(crate) fn part_at(&mut self, part: PartId, at: u64) -> Option<CheckedPart> {
        if self.floor.is_none_or(|floor| floor > at) {
            return None;
        }
        let changed = self.columns_changed(part.0);
        let read = self.parts.get(&part)?;
        changed.shares(at, read.at).then(|| read.bytes.clone())
    }

    /// Keeps `bytes` as segment part `part`, read in the snapshot at position `at`, when no
    /// change to its group's columns this process knows of came after that snapshot.
    pub(crate) fn learn_part(&mut self, part: PartId, at: u64, bytes: &CheckedPart) {
        if self.floor.is_none_or(|floor| floor > at) {
            return;
        }
        if !self.columns_changed(part.0).seen_by(at) {
            return;
        }
        self.parts.insert(
            part,
            PartAt {
                at,
                bytes: bytes.clone(),
            },
        );
    }

    /// Keeps `meta` as the node meta of `group`, loaded in the snapshot at position `at`, when
    /// no change this process knows of came after that snapshot.
    pub(crate) fn learn_meta(&mut self, group: u64, at: u64, meta: &meta::Loaded) {
        if self.floor.is_none_or(|floor| floor > at) {
            return;
        }
        if !self.meta_changed(group).seen_by(at) {
            return;
        }
        self.meta.insert(
            group,
            LoadedAt {
                at,
                meta: meta.clone(),
            },
        );
    }
}

/// The tokens of every name space by name and by ID, as committed. A committed token never
/// changes, and no element of a snapshot taken before a token was committed refers to it.
#[derive(Debug, Default)]
pub(crate) struct CommittedTokens {
    spaces: RwLock<[TokenSpace; 3]>,
}

#[derive(Debug, Default)]
struct TokenSpace {
    by_name: HashMap<Arc<str>, u32>,
    by_id: HashMap<u32, Arc<str>>,
}

impl CommittedTokens {
    fn get<K: TokenKind>(&self, name: &str) -> Option<Token<K>> {
        let spaces = self.spaces.read().unwrap_or_else(PoisonError::into_inner);
        spaces
            .get(usize::from(K::TAG))?
            .by_name
            .get(name)
            .map(|id| Token::new(*id))
    }

    fn name<K: TokenKind>(&self, token: Token<K>) -> Option<Arc<str>> {
        let spaces = self.spaces.read().unwrap_or_else(PoisonError::into_inner);
        spaces
            .get(usize::from(K::TAG))?
            .by_id
            .get(&token.id())
            .cloned()
    }

    fn insert<K: TokenKind>(&self, name: Arc<str>, token: Token<K>) {
        let mut spaces = self.spaces.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(space) = spaces.get_mut(usize::from(K::TAG)) {
            space.by_id.insert(token.id(), Arc::clone(&name));
            space.by_name.insert(name, token.id());
        }
    }
}

struct FinishOnUnwind<'a, S: Storage>(&'a Graph<S>);

impl<S: Storage> Drop for FinishOnUnwind<'_, S> {
    fn drop(&mut self) {
        if thread::panicking() {
            drop(self.0.finish_pending_upgrade(false));
        }
    }
}

struct EndOutside<'a, S: Storage>(&'a Graph<S>);

impl<S: Storage> Drop for EndOutside<'_, S> {
    fn drop(&mut self) {
        let mut states = lock(&self.0.committed_groups);
        let floor = self.0.storage.position();
        states.end_outside(floor);
    }
}

impl<S: Storage> Graph<S> {
    /// Records the format version on first open, upgrades a database written in an older
    /// version to the current one, and rejects a database written in a newer version or one
    /// older than the oldest it upgrades. Keyword indexes built by another tokenizer are rebuilt
    /// as the upgrade's last step, in commits of bounded size like its other steps.
    #[cfg(test)]
    pub(crate) fn open(storage: S) -> Result<Self, GraphError> {
        Self::open_as(storage, Access::Writer)
    }

    /// Opens the graph as [`Graph::open`] does, or, for any `access` but a writer's, without
    /// writing the format version or an upgrade: a replica of an older format or tokenizer opens
    /// waiting for its writer's upgrade, and a graph opened read-only reads the current format
    /// and tokenizer only, since the graph reads no older layout as it is.
    pub(crate) fn open_as(storage: S, access: Access) -> Result<Self, GraphError> {
        if access == Access::ReadOnly {
            let tx = GraphTx::bare(storage.begin_read()?);
            let found = Self::stored_format(&tx)?;
            if found.is_some_and(|(found, upgrading)| upgrading || found != FORMAT_VERSION) {
                return Err(GraphError::ReadOnly(
                    "upgrade a database written in an older format",
                ));
            }
            if found.is_some() && !tx.tokenizer_is_current()? {
                return Err(GraphError::ReadOnly(
                    "rebuild keyword indexes for this build's tokenizer",
                ));
            }
        }
        let replica = access == Access::Replica;
        let pending = match access {
            Access::Replica => Self::pending_format(&storage)?,
            Access::Writer => {
                Self::upgrade(&storage)?;
                None
            }
            Access::ReadOnly => None,
        };
        let definitions = match pending {
            Some(_) => Arc::from(Vec::new()),
            None => GraphTx::bare(storage.begin_read()?).index_definitions()?,
        };
        let storage_position = storage.position();
        Ok(Self {
            storage,
            writers: Arc::default(),
            replica: AtomicBool::new(replica),
            pending: AtomicU32::new(pending.unwrap_or(0)),
            upgrades: AtomicU64::new(0),
            #[cfg(test)]
            read_hook: Mutex::new(ReadHook(None)),
            committed_index_definitions: Arc::new(CommittedCatalog {
                definitions: Mutex::new(definitions),
                changes: AtomicU64::new(0),
                publishing: Mutex::new(()),
            }),
            committed_tokens: Arc::default(),
            committed_label_sets: Arc::default(),
            committed_groups: Arc::new(Mutex::new(GroupStates::starting_at(storage_position))),
            followed: AtomicU64::new(0),
        })
    }

    /// Reads what an open of the graph reads before it writes: the stored format, and for a
    /// graph of the current format and tokenizer its index definitions, so an open fails on a
    /// damaged file before its storage writes to it.
    pub(crate) fn check_readable(storage: &S) -> Result<(), GraphError> {
        let tx = GraphTx::bare(storage.begin_read()?);
        let current = Self::stored_format(&tx)?
            .is_some_and(|(found, upgrading)| !upgrading && found == FORMAT_VERSION);
        if current && tx.tokenizer_is_current()? {
            tx.index_definitions()?;
        }
        Ok(())
    }

    /// Fails with [`GraphError::ImportIncomplete`] when an import into `storage` began and never
    /// committed its last batch.
    pub(crate) fn refuse_incomplete_import(storage: &S) -> Result<(), GraphError> {
        GraphTx::bare(storage.begin_read()?).refuse_incomplete_import()
    }

    fn stored_format(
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

    fn pending_format(storage: &S) -> Result<Option<u32>, GraphError> {
        Self::pending_in(&GraphTx::bare(storage.begin_read()?))
    }

    fn pending_in(tx: &GraphTx<impl ReadTransaction>) -> Result<Option<u32>, GraphError> {
        let Some((found, upgrading)) = Self::stored_format(tx)? else {
            return Ok(None);
        };
        Ok((upgrading || found != FORMAT_VERSION || !tx.tokenizer_is_current()?).then_some(found))
    }

    fn upgrade(storage: &S) -> Result<(), GraphError> {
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

    fn ready(&self) -> Result<(), GraphError> {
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

    #[cfg(test)]
    /// Calls `hook` with 0 after a read checks that the graph is ready, with 1 after it begins
    /// its snapshot, and with 2 between the two steps of `wait_for_upgrade`, so a test can run
    /// an apply or a read between them.
    pub(crate) fn hook_reads(&self, hook: Arc<dyn Fn(u8) + Send + Sync>) {
        lock(&self.read_hook).0 = Some(hook);
    }

    #[cfg(test)]
    fn reached(&self, point: u8) {
        let hook = lock(&self.read_hook).0.clone();
        if let Some(hook) = hook {
            hook(point);
        }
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
        let committed = &self.committed_index_definitions;
        let publishing = lock(&committed.publishing);
        committed.changes.fetch_add(1, Ordering::SeqCst);
        let reloaded = self
            .storage
            .begin_read()
            .map_err(GraphError::from)
            .and_then(|read| GraphTx::bare(read).index_definitions());
        if let Ok(definitions) = &reloaded {
            *lock(&committed.definitions) = Arc::clone(definitions);
        }
        committed.changes.fetch_add(1, Ordering::SeqCst);
        drop(publishing);
        reloaded?;
        self.start_groups_over();
        self.pending.store(0, Ordering::Release);
        Ok(())
    }

    pub(crate) fn storage(&self) -> &S {
        &self.storage
    }

    /// Forgets every column delta count and all node meta readers share, recording changes from
    /// the position the store reads now. It reads the position while it holds the states, since a
    /// writer publishes its commit while it holds them, so no commit falls between the two
    /// unrecorded.
    pub(crate) fn start_groups_over(&self) {
        let mut states = lock(&self.committed_groups);
        let floor = self.storage.position();
        states.reset(floor);
    }

    /// The violations of the graph's invariants in its committed state, found in memory that
    /// does not grow with the graph, or none while the file waits for an upgrade of its graph
    /// format or tokenizer, whose older layout the check does not read.
    pub(crate) fn check_graph(&self) -> Result<Vec<check::IntegrityViolation>, GraphError> {
        self.catch_up()?;
        let tx = GraphTx::bare(self.storage.begin_read()?);
        let format = tx
            .transaction
            .get(Table::Metadata, keys::FORMAT_VERSION_KEY)?;
        let tokenizer = tx.transaction.get(Table::Metadata, keys::TOKENIZER_KEY)?;
        if format.as_deref() != Some(FORMAT_VERSION.to_be_bytes().as_slice())
            || tokenizer.as_deref() != Some(tokenize::fingerprint())
        {
            return Ok(Vec::new());
        }
        Ok(tx.check_bounded()?.0)
    }

    /// Checks every committed relationship chunk against its checksum, unless the graph holds an
    /// older format, whose chunks carry none until its writer upgrades it.
    pub(crate) fn check_relationship_chunks(&self) -> Result<(), GraphError> {
        self.catch_up()?;
        let tx = GraphTx::bare(self.storage.begin_read()?);
        let format = tx
            .transaction
            .get(Table::Metadata, keys::FORMAT_VERSION_KEY)?;
        if format.as_deref() != Some(FORMAT_VERSION.to_be_bytes().as_slice()) {
            return Ok(());
        }
        tx.transaction
            .visit_prefix(Table::RelationshipChunks, &[], |key, value| {
                relationships::parse_key(key)?;
                ChunkRef::parse(key, value)?
                    .entries()
                    .try_for_each(|entry| entry.map(drop))
            })
    }

    /// Copies the committed graph, as one read snapshot sees it, into a new database file at
    /// `path`, which opens as this graph.
    pub(crate) fn backup_to(&self, path: &std::path::Path) -> Result<(), GraphError> {
        self.catch_up()?;
        Ok(crate::storage::backup::write(&self.storage, path)?)
    }

    pub(crate) fn catch_up(&self) -> Result<(), GraphError> {
        if self.storage.is_behind() {
            self.storage.catch_up()?;
        }
        Ok(())
    }

    pub(crate) fn read(&self) -> Result<GraphTx<S::Read<'_>>, GraphError> {
        self.catch_up()?;
        let writing_here = lock(&self.writers.slot).writer == Some(thread::current().id());
        self.storage.with_follow_held(|| {
            let epoch = self.storage.follow_epoch();
            if epoch != self.followed.load(Ordering::SeqCst) && !writing_here {
                self.apply_outside(true, false, |_| ())?;
                self.followed.store(epoch, Ordering::SeqCst);
            }
            self.read_followed()
        })
    }

    fn read_followed(&self) -> Result<GraphTx<S::Read<'_>>, GraphError> {
        let upgrades = self.upgrades.load(Ordering::SeqCst);
        self.ready()?;
        #[cfg(test)]
        self.reached(0);
        let committed = &self.committed_index_definitions;
        let before = committed.changes.load(Ordering::SeqCst);
        let transaction = self.storage.begin_read()?;
        #[cfg(test)]
        self.reached(1);
        self.ready()?;
        let waited = self.upgrades.load(Ordering::SeqCst) != upgrades;
        let definitions = Arc::clone(&lock(&committed.definitions));
        let index_definitions =
            if before.is_multiple_of(2) && committed.changes.load(Ordering::SeqCst) == before {
                OnceLock::from(definitions)
            } else {
                OnceLock::new()
            };
        let tx = GraphTx::new(
            transaction,
            Shared {
                index_definitions,
                tokens: Arc::clone(&self.committed_tokens),
                label_sets: Arc::clone(&self.committed_label_sets),
                committed: Some(Arc::clone(&self.committed_groups)),
                writer: None,
                catalog: None,
            },
        );
        if waited && let Some(found) = Self::pending_in(&tx)? {
            return Err(GraphError::UpgradePending(found));
        }
        Ok(tx)
    }

    /// Records the format version and the tokenizer in a graph that holds neither, as a
    /// replica that never applied a change leaves it, so a replica promoted before its first
    /// change writes what opening a new database as a writer writes.
    pub(crate) fn record_format_if_missing(&self) -> Result<(), GraphError> {
        let mut tx = self.write()?;
        if tx
            .transaction
            .get(Table::Metadata, keys::FORMAT_VERSION_KEY)?
            .is_some()
        {
            return tx.rollback();
        }
        tx.transaction.put(
            Table::Metadata,
            keys::FORMAT_VERSION_KEY,
            &FORMAT_VERSION.to_be_bytes(),
        )?;
        tx.record_current_tokenizer()?;
        tx.commit()
    }

    // ast-grep-ignore
    // In a session another process's promote or demote changes the role, which the storage reads from the side file.
    fn refuses_writes(&self) -> bool {
        self.storage
            .shared_role_takes_writes()
            .map_or_else(|| self.replica.load(Ordering::Acquire), |takes| !takes)
    }

    /// Makes the graph a replica that refuses local writes, or a writer that takes them. A
    /// write transaction that began before stays open, so a caller that needs every write to
    /// have ended waits for the storage's writer after this.
    pub(crate) fn set_replica(&self, replica: bool) {
        if !replica {
            self.start_groups_over();
        }
        self.replica.store(replica, Ordering::Release);
    }

    /// Runs `work`, which changes the storage outside a graph transaction, and then reloads the
    /// index definitions when `indexes` says the work may have changed them. Readers that begin
    /// meanwhile read the definitions from their own snapshot, so none sees data and
    /// definitions of different commits. When `waits` says the work may make the graph wait for
    /// an upgrade, or the graph already waits, the wait ends after the work once the file holds
    /// this build's format, even when the work panics. No reader trusts a column delta count
    /// or shared node meta while `work` runs, since it publishes changes the group states do not
    /// record, and the states start over from the position the store reads once it and every such work beside it has
    /// returned or unwound.
    pub(crate) fn apply_outside<R>(
        &self,
        indexes: bool,
        waits: bool,
        work: impl FnOnce(&S) -> R,
    ) -> Result<R, GraphError> {
        if lock(&self.writers.slot).writer == Some(thread::current().id()) {
            return Err(GraphError::WriterOnThisThread);
        }
        lock(&self.committed_groups).begin_outside();
        let outside = EndOutside(self);
        let applied = self.apply_untracked(indexes, waits, work);
        drop(outside);
        applied
    }

    fn apply_untracked<R>(
        &self,
        indexes: bool,
        waits: bool,
        work: impl FnOnce(&S) -> R,
    ) -> Result<R, GraphError> {
        if waits || self.upgrade_pending() {
            let unwinding = FinishOnUnwind(self);
            let result = work(&self.storage);
            drop(unwinding);
            self.finish_pending_upgrade(false)?;
            return Ok(result);
        }
        if !indexes {
            return Ok(work(&self.storage));
        }
        let committed = &self.committed_index_definitions;
        let publishing = lock(&committed.publishing);
        committed.changes.fetch_add(1, Ordering::SeqCst);
        let result = work(&self.storage);
        let reloaded = self
            .storage
            .begin_read()
            .map_err(GraphError::from)
            .and_then(|read| GraphTx::bare(read).index_definitions());
        if let Ok(definitions) = &reloaded {
            *lock(&committed.definitions) = Arc::clone(definitions);
        }
        committed.changes.fetch_add(1, Ordering::SeqCst);
        drop(publishing);
        reloaded?;
        Ok(result)
    }

    /// Runs `work` on the storage, which may take the storage's writer itself, and fails when
    /// this thread holds the write transaction that work would wait for.
    pub(crate) fn maintain<R>(&self, work: impl FnOnce(&S) -> R) -> Result<R, GraphError> {
        self.refuse_on_writer_thread()?;
        Ok(work(&self.storage))
    }

    /// Folds the deltas of every row group into its segments, in write transactions of bounded
    /// size, so no segment keeps a value that a delta replaced or removed and no delta holds a
    /// value too large to share a part, unless the graph refuses local writes or no group keeps a
    /// delta.
    pub(crate) fn fold_deltas(&self) -> Result<(), GraphError> {
        let mut cursor: Option<Vec<u8>> = None;
        loop {
            if self.refuses_writes() {
                return Ok(());
            }
            let (found, _) = GraphTx::bare(self.storage.begin_read()?).delta_groups(
                cursor.as_deref(),
                &mut UpgradeBudget::new(1),
                Folding::Every,
            )?;
            if found.is_empty() {
                return Ok(());
            }
            let mut tx = self.write()?;
            let mut budget = UpgradeBudget::new(UPGRADE_BATCH_BYTES);
            let next = tx.fold_deltas_from(cursor.as_deref(), &mut budget, Folding::Every)?;
            tx.commit()?;
            match next {
                Some(next) => cursor = Some(next),
                None => return Ok(()),
            }
        }
    }

    /// Fails as [`Graph::maintain`] does when this thread holds the write transaction, so a
    /// caller that changes the graph before its maintenance refuses before that change.
    pub(crate) fn refuse_on_writer_thread(&self) -> Result<(), GraphError> {
        if lock(&self.writers.slot).writer == Some(thread::current().id()) {
            return Err(GraphError::WriterOnThisThread);
        }
        Ok(())
    }

    /// Runs `work` on the storage, which must take no writer, from any thread.
    pub(crate) fn inspect<R>(&self, work: impl FnOnce(&S) -> R) -> R {
        work(&self.storage)
    }

    /// Keeps write transactions of other threads from beginning until the claim is dropped,
    /// waiting for another thread's claim to end. The calling thread goes on beginning write
    /// transactions one after another. Fails when the calling thread holds a write transaction.
    pub(crate) fn exclusive_writes(&self) -> Result<ExclusiveWrites, GraphError> {
        let current = thread::current().id();
        let mut slot = lock(&self.writers.slot);
        if slot.writer == Some(current) {
            return Err(GraphError::WriterOnThisThread);
        }
        while slot.exclusive.is_some() {
            slot = wait(&self.writers.released, slot);
        }
        slot.exclusive = Some(current);
        Ok(ExclusiveWrites {
            writers: Arc::clone(&self.writers),
        })
    }

    /// Opens the one write transaction, waiting for another thread's to end and for another
    /// thread's exclusive writes. Fails instead of waiting forever when the calling thread
    /// already holds it.
    pub(crate) fn write(&self) -> Result<GraphTx<S::Write<'_>>, GraphError> {
        if self.refuses_writes() {
            return Err(GraphError::NotWriter("write to the graph"));
        }
        self.ready()?;
        let current = thread::current().id();
        let transaction = loop {
            {
                let mut slot = lock(&self.writers.slot);
                if slot.writer == Some(current) {
                    return Err(GraphError::WriterOnThisThread);
                }
                while slot.excludes(current) {
                    slot = wait(&self.writers.released, slot);
                }
            }
            let transaction = self.storage.begin_write()?;
            if self.refuses_writes() {
                transaction.rollback()?;
                return Err(GraphError::NotWriter("write to the graph"));
            }
            let mut slot = lock(&self.writers.slot);
            if !slot.excludes(current) {
                slot.writer = Some(current);
                break transaction;
            }
            drop(slot);
            transaction.rollback()?;
        };
        let committed = &self.committed_index_definitions;
        let followed = self.storage.follow_epoch() == self.followed.load(Ordering::SeqCst);
        if !followed {
            self.start_groups_over();
        }
        let index_definitions =
            if followed && committed.changes.load(Ordering::SeqCst).is_multiple_of(2) {
                OnceLock::from(Arc::clone(&lock(&committed.definitions)))
            } else {
                OnceLock::new()
            };
        Ok(GraphTx::new(
            transaction,
            Shared {
                writer: Some(WriterClaim {
                    writers: Arc::clone(&self.writers),
                    owner: current,
                }),
                index_definitions,
                catalog: Some(Catalog {
                    shared: Arc::clone(&self.committed_index_definitions),
                    changed: false,
                }),
                tokens: Arc::clone(&self.committed_tokens),
                label_sets: Arc::clone(&self.committed_label_sets),
                committed: Some(Arc::clone(&self.committed_groups)),
            },
        ))
    }
}

/// How many nodes a transaction has deleted, which tells whether a node it found live still is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NodeDeaths(u64);

/// The graph operations over one storage transaction. Reads need a read transaction, writes a write transaction.
#[derive(Debug)]
pub(crate) struct GraphTx<T> {
    transaction: Recorded<T>,
    _writer: Option<WriterClaim>,
    index_definitions: OnceLock<Arc<[Vec<u8>]>>,
    catalog: Option<Catalog>,
    tokens: Arc<CommittedTokens>,
    own_tokens: CommittedTokens,
    label_sets: Arc<LabelSetCache>,
    own_label_sets: LabelSetCache,
    new_label_sets: BTreeMap<LabelSetId, Vec<u8>>,
    meta: BTreeMap<u64, GroupEdit>,
    columns: BTreeMap<u64, ColumnsEdit>,
    reader: ColumnReader,
    labels: LabelReader,
    committed: Option<Arc<SharedGroupStates>>,
    own_column_deltas: BTreeMap<u64, (usize, u16)>,
    own_meta: BTreeMap<u64, Stored>,
    adjacency: SegmentEdits,
    relationship_chunks: BTreeMap<u64, ChunkEdit>,
    relationship_bytes: usize,
    chunk_writes: u64,
    node_deaths: NodeDeaths,
    record_buffer: Vec<u8>,
    committing: bool,
    postings: postings::Held,
    counters: Vec<(Vec<u8>, u64)>,
    relationship_counts: BTreeMap<u32, i64>,
    unique_values: BTreeSet<(u32, Vec<u8>)>,
}

#[derive(Debug, Default)]
struct Shared {
    writer: Option<WriterClaim>,
    index_definitions: OnceLock<Arc<[Vec<u8>]>>,
    catalog: Option<Catalog>,
    tokens: Arc<CommittedTokens>,
    label_sets: Arc<LabelSetCache>,
    committed: Option<Arc<SharedGroupStates>>,
}

impl<T> GraphTx<T> {
    fn new(transaction: T, shared: Shared) -> Self {
        let Shared {
            writer,
            index_definitions,
            catalog,
            tokens,
            label_sets,
            committed,
        } = shared;
        Self {
            transaction: Recorded::new(transaction),
            _writer: writer,
            index_definitions,
            catalog,
            tokens,
            own_tokens: CommittedTokens::default(),
            label_sets,
            own_label_sets: LabelSetCache::default(),
            new_label_sets: BTreeMap::new(),
            meta: BTreeMap::new(),
            columns: BTreeMap::new(),
            reader: ColumnReader::default(),
            labels: LabelReader::default(),
            committed,
            own_column_deltas: BTreeMap::new(),
            own_meta: BTreeMap::new(),
            adjacency: SegmentEdits::default(),
            relationship_chunks: BTreeMap::new(),
            relationship_bytes: 0,
            chunk_writes: 0,
            node_deaths: NodeDeaths(0),
            record_buffer: Vec::new(),
            committing: false,
            postings: postings::Held::default(),
            counters: Vec::new(),
            relationship_counts: BTreeMap::new(),
            unique_values: BTreeSet::new(),
        }
    }

    fn bare(transaction: T) -> Self {
        Self::new(transaction, Shared::default())
    }
}

#[derive(Debug)]
struct Catalog {
    shared: Arc<CommittedCatalog>,
    changed: bool,
}

#[derive(Debug)]
struct CommittedCatalog {
    definitions: Mutex<Arc<[Vec<u8>]>>,
    changes: AtomicU64,
    publishing: Mutex<()>,
}

#[derive(Debug, Default)]
struct Writers {
    slot: Mutex<WriterSlot>,
    released: Condvar,
}

#[derive(Debug, Default)]
struct WriterSlot {
    writer: Option<ThreadId>,
    exclusive: Option<ThreadId>,
}

impl WriterSlot {
    fn excludes(&self, thread: ThreadId) -> bool {
        self.exclusive.is_some_and(|owner| owner != thread)
    }
}

#[derive(Debug)]
struct WriterClaim {
    writers: Arc<Writers>,
    owner: ThreadId,
}

impl Drop for WriterClaim {
    fn drop(&mut self) {
        let mut slot = lock(&self.writers.slot);
        if slot.writer == Some(self.owner) {
            slot.writer = None;
        }
    }
}

/// Write transactions of other threads wait while it lives.
#[derive(Debug)]
pub(crate) struct ExclusiveWrites {
    writers: Arc<Writers>,
}

impl Drop for ExclusiveWrites {
    fn drop(&mut self) {
        lock(&self.writers.slot).exclusive = None;
        self.writers.released.notify_all();
    }
}

fn wait<'a, V>(
    condition: &Condvar,
    guard: std::sync::MutexGuard<'a, V>,
) -> std::sync::MutexGuard<'a, V> {
    condition
        .wait(guard)
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn lock<V>(value: &Mutex<V>) -> std::sync::MutexGuard<'_, V> {
    value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn decode_u32(bytes: &[u8]) -> Result<u32, DecodeError> {
    let mut reader = Reader::new(bytes);
    let value = reader.u32()?;
    reader.finish()?;
    Ok(value)
}

fn decode_u64(bytes: &[u8]) -> Result<u64, DecodeError> {
    let mut reader = Reader::new(bytes);
    let value = reader.u64()?;
    reader.finish()?;
    Ok(value)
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
    /// The stored graph format version this transaction sees.
    pub(crate) fn stored_format_version(&self) -> Option<Vec<u8>> {
        self.transaction
            .get(Table::Metadata, keys::FORMAT_VERSION_KEY)
            .ok()
            .flatten()
    }

    #[cfg(test)]
    pub(crate) fn node(&self, id: NodeId) -> Result<Option<NodeRecord>, GraphError> {
        let Some(labels) = self.node_labels(id)? else {
            return Ok(None);
        };
        let properties = self.live_node_properties(&mut ColumnReader::default(), id)?;
        Ok(Some(NodeRecord {
            labels: labels.iter().copied().collect(),
            properties,
        }))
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
        tests::note(tests::Read::RelationshipDecode);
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

    fn stored_group(&self, group: u64) -> Result<Option<meta::StoredGroup>, GraphError> {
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
        tests::note(tests::Read::MetaLoad);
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

    /// Every token of kind `K` the graph has named, ascending, whether or not any element still
    /// uses it, since tokens are never deleted.
    pub(crate) fn tokens<K: TokenKind>(&self) -> Result<Vec<Token<K>>, GraphError> {
        let mut tokens = Vec::new();
        self.transaction
            .visit_prefix(Table::TokenById, &[K::TAG], |key, _| {
                let id = key
                    .get(1..)
                    .and_then(|id| <[u8; 4]>::try_from(id).ok())
                    .ok_or(GraphError::Corrupt("a token key holds no ID"))?;
                tokens.push(Token::new(u32::from_be_bytes(id)));
                Ok::<(), GraphError>(())
            })?;
        Ok(tokens)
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

    fn stored_relationship_count(&self, key: &[u8]) -> Result<u64, GraphError> {
        match self.transaction.get(Table::Metadata, key)? {
            Some(bytes) => Ok(decode_u64(&bytes)?),
            None => Ok(0),
        }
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

    /// Looks a name up without creating it, so a read never writes.
    pub(crate) fn lookup_token<K: TokenKind>(
        &self,
        name: &str,
    ) -> Result<Option<Token<K>>, GraphError> {
        Ok(self.find_token(name)?.map(|(token, _)| token))
    }

    /// The token of `name` as [`GraphTx::lookup_token`] finds it, and whether it is committed,
    /// so that any later transaction of the database may take it as it is.
    pub(crate) fn find_token<K: TokenKind>(
        &self,
        name: &str,
    ) -> Result<Option<(Token<K>, bool)>, GraphError> {
        #[cfg(test)]
        tests::note(tests::Read::TokenLookup);
        if let Some(token) = self.tokens.get(name) {
            return Ok(Some((token, true)));
        }
        if let Some(token) = self.own_tokens.get(name) {
            return Ok(Some((token, T::SEES_ONLY_COMMITTED)));
        }
        let bytes = self
            .transaction
            .get(Table::TokenByName, &keys::token_name_key(K::TAG, name))?;
        let token = bytes
            .map(|bytes| decode_u32(&bytes).map(Token::new))
            .transpose()?;
        if let Some(token) = token {
            self.remember_token(Arc::from(name), token);
        }
        Ok(token.map(|token| (token, T::SEES_ONLY_COMMITTED)))
    }

    pub(crate) fn token_name<K: TokenKind>(&self, token: Token<K>) -> Result<Arc<str>, GraphError> {
        if let Some(name) = self
            .tokens
            .name(token)
            .or_else(|| self.own_tokens.name(token))
        {
            return Ok(name);
        }
        let bytes = self
            .transaction
            .get(Table::TokenById, &keys::token_id_key(K::TAG, token.id()))?
            .ok_or(GraphError::Corrupt("token has no name"))?;
        let name: Arc<str> = String::from_utf8(bytes)
            .map_err(|_| GraphError::Decode(DecodeError::InvalidUtf8))?
            .into();
        self.remember_token(Arc::clone(&name), token);
        Ok(name)
    }

    fn remember_token<K: TokenKind>(&self, name: Arc<str>, token: Token<K>) {
        if T::SEES_ONLY_COMMITTED {
            self.tokens.insert(name, token);
        } else {
            self.own_tokens.insert(name, token);
        }
    }
}

impl<T: WriteTransaction> GraphTx<T> {
    /// Takes the edits this transaction holds and leaves it with none, so that the caller can
    /// let go of them elsewhere before it rolls the transaction back.
    pub(crate) fn shed(&mut self) -> impl Send + 'static {
        (
            std::mem::take(&mut self.meta),
            std::mem::take(&mut self.columns),
            std::mem::take(&mut self.adjacency),
            std::mem::take(&mut self.relationship_chunks),
            std::mem::take(&mut self.new_label_sets),
            std::mem::take(&mut self.own_column_deltas),
            std::mem::take(&mut self.own_meta),
            std::mem::take(&mut self.counters),
            std::mem::take(&mut self.relationship_counts),
            std::mem::take(&mut self.record_buffer),
            std::mem::take(&mut self.postings),
            std::mem::take(&mut self.unique_values),
        )
    }

    pub(crate) fn commit(mut self) -> Result<(), GraphError> {
        self.check_unique()?;
        self.committing = true;
        self.flush()?;
        let definitions = match &self.catalog {
            Some(Catalog {
                shared,
                changed: true,
            }) => Some((shared, self.index_definitions()?)),
            _ => None,
        };
        let publishing = definitions.as_ref().map(|(shared, _)| {
            let publishing = lock(&shared.publishing);
            shared.changes.fetch_add(1, Ordering::SeqCst);
            publishing
        });
        let written = self.transaction.take_written();
        let mut states = self.committed.as_ref().map(|shared| lock(shared));
        let committed = self.transaction.commit_at();
        if let Some(states) = &mut states {
            match &committed {
                Ok(at) => states.committed(
                    *at,
                    std::mem::take(&mut self.own_column_deltas),
                    std::mem::take(&mut self.own_meta),
                    written,
                ),
                Err(_) => states.reset(None),
            }
        }
        let committed = committed.map(|_| ());
        if let Some((shared, definitions)) = definitions {
            if committed.is_ok() {
                *lock(&shared.definitions) = definitions;
            }
            shared.changes.fetch_add(1, Ordering::SeqCst);
        }
        drop(publishing);
        Ok(committed?)
    }

    pub(crate) fn rollback(self) -> Result<(), GraphError> {
        Ok(self.transaction.rollback()?)
    }

    fn flush(&mut self) -> Result<(), GraphError> {
        for (key, next) in std::mem::take(&mut self.counters) {
            self.transaction
                .put(Table::Metadata, &key, &next.to_be_bytes())?;
        }
        for (rel_type, change) in std::mem::take(&mut self.relationship_counts) {
            let key = keys::relationship_count_key(rel_type);
            let stored = self.stored_relationship_count(&key)?;
            let count = stored
                .checked_add_signed(change)
                .ok_or(GraphError::Corrupt(
                    "a relationship count does not cover the relationships a commit deletes",
                ))?;
            match count {
                0 => self.transaction.delete(Table::Metadata, &key)?,
                count => self
                    .transaction
                    .put(Table::Metadata, &key, &count.to_be_bytes())?,
            }
        }
        self.flush_postings()?;
        self.flush_columns()?;
        self.flush_adjacency()?;
        self.flush_relationships()?;
        self.expect_commit();
        let mut changes: BTreeMap<LabelSetId, i64> = BTreeMap::new();
        for (group, edit) in std::mem::take(&mut self.meta) {
            let (flush, references) = edit.flush()?;
            for set in &references.added {
                *changes.entry(*set).or_default() += 1;
            }
            for set in &references.removed {
                *changes.entry(*set).or_default() -= 1;
            }
            let stored = match flush {
                Flush::Rewrite { view, stale } => {
                    let key = meta::meta_key(group);
                    let chunk = view.encode(group, |set| self.label_set(set))?;
                    match &chunk {
                        Some(chunk) => self.transaction.put(Table::NodeChunks, &key, chunk)?,
                        None => {
                            self.transaction.delete(Table::NodeChunks, &key)?;
                            self.drop_group_columns(group)?;
                        }
                    }
                    for slot in stale {
                        self.transaction
                            .delete(Table::NodeChunks, &meta::delta_key(group, slot))?;
                    }
                    StoredMeta::rewritten(chunk)?
                }
                Flush::Deltas {
                    put,
                    delete,
                    stored,
                } => {
                    for delta in put {
                        self.transaction.put(
                            Table::NodeChunks,
                            &meta::delta_key(group, delta.slot),
                            &delta.encode(group),
                        )?;
                    }
                    for slot in delete {
                        self.transaction
                            .delete(Table::NodeChunks, &meta::delta_key(group, slot))?;
                    }
                    Some(stored)
                }
            };
            self.own_meta.insert(group, stored);
        }
        self.flush_label_sets(changes)
    }

    /// Checks, in a debug build, that the node meta, property column, and adjacency tables are
    /// being written by [`GraphTx::commit`]. Those tables change only at commit, never while a
    /// statement runs: the query layer's read caches keep what they read of them for a whole
    /// statement and read the transaction's own pending writes in front of it, so a write to them
    /// before commit would leave those caches stale.
    pub(crate) fn expect_commit(&self) {
        debug_assert!(
            self.committing,
            "node meta, property columns, and adjacency are written only at commit"
        );
    }

    fn flush_adjacency(&mut self) -> Result<(), GraphError> {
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

    fn flush_relationships(&mut self) -> Result<(), GraphError> {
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

    fn run_upgrade_step(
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
        upgrade::advanced(cursor, next)
    }

    fn move_relationships_to_chunks_from(
        &mut self,
        budget: &mut UpgradeBudget,
    ) -> Result<Option<Vec<u8>>, GraphError> {
        let mut chunks: BTreeMap<u64, ChunkEdit> = BTreeMap::new();
        let mut next = None;
        let complete = upgrade::finished(self.transaction.visit_prefix(
            Table::Relationships,
            &[],
            |key, value| {
                let (chunk, slot) = relationships::locate(RelationshipId(decode_u64(key)?));
                if budget.full() && !chunks.contains_key(&chunk) {
                    next = Some(chunk);
                    return Err(upgrade::Scan::Full);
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
        let complete = upgrade::finished(self.transaction.visit_range(
            Table::RelationshipChunks,
            cursor.unwrap_or_default(),
            &[0xff; 9],
            |key, value| {
                if budget.full() {
                    next = Some(key.to_vec());
                    return Err(upgrade::Scan::Full);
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

    fn count_relationships_from(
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
        let complete = upgrade::finished(self.transaction.visit_range(
            Table::RelationshipChunks,
            cursor.unwrap_or_default(),
            &[0xff; 9],
            |key, value| {
                if budget.full() {
                    next = Some(key.to_vec());
                    return Err(upgrade::Scan::Full);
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
        let complete = upgrade::finished(transaction.visit_range_peek(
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
                        return Err(upgrade::Scan::Full);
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
        let complete = upgrade::finished(self.transaction.visit_range(
            Table::LabelSetByTokens,
            cursor.unwrap_or_default(),
            &[0xff; 5],
            |key, value| {
                if budget.full() {
                    next = Some(key.to_vec());
                    return Err(upgrade::Scan::Full);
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
                    tests::note(tests::Read::WriterMetaLoad);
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

    fn flush_label_sets(&mut self, changes: BTreeMap<LabelSetId, i64>) -> Result<(), GraphError> {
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

    pub(crate) fn intern_token<K: TokenKind>(
        &mut self,
        name: &str,
    ) -> Result<Token<K>, GraphError> {
        if let Some(token) = self.lookup_token(name)? {
            return Ok(token);
        }
        let id = u32::try_from(self.next_counter(&keys::next_token_key(K::TAG))?)
            .map_err(|_| GraphError::IdSpaceExhausted)?;
        self.transaction.put(
            Table::TokenByName,
            &keys::token_name_key(K::TAG, name),
            &id.to_be_bytes(),
        )?;
        self.transaction.put(
            Table::TokenById,
            &keys::token_id_key(K::TAG, id),
            name.as_bytes(),
        )?;
        let token = Token::new(id);
        self.own_tokens.insert(Arc::from(name), token);
        Ok(token)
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

    fn require_node(&mut self, id: NodeId) -> Result<(), GraphError> {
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

    fn next_counter(&mut self, key: &[u8]) -> Result<u64, GraphError> {
        self.next_counter_below(key, u64::MAX)
    }

    fn next_counter_below(&mut self, key: &[u8], end: u64) -> Result<u64, GraphError> {
        let index = match self.counters.iter().position(|(held, _)| held == key) {
            Some(index) => index,
            None => {
                let stored = match self.transaction.get(Table::Metadata, key)? {
                    Some(bytes) => decode_u64(&bytes)?,
                    None => 0,
                };
                self.counters.push((key.to_vec(), stored));
                self.counters.len() - 1
            }
        };
        let held = &mut self.counters[index].1;
        let current = *held;
        if current >= end {
            return Err(GraphError::IdSpaceExhausted);
        }
        *held = current + 1;
        Ok(current)
    }
}

#[cfg(test)]
#[path = "graph.test.rs"]
pub(crate) mod tests;
#[cfg(test)]
pub(crate) use tests::counted;

#[cfg(test)]
pub(crate) use tests::store_as_format_eleven;
#[cfg(test)]
pub(crate) use upgrade::UPGRADE_BATCH_BYTES as TEST_UPGRADE_BATCH_BYTES;

#[cfg(test)]
#[path = "graph/crash.test.rs"]
mod crash_tests;

#[cfg(test)]
#[path = "graph/maintenance.test.rs"]
mod maintenance_tests;

#[cfg(test)]
#[path = "graph/node_meta.test.rs"]
mod node_meta_tests;

#[cfg(test)]
#[path = "graph/node_meta_crash.test.rs"]
mod node_meta_crash_tests;

#[cfg(test)]
#[path = "graph/node_meta_corrupt.test.rs"]
mod node_meta_corrupt_tests;

#[cfg(test)]
#[path = "graph/columns_model.test.rs"]
mod columns_model_tests;

#[cfg(test)]
#[path = "graph/delta_counts.test.rs"]
mod delta_counts_tests;

#[cfg(test)]
#[path = "graph/shared_meta.test.rs"]
mod shared_meta_tests;

#[cfg(test)]
#[path = "graph/shared_parts.test.rs"]
mod shared_parts_tests;

#[cfg(test)]
#[path = "graph/hop_reads.test.rs"]
mod hop_reads_tests;

#[cfg(test)]
#[path = "graph/columns_crash.test.rs"]
mod columns_crash_tests;

#[cfg(test)]
#[path = "graph/columns_corrupt.test.rs"]
mod columns_corrupt_tests;

#[cfg(test)]
#[path = "graph/adjacency_model.test.rs"]
mod adjacency_model_tests;

#[cfg(test)]
#[path = "graph/adjacency_crash.test.rs"]
mod adjacency_crash_tests;

#[cfg(test)]
#[path = "graph/relationships_corrupt.test.rs"]
mod relationships_corrupt_tests;

#[cfg(test)]
#[path = "graph/relationships_crash.test.rs"]
mod relationships_crash_tests;

#[cfg(test)]
#[path = "graph/large_deltas.test.rs"]
mod large_deltas_tests;

fn visit_held(
    chunk: u64,
    edit: &ChunkEdit,
    visit: &mut impl FnMut(RelationshipId, &[u8]) -> Result<(), GraphError>,
) -> Result<(), GraphError> {
    edit.entries()?
        .iter()
        .try_for_each(|(slot, record)| visit(relationships::relationship_at(chunk, *slot), record))
}

fn fetch_adjacency(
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

/// How a visit of node meta ends early: its visitor stopped it, or it failed.
pub(crate) enum Flow<E> {
    Stop,
    Failed(E),
}

impl<E: From<GraphError>> From<GraphError> for Flow<E> {
    fn from(error: GraphError) -> Self {
        Self::Failed(error.into())
    }
}

impl<E: From<GraphError>> From<StorageError> for Flow<E> {
    fn from(error: StorageError) -> Self {
        Self::Failed(GraphError::from(error).into())
    }
}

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

#[cfg(test)]
#[path = "graph/single_vectors.test.rs"]
mod single_vectors_tests;

#[cfg(test)]
#[path = "graph/relationship_counts.test.rs"]
mod relationship_counts_tests;
