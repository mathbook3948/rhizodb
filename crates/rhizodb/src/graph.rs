use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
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

use crate::storage::ReadTransaction;
use crate::storage::Storage;
use crate::storage::StorageError;
use crate::storage::Table;
use crate::storage::WriteTransaction;
use crate::value::DecodeError;
use crate::value::Reader;
use crate::value::ValueKinds;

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
mod node_ops;
mod postings;
mod properties;
mod records;
mod relationship_ops;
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

use adjacency::SegmentEdits;
use budget::Budgeted;
use budget::SHARED_META_BUDGET;
use budget::SHARED_PARTS_BUDGET;
use budget::Weigh;
use columns::ColumnsEdit;
use meta::Flush;
use meta::GroupEdit;
use meta::LabelSetCache;
use meta::LabelSetId;
use meta::Stored;
use meta::StoredMeta;
use relationships::ChunkEdit;
use relationships::ChunkRef;
use upgrade::UPGRADE_BATCH_BYTES;
use upgrade::UPGRADING;
use upgrade::UpgradeBudget;
use written::Recorded;
use written::Written;

pub(crate) const FORMAT_VERSION: u32 = 24;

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

const HELD_RELATIONSHIP_BYTES: usize = 4 << 20;
const EMPTIED_SEGMENTS_A_COMMIT: usize = 256;
const LABEL_SET_MISSING: GraphError =
    GraphError::Corrupt("a node has a label set that is not stored by its labels");
const ENTRIES_OUT_OF_ORDER: GraphError =
    GraphError::Corrupt("the adjacency entries of a segment are out of order");

/// Whether an index build must stop, asked with the number of elements the build read since it
/// last asked.
pub(crate) struct Pace(Mutex<Box<dyn FnMut(u32) -> bool + Send>>);

impl Pace {
    pub(crate) fn new(stops: impl FnMut(u32) -> bool + Send + 'static) -> Self {
        Self(Mutex::new(Box::new(stops)))
    }

    fn stops(&mut self, elements: u32) -> bool {
        (self.0.get_mut().unwrap_or_else(PoisonError::into_inner))(elements)
    }
}

impl fmt::Debug for Pace {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Pace")
    }
}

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
    Stopped,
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
            Self::Stopped => write!(
                formatter,
                "the index build was interrupted by Database::interrupt"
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
        if lock(&self.writers.slot).writer != Some(thread::current().id()) {
            self.refresh_followed()?;
        }
        crate::engine::crash_point::reached("followed-refreshed");
        self.storage.with_follow_held(|| {
            let shares = self.storage.follow_epoch() == self.followed.load(Ordering::SeqCst);
            self.read_followed(shares)
        })
    }

    // ast-grep-ignore
    // The epoch is read first, so a catch-up that ends meanwhile leaves what readers share marked as behind.
    fn refresh_followed(&self) -> Result<(), GraphError> {
        let epoch = self.storage.follow_epoch();
        if epoch != self.followed.load(Ordering::SeqCst) {
            self.apply_outside(true, false, |_| ())?;
            self.followed.fetch_max(epoch, Ordering::SeqCst);
        }
        Ok(())
    }

    // ast-grep-ignore
    // A read that a catch-up overtook since the refresh shares nothing and reads its own snapshot, rather than refresh again under the follow gate, where it would wait for a commit that itself waits for the gate.
    fn read_followed(&self, shares: bool) -> Result<GraphTx<S::Read<'_>>, GraphError> {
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
        let index_definitions = if shares
            && before.is_multiple_of(2)
            && committed.changes.load(Ordering::SeqCst) == before
        {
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
                committed: shares.then(|| Arc::clone(&self.committed_groups)),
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
        crate::engine::crash_point::reached("group-states-awaited");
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
        self.republish_index_definitions(work)
    }

    fn republish_index_definitions<R>(&self, work: impl FnOnce(&S) -> R) -> Result<R, GraphError> {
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

    /// Lays out again every adjacency segment in which a stored delta removes every relationship
    /// of a part larger than a part may be, in write transactions of bounded size, unless the
    /// graph refuses local writes, waits for an upgrade, or holds no such segment. A release that
    /// kept such a delta beside its part left them, and the check counts a segment they leave
    /// without relationships as not canonical.
    pub(crate) fn drop_emptied_adjacency(&self) -> Result<(), GraphError> {
        if self.refuses_writes() || self.upgrade_pending() {
            return Ok(());
        }
        let emptied = GraphTx::bare(self.storage.begin_read()?).segments_with_emptied_parts()?;
        for segments in emptied.chunks(EMPTIED_SEGMENTS_A_COMMIT) {
            let mut tx = self.write()?;
            for id in segments {
                tx.drop_emptied_parts(*id)?;
            }
            tx.commit()?;
        }
        Ok(())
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
    value_kinds: Option<ValueKinds>,
    pace: Option<Pace>,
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
            value_kinds: None,
            pace: None,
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
    /// The stored graph format version this transaction sees.
    pub(crate) fn stored_format_version(&self) -> Option<Vec<u8>> {
        self.transaction
            .get(Table::Metadata, keys::FORMAT_VERSION_KEY)
            .ok()
            .flatten()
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

#[cfg(test)]
#[path = "graph/single_vectors.test.rs"]
mod single_vectors_tests;

#[cfg(test)]
#[path = "graph/relationship_counts.test.rs"]
mod relationship_counts_tests;
