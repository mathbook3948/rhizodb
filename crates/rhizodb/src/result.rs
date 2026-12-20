use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fmt;
use std::fmt::Write;

use crate::graph::NodeId;
use crate::graph::RelationshipId;
use crate::query::float_text;
use crate::spatial::Point;
use crate::temporal::Date;
use crate::temporal::DateTime;
use crate::temporal::Duration;
use crate::temporal::LocalDateTime;
use crate::temporal::LocalTime;
use crate::temporal::Temporal;
use crate::temporal::Time;
use crate::uuid::Uuid;
use crate::vector::Vector;

/// Named query parameters, referred to as `$name` in the query text.
///
/// ```
/// use rhizodb::Parameters;
/// use rhizodb::Value;
///
/// let mut parameters = Parameters::new().with("name", "Ada");
/// parameters.insert("born", 1815);
/// assert_eq!(parameters.get("born"), Some(&Value::Integer(1815)));
/// assert_eq!(parameters.len(), 2);
///
/// let tags = Parameters::from([("a", 1), ("b", 2)]);
/// assert_eq!(tags.iter().map(|(name, _)| name).collect::<Vec<_>>(), ["a", "b"]);
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Parameters {
    values: BTreeMap<String, Value>,
}

impl Parameters {
    /// No parameters.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the parameter `name`, returning the value it replaced.
    pub fn insert(&mut self, name: impl Into<String>, value: impl Into<Value>) -> Option<Value> {
        self.values.insert(name.into(), value.into())
    }

    /// These parameters with `name` set to `value`.
    #[must_use]
    pub fn with(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.insert(name, value);
        self
    }

    /// The value of the parameter `name`.
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.values.get(name)
    }

    /// The parameters in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.values
            .iter()
            .map(|(name, value)| (name.as_str(), value))
    }

    /// How many parameters are set.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether no parameter is set.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

impl<K: Into<String>, V: Into<Value>> FromIterator<(K, V)> for Parameters {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        let mut parameters = Self::new();
        parameters.extend(iter);
        parameters
    }
}

impl<K: Into<String>, V: Into<Value>> Extend<(K, V)> for Parameters {
    fn extend<I: IntoIterator<Item = (K, V)>>(&mut self, iter: I) {
        for (name, value) in iter {
            self.insert(name, value);
        }
    }
}

impl<K: Into<String>, V: Into<Value>, const N: usize> From<[(K, V); N]> for Parameters {
    fn from(entries: [(K, V); N]) -> Self {
        entries.into_iter().collect()
    }
}

/// A value passed into or returned from a query.
///
/// A node, relationship, or path passed as a parameter refers to the stored element by its ID.
/// An integer and a float are different values even when they are equal numbers. New variants
/// may be added in any release, so a match needs a catch-all arm.
///
/// # Display
///
/// A value displays as GQL text, so an output line reads like the query that could have produced
/// it. For `Null`, `Boolean`, `Integer`, a finite `Float`, `String`, `Temporal`, `Point`, `Uuid`, `Vector`, and
/// lists and maps of them, the text is an expression that evaluates back to an equal value, and that holds
/// in every later release. A datetime in a named zone reads back through the zone rules of the
/// build that reads it, so a changed rule can move it to another instant. `Bytes`, a non-finite
/// `Float`, and anything holding a node, relationship, or path display for people to read, and
/// their text may change.
///
/// | Value | Output |
/// | --- | --- |
/// | `Null`, `Boolean` | `null`, `true`, `false` |
/// | `Integer` | `42`, `-7` |
/// | `Float` | `1.5`, `1.0`, `NaN`, `Infinity`, `-Infinity`, `1.0E10`, as `toString` writes it |
/// | `String` | `'text'`, with `\\`, `\'`, `\n`, `\r`, `\t`, `\b`, `\f` and `\u00XX` for other control characters escaped |
/// | `Bytes` | `X'00ff'`, two lowercase hex digits per byte |
/// | `List` | `[1, 'a']`, `[]` |
/// | `Map` | `{k: 1, m: {}}` in key order, `{}`; a key that is not a plain name is in backticks |
/// | `Node`, `Relationship`, `Path` | as documented on those types |
/// | `Temporal` | a constructor call such as `date('2024-02-29')` or `duration('PT1H')` |
/// | `Point` | a `point()` call such as `point({x: 1.0, y: 2.0, crs: 'cartesian'})` |
/// | `Uuid` | a `uuid()` call such as `uuid('550e8400-e29b-41d4-a716-446655440000')` |
/// | `Vector` | a `vector()` call such as `vector([1, 2, 3], 3, INTEGER8 NOT NULL)` |
///
/// A float always has a fraction or an exponent, so it never reads as an integer, and a string is
/// always quoted, so it never reads as a temporal.
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::Parameters;
/// use rhizodb::Value;
///
/// let db = Database::in_memory()?;
/// let result = db.execute(
///     "RETURN 1 AS i, 1.0 AS f, 'it\\'s' AS s, [null, true] AS l, {k: 'v'} AS m, date('2024-02-29') AS d",
///     &Parameters::new(),
/// )?;
/// let shown: Vec<String> = result.rows()[0].iter().map(Value::to_string).collect();
/// assert_eq!(shown, ["1", "1.0", r"'it\'s'", "[null, true]", "{k: 'v'}", "date('2024-02-29')"]);
/// assert_eq!(Value::Bytes(vec![0, 255]).to_string(), "X'00ff'");
/// # Ok::<(), rhizodb::Error>(())
/// ```
///
/// The `as_` methods read a value of one variant and give `None` for every other, so an integer
/// never reads as a float or the other way around. Values convert from Rust types with `From`:
/// `Option` gives `Null` for `None`, a `Vec` or slice gives a `List`, a map gives a `Map`, the
/// temporal types give a `Temporal`, a [`Point`] gives a `Point`, a [`Uuid`] gives a `Uuid`, a [`Vector`] gives a `Vector`, and a [`NodeId`] or [`RelationshipId`] gives the `Integer`
/// that `id()` returns for it.
///
/// ```
/// use std::collections::BTreeMap;
///
/// use rhizodb::Database;
/// use rhizodb::Parameters;
/// use rhizodb::Value;
///
/// let db = Database::in_memory()?;
/// let embedding: Vec<f32> = vec![0.5, 0.25];
/// let nickname: Option<&str> = None;
/// let parameters = Parameters::new()
///     .with("embedding", embedding.as_slice())
///     .with("nickname", nickname)
///     .with("tags", vec!["a", "b"])
///     .with("extra", BTreeMap::from([("k", 1_i64)]));
/// let result = db.execute(
///     "RETURN $embedding AS e, $nickname AS n, size($tags) AS t, $extra.k AS k",
///     &parameters,
/// )?;
/// let row = &result.rows()[0];
/// let floats: Vec<f64> = row[0].as_list().unwrap_or_default().iter().filter_map(Value::as_f64).collect();
/// assert_eq!(floats, [0.5, 0.25]);
/// assert!(row[1].is_null());
/// assert_eq!(row[2].as_i64(), Some(2));
/// assert_eq!(row[3].as_f64(), None);
/// # Ok::<(), rhizodb::Error>(())
/// ```
///
/// Values travel into a query as parameters and come back unchanged:
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::Parameters;
/// use rhizodb::Value;
///
/// let db = Database::in_memory()?;
/// let parameters = Parameters::from([
///     ("tags", Value::List(vec![Value::String("a".to_owned())])),
///     ("raw", Value::Bytes(vec![0, 255])),
/// ]);
/// let result = db.execute(
///     "RETURN 1 AS i, 1.0 AS f, null AS n, {k: true} AS m, $tags AS tags, $raw AS raw",
///     &parameters,
/// )?;
/// let row = &result.rows()[0];
/// assert_eq!(row[0], Value::Integer(1));
/// assert_eq!(row[1], Value::Float(1.0));
/// assert_eq!(row[2], Value::Null);
/// assert_eq!(row[3], Value::Map([("k".to_owned(), Value::Boolean(true))].into()));
/// assert_eq!(Some(&row[4]), parameters.get("tags"));
/// assert_eq!(row[5], Value::Bytes(vec![0, 255]));
/// # Ok::<(), rhizodb::Error>(())
/// ```
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Value {
    /// The absence of a value.
    Null,
    /// A boolean.
    Boolean(bool),
    /// A 64-bit signed integer.
    Integer(i64),
    /// A 64-bit float.
    Float(f64),
    /// A string.
    String(String),
    /// A byte string.
    Bytes(Vec<u8>),
    /// A list.
    List(Vec<Value>),
    /// A map with string keys.
    Map(BTreeMap<String, Value>),
    /// A node with its labels and properties as they were when the query finished.
    Node(Node),
    /// A relationship with its type and properties as they were when the query finished.
    Relationship(Relationship),
    /// A path.
    Path(Path),
    /// A date, a time, a datetime, or a duration.
    Temporal(Temporal),
    /// A 2D or 3D point.
    Point(Point),
    /// A UUID.
    Uuid(Uuid),
    /// A vector of numbers of one coordinate type.
    Vector(Vector),
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Boolean(value)
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::Integer(value)
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<f32> for Value {
    fn from(value: f32) -> Self {
        Self::Float(f64::from(value))
    }
}

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Null, Into::into)
    }
}

impl<T: Into<Value>> From<Vec<T>> for Value {
    fn from(items: Vec<T>) -> Self {
        Self::List(items.into_iter().map(Into::into).collect())
    }
}

impl<T: Clone + Into<Value>> From<&[T]> for Value {
    fn from(items: &[T]) -> Self {
        Self::List(items.iter().cloned().map(Into::into).collect())
    }
}

impl<K: Into<String>, V: Into<Value>> From<BTreeMap<K, V>> for Value {
    fn from(entries: BTreeMap<K, V>) -> Self {
        Self::Map(
            entries
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        )
    }
}

impl<K: Into<String>, V: Into<Value>, S> From<HashMap<K, V, S>> for Value {
    fn from(entries: HashMap<K, V, S>) -> Self {
        Self::Map(
            entries
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        )
    }
}

impl From<Uuid> for Value {
    fn from(value: Uuid) -> Self {
        Self::Uuid(value)
    }
}

impl From<Vector> for Value {
    fn from(value: Vector) -> Self {
        Self::Vector(value)
    }
}

impl From<Point> for Value {
    fn from(value: Point) -> Self {
        Self::Point(value)
    }
}

impl From<Temporal> for Value {
    fn from(value: Temporal) -> Self {
        Self::Temporal(value)
    }
}

macro_rules! from_temporal {
    ($($kind:ident),*) => {$(
        impl From<$kind> for Value {
            fn from(value: $kind) -> Self {
                Self::Temporal(Temporal::$kind(value))
            }
        }
    )*};
}

from_temporal!(Date, LocalTime, Time, LocalDateTime, DateTime, Duration);

impl From<NodeId> for Value {
    fn from(id: NodeId) -> Self {
        Self::Integer(id.as_u64() as i64)
    }
}

impl From<RelationshipId> for Value {
    fn from(id: RelationshipId) -> Self {
        Self::Integer(id.as_u64() as i64)
    }
}

impl Value {
    /// Whether the value is `Null`.
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// The boolean, when the value is a `Boolean`.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Boolean(value) => Some(*value),
            _ => None,
        }
    }

    /// The integer, when the value is an `Integer`. A `Float` gives `None`, even when its number
    /// is whole.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            _ => None,
        }
    }

    /// The float, when the value is a `Float`. An `Integer` gives `None`.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(value) => Some(*value),
            _ => None,
        }
    }

    /// The text, when the value is a `String`.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    /// The bytes, when the value is a `Bytes`.
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// The items, when the value is a `List`.
    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Self::List(items) => Some(items),
            _ => None,
        }
    }

    /// The entries, when the value is a `Map`.
    pub fn as_map(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Self::Map(entries) => Some(entries),
            _ => None,
        }
    }

    /// The node, when the value is a `Node`.
    pub fn as_node(&self) -> Option<&Node> {
        match self {
            Self::Node(node) => Some(node),
            _ => None,
        }
    }

    /// The relationship, when the value is a `Relationship`.
    pub fn as_relationship(&self) -> Option<&Relationship> {
        match self {
            Self::Relationship(relationship) => Some(relationship),
            _ => None,
        }
    }

    /// The path, when the value is a `Path`.
    pub fn as_path(&self) -> Option<&Path> {
        match self {
            Self::Path(path) => Some(path),
            _ => None,
        }
    }

    /// The date, time, datetime, or duration, when the value is a `Temporal`.
    pub fn as_temporal(&self) -> Option<&Temporal> {
        match self {
            Self::Temporal(temporal) => Some(temporal),
            _ => None,
        }
    }

    /// The UUID, when the value is a `Uuid`.
    pub fn as_uuid(&self) -> Option<Uuid> {
        match self {
            Self::Uuid(uuid) => Some(*uuid),
            _ => None,
        }
    }

    /// The point, when the value is a `Point`.
    pub fn as_point(&self) -> Option<&Point> {
        match self {
            Self::Point(point) => Some(point),
            _ => None,
        }
    }

    /// The vector, when the value is a `Vector`.
    pub fn as_vector(&self) -> Option<&Vector> {
        match self {
            Self::Vector(vector) => Some(vector),
            _ => None,
        }
    }
}

/// A node as it was when the query finished.
///
/// A node displays as `(:Label1:Label2 {key: value})` in label and key order, without its ID, and
/// leaves out the labels or the properties it does not have, down to `()`. Two nodes that differ
/// only by ID display the same.
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::Parameters;
/// use rhizodb::Value;
///
/// let db = Database::in_memory()?;
/// let result = db.execute("INSERT (n:Person:Admin {name: 'Ada'}) RETURN n", &Parameters::new())?;
/// let node = result.single().and_then(Value::as_node).expect("a node");
/// assert!(node.has_label("Admin"));
/// assert_eq!(node.property("name").and_then(Value::as_str), Some("Ada"));
/// let found = db.execute(
///     "MATCH (n) WHERE id(n) = $id RETURN n.name",
///     &Parameters::from([("id", node.id())]),
/// )?;
/// assert_eq!(found.rows().len(), 1);
/// assert_eq!(node.to_string(), "(:Admin:Person {name: 'Ada'})");
/// # Ok::<(), rhizodb::Error>(())
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub(crate) id: NodeId,
    pub(crate) labels: BTreeSet<String>,
    pub(crate) properties: BTreeMap<String, Value>,
}

impl Node {
    /// The node's ID.
    pub fn id(&self) -> NodeId {
        self.id
    }

    /// The node's labels.
    pub fn labels(&self) -> &BTreeSet<String> {
        &self.labels
    }

    /// Whether the node carries `label`.
    pub fn has_label(&self, label: &str) -> bool {
        self.labels.contains(label)
    }

    /// The node's properties.
    pub fn properties(&self) -> &BTreeMap<String, Value> {
        &self.properties
    }

    /// The value of the property `key`, or `None` when the node has no such property.
    pub fn property(&self, key: &str) -> Option<&Value> {
        self.properties.get(key)
    }
}

/// A relationship as it was when the query finished.
///
/// A relationship displays as `[:TYPE {key: value}]` in key order, without its ID or its end
/// nodes, and leaves out the properties it does not have.
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::Parameters;
/// use rhizodb::Value;
///
/// let db = Database::in_memory()?;
/// let result = db.execute(
///     "INSERT (a:A)-[r:KNOWS {since: 2020}]->(b:B) RETURN a, r",
///     &Parameters::new(),
/// )?;
/// let [Value::Node(a), Value::Relationship(r)] = result.rows()[0].as_slice() else { panic!() };
/// assert_eq!(r.relationship_type(), "KNOWS");
/// assert_eq!(r.start(), a.id());
/// assert_eq!(r.property("since").unwrap(), &Value::Integer(2020));
/// assert_eq!(r.to_string(), "[:KNOWS {since: 2020}]");
/// # Ok::<(), rhizodb::Error>(())
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct Relationship {
    pub(crate) id: RelationshipId,
    pub(crate) relationship_type: String,
    pub(crate) start: NodeId,
    pub(crate) end: NodeId,
    pub(crate) properties: BTreeMap<String, Value>,
}

impl Relationship {
    /// The relationship's ID.
    pub fn id(&self) -> RelationshipId {
        self.id
    }

    /// The relationship's type.
    pub fn relationship_type(&self) -> &str {
        &self.relationship_type
    }

    /// The node the relationship leaves.
    pub fn start(&self) -> NodeId {
        self.start
    }

    /// The node the relationship enters.
    pub fn end(&self) -> NodeId {
        self.end
    }

    /// The relationship's properties.
    pub fn properties(&self) -> &BTreeMap<String, Value> {
        &self.properties
    }

    /// The value of the property `key`, or `None` when the relationship has no such property.
    pub fn property(&self, key: &str) -> Option<&Value> {
        self.properties.get(key)
    }
}

/// A walk through the graph: nodes alternating with the relationships between them.
///
/// There is always one more node than relationships, and relationship `i` connects node `i` and
/// node `i + 1` in either direction.
///
/// A path displays as its nodes and relationships between angle brackets, such as
/// `<(:A)-[:T]->(:B)<-[:T]-(:C)>`. A relationship that starts at the node before it points
/// forward, as `-[:T]->`, and one that ends there points back, as `<-[:T]-`.
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::Parameters;
/// use rhizodb::Value;
///
/// let db = Database::in_memory()?;
/// db.execute("INSERT (:Stop {n: 1})-[:TO]->(:Stop {n: 2})<-[:TO]-(:Stop {n: 3})", &Parameters::new())?;
/// let result = db.execute(
///     "MATCH p = (:Stop {n: 1})-[:TO]->()<-[:TO]-(:Stop {n: 3}) RETURN p",
///     &Parameters::new(),
/// )?;
/// let Value::Path(path) = &result.rows()[0][0] else { panic!("not a path") };
/// assert_eq!(path.nodes().len(), 3);
/// assert_eq!(path.relationships().len(), 2);
/// assert_eq!(path.relationships()[1].start(), path.nodes()[2].id());
/// assert_eq!(path.to_string(), "<(:Stop {n: 1})-[:TO]->(:Stop {n: 2})<-[:TO]-(:Stop {n: 3})>");
/// # Ok::<(), rhizodb::Error>(())
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct Path {
    nodes: Vec<Node>,
    relationships: Vec<Relationship>,
}

impl Path {
    pub(crate) fn new(nodes: Vec<Node>, relationships: Vec<Relationship>) -> Self {
        Self {
            nodes,
            relationships,
        }
    }

    pub(crate) fn into_parts(self) -> (Vec<Node>, Vec<Relationship>) {
        (self.nodes, self.relationships)
    }

    /// The nodes in walk order, starting with the start node.
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    /// The relationships in walk order.
    pub fn relationships(&self) -> &[Relationship] {
        &self.relationships
    }
}

impl fmt::Display for Value {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => formatter.write_str("null"),
            Self::Boolean(value) => write!(formatter, "{value}"),
            Self::Integer(value) => write!(formatter, "{value}"),
            Self::Float(value) => formatter.write_str(&float_text(*value)),
            Self::String(text) => write_string(formatter, text),
            Self::Bytes(bytes) => {
                formatter.write_str("X'")?;
                for byte in bytes {
                    write!(formatter, "{byte:02x}")?;
                }
                formatter.write_char('\'')
            }
            Self::List(items) => {
                formatter.write_char('[')?;
                for (at, item) in items.iter().enumerate() {
                    if at > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{item}")?;
                }
                formatter.write_char(']')
            }
            Self::Map(entries) => write_map(formatter, entries),
            Self::Node(node) => node.fmt(formatter),
            Self::Relationship(relationship) => relationship.fmt(formatter),
            Self::Path(path) => path.fmt(formatter),
            Self::Temporal(temporal) => {
                write!(formatter, "{}('{temporal}')", temporal.constructor())
            }
            Self::Point(point) => point.fmt(formatter),
            Self::Uuid(uuid) => write!(formatter, "uuid('{uuid}')"),
            Self::Vector(vector) => vector.fmt(formatter),
        }
    }
}

impl fmt::Display for Node {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_char('(')?;
        for label in &self.labels {
            formatter.write_char(':')?;
            write_name(formatter, label)?;
        }
        if !self.properties.is_empty() {
            if !self.labels.is_empty() {
                formatter.write_char(' ')?;
            }
            write_map(formatter, &self.properties)?;
        }
        formatter.write_char(')')
    }
}

impl fmt::Display for Relationship {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[:")?;
        write_name(formatter, &self.relationship_type)?;
        if !self.properties.is_empty() {
            formatter.write_char(' ')?;
            write_map(formatter, &self.properties)?;
        }
        formatter.write_char(']')
    }
}

impl fmt::Display for Path {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_char('<')?;
        if let Some((first, rest)) = self.nodes.split_first() {
            write!(formatter, "{first}")?;
            let mut previous = first.id;
            for (relationship, node) in self.relationships.iter().zip(rest) {
                if relationship.start == previous {
                    write!(formatter, "-{relationship}->")?;
                } else {
                    write!(formatter, "<-{relationship}-")?;
                }
                write!(formatter, "{node}")?;
                previous = node.id;
            }
        }
        formatter.write_char('>')
    }
}

fn write_map(formatter: &mut fmt::Formatter<'_>, entries: &BTreeMap<String, Value>) -> fmt::Result {
    formatter.write_char('{')?;
    for (at, (key, value)) in entries.iter().enumerate() {
        if at > 0 {
            formatter.write_str(", ")?;
        }
        write_name(formatter, key)?;
        write!(formatter, ": {value}")?;
    }
    formatter.write_char('}')
}

fn write_string(formatter: &mut fmt::Formatter<'_>, text: &str) -> fmt::Result {
    formatter.write_char('\'')?;
    for character in text.chars() {
        match character {
            '\\' => formatter.write_str("\\\\")?,
            '\'' => formatter.write_str("\\'")?,
            '\n' => formatter.write_str("\\n")?,
            '\r' => formatter.write_str("\\r")?,
            '\t' => formatter.write_str("\\t")?,
            '\u{8}' => formatter.write_str("\\b")?,
            '\u{c}' => formatter.write_str("\\f")?,
            control if control.is_control() => write!(formatter, "\\u{:04x}", u32::from(control))?,
            other => formatter.write_char(other)?,
        }
    }
    formatter.write_char('\'')
}

fn write_name(formatter: &mut fmt::Formatter<'_>, name: &str) -> fmt::Result {
    let mut characters = name.chars();
    let plain = characters
        .next()
        .is_some_and(|first| first.is_alphabetic() || first == '_')
        && characters.all(|character| character.is_alphanumeric() || character == '_');
    if plain {
        return formatter.write_str(name);
    }
    formatter.write_char('`')?;
    for character in name.chars() {
        if character == '`' {
            formatter.write_char('`')?;
        }
        formatter.write_char(character)?;
    }
    formatter.write_char('`')
}

/// The table a query returns: column names and rows aligned with them.
///
/// A query without `RETURN` has no columns and no rows, unless it is a single `CALL`, which returns
/// every output of the procedure, or the outputs its `YIELD` names. Every row is held in memory, so
/// a query over a large graph uses `LIMIT`, or `SKIP` and `LIMIT` in pages, to bound what it
/// returns.
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::Parameters;
/// use rhizodb::Value;
///
/// let db = Database::in_memory()?;
/// let result = db.execute("UNWIND [1, 2] AS x RETURN x, x * 10 AS y", &Parameters::new())?;
/// assert_eq!(result.columns(), ["x", "y"]);
/// assert_eq!(result.rows()[1], [Value::Integer(2), Value::Integer(20)]);
/// assert_eq!(result.get(1, "y").and_then(Value::as_i64), Some(20));
/// let y = result.column_index("y").expect("a column y");
/// let ys: Vec<Value> = result.into_iter().map(|mut row| row.swap_remove(y)).collect();
/// assert_eq!(ys, [Value::Integer(10), Value::Integer(20)]);
///
/// let count = db.execute("UNWIND range(1, 5) AS x RETURN count(*)", &Parameters::new())?;
/// assert_eq!(count.single(), Some(&Value::Integer(5)));
/// assert!(db.execute("INSERT ()", &Parameters::new())?.rows().is_empty());
/// # Ok::<(), rhizodb::Error>(())
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct QueryResult {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
}

impl QueryResult {
    pub(crate) fn new(columns: Vec<String>, rows: Vec<Vec<Value>>) -> Self {
        Self { columns, rows }
    }

    /// Column names in projection order.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Rows, each with one value per column.
    pub fn rows(&self) -> &[Vec<Value>] {
        &self.rows
    }

    /// The position of the column `name` in each row, or `None` when no column has that name.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|column| column == name)
    }

    /// The value in row `row` under the column `name`, or `None` when there is no such row or
    /// column.
    pub fn get(&self, row: usize, name: &str) -> Option<&Value> {
        self.rows.get(row)?.get(self.column_index(name)?)
    }

    /// The one value of a result with one row and one column, such as a `count(*)`, or `None`
    /// for any other shape.
    pub fn single(&self) -> Option<&Value> {
        match self.rows.as_slice() {
            [row] => match row.as_slice() {
                [value] => Some(value),
                _ => None,
            },
            _ => None,
        }
    }

    /// The rows, taken out of the result without copying them.
    pub fn into_rows(self) -> Vec<Vec<Value>> {
        self.rows
    }
}

impl IntoIterator for QueryResult {
    type Item = Vec<Value>;
    type IntoIter = std::vec::IntoIter<Vec<Value>>;

    fn into_iter(self) -> Self::IntoIter {
        self.rows.into_iter()
    }
}

impl<'result> IntoIterator for &'result QueryResult {
    type Item = &'result Vec<Value>;
    type IntoIter = std::slice::Iter<'result, Vec<Value>>;

    fn into_iter(self) -> Self::IntoIter {
        self.rows.iter()
    }
}
