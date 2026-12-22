use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::BinaryHeap;
use std::sync::Arc;

use crate::storage::ReadTransaction;
use crate::storage::StorageError;
use crate::storage::Table;
use crate::storage::WriteTransaction;
use crate::value::DecodeError;
use crate::value::PropertyValue;
use crate::value::Reader;
use crate::value::put_varint;
use crate::value::single_precision;

use super::ColumnReader;
use super::GraphError;
use super::GraphTx;
use super::NodeId;
use super::NodeRecord;
use super::Pace;
use super::Properties;
use super::RelationshipId;
use super::RelationshipRecord;
use super::ids::Label;
use super::ids::PropertyKey;
use super::ids::RelationshipType;
use super::ids::Token;
use super::keys;
use super::meta;
use super::postings;
use super::postings::Block;
use super::postings::Entries;
use super::postings::Posting;
use super::relationships;
use super::relationships::ChunkRef;
use super::tokenize;
use super::tokenize::Clause;
use super::tokenize::Purpose;
use super::tokenize::Term;
use super::upgrade::Scan;
use super::upgrade::UpgradeBudget;
use super::upgrade::finished;
use super::value_key;
use super::value_key::KeyRange;

const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;

const VALUE_DISTANCE: u32 = 3;

const HELD_POSTING_BYTES: usize = 16 << 20;

const LARGEST_SQUARED_LENGTH: f64 = f64::MAX / 4.0;
const SMALLEST_COSINE_SQUARED_LENGTH: f64 = f64::MIN_POSITIVE;

const TARGET_LABEL: u8 = 0;
const TARGET_RELATIONSHIP_TYPE: u8 = 1;

const KIND_KEYWORD: u8 = 0;
const KIND_VECTOR: u8 = 1;
const KIND_PROPERTY: u8 = 2;
const KIND_UNIQUE: u8 = 3;

const METRIC_COSINE: u8 = 0;
const METRIC_EUCLIDEAN: u8 = 1;
const METRIC_DOT_PRODUCT: u8 = 2;

const SCAN_BYTES: usize = 64;
const DELETE_BYTES: usize = 16;
const TOTALS_ROW_BYTES: usize = 32;

/// The tables that hold index entries, each keyed first by index ID.
pub(crate) const ENTRY_TABLES: [Table; 5] = [
    Table::KeywordPostings,
    Table::KeywordDocuments,
    Table::KeywordTotals,
    Table::Vectors,
    Table::PropertyEntries,
];

#[derive(Debug, PartialEq, Eq)]
enum Rebuild {
    /// Deleting the index's entries, from the key `from` of `ENTRY_TABLES[table]` on.
    Clearing { table: u8, from: Vec<u8> },
    /// Indexing the covered elements, from the element with ID `at` on.
    Filling { at: u64 },
}

const OLDER_BUILDS_CLEARING_FROM_START: u8 = 0;
const REBUILD_FILLING: u8 = 1;
const REBUILD_CLEARING: u8 = 2;

impl Rebuild {
    fn start(index: u32) -> Self {
        Self::Clearing {
            table: 0,
            from: keys::index_prefix(index).to_vec(),
        }
    }

    fn encode(&self, index: u32) -> Vec<u8> {
        let mut out = index.to_be_bytes().to_vec();
        match self {
            Self::Clearing { table, from } => {
                out.push(REBUILD_CLEARING);
                out.push(*table);
                out.extend_from_slice(from);
            }
            Self::Filling { at } => {
                out.push(REBUILD_FILLING);
                out.extend_from_slice(&at.to_be_bytes());
            }
        }
        out
    }

    fn decode(cursor: &[u8]) -> Result<(u32, Self), GraphError> {
        let mut reader = Reader::new(cursor);
        let index = reader.u32()?;
        let rebuild = match reader.u8()? {
            OLDER_BUILDS_CLEARING_FROM_START => {
                if reader.u64()? != 0 {
                    return Err(GraphError::Corrupt(
                        "an upgrade cursor clears from an element",
                    ));
                }
                Self::start(index)
            }
            REBUILD_FILLING => Self::Filling { at: reader.u64()? },
            REBUILD_CLEARING => {
                let table = reader.u8()?;
                let from = reader.take(reader.remaining())?.to_vec();
                if usize::from(table) >= ENTRY_TABLES.len()
                    || !from.starts_with(&keys::index_prefix(index))
                {
                    return Err(GraphError::Corrupt(
                        "an upgrade cursor clears outside its index",
                    ));
                }
                Self::Clearing { table, from }
            }
            _ => {
                return Err(GraphError::Corrupt(
                    "an upgrade cursor names no rebuild phase",
                ));
            }
        };
        reader.finish()?;
        Ok((index, rebuild))
    }
}

/// How a vector index measures closeness. Every metric gives a score that is higher for closer
/// vectors, so results always come in descending score order. A vector so long that a score
/// could overflow is not indexed and cannot be searched for, under every metric.
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::IndexTarget;
/// use rhizodb::Parameters;
/// use rhizodb::Value;
/// use rhizodb::VectorMetric;
///
/// let db = Database::in_memory()?;
/// db.create_vector_index("v", IndexTarget::Label("P"), "v", 2, VectorMetric::DotProduct)?;
/// db.execute("INSERT (:P {v: [1.0, 2.0]})", &Parameters::new())?;
/// let result = db.execute(
///     "CALL db.index.vector.queryNodes('v', [3.0, 4.0], 1) YIELD score RETURN score",
///     &Parameters::new(),
/// )?;
/// assert_eq!(result.rows(), [vec![Value::Float(11.0)]]);
/// # Ok::<(), rhizodb::Error>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum VectorMetric {
    /// The cosine of the angle between two vectors, which is also the score. A zero vector has no
    /// direction, so it is not indexed and cannot be searched for, and neither is a vector so
    /// short that the product of two lengths would underflow.
    Cosine,
    /// The straight-line distance between two vectors. The score is the negative distance.
    Euclidean,
    /// The dot product of two vectors, which is also the score.
    DotProduct,
}

impl VectorMetric {
    /// The name of the metric in dumps and query results.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Cosine => "cosine",
            Self::Euclidean => "euclidean",
            Self::DotProduct => "dot_product",
        }
    }
}

impl VectorMetric {
    fn tag(self) -> u8 {
        match self {
            Self::Cosine => METRIC_COSINE,
            Self::Euclidean => METRIC_EUCLIDEAN,
            Self::DotProduct => METRIC_DOT_PRODUCT,
        }
    }

    fn from_tag(tag: u8) -> Result<Self, DecodeError> {
        match tag {
            METRIC_COSINE => Ok(Self::Cosine),
            METRIC_EUCLIDEAN => Ok(Self::Euclidean),
            METRIC_DOT_PRODUCT => Ok(Self::DotProduct),
            other => Err(DecodeError::UnknownTag(other)),
        }
    }

    fn admits(self, vector: &[f64]) -> bool {
        let smallest = if self == Self::Cosine {
            SMALLEST_COSINE_SQUARED_LENGTH
        } else {
            0.0
        };
        (smallest..=LARGEST_SQUARED_LENGTH).contains(&dot(vector, vector))
    }
}

const LANES: usize = 4;

const ITERATOR_SUM_START: f64 = -0.0;

// ast-grep-ignore
// The batches of vectors that searches on this thread scored, which tests read.
#[cfg(test)]
thread_local! {
    pub(crate) static SCORED_BATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct Batch<T> {
    ids: [u64; LANES],
    rows: Vec<[T; LANES]>,
    len: usize,
}

impl<T: Copy + Default + Into<f64>> Batch<T> {
    fn new(dimension: usize) -> Self {
        Self {
            ids: [0; LANES],
            rows: vec![[T::default(); LANES]; dimension],
            len: 0,
        }
    }

    fn push<const WIDTH: usize>(
        &mut self,
        id: u64,
        numbers: &[[u8; WIDTH]],
        read: impl Fn([u8; WIDTH]) -> T,
    ) -> bool {
        let lane = self.len;
        self.ids[lane] = id;
        for (row, bytes) in self.rows.iter_mut().zip(numbers) {
            row[lane] = read(*bytes);
        }
        self.len += 1;
        self.len == LANES
    }

    fn score_into(
        &mut self,
        metric: VectorMetric,
        query: &[f64],
        query_norm: f64,
        scored: &mut impl Scores,
    ) {
        if self.len == 0 {
            return;
        }
        #[cfg(test)]
        SCORED_BATCHES.set(SCORED_BATCHES.get() + 1);
        let (sums, squares) = lane_sums(metric, query, &self.rows);
        for lane in 0..self.len {
            let score = match metric {
                VectorMetric::Cosine => sums[lane] / (query_norm * squares[lane].sqrt()),
                VectorMetric::Euclidean => 0.0 - sums[lane].sqrt(),
                VectorMetric::DotProduct => sums[lane],
            };
            scored.offer((self.ids[lane], score + 0.0));
        }
        self.len = 0;
    }
}

#[inline(never)]
fn lane_sums<T: Copy + Into<f64>>(
    metric: VectorMetric,
    query: &[f64],
    rows: &[[T; LANES]],
) -> ([f64; LANES], [f64; LANES]) {
    let mut sums = [ITERATOR_SUM_START; LANES];
    let mut squares = [ITERATOR_SUM_START; LANES];
    match metric {
        VectorMetric::Cosine => {
            for (left, row) in query.iter().zip(rows) {
                let row = row.map(Into::into);
                for lane in 0..LANES {
                    sums[lane] += left * row[lane];
                    squares[lane] += row[lane] * row[lane];
                }
            }
        }
        VectorMetric::Euclidean => {
            for (left, row) in query.iter().zip(rows) {
                let row = row.map(Into::into);
                for lane in 0..LANES {
                    sums[lane] += (left - row[lane]) * (left - row[lane]);
                }
            }
        }
        VectorMetric::DotProduct => {
            for (left, row) in query.iter().zip(rows) {
                let row = row.map(Into::into);
                for lane in 0..LANES {
                    sums[lane] += left * row[lane];
                }
            }
        }
    }
    (sums, squares)
}

fn dot(left: &[f64], right: &[f64]) -> f64 {
    left.iter()
        .zip(right)
        .map(|(left, right)| left * right)
        .sum()
}

fn norm(vector: &[f64]) -> f64 {
    dot(vector, vector).sqrt()
}

/// What an index covers: the nodes that carry a label, or the relationships of a type.
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::IndexTarget;
///
/// let db = Database::in_memory()?;
/// db.create_property_index("person_email", IndexTarget::Label("Person"), "email")?;
/// db.create_property_index("follow_since", IndexTarget::RelationshipType("FOLLOWS"), "since")?;
/// # Ok::<(), rhizodb::Error>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum IndexTarget<'a> {
    /// The nodes that carry this label.
    Label(&'a str),
    /// The relationships of this type.
    RelationshipType(&'a str),
}

/// An index of the database, as [`Database::indexes`](crate::Database::indexes) lists it.
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::IndexDetails;
/// use rhizodb::IndexTarget;
/// use rhizodb::VectorMetric;
///
/// let db = Database::in_memory()?;
/// db.create_vector_index("faces", IndexTarget::Label("Person"), "face", 2, VectorMetric::Cosine)?;
/// let indexes = db.indexes()?;
/// assert_eq!(indexes[0].name(), "faces");
/// assert_eq!(indexes[0].target(), IndexTarget::Label("Person"));
/// assert!(matches!(
///     indexes[0].details(),
///     IndexDetails::Vector { property, dimension: 2, metric: VectorMetric::Cosine, .. } if property == "face"
/// ));
/// # Ok::<(), rhizodb::Error>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct IndexInfo {
    name: String,
    element: ElementKind,
    target: String,
    details: IndexDetails,
}

impl IndexInfo {
    /// The name the index was created under.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The label or relationship type whose elements the index covers.
    pub fn target(&self) -> IndexTarget<'_> {
        match self.element {
            ElementKind::Node => IndexTarget::Label(&self.target),
            ElementKind::Relationship => IndexTarget::RelationshipType(&self.target),
        }
    }

    /// The kind of the index, with the properties it covers and the settings of that kind.
    pub fn details(&self) -> &IndexDetails {
        &self.details
    }
}

/// The kind of an index, with the properties it covers and the settings of that kind, as given
/// when it was created.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum IndexDetails {
    /// A keyword index, from [`Database::create_keyword_index`](crate::Database::create_keyword_index).
    #[non_exhaustive]
    Keyword {
        /// The properties whose words the index holds, in ascending byte order.
        properties: Vec<String>,
    },
    /// A vector index, from [`Database::create_vector_index`](crate::Database::create_vector_index).
    #[non_exhaustive]
    Vector {
        /// The property that holds each vector.
        property: String,
        /// The number of items of every vector the index holds.
        dimension: usize,
        /// How the index scores closeness.
        metric: VectorMetric,
    },
    /// A property index, from [`Database::create_property_index`](crate::Database::create_property_index).
    #[non_exhaustive]
    Property {
        /// The property whose values the index holds.
        property: String,
    },
    /// A unique index, from [`Database::create_unique_index`](crate::Database::create_unique_index):
    /// a property index that holds each value for at most one element.
    #[non_exhaustive]
    Unique {
        /// The property whose values the index holds.
        property: String,
    },
}

/// The fields a search reads from the definition of the index it searches, which also fix
/// which kind of index it searches.
pub(crate) trait Searched: Sized {
    /// How an error names the index this search reads over nodes.
    const OVER_NODES: &'static str;

    /// How an error names the index this search reads over relationships.
    const OVER_RELATIONSHIPS: &'static str;

    /// The fields, or `None` when `kind` is another kind of index.
    fn fields(kind: &IndexKind) -> Option<Self>;
}

pub(crate) struct KeywordFields;

impl Searched for KeywordFields {
    const OVER_NODES: &'static str = "keyword index over nodes";
    const OVER_RELATIONSHIPS: &'static str = "keyword index over relationships";

    fn fields(kind: &IndexKind) -> Option<Self> {
        match kind {
            IndexKind::Keyword { .. } => Some(Self),
            IndexKind::Vector { .. } | IndexKind::Property { .. } => None,
        }
    }
}

pub(crate) struct VectorFields {
    dimension: u32,
    metric: VectorMetric,
}

impl Searched for VectorFields {
    const OVER_NODES: &'static str = "vector index over nodes";
    const OVER_RELATIONSHIPS: &'static str = "vector index over relationships";

    fn fields(kind: &IndexKind) -> Option<Self> {
        match kind {
            IndexKind::Vector {
                dimension, metric, ..
            } => Some(Self {
                dimension: *dimension,
                metric: *metric,
            }),
            IndexKind::Keyword { .. } | IndexKind::Property { .. } => None,
        }
    }
}

/// Whether an index holds nodes or relationships.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ElementKind {
    Node,
    Relationship,
}

/// What a stored index covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    Label(Token<Label>),
    RelationshipType(Token<RelationshipType>),
}

fn read(pace: &mut Option<Pace>, elements: u32) -> Result<(), GraphError> {
    if pace.as_mut().is_some_and(|pace| pace.stops(elements)) {
        return Err(GraphError::Stopped);
    }
    Ok(())
}

enum Visit {
    Over,
    Failed(GraphError),
}

impl From<StorageError> for Visit {
    fn from(error: StorageError) -> Self {
        Self::Failed(error.into())
    }
}

impl From<DecodeError> for Visit {
    fn from(error: DecodeError) -> Self {
        Self::Failed(error.into())
    }
}

impl Target {
    pub(crate) fn element_kind(self) -> ElementKind {
        match self {
            Self::Label(_) => ElementKind::Node,
            Self::RelationshipType(_) => ElementKind::Relationship,
        }
    }

    fn covered<'a>(self, element: Element<'a>) -> Option<&'a Properties> {
        match (self, element) {
            (Self::Label(label), Element::Node(record)) if record.labels.contains(&label) => {
                Some(&record.properties)
            }
            (Self::RelationshipType(rel_type), Element::Relationship(record))
                if record.rel_type == rel_type =>
            {
                Some(&record.properties)
            }
            _ => None,
        }
    }
}

/// A stored node or relationship, as an index reads it.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Element<'a> {
    Node(&'a NodeRecord),
    Relationship(&'a RelationshipRecord),
}

/// What an index reads from each element it covers. Keyword properties are sorted and
/// distinct, so two definitions over the same properties are equal. A unique property index
/// holds its entries as any property index does, and also refuses two elements with one key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IndexKind {
    Keyword {
        properties: Vec<Token<PropertyKey>>,
    },
    Vector {
        property: Token<PropertyKey>,
        dimension: u32,
        metric: VectorMetric,
    },
    Property {
        property: Token<PropertyKey>,
        unique: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IndexDefinition {
    pub(crate) target: Target,
    pub(crate) kind: IndexKind,
}

/// A stored index. Its entries are keyed by `id`, so a dropped index's name can be reused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Index {
    pub(crate) id: u32,
    pub(crate) definition: IndexDefinition,
}

/// A keyword document: the positions, in ascending order, at which each term occurs in the
/// indexed properties of one element, with the terms in byte order. How often a term occurs is
/// how many positions it has. Every term lives in one string and every position in one list,
/// so a document takes the same few allocations however many terms it holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Document {
    text: String,
    ends: Vec<(usize, usize)>,
    positions: Vec<u32>,
}

impl Document {
    /// Each term with its positions, in byte order of the terms.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &[u32])> {
        let mut starts = (0, 0);
        self.ends.iter().map(move |&(text_end, positions_end)| {
            let (text_start, positions_start) =
                std::mem::replace(&mut starts, (text_end, positions_end));
            (
                &self.text[text_start..text_end],
                &self.positions[positions_start..positions_end],
            )
        })
    }

    /// The positions of `term`, or `None` when the document does not hold it.
    pub(crate) fn get(&self, term: &str) -> Option<&[u32]> {
        self.iter()
            .find_map(|(held, positions)| (held == term).then_some(positions))
    }

    /// How many distinct terms the document holds.
    pub(crate) fn len(&self) -> usize {
        self.ends.len()
    }

    /// Whether the document holds no term.
    pub(crate) fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }
}

/// The terms of a document as they are read, each a range of one string and a position, before
/// [`Occurrences::finish`] sorts them into a [`Document`]. Each also keeps its first eight bytes
/// as a big-endian integer padded with zeros. Two terms whose integers differ order as those
/// integers do, so the sort compares whole terms only where the integers tie.
#[derive(Default)]
pub(crate) struct Occurrences {
    text: String,
    found: Vec<(u64, usize, usize, u32)>,
}

impl Occurrences {
    /// Records that `term` occurs at `position`.
    pub(crate) fn push(&mut self, term: &str, position: u32) {
        let start = self.text.len();
        self.text.push_str(term);
        let mut prefix = [0; 8];
        let head = term.len().min(8);
        prefix[..head].copy_from_slice(&term.as_bytes()[..head]);
        self.found
            .push((u64::from_be_bytes(prefix), start, self.text.len(), position));
    }

    /// The document of every occurrence recorded.
    pub(crate) fn finish(mut self) -> Document {
        let text = &self.text;
        self.found.sort_unstable_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| text[left.1..left.2].cmp(&text[right.1..right.2]))
                .then(left.3.cmp(&right.3))
        });
        let mut document = Document {
            positions: Vec::with_capacity(self.found.len()),
            ..Document::default()
        };
        let mut last = None;
        for &(_, start, end, position) in &self.found {
            let term = &text[start..end];
            document.positions.push(position);
            if last == Some(term) {
                if let Some(ends) = document.ends.last_mut() {
                    ends.1 = document.positions.len();
                }
            } else {
                document.text.push_str(term);
                document
                    .ends
                    .push((document.text.len(), document.positions.len()));
                last = Some(term);
            }
        }
        document
    }
}

/// What one element contributes to one index.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Entry {
    Keyword(Document),
    Vector(Vec<f64>),
    /// The key of the property value, as `value_key::key` gives it.
    Property(Vec<u8>),
}

/// A stored row: the table, the key, and the value.
pub(crate) type Row = (Table, Vec<u8>, Vec<u8>);

impl Index {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&self.id.to_be_bytes());
        match self.definition.target {
            Target::Label(label) => {
                out.push(TARGET_LABEL);
                out.extend_from_slice(&label.id().to_be_bytes());
            }
            Target::RelationshipType(rel_type) => {
                out.push(TARGET_RELATIONSHIP_TYPE);
                out.extend_from_slice(&rel_type.id().to_be_bytes());
            }
        }
        match &self.definition.kind {
            IndexKind::Keyword { properties } => {
                out.push(KIND_KEYWORD);
                put_varint(&mut out, properties.len());
                for property in properties {
                    out.extend_from_slice(&property.id().to_be_bytes());
                }
            }
            IndexKind::Vector {
                property,
                dimension,
                metric,
            } => {
                out.push(KIND_VECTOR);
                out.extend_from_slice(&property.id().to_be_bytes());
                out.extend_from_slice(&dimension.to_be_bytes());
                out.push(metric.tag());
            }
            IndexKind::Property { property, unique } => {
                out.push(if *unique { KIND_UNIQUE } else { KIND_PROPERTY });
                out.extend_from_slice(&property.id().to_be_bytes());
            }
        }
        out
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let (id, target, reader) = Self::decode_target(bytes)?;
        Self::decode_kind(id, target, reader)
    }

    fn decode_target(bytes: &[u8]) -> Result<(u32, Target, Reader<'_>), DecodeError> {
        let mut reader = Reader::new(bytes);
        let id = reader.u32()?;
        let target = match reader.u8()? {
            TARGET_LABEL => Target::Label(Token::new(reader.u32()?)),
            TARGET_RELATIONSHIP_TYPE => Target::RelationshipType(Token::new(reader.u32()?)),
            other => return Err(DecodeError::UnknownTag(other)),
        };
        Ok((id, target, reader))
    }

    fn decode_kind(id: u32, target: Target, mut reader: Reader<'_>) -> Result<Self, DecodeError> {
        let tag = reader.u8()?;
        let kind = match tag {
            KIND_KEYWORD => {
                let count = reader.varint()?;
                let mut properties = Vec::new();
                for _ in 0..count {
                    properties.push(Token::new(reader.u32()?));
                }
                IndexKind::Keyword { properties }
            }
            KIND_VECTOR => IndexKind::Vector {
                property: Token::new(reader.u32()?),
                dimension: reader.u32()?,
                metric: VectorMetric::from_tag(reader.u8()?)?,
            },
            KIND_PROPERTY | KIND_UNIQUE => IndexKind::Property {
                property: Token::new(reader.u32()?),
                unique: tag == KIND_UNIQUE,
            },
            other => return Err(DecodeError::UnknownTag(other)),
        };
        reader.finish()?;
        Ok(Self {
            id,
            definition: IndexDefinition { target, kind },
        })
    }

    /// The rows that hold `entry` for the element with ID `element`, leaving out the keyword
    /// postings, which share blocks with other elements, and the keyword totals.
    pub(crate) fn rows(&self, element: u64, entry: &Entry) -> Vec<Row> {
        let entry_key = keys::index_entry_key(self.id, element).to_vec();
        match entry {
            Entry::Keyword(document) => vec![(
                Table::KeywordDocuments,
                entry_key,
                encode_document(document),
            )],
            Entry::Vector(vector) => vec![(Table::Vectors, entry_key, encode_vector(vector))],
            Entry::Property(value) => vec![(
                Table::PropertyEntries,
                keys::property_entry_key(self.id, value, element),
                Vec::new(),
            )],
        }
    }
}

impl IndexDefinition {
    /// What `element` contributes, or `None` when the target does not cover it or it holds
    /// nothing to index. A keyword document numbers the terms of its string values in property
    /// order, list items in list order, and starts each value three positions past the last
    /// term of the one before. Neighbouring query terms are at most two positions apart, so a
    /// phrase never matches across two values.
    pub(crate) fn entry(&self, element: Element<'_>) -> Option<Entry> {
        self.kind.entry(self.target.covered(element)?)
    }
}

impl IndexKind {
    /// The properties the index reads.
    pub(crate) fn properties(&self) -> &[Token<PropertyKey>] {
        match self {
            IndexKind::Keyword { properties } => properties,
            IndexKind::Vector { property, .. } | IndexKind::Property { property, .. } => {
                std::slice::from_ref(property)
            }
        }
    }

    fn entry(&self, values: &Properties) -> Option<Entry> {
        match self {
            IndexKind::Keyword { properties } => {
                let mut occurrences = Occurrences::default();
                let mut start = 0u32;
                let mut add = |text: &str| {
                    let mut last = None;
                    tokenize::each_term(text, Purpose::Document, |term, position| {
                        last = last.max(Some(position));
                        occurrences.push(term, start.saturating_add(position));
                    });
                    let Some(last) = last else {
                        return;
                    };
                    start = start.saturating_add(last).saturating_add(VALUE_DISTANCE);
                };
                for property in properties {
                    match values.get(property) {
                        Some(PropertyValue::String(text)) => add(text),
                        Some(PropertyValue::List(items)) => {
                            for item in items {
                                if let PropertyValue::String(text) = item {
                                    add(text);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                let document = occurrences.finish();
                (!document.is_empty()).then_some(Entry::Keyword(document))
            }
            IndexKind::Vector {
                property,
                dimension,
                metric,
            } => {
                let wanted = usize::try_from(*dimension).ok()?;
                let vector = match values.get(property)? {
                    PropertyValue::Vector(vector) if vector.dimension() == wanted => {
                        vector.to_floats()
                    }
                    PropertyValue::List(items) if items.len() == wanted => items
                        .iter()
                        .map(|item| match item {
                            PropertyValue::Integer(value) => Some(*value as f64),
                            PropertyValue::Float(value) if value.is_finite() => Some(*value),
                            _ => None,
                        })
                        .collect::<Option<Vec<f64>>>()?,
                    _ => return None,
                };
                metric.admits(&vector).then_some(Entry::Vector(vector))
            }
            IndexKind::Property { property, .. } => {
                value_key::key(values.get(property)?).map(Entry::Property)
            }
        }
    }
}

/// The number of terms in a document, counting repeats.
pub(crate) fn document_length(document: &Document) -> u32 {
    document.iter().fold(0u32, |total, (_, positions)| {
        total.saturating_add(frequency(positions))
    })
}

fn frequency(positions: &[u32]) -> u32 {
    u32::try_from(positions.len()).unwrap_or(u32::MAX)
}

/// The keyword totals row value: how many elements the index holds and their summed length.
pub(crate) fn encode_totals(documents: u64, length: u64) -> Vec<u8> {
    let mut out = documents.to_be_bytes().to_vec();
    out.extend_from_slice(&length.to_be_bytes());
    out
}

fn decode_totals(bytes: &[u8]) -> Result<(u64, u64), DecodeError> {
    let mut reader = Reader::new(bytes);
    let totals = (reader.u64()?, reader.u64()?);
    reader.finish()?;
    Ok(totals)
}

fn encode_document(document: &Document) -> Vec<u8> {
    let mut out = Vec::new();
    put_varint(&mut out, document.len());
    for (term, positions) in document.iter() {
        put_varint(&mut out, term.len());
        out.extend_from_slice(term.as_bytes());
        out.extend_from_slice(&frequency(positions).to_be_bytes());
    }
    out
}

fn decode_document(bytes: &[u8]) -> Result<Vec<(String, u32)>, DecodeError> {
    let mut reader = Reader::new(bytes);
    let count = reader.varint()?;
    let mut document = Vec::new();
    for _ in 0..count {
        let length = reader.varint()?;
        let term = std::str::from_utf8(reader.take(length)?)
            .map_err(|_| DecodeError::InvalidUtf8)?
            .to_owned();
        document.push((term, reader.u32()?));
    }
    reader.finish()?;
    Ok(document)
}

fn decode_row_posting(bytes: &[u8]) -> Result<(Vec<u32>, u32), DecodeError> {
    let mut reader = Reader::new(bytes);
    let frequency = reader.u32()?;
    let length = reader.u32()?;
    let mut positions = Vec::new();
    let mut position = 0u32;
    for _ in 0..frequency {
        let step = u32::try_from(reader.varint()?).map_err(|_| DecodeError::LengthOverflow)?;
        position = position
            .checked_add(step)
            .ok_or(DecodeError::LengthOverflow)?;
        positions.push(position);
    }
    reader.finish()?;
    if positions.is_empty() {
        return Err(DecodeError::UnexpectedEnd);
    }
    Ok((positions, length))
}

fn encode_vector(vector: &[f64]) -> Vec<u8> {
    match vector
        .iter()
        .map(|item| single_precision(*item))
        .collect::<Option<Vec<f32>>>()
    {
        Some(single) => single.iter().flat_map(|item| item.to_be_bytes()).collect(),
        None => vector.iter().flat_map(|item| item.to_be_bytes()).collect(),
    }
}

enum StoredVector<'a> {
    Single(&'a [[u8; 4]]),
    Double(&'a [[u8; 8]]),
}

fn stored_vector(bytes: &[u8], dimension: usize) -> Result<StoredVector<'_>, DecodeError> {
    let single = dimension
        .checked_mul(4)
        .ok_or(DecodeError::LengthOverflow)?;
    if bytes.len() < single {
        return Err(DecodeError::UnexpectedEnd);
    }
    if bytes.len() == single {
        return Ok(StoredVector::Single(bytes.as_chunks::<4>().0));
    }
    if bytes.len() - single == single {
        return Ok(StoredVector::Double(bytes.as_chunks::<8>().0));
    }
    Err(DecodeError::TrailingBytes)
}

fn bm25(idf: f64, frequency: u32, length: u32, average_length: f64) -> f64 {
    let frequency = f64::from(frequency);
    let relative_length = f64::from(length) / average_length;
    idf * frequency * (BM25_K1 + 1.0)
        / (frequency + BM25_K1 * (1.0 - BM25_B + BM25_B * relative_length))
}

fn ranking(left: &(u64, f64), right: &(u64, f64)) -> Ordering {
    left.1
        .is_nan()
        .cmp(&right.1.is_nan())
        .then_with(|| right.1.total_cmp(&left.1))
        .then_with(|| left.0.cmp(&right.0))
}

trait Scores {
    fn offer(&mut self, scored: (u64, f64));
}

impl Scores for Vec<(u64, f64)> {
    fn offer(&mut self, scored: (u64, f64)) {
        self.push(scored);
    }
}

struct Best {
    limit: usize,
    held: Vec<(u64, f64)>,
    floor: Option<(u64, f64)>,
}

impl Scores for Best {
    fn offer(&mut self, scored: (u64, f64)) {
        if self.limit == 0
            || self.floor.is_some_and(|floor| {
                scored.1 < floor.1 || ranking(&scored, &floor) != Ordering::Less
            })
        {
            return;
        }
        self.held.push(scored);
        if self.held.len() >= self.limit.saturating_mul(2).max(Self::LEAST_ROOM) {
            self.keep_best();
            self.floor = self.held.last().copied();
        }
    }
}

impl Best {
    const LEAST_ROOM: usize = 64;

    fn new(limit: usize) -> Self {
        Self {
            limit,
            held: Vec::new(),
            floor: None,
        }
    }

    fn keep_best(&mut self) {
        if self.limit < self.held.len() {
            self.held.select_nth_unstable_by(self.limit - 1, ranking);
            self.held.truncate(self.limit);
        }
    }

    fn into_sorted(mut self) -> Vec<(u64, f64)> {
        self.keep_best();
        self.held.sort_unstable_by(ranking);
        self.held
    }
}

/// Scored elements read best first, in the order of [`ranking`]. Building it costs about one
/// comparison per element, and reading each element about two per level of the heap, so a
/// search that reads few of many elements does not sort the rest.
pub(crate) struct Ranked(BinaryHeap<Ranking>);

struct Ranking((u64, f64));

impl Ord for Ranking {
    fn cmp(&self, other: &Self) -> Ordering {
        ranking(&other.0, &self.0)
    }
}

impl PartialOrd for Ranking {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Ranking {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Ranking {}

impl Ranked {
    pub(crate) fn new(scored: Vec<(u64, f64)>) -> Self {
        Self(scored.into_iter().map(Ranking).collect())
    }
}

impl Iterator for Ranked {
    type Item = (u64, f64);

    fn next(&mut self) -> Option<(u64, f64)> {
        self.0.pop().map(|Ranking(scored)| scored)
    }
}

impl<T: ReadTransaction> GraphTx<T> {
    /// Whether the keyword indexes were built by this build's tokenizer, as the stored
    /// fingerprint records.
    pub(crate) fn tokenizer_is_current(&self) -> Result<bool, GraphError> {
        let stored = self.transaction.get(Table::Metadata, keys::TOKENIZER_KEY)?;
        Ok(stored.as_deref() == Some(tokenize::fingerprint()))
    }

    /// Every index, by name.
    pub(crate) fn indexes(&self) -> Result<Vec<(String, Index)>, GraphError> {
        self.transaction
            .scan_prefix(Table::Indexes, &[])?
            .into_iter()
            .map(|(name, value)| {
                let name = String::from_utf8(name).map_err(|_| DecodeError::InvalidUtf8)?;
                Ok((name, Index::decode(&value)?))
            })
            .collect()
    }

    /// Every index as the host sees it, in ascending byte order of name.
    pub(crate) fn index_infos(&self) -> Result<Vec<IndexInfo>, GraphError> {
        self.indexes()?
            .into_iter()
            .map(|(name, index)| {
                let (element, target) = match index.definition.target {
                    Target::Label(label) => (ElementKind::Node, self.token_name(label)?),
                    Target::RelationshipType(rel_type) => {
                        (ElementKind::Relationship, self.token_name(rel_type)?)
                    }
                };
                let property = |key| self.token_name(key).map(|name| name.to_string());
                let details = match index.definition.kind {
                    IndexKind::Keyword { properties } => {
                        let mut properties = properties
                            .into_iter()
                            .map(property)
                            .collect::<Result<Vec<_>, _>>()?;
                        properties.sort();
                        IndexDetails::Keyword { properties }
                    }
                    IndexKind::Vector {
                        property: key,
                        dimension,
                        metric,
                    } => IndexDetails::Vector {
                        property: property(key)?,
                        dimension: dimension as usize,
                        metric,
                    },
                    IndexKind::Property {
                        property: key,
                        unique: false,
                    } => IndexDetails::Property {
                        property: property(key)?,
                    },
                    IndexKind::Property {
                        property: key,
                        unique: true,
                    } => IndexDetails::Unique {
                        property: property(key)?,
                    },
                };
                Ok(IndexInfo {
                    name,
                    element,
                    target: target.to_string(),
                    details,
                })
            })
            .collect()
    }

    /// The stored bytes of every index definition, read from storage at most once per transaction.
    /// The properties of the node indexes for which `covers` holds, given each index's label
    /// and properties.
    pub(crate) fn node_index_keys(
        &self,
        mut covers: impl FnMut(Token<Label>, &[Token<PropertyKey>]) -> bool,
    ) -> Result<BTreeSet<Token<PropertyKey>>, GraphError> {
        let mut keys = BTreeSet::new();
        for bytes in self.index_definitions()?.iter() {
            let (id, target, reader) = Index::decode_target(bytes)?;
            if let Target::Label(label) = target {
                let index = Index::decode_kind(id, target, reader)?;
                let properties = index.definition.kind.properties();
                if covers(label, properties) {
                    keys.extend(properties.iter().copied());
                }
            }
        }
        Ok(keys)
    }

    /// Whether an index covers relationships of type `rel_type`.
    pub(crate) fn relationship_type_indexed(
        &self,
        rel_type: Token<RelationshipType>,
    ) -> Result<bool, GraphError> {
        for bytes in self.index_definitions()?.iter() {
            if Index::decode_target(bytes)?.1 == Target::RelationshipType(rel_type) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn index_definitions(&self) -> Result<Arc<[Vec<u8>]>, GraphError> {
        if let Some(definitions) = self.index_definitions.get() {
            return Ok(Arc::clone(definitions));
        }
        let mut definitions = Vec::new();
        self.transaction.visit_prefix(
            Table::Indexes,
            &[],
            |_, bytes| -> Result<(), GraphError> {
                definitions.push(bytes.to_vec());
                Ok(())
            },
        )?;
        let definitions: Arc<[Vec<u8>]> = definitions.into();
        Ok(Arc::clone(
            self.index_definitions.get_or_init(|| definitions),
        ))
    }

    fn index(&self, name: &str) -> Result<Option<Index>, GraphError> {
        let bytes = self.transaction.get(Table::Indexes, name.as_bytes())?;
        Ok(bytes.map(|bytes| Index::decode(&bytes)).transpose()?)
    }

    fn searched_index<F: Searched>(
        &self,
        name: &str,
        element: ElementKind,
    ) -> Result<(u32, F), GraphError> {
        let what = match element {
            ElementKind::Node => F::OVER_NODES,
            ElementKind::Relationship => F::OVER_RELATIONSHIPS,
        };
        self.index(name)?
            .filter(|index| index.definition.target.element_kind() == element)
            .and_then(|index| Some((index.id, F::fields(&index.definition.kind)?)))
            .ok_or_else(|| GraphError::IndexNotFound(name.to_owned(), what))
    }

    /// The IDs of the elements of kind `element` that best match `text` in the keyword index
    /// `name`, ranked by BM25. An element matches when it matches any clause of the text. A
    /// phrase is ranked as one term whose occurrences are the phrase's, and a prefix by the
    /// best of the terms it starts.
    pub(crate) fn keyword_search(
        &self,
        name: &str,
        element: ElementKind,
        text: &str,
        limit: usize,
    ) -> Result<Vec<(u64, f64)>, GraphError> {
        let (id, KeywordFields) = self.searched_index(name, element)?;
        let totals = self
            .transaction
            .get(Table::KeywordTotals, &keys::index_prefix(id))?
            .ok_or(GraphError::Corrupt("a keyword index has no totals"))?;
        let (documents, length) = decode_totals(&totals)?;
        if documents == 0 {
            return Ok(Vec::new());
        }
        let average_length = length as f64 / documents as f64;
        let score = |matches: BTreeMap<u64, (u32, u32)>| {
            let matching = matches.len() as f64;
            let idf = (1.0 + (documents as f64 - matching + 0.5) / (matching + 0.5)).ln();
            matches
                .into_iter()
                .map(move |(element, (frequency, length))| {
                    (element, bm25(idf, frequency, length, average_length))
                })
        };
        let mut scores: BTreeMap<u64, f64> = BTreeMap::new();
        for clause in tokenize::clauses(text) {
            let clause_scores: BTreeMap<u64, f64> = match &clause {
                Clause::Term(term) => {
                    let mut counts = BTreeMap::new();
                    self.visit_posting_blocks(&keys::posting_prefix(id, term), |key, value| {
                        let mut entries = Entries::new(keys::parse_posting_block(key)?, value);
                        while let Some(entry) = entries.next_counts() {
                            let (element, frequency, length) = entry?;
                            counts.insert(element, (frequency, length));
                        }
                        Ok(())
                    })?;
                    score(counts).collect()
                }
                Clause::Prefix(prefix) => {
                    let mut best_scores: BTreeMap<u64, f64> = BTreeMap::new();
                    let mut current: Option<Vec<u8>> = None;
                    let mut counts = BTreeMap::new();
                    let mut merge = |counts: BTreeMap<u64, (u32, u32)>| {
                        for (element, value) in score(counts) {
                            let held = best_scores.entry(element).or_insert(value);
                            *held = held.max(value);
                        }
                    };
                    self.visit_posting_blocks(&keys::term_prefix(id, prefix), |key, value| {
                        let term = keys::parse_posting_term(key)?.as_bytes();
                        if current.as_deref() != Some(term) {
                            merge(std::mem::take(&mut counts));
                            current = Some(term.to_vec());
                        }
                        let mut entries = Entries::new(keys::parse_posting_block(key)?, value);
                        while let Some(entry) = entries.next_counts() {
                            let (element, frequency, length) = entry?;
                            counts.insert(element, (frequency, length));
                        }
                        Ok(())
                    })?;
                    merge(counts);
                    best_scores
                }
                Clause::Phrase(terms) => score(self.phrase_matches(id, terms)?).collect(),
            };
            for (element, value) in clause_scores {
                *scores.entry(element).or_insert(0.0) += value;
            }
        }
        let mut best = Best::new(limit);
        scores.into_iter().for_each(|scored| best.offer(scored));
        Ok(best.into_sorted())
    }

    fn postings(&self, index: u32, term: &str) -> Result<BTreeMap<u64, Posting>, GraphError> {
        let mut postings = BTreeMap::new();
        self.visit_posting_blocks(&keys::posting_prefix(index, term), |key, value| {
            for posting in Entries::new(keys::parse_posting_block(key)?, value) {
                let posting = posting?;
                postings.insert(posting.element, posting);
            }
            Ok(())
        })?;
        Ok(postings)
    }

    fn visit_posting_blocks(
        &self,
        prefix: &[u8],
        mut visit: impl FnMut(&[u8], &[u8]) -> Result<(), GraphError>,
    ) -> Result<(), GraphError> {
        let mut held = self.postings.under(prefix).peekable();
        self.transaction
            .visit_prefix(Table::KeywordPostings, prefix, |key, value| {
                while let Some((at, block)) = held.next_if(|(at, _)| at.as_slice() <= key) {
                    if let Some(bytes) = block.bytes() {
                        visit(&at, bytes)?;
                    }
                    if at.as_slice() == key {
                        return Ok(());
                    }
                }
                visit(key, value)
            })?;
        held.try_for_each(|(at, block)| match block.bytes() {
            Some(bytes) => visit(&at, bytes),
            None => Ok(()),
        })
    }

    fn posting_blocks(&self, index: u32, term: &str) -> Result<usize, GraphError> {
        let prefix = keys::posting_prefix(index, term);
        let mut blocks = self.postings.under(&prefix).count();
        self.transaction
            .visit_prefix_peek(Table::KeywordPostings, &prefix, |_, _| {
                blocks += 1;
                Ok::<(), GraphError>(())
            })?;
        Ok(blocks)
    }

    fn postings_of<V>(
        &self,
        index: u32,
        term: &str,
        elements: &BTreeMap<u64, V>,
    ) -> Result<BTreeMap<u64, Posting>, GraphError> {
        let mut postings = BTreeMap::new();
        let mut keep = |block: u64, bytes: &[u8]| -> Result<(), GraphError> {
            for posting in Entries::new(block, bytes) {
                let posting = posting?;
                if elements.contains_key(&posting.element) {
                    postings.insert(posting.element, posting);
                }
            }
            Ok(())
        };
        let mut key = Vec::new();
        let mut blocks: Vec<u64> = elements
            .keys()
            .map(|element| postings::block_of(*element))
            .collect();
        blocks.dedup();
        for block in blocks {
            keys::put_posting_key(&mut key, index, term, block);
            match self.postings.get(&key, block) {
                Some(held) => {
                    if let Some(bytes) = held.bytes() {
                        keep(block, bytes)?;
                    }
                }
                None => {
                    self.transaction
                        .get_with(Table::KeywordPostings, &key, |bytes| keep(block, bytes))?;
                }
            }
        }
        Ok(postings)
    }

    fn phrase_matches(
        &self,
        index: u32,
        terms: &[Term],
    ) -> Result<BTreeMap<u64, (u32, u32)>, GraphError> {
        let mut matches = BTreeMap::new();
        let mut sizes = Vec::with_capacity(terms.len());
        for term in terms {
            sizes.push(self.posting_blocks(index, &term.text)?);
        }
        let Some((rarest, _)) = sizes.iter().enumerate().min_by_key(|(_, size)| **size) else {
            return Ok(matches);
        };
        let rarest_offset = terms[rarest].position;
        let mut anchor = self.postings(index, &terms[rarest].text)?;
        let mut lists = Vec::with_capacity(terms.len() - 1);
        for (position, term) in terms.iter().enumerate() {
            if position == rarest {
                continue;
            }
            let postings = self.postings_of(index, &term.text, &anchor)?;
            anchor.retain(|element, _| postings.contains_key(element));
            lists.push((term.position, postings));
        }
        for (element, posting) in &anchor {
            let others: Vec<_> = lists
                .iter()
                .map(|(offset, postings)| (*offset, &postings[element]))
                .collect();
            let occurrences = posting
                .positions
                .iter()
                .filter_map(|start| start.checked_sub(rarest_offset))
                .filter(|base| {
                    others.iter().all(|(offset, other)| {
                        base.checked_add(*offset)
                            .is_some_and(|at| other.positions.binary_search(&at).is_ok())
                    })
                })
                .count();
            if occurrences > 0 {
                let occurrences = u32::try_from(occurrences).unwrap_or(u32::MAX);
                matches.insert(*element, (occurrences, posting.length));
            }
        }
        Ok(matches)
    }

    /// The IDs of the elements of kind `element` whose vectors in the vector index `name` are
    /// closest to `query`, found by scoring every vector in the index.
    pub(crate) fn vector_search(
        &self,
        name: &str,
        element: ElementKind,
        query: &[f64],
        limit: usize,
    ) -> Result<Vec<(u64, f64)>, GraphError> {
        let mut best = Best::new(limit);
        self.score_vectors(name, element, query, &mut best)?;
        Ok(best.into_sorted())
    }

    /// Every element of kind `element` in the vector index `name`, with the score of its vector
    /// against `query`, in no particular order.
    pub(crate) fn vector_scores(
        &self,
        name: &str,
        element: ElementKind,
        query: &[f64],
    ) -> Result<Vec<(u64, f64)>, GraphError> {
        let mut scored = Vec::new();
        self.score_vectors(name, element, query, &mut scored)?;
        Ok(scored)
    }

    fn score_vectors(
        &self,
        name: &str,
        element: ElementKind,
        query: &[f64],
        scored: &mut impl Scores,
    ) -> Result<(), GraphError> {
        let (id, VectorFields { dimension, metric }) = self.searched_index(name, element)?;
        if usize::try_from(dimension).ok() != Some(query.len()) {
            return Err(GraphError::InvalidQueryVector(format!(
                "index `{name}` holds vectors of {dimension} numbers, not {}",
                query.len()
            )));
        }
        if !query.iter().all(|item| item.is_finite()) {
            return Err(GraphError::InvalidQueryVector(
                "a query vector holds only finite numbers".to_owned(),
            ));
        }
        if !metric.admits(query) {
            return Err(GraphError::InvalidQueryVector(
                "the query vector is too long, or for a cosine index too short, to score"
                    .to_owned(),
            ));
        }
        let query_norm = norm(query);
        let mut singles = Batch::<f32>::new(query.len());
        let mut doubles = Batch::<f64>::new(query.len());
        self.transaction.visit_prefix(
            Table::Vectors,
            &keys::index_prefix(id),
            |key, value| -> Result<(), GraphError> {
                let id = keys::parse_index_entry_key(key)?;
                match stored_vector(value, query.len())? {
                    StoredVector::Single(numbers) => {
                        if singles.push(id, numbers, f32::from_be_bytes) {
                            singles.score_into(metric, query, query_norm, scored);
                        }
                    }
                    StoredVector::Double(numbers) => {
                        if doubles.push(id, numbers, f64::from_be_bytes) {
                            doubles.score_into(metric, query, query_norm, scored);
                        }
                    }
                }
                Ok(())
            },
        )?;
        singles.score_into(metric, query, query_norm, scored);
        doubles.score_into(metric, query, query_norm, scored);
        Ok(())
    }

    /// The ID of a property index, unique or not, over `property` of the elements `target`
    /// covers, if there is one.
    pub(crate) fn property_index(
        &self,
        target: Target,
        property: Token<PropertyKey>,
    ) -> Result<Option<u32>, GraphError> {
        for bytes in self.index_definitions()?.iter() {
            let index = Index::decode(bytes)?;
            if index.definition.target == target
                && matches!(index.definition.kind, IndexKind::Property { property: held, .. } if held == property)
            {
                return Ok(Some(index.id));
            }
        }
        Ok(None)
    }

    fn first_two_holders(&self, index: u32, value: &[u8]) -> Result<Vec<u64>, GraphError> {
        let mut holders = Vec::with_capacity(2);
        let visited = self.transaction.visit_prefix(
            Table::PropertyEntries,
            &keys::property_entry_bound(index, value),
            |key, _| {
                if holders.len() == 2 {
                    return Err(Visit::Over);
                }
                holders.push(keys::parse_property_entry_element(key)?);
                Ok(())
            },
        );
        match visited {
            Ok(()) | Err(Visit::Over) => Ok(holders),
            Err(Visit::Failed(error)) => Err(error),
        }
    }

    /// The first value that two elements of the unique index `index` share, in key order, read
    /// in one pass over its entries, as the two elements that hold it.
    pub(crate) fn first_shared_value(&self, index: u32) -> Result<Option<(u64, u64)>, GraphError> {
        self.first_shared_value_paced(index, &mut None)
    }

    fn first_shared_value_paced(
        &self,
        index: u32,
        pace: &mut Option<Pace>,
    ) -> Result<Option<(u64, u64)>, GraphError> {
        let mut last: Option<(Vec<u8>, u64)> = None;
        let mut shared = None;
        let visited = self.transaction.visit_prefix(
            Table::PropertyEntries,
            &keys::index_prefix(index),
            |key, _| {
                read(pace, 1).map_err(Visit::Failed)?;
                let element = keys::parse_property_entry_element(key)?;
                let value = &key[..key.len() - 8];
                if let Some((held, first)) = &last
                    && held.as_slice() == value
                {
                    shared = Some((*first, element));
                    return Err(Visit::Over);
                }
                last = Some((value.to_vec(), element));
                Ok(())
            },
        );
        match visited {
            Ok(()) | Err(Visit::Over) => Ok(shared),
            Err(Visit::Failed(error)) => Err(error),
        }
    }

    fn unique_violation(&self, index: u32, elements: (u64, u64)) -> Result<GraphError, GraphError> {
        let (name, index) = self
            .indexes()?
            .into_iter()
            .find(|(_, held)| held.id == index)
            .ok_or(GraphError::Corrupt("a unique index went missing"))?;
        let property = self.token_name(index.definition.kind.properties()[0])?;
        Ok(GraphError::UniqueViolation {
            index: name,
            property: property.to_string(),
            element: index.definition.target.element_kind(),
            elements,
        })
    }

    /// The IDs, ascending and each once, of the elements in the property index `index` whose
    /// value keys lie in any of `ranges`.
    pub(crate) fn property_seek(
        &self,
        index: u32,
        ranges: &[KeyRange],
    ) -> Result<Vec<u64>, GraphError> {
        let mut elements = Vec::new();
        for range in ranges {
            self.transaction.visit_range(
                Table::PropertyEntries,
                &keys::property_entry_bound(index, &range.start),
                &keys::property_entry_bound(index, &range.end),
                |key, _| -> Result<(), GraphError> {
                    elements.push(keys::parse_property_entry_element(key)?);
                    Ok(())
                },
            )?;
        }
        elements.sort_unstable();
        elements.dedup();
        Ok(elements)
    }

    /// [`property_seek`](Self::property_seek), or `None` as soon as the ranges hold more than
    /// `limit` entries, without reading the rest.
    pub(crate) fn property_seek_within(
        &self,
        index: u32,
        ranges: &[KeyRange],
        limit: usize,
    ) -> Result<Option<Vec<u64>>, GraphError> {
        let mut elements = Vec::new();
        for range in ranges {
            let visited = self.transaction.visit_range(
                Table::PropertyEntries,
                &keys::property_entry_bound(index, &range.start),
                &keys::property_entry_bound(index, &range.end),
                |key, _| {
                    if elements.len() == limit {
                        return Err(Visit::Over);
                    }
                    elements.push(keys::parse_property_entry_element(key)?);
                    Ok(())
                },
            );
            match visited {
                Ok(()) => {}
                Err(Visit::Over) => return Ok(None),
                Err(Visit::Failed(error)) => return Err(error),
            }
        }
        elements.sort_unstable();
        elements.dedup();
        Ok(Some(elements))
    }

    fn covered_ids(&self, target: Target, pace: &mut Option<Pace>) -> Result<Vec<u64>, GraphError> {
        let mut ids = Vec::new();
        match target {
            Target::Label(label) => {
                ids.extend(
                    self.node_ids_with_label(label)?
                        .into_iter()
                        .map(|node| node.0),
                );
                read(pace, u32::try_from(ids.len()).unwrap_or(u32::MAX))?;
            }
            Target::RelationshipType(covered) => {
                self.visit_relationship_records(|id, record| {
                    read(pace, 1)?;
                    if RelationshipRecord::decode(record)?.rel_type == covered {
                        ids.push(id.0);
                    }
                    Ok(())
                })?
            }
        }
        Ok(ids)
    }

    fn covered_entry(
        &self,
        reader: &mut ColumnReader,
        definition: &IndexDefinition,
        id: u64,
    ) -> Result<Option<Entry>, GraphError> {
        Ok(match definition.target {
            Target::Label(label) => {
                let (group, slot) = meta::locate(NodeId(id));
                let mut record = NodeRecord {
                    labels: BTreeSet::from([label]),
                    properties: Properties::new(),
                };
                for key in definition.kind.properties() {
                    if let Some(value) = self.column_value(reader, group, slot, *key)? {
                        record.properties.insert(*key, value);
                    }
                }
                definition.entry(Element::Node(&record))
            }
            Target::RelationshipType(_) => {
                let relationship = RelationshipId(id);
                let record = self
                    .relationship(relationship)?
                    .ok_or(GraphError::RelationshipNotFound(relationship))?;
                definition.entry(Element::Relationship(&record))
            }
        })
    }
}

impl<T: WriteTransaction> GraphTx<T> {
    fn intern_target(&mut self, target: IndexTarget<'_>) -> Result<Target, GraphError> {
        Ok(match target {
            IndexTarget::Label(label) => Target::Label(self.intern_token(label)?),
            IndexTarget::RelationshipType(rel_type) => {
                Target::RelationshipType(self.intern_token(rel_type)?)
            }
        })
    }

    /// Creates a keyword index over the string properties `properties` of the elements
    /// `target` covers, filled from the elements already there.
    pub(crate) fn create_keyword_index(
        &mut self,
        name: &str,
        target: IndexTarget<'_>,
        properties: &[&str],
    ) -> Result<(), GraphError> {
        if properties.is_empty() {
            return Err(GraphError::InvalidIndex(
                "a keyword index needs at least one property",
            ));
        }
        let target = self.intern_target(target)?;
        let mut tokens = properties
            .iter()
            .map(|property| self.intern_token(property))
            .collect::<Result<Vec<_>, _>>()?;
        tokens.sort();
        tokens.dedup();
        self.create_index(
            name,
            IndexDefinition {
                target,
                kind: IndexKind::Keyword { properties: tokens },
            },
        )
    }

    /// Creates a vector index over the list property `property` of the elements `target`
    /// covers, filled from the elements already there.
    pub(crate) fn create_vector_index(
        &mut self,
        name: &str,
        target: IndexTarget<'_>,
        property: &str,
        dimension: usize,
        metric: VectorMetric,
    ) -> Result<(), GraphError> {
        let dimension = u32::try_from(dimension)
            .ok()
            .filter(|dimension| *dimension > 0)
            .ok_or(GraphError::InvalidIndex(
                "a vector index needs a dimension from one to u32::MAX",
            ))?;
        let target = self.intern_target(target)?;
        let property = self.intern_token(property)?;
        self.create_index(
            name,
            IndexDefinition {
                target,
                kind: IndexKind::Vector {
                    property,
                    dimension,
                    metric,
                },
            },
        )
    }

    /// Creates a property index over the property `property` of the elements `target` covers,
    /// filled from the elements already there.
    pub(crate) fn create_property_index(
        &mut self,
        name: &str,
        target: IndexTarget<'_>,
        property: &str,
    ) -> Result<(), GraphError> {
        self.create_value_index(name, target, property, false)
    }

    /// Creates a unique property index over the property `property` of the elements `target`
    /// covers, filled from the elements already there. Fails with `UniqueViolation` when two of
    /// those elements hold one value.
    pub(crate) fn create_unique_index(
        &mut self,
        name: &str,
        target: IndexTarget<'_>,
        property: &str,
    ) -> Result<(), GraphError> {
        self.create_value_index(name, target, property, true)
    }

    fn create_value_index(
        &mut self,
        name: &str,
        target: IndexTarget<'_>,
        property: &str,
        unique: bool,
    ) -> Result<(), GraphError> {
        let target = self.intern_target(target)?;
        let property = self.intern_token(property)?;
        self.create_index(
            name,
            IndexDefinition {
                target,
                kind: IndexKind::Property { property, unique },
            },
        )
    }

    /// Fails with `UniqueViolation` when a value that this transaction indexed since the last
    /// check is held by more than one element of its unique index. Each statement and each
    /// commit ends with it, so a statement may pass through a shared value, as a swap of two
    /// values does, as long as it leaves none.
    pub(crate) fn check_unique(&mut self) -> Result<(), GraphError> {
        for (index, value) in std::mem::take(&mut self.unique_values) {
            if let [first, second] = self.first_two_holders(index, &value)?[..] {
                return Err(self.unique_violation(index, (first, second))?);
            }
        }
        Ok(())
    }

    fn create_index(&mut self, name: &str, definition: IndexDefinition) -> Result<(), GraphError> {
        if name.is_empty() {
            return Err(GraphError::InvalidIndex("an index needs a name"));
        }
        match self.index(name)? {
            Some(existing) if existing.definition == definition => return Ok(()),
            Some(_) => return Err(GraphError::IndexExists(name.to_owned())),
            None => {}
        }
        let id = u32::try_from(self.next_counter(keys::NEXT_INDEX_ID_KEY)?)
            .map_err(|_| GraphError::IdSpaceExhausted)?;
        let index = Index { id, definition };
        self.put_index_definition(name.as_bytes(), &index)?;
        let mut pace = self.pace.take();
        let built = self.build(&index, &mut pace);
        self.pace = pace;
        built
    }

    fn build(&mut self, index: &Index, pace: &mut Option<Pace>) -> Result<(), GraphError> {
        self.fill(index, pace)?;
        if matches!(
            index.definition.kind,
            IndexKind::Property { unique: true, .. }
        ) && let Some(elements) = self.first_shared_value_paced(index.id, pace)?
        {
            return Err(self.unique_violation(index.id, elements)?);
        }
        Ok(())
    }

    /// Makes each index this transaction builds from now on ask `pace` whether it must stop,
    /// once for each run of elements it reads, and fail with [`GraphError::Stopped`] when it
    /// must. With `None` a build never stops.
    pub(crate) fn pace_builds(&mut self, pace: Option<Pace>) {
        self.pace = pace;
    }

    fn forget_index_definitions(&mut self) {
        self.index_definitions.take();
        if let Some(catalog) = &mut self.catalog {
            catalog.changed = true;
        }
    }

    fn put_index_definition(&mut self, name: &[u8], index: &Index) -> Result<(), GraphError> {
        self.forget_index_definitions();
        Ok(self
            .transaction
            .put(Table::Indexes, name, &index.encode())?)
    }

    fn fill(&mut self, index: &Index, pace: &mut Option<Pace>) -> Result<(), GraphError> {
        if matches!(index.definition.kind, IndexKind::Keyword { .. }) {
            self.transaction.put(
                Table::KeywordTotals,
                &keys::index_prefix(index.id),
                &encode_totals(0, 0),
            )?;
        }
        for element in self.covered_ids(index.definition.target, pace)? {
            read(pace, 1)?;
            let entry = self
                .with_reader(|tx, reader| tx.covered_entry(reader, &index.definition, element))?;
            if let Some(entry) = entry {
                self.put_entry(index, element, &entry)?;
            }
        }
        Ok(())
    }

    /// Records this build's tokenizer as the one the keyword indexes follow.
    pub(crate) fn record_current_tokenizer(&mut self) -> Result<(), GraphError> {
        Ok(self.transaction.put(
            Table::Metadata,
            keys::TOKENIZER_KEY,
            tokenize::fingerprint(),
        )?)
    }

    fn keyword_indexes(&self) -> Result<Vec<Index>, GraphError> {
        let mut keyword: Vec<Index> = self
            .indexes()?
            .into_iter()
            .map(|(_, index)| index)
            .filter(|index| matches!(index.definition.kind, IndexKind::Keyword { .. }))
            .collect();
        keyword.sort_by_key(|index| index.id);
        Ok(keyword)
    }

    /// Stores each vector of a vector index that single precision holds bit for bit in four bytes
    /// a number, from `cursor` on, until `budget` is full, as graph formats before 18 stored every
    /// vector in eight. Returns where the next commit resumes, or `None` once every vector is
    /// stored as this build stores it. A vector already in four bytes a number is left as it is,
    /// so the step can restart from its beginning.
    pub(crate) fn narrow_vectors_from(
        &mut self,
        cursor: Option<&[u8]>,
        budget: &mut UpgradeBudget,
    ) -> Result<Option<Vec<u8>>, GraphError> {
        let dimensions: BTreeMap<[u8; 4], usize> = self
            .indexes()?
            .into_iter()
            .filter_map(|(_, index)| match index.definition.kind {
                IndexKind::Vector { dimension, .. } => usize::try_from(dimension)
                    .ok()
                    .map(|dimension| (keys::index_prefix(index.id), dimension)),
                IndexKind::Keyword { .. } | IndexKind::Property { .. } => None,
            })
            .collect();
        let mut after_every_entry = keys::index_entry_key(u32::MAX, u64::MAX).to_vec();
        after_every_entry.push(0);
        let mut narrowed = Vec::new();
        let mut next = None;
        let complete = finished(self.transaction.visit_range(
            Table::Vectors,
            cursor.unwrap_or_default(),
            &after_every_entry,
            |key, value| {
                let Some(dimension) = key
                    .first_chunk::<4>()
                    .and_then(|index| dimensions.get(index))
                else {
                    return Ok(());
                };
                let StoredVector::Double(numbers) = stored_vector(value, *dimension)? else {
                    return Ok(());
                };
                let vector: Vec<f64> = numbers
                    .iter()
                    .map(|bytes| f64::from_be_bytes(*bytes))
                    .collect();
                let encoded = encode_vector(&vector);
                if encoded.len() == value.len() {
                    return Ok(());
                }
                if budget.full() {
                    next = Some(key.to_vec());
                    return Err(Scan::Full);
                }
                budget.spend(key.len() + encoded.len());
                narrowed.push((key.to_vec(), encoded));
                Ok(())
            },
        ))?;
        for (key, value) in narrowed {
            self.transaction.put(Table::Vectors, &key, &value)?;
        }
        Ok(if complete { None } else { next })
    }

    /// Rebuilds the keyword indexes for this build's tokenizer from `cursor` on, until `budget`
    /// is full. Returns where the next commit resumes, or `None` once every keyword index is
    /// rebuilt. The upgrade records the tokenizer after the last step.
    pub(crate) fn rebuild_keyword_indexes_from(
        &mut self,
        cursor: Option<&[u8]>,
        budget: &mut UpgradeBudget,
    ) -> Result<Option<Vec<u8>>, GraphError> {
        let keyword = self.keyword_indexes()?;
        let (mut id, mut rebuild) = match cursor {
            Some(cursor) => Rebuild::decode(cursor)?,
            None => (0, Rebuild::start(0)),
        };
        loop {
            let Some(index) = keyword.iter().find(|index| index.id >= id) else {
                return Ok(None);
            };
            if index.id != id {
                (id, rebuild) = (index.id, Rebuild::start(index.id));
            }
            let at = match rebuild {
                Rebuild::Filling { at } => at,
                Rebuild::Clearing { table, from } => {
                    if let Some(resume) = self.clear_from(index, table, from, budget)? {
                        return Ok(Some(resume.encode(id)));
                    }
                    self.transaction.put(
                        Table::KeywordTotals,
                        &keys::index_prefix(index.id),
                        &encode_totals(0, 0),
                    )?;
                    budget.spend(64);
                    if budget.full() {
                        return Ok(Some(Rebuild::Filling { at: 0 }.encode(id)));
                    }
                    0
                }
            };
            match self.fill_from(index, at, budget)? {
                Some(next) => return Ok(Some(Rebuild::Filling { at: next }.encode(id))),
                None => match id.checked_add(1) {
                    Some(next) => (id, rebuild) = (next, Rebuild::start(next)),
                    None => return Ok(None),
                },
            }
            if budget.full() {
                return Ok(Some(rebuild.encode(id)));
            }
        }
    }

    fn fill_from(
        &mut self,
        index: &Index,
        at: u64,
        budget: &mut UpgradeBudget,
    ) -> Result<Option<u64>, GraphError> {
        const WINDOW: u64 = 64;
        let mut at = at;
        loop {
            let (elements, next) = match index.definition.target {
                Target::Label(label) => {
                    let (group, _) = meta::locate(NodeId(at));
                    match self.node_group(group, Some(label))? {
                        Some((group, ids)) => (
                            ids.iter().map(|id| id.0).filter(|id| *id >= at).collect(),
                            meta::first_node(group + 1).0,
                        ),
                        None => return Ok(None),
                    }
                }
                Target::RelationshipType(covered) => {
                    let last = match self
                        .transaction
                        .get(Table::Metadata, keys::NEXT_RELATIONSHIP_ID_KEY)?
                    {
                        Some(bytes) => super::decode_u64(&bytes)?,
                        None => 0,
                    };
                    if at > last {
                        return Ok(None);
                    }
                    let (chunk, _) = relationships::locate(RelationshipId(at));
                    let end = chunk.saturating_add(WINDOW);
                    let mut ids = Vec::new();
                    self.transaction.visit_range(
                        Table::RelationshipChunks,
                        &relationships::chunk_key(chunk),
                        &relationships::chunk_key(end),
                        |key, value| {
                            let chunk = relationships::parse_key(key)?;
                            for entry in ChunkRef::parse(key, value)?.entries() {
                                let (slot, record) = entry?;
                                let id = relationships::relationship_at(chunk, slot).0;
                                if id >= at
                                    && RelationshipRecord::decode(&record)?.rel_type == covered
                                {
                                    ids.push(id);
                                }
                            }
                            Ok::<(), GraphError>(())
                        },
                    )?;
                    (ids, relationships::relationship_at(end, 0).0)
                }
            };
            for element in elements {
                let entry = self.with_reader(|tx, reader| {
                    tx.covered_entry(reader, &index.definition, element)
                })?;
                let staged = match entry {
                    Some(entry) => self.insert_entry(index, element, &entry)?,
                    None => 0,
                };
                budget.spend(SCAN_BYTES.saturating_add(staged));
                if budget.full() {
                    return Ok(Some(element + 1));
                }
            }
            at = next;
        }
    }

    /// Rewrites the postings stored before format version 14, one row per term and element, as
    /// posting blocks, from the row key `cursor` on, until `budget` is full. Rows sort by index,
    /// term, and element, and a block's key sorts before the rows of the elements after it, so
    /// every key from the cursor on is a row still to move. Returns where the next commit
    /// resumes, or `None` once every keyword index holds blocks only.
    pub(crate) fn move_postings_to_blocks_from(
        &mut self,
        cursor: Option<&[u8]>,
        budget: &mut UpgradeBudget,
    ) -> Result<Option<Vec<u8>>, GraphError> {
        let keyword: Vec<u32> = self
            .keyword_indexes()?
            .iter()
            .map(|index| index.id)
            .collect();
        let mut start = match cursor {
            Some(cursor) => cursor.to_vec(),
            None => match keyword.first() {
                Some(id) => keys::index_prefix(*id).to_vec(),
                None => return Ok(None),
            },
        };
        loop {
            let id = start
                .get(..4)
                .and_then(|bytes| bytes.try_into().ok())
                .map(u32::from_be_bytes)
                .ok_or(GraphError::Corrupt("an upgrade cursor names no index"))?;
            let end = id
                .checked_add(1)
                .map_or_else(|| vec![0xff; 5], |next| keys::index_prefix(next).to_vec());
            let mut rows = Vec::new();
            let complete = finished(self.transaction.visit_range(
                Table::KeywordPostings,
                &start,
                &end,
                |key, value| {
                    if budget.full() {
                        return Err(Scan::Full);
                    }
                    budget.spend(key.len() + value.len());
                    rows.push((key.to_vec(), value.to_vec()));
                    Ok(())
                },
            ))?;
            for (key, _) in &rows {
                self.transaction.delete(Table::KeywordPostings, key)?;
            }
            let mut block_key = Vec::new();
            for (key, value) in &rows {
                let term = keys::parse_posting_term(key)?;
                let element = keys::parse_posting_block(key)?;
                let (positions, length) = decode_row_posting(value)?;
                let block = postings::block_of(element);
                keys::put_posting_key(&mut block_key, id, term, block);
                self.edit_posting_block(&block_key, block, |held| {
                    held.insert(block, element, &positions, length)
                })?;
            }
            self.flush_postings()?;
            if !complete {
                let mut next = rows.last().map_or(start, |(key, _)| key.clone());
                next.push(0);
                return Ok(Some(next));
            }
            match keyword.iter().find(|next| **next > id) {
                Some(next) => start = keys::index_prefix(*next).to_vec(),
                None => return Ok(None),
            }
            if budget.full() {
                return Ok(Some(start));
            }
        }
    }

    /// Removes the index and all its entries. Returns whether there was one to remove.
    pub(crate) fn drop_index(&mut self, name: &str) -> Result<bool, GraphError> {
        let Some(index) = self.index(name)? else {
            return Ok(false);
        };
        self.forget_index_definitions();
        self.transaction.delete(Table::Indexes, name.as_bytes())?;
        self.clear(&index)?;
        Ok(true)
    }

    fn clear(&mut self, index: &Index) -> Result<(), GraphError> {
        let prefix = keys::index_prefix(index.id);
        self.postings.forget(&prefix);
        for table in ENTRY_TABLES {
            match index.id.checked_add(1) {
                Some(next) => {
                    self.transaction
                        .delete_range(table, &prefix, &keys::index_prefix(next))?;
                }
                None => {
                    let mut doomed = Vec::new();
                    self.transaction.visit_prefix(table, &prefix, |key, _| {
                        doomed.push(key.to_vec());
                        Ok::<(), GraphError>(())
                    })?;
                    for key in doomed {
                        self.transaction.delete(table, &key)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn clear_from(
        &mut self,
        index: &Index,
        table: u8,
        mut from: Vec<u8>,
        budget: &mut UpgradeBudget,
    ) -> Result<Option<Rebuild>, GraphError> {
        let prefix = keys::index_prefix(index.id);
        let end = index.id.checked_add(1).map(keys::index_prefix);
        self.postings.forget(&prefix);
        for (at, table) in (0u8..).zip(ENTRY_TABLES).skip(usize::from(table)) {
            let mut doomed = Vec::new();
            let mut visit = |key: &[u8]| {
                if budget.full() {
                    return Err(Scan::Full);
                }
                budget.spend(key.len().saturating_add(DELETE_BYTES));
                doomed.push(key.to_vec());
                Ok(())
            };
            let scanned = match &end {
                Some(end) => self
                    .transaction
                    .visit_range_peek(table, &from, end, |key, _| visit(key)),
                None => self
                    .transaction
                    .visit_prefix_peek(table, &prefix, |key, _| {
                        if key < from.as_slice() {
                            return Ok(());
                        }
                        visit(key)
                    }),
            };
            let complete = finished(scanned)?;
            for key in &doomed {
                self.transaction.delete(table, key)?;
            }
            if !complete {
                let from = doomed.pop().unwrap_or(from);
                return Ok(Some(Rebuild::Clearing { table: at, from }));
            }
            from = prefix.to_vec();
        }
        Ok(None)
    }

    /// Brings every index in line with the element with ID `element` that changed from
    /// `before` to `after`, both records of one node or of one relationship. `None` stands for
    /// an element that did not exist or no longer does. Only the definitions whose target
    /// covers `before` or `after` are decoded past their target.
    pub(crate) fn reindex(
        &mut self,
        element: u64,
        before: Option<Element<'_>>,
        after: Option<Element<'_>>,
    ) -> Result<(), GraphError> {
        for bytes in self.index_definitions()?.iter() {
            let (id, target, reader) = Index::decode_target(bytes)?;
            let covers = |record: &Element<'_>| target.covered(*record).is_some();
            let before = before.filter(covers);
            let after = after.filter(covers);
            if before.is_none() && after.is_none() {
                continue;
            }
            let index = Index::decode_kind(id, target, reader)?;
            let definition = &index.definition;
            let rows = |entry: &Entry| index.rows(element, entry);
            let old = before.and_then(|record| definition.entry(record));
            let new = after.and_then(|record| definition.entry(record));
            let unchanged = match definition.kind {
                IndexKind::Keyword { .. } => old == new,
                IndexKind::Vector { .. } | IndexKind::Property { .. } => {
                    old.as_ref().map(rows) == new.as_ref().map(rows)
                }
            };
            if unchanged {
                continue;
            }
            if before.is_some() {
                self.remove_entry(&index, element, old.as_ref())?;
            }
            if let Some(entry) = new {
                self.insert_entry(&index, element, &entry)?;
            }
        }
        Ok(())
    }

    fn insert_entry(
        &mut self,
        index: &Index,
        element: u64,
        entry: &Entry,
    ) -> Result<usize, GraphError> {
        if let (IndexKind::Property { unique: true, .. }, Entry::Property(value)) =
            (&index.definition.kind, entry)
        {
            self.unique_values.insert((index.id, value.clone()));
        }
        self.put_entry(index, element, entry)
    }

    fn put_entry(
        &mut self,
        index: &Index,
        element: u64,
        entry: &Entry,
    ) -> Result<usize, GraphError> {
        let mut staged = 0usize;
        for (table, key, value) in index.rows(element, entry) {
            staged = staged.saturating_add(key.len()).saturating_add(value.len());
            self.transaction.put(table, &key, &value)?;
        }
        if let Entry::Keyword(document) = entry {
            let length = document_length(document);
            let block = postings::block_of(element);
            let mut key = Vec::new();
            for (term, positions) in document.iter() {
                keys::put_posting_key(&mut key, index.id, term, block);
                let grown = self.edit_posting_block(&key, block, |held| {
                    held.insert(block, element, positions, length)
                })?;
                staged = staged.saturating_add(grown);
            }
            self.adjust_totals(index.id, length, true)?;
            staged = staged.saturating_add(TOTALS_ROW_BYTES);
        }
        Ok(staged)
    }

    fn edit_posting_block(
        &mut self,
        key: &[u8],
        block: u64,
        edit: impl FnOnce(&mut Block) -> Result<(), DecodeError>,
    ) -> Result<usize, GraphError> {
        let mut staged = 0usize;
        let held = match self.postings.get_mut(key, block) {
            Some(held) => held,
            None => {
                let loaded = self
                    .transaction
                    .get_with(Table::KeywordPostings, key, |bytes| {
                        Block::load(block, bytes).map_err(GraphError::from)
                    })?
                    .unwrap_or_default();
                staged = key.len().saturating_add(loaded.len());
                self.postings.insert(key, block, loaded);
                self.postings
                    .get_mut(key, block)
                    .ok_or(GraphError::Corrupt("a held posting block went missing"))?
            }
        };
        let before = held.len();
        edit(held)?;
        let after = held.len();
        self.postings.resized(before, after);
        if self.postings.bytes() > HELD_POSTING_BYTES {
            self.flush_postings()?;
        }
        Ok(staged.saturating_add(after.saturating_sub(before)))
    }

    /// Writes every posting block this transaction holds into storage.
    pub(crate) fn flush_postings(&mut self) -> Result<(), GraphError> {
        for (key, block) in self.postings.take() {
            match block.bytes() {
                Some(bytes) => self.transaction.put(Table::KeywordPostings, &key, bytes)?,
                None => self.transaction.delete(Table::KeywordPostings, &key)?,
            }
        }
        Ok(())
    }

    fn remove_entry(
        &mut self,
        index: &Index,
        element: u64,
        old: Option<&Entry>,
    ) -> Result<(), GraphError> {
        let entry_key = keys::index_entry_key(index.id, element);
        match index.definition.kind {
            IndexKind::Keyword { .. } => {
                let Some(bytes) = self.transaction.get(Table::KeywordDocuments, &entry_key)? else {
                    return Ok(());
                };
                let mut length = 0u32;
                let block = postings::block_of(element);
                let mut key = Vec::new();
                for (term, frequency) in decode_document(&bytes)? {
                    keys::put_posting_key(&mut key, index.id, &term, block);
                    self.edit_posting_block(&key, block, |held| held.remove(block, element))?;
                    length = length.saturating_add(frequency);
                }
                self.transaction
                    .delete(Table::KeywordDocuments, &entry_key)?;
                self.adjust_totals(index.id, length, false)
            }
            IndexKind::Vector { .. } => Ok(self.transaction.delete(Table::Vectors, &entry_key)?),
            IndexKind::Property { .. } => {
                if let Some(Entry::Property(value)) = old {
                    self.transaction.delete(
                        Table::PropertyEntries,
                        &keys::property_entry_key(index.id, value, element),
                    )?;
                }
                Ok(())
            }
        }
    }

    fn adjust_totals(&mut self, index: u32, length: u32, add: bool) -> Result<(), GraphError> {
        let key = keys::index_prefix(index);
        let bytes = self
            .transaction
            .get(Table::KeywordTotals, &key)?
            .ok_or(GraphError::Corrupt("a keyword index has no totals"))?;
        let (documents, total) = decode_totals(&bytes)?;
        let length = u64::from(length);
        let updated = if add {
            documents.checked_add(1).zip(total.checked_add(length))
        } else {
            documents.checked_sub(1).zip(total.checked_sub(length))
        };
        let (documents, total) =
            updated.ok_or(GraphError::Corrupt("keyword index totals out of range"))?;
        self.transaction
            .put(Table::KeywordTotals, &key, &encode_totals(documents, total))?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "index.test.rs"]
mod tests;
