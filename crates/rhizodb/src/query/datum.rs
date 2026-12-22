use std::collections::BTreeMap;
use std::fmt;
use std::ops::Deref;
use std::ops::DerefMut;
use std::sync::Arc;
use std::sync::OnceLock;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::graph::Cell;
use crate::graph::GraphError;
use crate::graph::NodeId;
use crate::graph::RelationshipId;
use crate::result::Value;
use crate::spatial::Point;
use crate::temporal::Temporal;
use crate::uuid::Uuid;
use crate::value::MAX_DEPTH;
use crate::value::PropertyValue;
use crate::vector::Vector;

use super::members::Sought;
use super::shape::Shape;
use super::string::Counted;
use super::string::Shared;
use super::string::StringValue;

/// A value while a query runs. Graph elements are referred to by ID and read on demand.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Datum {
    Null,
    Boolean(bool),
    Integer(i64),
    Float(f64),
    /// A string no longer than [`COPIED_BYTES`](super::string::COPIED_BYTES), which each copy of the value copies.
    String(String),
    /// A longer string, whose text every copy of the value shares. Keeping it apart from
    /// [`Datum::String`] lets every match on the value tell the two apart in the one branch on
    /// its kind, so a short string costs no more to read than a plain `String`.
    LongString(Shared),
    Bytes(Arc<Counted<Vec<u8>>>),
    List(Arc<Measured<Vec<Datum>>>),
    Map(Arc<Measured<BTreeMap<Arc<str>, Datum>>>),
    Node(NodeId),
    Relationship(RelationshipId),
    Path(PathIds),
    Temporal(Temporal),
    Point(Point),
    Uuid(Uuid),
    Vector(Arc<Vector>),
}

/// A path by element IDs. `nodes` has one more entry than `relationships`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PathIds {
    pub(crate) nodes: Vec<NodeId>,
    pub(crate) relationships: Vec<RelationshipId>,
}

/// A list or map with its [`Measure`], worked out the first time a query asks for it and kept
/// until the list or map changes, so that measuring a value never walks a part of it that was
/// measured before.
#[derive(Clone, Default)]
pub(crate) struct Measured<T> {
    value: T,
    measure: OnceLock<Measure>,
    sought: Sought,
}

impl<T> Measured<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            value,
            measure: OnceLock::new(),
            sought: Sought::default(),
        }
    }

    /// What `IN` keeps with this value.
    pub(crate) fn sought(&self) -> &Sought {
        &self.sought
    }

    pub(crate) fn into_inner(self) -> T {
        self.value
    }

    fn known(&self) -> Option<Measure> {
        self.measure.get().copied()
    }

    /// Whether this value's measure is known already.
    pub(crate) fn is_measured(&self) -> bool {
        self.measure.get().is_some()
    }

    /// Keeps `measure` without changing the value, which must be what measuring it would give.
    pub(crate) fn learn(&self, measure: Measure) {
        let _ = self.measure.set(measure);
    }

    /// Keeps `measure`, which must be what measuring this value would give.
    pub(crate) fn remember(&mut self, measure: Measure) {
        self.measure = OnceLock::from(measure);
    }
}

impl<T> From<T> for Measured<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T> Deref for Measured<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for Measured<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.measure.take();
        self.sought.forget();
        &mut self.value
    }
}

impl<T: PartialEq> PartialEq for Measured<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<T: fmt::Debug> fmt::Debug for Measured<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.value.fmt(f)
    }
}

/// The list or map that `shared` holds, copied only when something else still holds it.
pub(crate) fn owned<T: Clone>(shared: Arc<Measured<T>>) -> T {
    Arc::unwrap_or_clone(shared).into_inner()
}

impl<T: IntoIterator> IntoIterator for Measured<T> {
    type Item = T::Item;
    type IntoIter = T::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        self.value.into_iter()
    }
}

impl<'a, T> IntoIterator for &'a Measured<T>
where
    &'a T: IntoIterator,
{
    type Item = <&'a T as IntoIterator>::Item;
    type IntoIter = <&'a T as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        (&self.value).into_iter()
    }
}

/// The size of a value and how many levels of lists and maps it nests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Measure {
    size: Size,
    depth: usize,
}

impl Datum {
    /// The list of `items`, not yet measured.
    #[inline]
    pub(crate) fn list(items: Vec<Datum>) -> Self {
        Datum::List(Arc::new(Measured::new(items)))
    }

    /// The list of `items`, whose measure is `measure`.
    pub(crate) fn measured_list(items: Vec<Datum>, measure: Measure) -> Self {
        let mut list = Measured::new(items);
        list.remember(measure);
        Datum::List(Arc::new(list))
    }

    /// The string `text`.
    #[inline]
    pub(crate) fn string(text: String) -> Self {
        Datum::from(StringValue::from(text))
    }

    /// The text of a string, or `None` for any other value.
    #[inline]
    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Datum::String(text) => Some(text),
            Datum::LongString(text) => Some(text),
            _ => None,
        }
    }

    /// The string the value is, or the value back when it is not a string.
    #[inline]
    pub(crate) fn into_text(self) -> Result<StringValue, Self> {
        match self {
            Datum::String(text) => Ok(StringValue::Copied(text)),
            Datum::LongString(text) => Ok(StringValue::Shared(text)),
            other => Err(other),
        }
    }

    /// The byte string `bytes`.
    pub(crate) fn bytes(bytes: Vec<u8>) -> Self {
        Datum::Bytes(Arc::new(Counted::new(bytes)))
    }

    /// The map of `entries`, not yet measured.
    pub(crate) fn map(entries: BTreeMap<Arc<str>, Datum>) -> Self {
        Datum::Map(Arc::new(Measured::new(entries)))
    }

    pub(crate) fn is_null(&self) -> bool {
        matches!(self, Datum::Null)
    }

    /// The name of the value's type after its indefinite article, as error messages give it.
    pub(crate) fn type_phrase(&self) -> String {
        Shape::of(self).map_or_else(|| "a null".to_owned(), Shape::phrase)
    }
}

impl From<StringValue> for Datum {
    #[inline]
    fn from(text: StringValue) -> Self {
        match text {
            StringValue::Copied(text) => Datum::String(text),
            StringValue::Shared(text) => Datum::LongString(text),
        }
    }
}

impl Datum {
    /// The value the stored cell `cell` holds, copied once out of the store.
    pub(crate) fn of_cell(cell: Cell<'_>) -> Result<Self, GraphError> {
        Ok(match cell {
            Cell::Bool(value) => Datum::Boolean(value),
            Cell::Int(value) => Datum::Integer(value),
            Cell::Float(value) => Datum::Float(value),
            Cell::Str(value) => Datum::from(StringValue::from(value.to_str()?)),
            other => Datum::from(other.to_value()?),
        })
    }
}

impl From<PropertyValue> for Datum {
    fn from(value: PropertyValue) -> Self {
        match value {
            PropertyValue::Boolean(value) => Datum::Boolean(value),
            PropertyValue::Integer(value) => Datum::Integer(value),
            PropertyValue::Float(value) => Datum::Float(value),
            PropertyValue::String(value) => Datum::string(value),
            PropertyValue::Bytes(value) => Datum::bytes(value),
            PropertyValue::List(items) => Datum::list(items.into_iter().map(Datum::from).collect()),
            PropertyValue::Temporal(value) => Datum::Temporal(value),
            PropertyValue::Point(value) => Datum::Point(value),
            PropertyValue::Uuid(value) => Datum::Uuid(value),
            PropertyValue::Vector(value) => Datum::Vector(Arc::new(value)),
        }
    }
}

/// How deep lists and maps may nest in a value while a query runs. Every step that walks a value
/// recursively, from comparing and hashing to dropping, stays within a bounded stack this way.
pub(crate) const MAX_NESTING: usize = 128;

const SHARED_KEYS: usize = 16;

/// How large one value that a query builds may grow: list items and map entries, and bytes of
/// strings and byte strings, each counted through every nested list and map. Also how many bytes
/// of rows one query may hold at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) items: usize,
    pub(crate) bytes: usize,
    pub(crate) query_bytes: usize,
    pub(crate) query_time: Option<std::time::Duration>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            items: 10_000_000,
            bytes: 1 << 28,
            query_bytes: 1 << 30,
            query_time: None,
        }
    }
}

/// How much of [`Limits`] a value takes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Size {
    pub(crate) items: usize,
    pub(crate) bytes: usize,
}

impl Limits {
    /// Fails unless a value can hold `items` list items and map entries.
    pub(crate) fn check_items(self, items: usize) -> Result<(), Error> {
        if items > self.items {
            return Err(Error::new(
                ErrorKind::NumberOutOfRange,
                format!(
                    "a query cannot build a value of more than {} list items and map entries",
                    self.items
                ),
            ));
        }
        Ok(())
    }

    /// Fails unless a value can hold `bytes` bytes of strings and byte strings.
    pub(crate) fn check_bytes(self, bytes: usize) -> Result<(), Error> {
        if bytes > self.bytes {
            return Err(Error::new(
                ErrorKind::NumberOutOfRange,
                format!(
                    "a query cannot build a value of more than {} bytes of strings",
                    self.bytes
                ),
            ));
        }
        Ok(())
    }

    /// `text` as a string, or an error when it is longer than these limits allow.
    pub(crate) fn text(self, text: String) -> Result<Datum, Error> {
        self.check_bytes(text.len())?;
        Ok(Datum::string(text))
    }

    /// Fails unless `a` and `b` together fit in one value.
    pub(crate) fn joined(self, a: Size, b: Size) -> Result<Size, Error> {
        let size = a.plus(b);
        self.check(size)?;
        Ok(size)
    }

    /// Fails unless a value of `size` fits these limits.
    pub(crate) fn check(self, size: Size) -> Result<(), Error> {
        self.check_items(size.items)?;
        self.check_bytes(size.bytes)
    }

    /// Fails unless `value` fits these limits and nests no deeper than a value may.
    pub(crate) fn check_value(self, value: &Datum) -> Result<(), Error> {
        self.check(measure(value, MAX_NESTING)?.size)
    }

    /// The list of `items`, or an error when it would pass these limits or nest too deeply.
    pub(crate) fn list(self, items: Vec<Datum>) -> Result<Datum, Error> {
        let value = Datum::list(items);
        self.check_value(&value)?;
        Ok(value)
    }

    /// The map of `entries`, or an error when it would pass these limits or nest too deeply.
    pub(crate) fn map(self, entries: BTreeMap<Arc<str>, Datum>) -> Result<Datum, Error> {
        let value = Datum::map(entries);
        self.check_value(&value)?;
        Ok(value)
    }

    /// Appends `item` to `list`, failing before it changes `list` when the result would pass
    /// these limits or nest too deeply. Once `list` is measured, this takes time in the size of
    /// `item` alone, beside the copy of `list` that a shared `list` needs.
    pub(crate) fn push(
        self,
        list: &mut Arc<Measured<Vec<Datum>>>,
        item: Datum,
    ) -> Result<(), Error> {
        let grown = self.with_item(list, &item)?;
        let list = Arc::make_mut(list);
        list.push(item);
        list.remember(grown);
        Ok(())
    }

    /// Puts `item` first in `list`, failing before it changes `list` when the result would pass
    /// these limits or nest too deeply.
    pub(crate) fn prepend(
        self,
        item: Datum,
        list: &mut Arc<Measured<Vec<Datum>>>,
    ) -> Result<(), Error> {
        let grown = self.with_item(list, &item)?;
        let list = Arc::make_mut(list);
        list.insert(0, item);
        list.remember(grown);
        Ok(())
    }

    /// Appends the items of `tail` to `list`, failing before it changes `list` when the result
    /// would pass these limits. Once both are measured, this takes time in the length of `tail`
    /// alone, beside the copy of `list` that a shared `list` needs.
    pub(crate) fn extend(
        self,
        list: &mut Arc<Measured<Vec<Datum>>>,
        tail: Arc<Measured<Vec<Datum>>>,
    ) -> Result<(), Error> {
        let grown = self.with_items(list, &tail)?;
        let list = Arc::make_mut(list);
        match Arc::try_unwrap(tail) {
            Ok(tail) => list.extend(tail.into_inner()),
            Err(tail) => list.extend(tail.iter().cloned()),
        }
        list.remember(grown);
        Ok(())
    }

    /// The measure of `list` with the items of `tail` appended, or the error
    /// [`Limits::extend`] gives when that would pass these limits.
    pub(crate) fn with_items(
        self,
        list: &Measured<Vec<Datum>>,
        tail: &Measured<Vec<Datum>>,
    ) -> Result<Measure, Error> {
        let mut grown = measure_list(list, MAX_NESTING)?;
        let added = measure_list(tail, MAX_NESTING)?;
        grown.size = self.joined(grown.size, added.size)?;
        grown.depth = grown.depth.max(added.depth);
        Ok(grown)
    }

    /// The measure of `list` with `item` added, or the error [`Limits::push`] gives when that
    /// would pass these limits or nest too deeply.
    pub(crate) fn with_item(
        self,
        list: &Measured<Vec<Datum>>,
        item: &Datum,
    ) -> Result<Measure, Error> {
        let mut grown = measure_list(list, MAX_NESTING)?;
        let added = measure(item, MAX_NESTING - 1)?;
        grown.size = self.joined(grown.size, item_size(added))?;
        grown.depth = grown.depth.max(added.depth + 1);
        Ok(grown)
    }
}

fn item_size(measure: Measure) -> Size {
    Size {
        items: measure.size.items.saturating_add(1),
        bytes: measure.size.bytes,
    }
}

fn measure(value: &Datum, levels: usize) -> Result<Measure, Error> {
    let measure = match value {
        Datum::String(_) | Datum::LongString(_) => Measure {
            size: Size {
                items: 0,
                bytes: value.text().map_or(0, str::len),
            },
            depth: 0,
        },
        Datum::Bytes(bytes) => Measure {
            size: Size {
                items: 0,
                bytes: bytes.len(),
            },
            depth: 0,
        },
        Datum::Vector(vector) => Measure {
            size: Size {
                items: 0,
                bytes: vector.byte_size(),
            },
            depth: 0,
        },
        Datum::List(items) => measure_list(items, levels)?,
        Datum::Map(entries) => measure_map(entries, levels)?,
        _ => Measure::default(),
    };
    if measure.depth > levels {
        return Err(nesting_too_deep());
    }
    Ok(measure)
}

fn measure_list(items: &Measured<Vec<Datum>>, levels: usize) -> Result<Measure, Error> {
    if let Some(known) = items.known() {
        return Ok(known);
    }
    let children = levels.checked_sub(1).ok_or_else(nesting_too_deep)?;
    let mut total = Measure {
        size: Size::default(),
        depth: 1,
    };
    for item in items.iter() {
        let child = measure(item, children)?;
        total.add(item_size(child), child.depth);
    }
    let _ = items.measure.set(total);
    Ok(total)
}

fn measure_map(
    entries: &Measured<BTreeMap<Arc<str>, Datum>>,
    levels: usize,
) -> Result<Measure, Error> {
    if let Some(known) = entries.known() {
        return Ok(known);
    }
    let children = levels.checked_sub(1).ok_or_else(nesting_too_deep)?;
    let mut total = Measure {
        size: Size::default(),
        depth: 1,
    };
    for (key, item) in entries.iter() {
        let child = measure(item, children)?;
        let mut size = item_size(child);
        size.bytes = size.bytes.saturating_add(key.len());
        total.add(size, child.depth);
    }
    let _ = entries.measure.set(total);
    Ok(total)
}

impl Measure {
    fn add(&mut self, size: Size, child_depth: usize) {
        self.size = self.size.plus(size);
        self.depth = self.depth.max(child_depth.saturating_add(1));
    }

    /// The measure of a list of `items`, which a query measures a part at a time when it
    /// measures a long list.
    pub(crate) fn of_items(items: &[Datum]) -> Result<Measure, Error> {
        let children = MAX_NESTING - 1;
        let mut total = Measure {
            size: Size::default(),
            depth: 1,
        };
        for item in items {
            let child = measure(item, children)?;
            total.add(item_size(child), child.depth);
        }
        Ok(total)
    }

    /// The measure of a list that holds the items of a list of this measure and then those of
    /// a list of measure `other`.
    pub(crate) fn then(self, other: Measure) -> Measure {
        Measure {
            size: self.size.plus(other.size),
            depth: self.depth.max(other.depth),
        }
    }
}

/// A list that grows one item at a time and fails as soon as it passes its [`Limits`].
pub(crate) struct ListBuilder {
    limits: Limits,
    measure: Measure,
    items: Vec<Datum>,
}

impl ListBuilder {
    pub(crate) fn new(limits: Limits) -> Self {
        Self {
            limits,
            measure: Measure {
                size: Size::default(),
                depth: 1,
            },
            items: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, item: Datum) -> Result<(), Error> {
        let added = measure(&item, MAX_NESTING - 1)?;
        self.limits
            .check(self.measure.size.plus(item_size(added)))?;
        self.measure.add(item_size(added), added.depth);
        self.items.push(item);
        Ok(())
    }

    /// Appends the items of `other`, failing before it changes this list when the result would
    /// pass its limits. Both lists are measured already, so this takes no time per item.
    pub(crate) fn append(&mut self, mut other: ListBuilder) -> Result<(), Error> {
        self.measure.size = self.limits.joined(self.measure.size, other.measure.size)?;
        self.measure.depth = self.measure.depth.max(other.measure.depth);
        if self.items.is_empty() {
            self.items = other.items;
        } else {
            self.items.append(&mut other.items);
        }
        Ok(())
    }

    /// The items so far, in the order they were pushed.
    pub(crate) fn into_items(self) -> Vec<Datum> {
        self.items
    }

    pub(crate) fn finish(self) -> Datum {
        let mut list = Measured::new(self.items);
        list.remember(self.measure);
        Datum::List(Arc::new(list))
    }
}

impl Size {
    fn plus(self, other: Size) -> Size {
        Size {
            items: self.items.saturating_add(other.items),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }
}

fn nesting_too_deep() -> Error {
    Error::new(
        ErrorKind::NestingTooDeep,
        format!("a value cannot nest lists and maps deeper than {MAX_NESTING} levels"),
    )
}

fn fits(value: &Datum, levels: usize) -> bool {
    match value {
        Datum::List(items) => levels > 0 && items.iter().all(|item| fits(item, levels - 1)),
        Datum::Map(entries) => levels > 0 && entries.values().all(|item| fits(item, levels - 1)),
        _ => true,
    }
}

/// Fails unless `item` can be an item of a list or a map entry.
pub(crate) fn check_item(item: &Datum) -> Result<(), Error> {
    if fits(item, MAX_NESTING - 1) {
        Ok(())
    } else {
        Err(nesting_too_deep())
    }
}

/// What writing `value` as a property does: `None` removes the property.
pub(crate) fn to_property(value: &Datum) -> Result<Option<PropertyValue>, Error> {
    match value {
        Datum::Null => Ok(None),
        other => to_stored(other, 0).map(Some),
    }
}

/// [`to_property`] of an owned value, which keeps a string's buffer.
pub(crate) fn into_property(value: Datum) -> Result<Option<PropertyValue>, Error> {
    match value {
        Datum::String(value) => Ok(Some(PropertyValue::String(value))),
        Datum::LongString(value) => Ok(Some(PropertyValue::String(
            StringValue::Shared(value).into_string(),
        ))),
        other => to_property(&other),
    }
}

fn listed_vector() -> Error {
    Error::new(
        ErrorKind::InvalidPropertyType,
        "a list that holds a vector cannot be stored as a property",
    )
}

fn to_stored(value: &Datum, depth: usize) -> Result<PropertyValue, Error> {
    match value {
        Datum::Boolean(value) => Ok(PropertyValue::Boolean(*value)),
        Datum::Integer(value) => Ok(PropertyValue::Integer(*value)),
        Datum::Float(value) => Ok(PropertyValue::Float(*value)),
        Datum::String(value) => Ok(PropertyValue::String(value.clone())),
        Datum::LongString(value) => Ok(PropertyValue::String(value.to_string())),
        Datum::Bytes(value) => Ok(PropertyValue::Bytes(Vec::clone(value))),
        Datum::Temporal(value) => Ok(PropertyValue::Temporal(value.clone())),
        Datum::Point(value) => Ok(PropertyValue::Point(*value)),
        Datum::Uuid(value) => Ok(PropertyValue::Uuid(*value)),
        Datum::Vector(value) => Ok(PropertyValue::Vector(Vector::clone(value))),
        Datum::List(items) => {
            if depth >= MAX_DEPTH {
                return Err(Error::new(
                    ErrorKind::InvalidPropertyType,
                    format!("a property list cannot nest deeper than {MAX_DEPTH} levels"),
                ));
            }
            let mut stored = Vec::with_capacity(items.len());
            for item in items.iter() {
                stored.push(match item {
                    Datum::Integer(value) => PropertyValue::Integer(*value),
                    Datum::Float(value) => PropertyValue::Float(*value),
                    Datum::Vector(_) => return Err(listed_vector()),
                    other => to_stored(other, depth + 1)?,
                });
            }
            Ok(PropertyValue::List(stored))
        }
        other => Err(Error::new(
            ErrorKind::InvalidPropertyType,
            format!("{} cannot be stored as a property", other.type_phrase()),
        )),
    }
}

/// Turns a parameter into a runtime value, or fails when it nests too deeply. Graph elements are
/// kept by ID.
pub(crate) fn from_parameter(value: &Value) -> Result<Datum, Error> {
    from_parameter_until(value, &mut Never).map(|converted| converted.unwrap_or(Datum::Null))
}

/// The values a conversion turns into the query's form between two looks at whether the query
/// must stop.
pub(crate) const PACE: u32 = 64;

/// How a conversion looks at whether its query must stop.
pub(crate) trait Pace {
    /// Counts one value turned into the query's form, and says whether the query must stop.
    fn step(&mut self) -> bool;
}

struct Never;

impl Pace for Never {
    #[inline(always)]
    fn step(&mut self) -> bool {
        false
    }
}

/// A [`Pace`] that counts [`PACE`] steps at a time with `stops`, which says whether the query
/// must stop.
pub(crate) struct Paced<F> {
    left: u32,
    stops: F,
}

impl<F: FnMut(u32) -> bool> Paced<F> {
    pub(crate) fn new(stops: F) -> Self {
        Self { left: PACE, stops }
    }

    /// Counts the steps taken since the last whole pace, and says whether the query must stop.
    pub(crate) fn finish(mut self) -> bool {
        let taken = PACE - self.left;
        taken > 0 && (self.stops)(taken)
    }
}

impl<F: FnMut(u32) -> bool> Pace for Paced<F> {
    #[inline]
    fn step(&mut self) -> bool {
        self.left -= 1;
        if self.left > 0 {
            return false;
        }
        self.left = PACE;
        (self.stops)(PACE)
    }
}

/// [`from_parameter`], counting each value it turns into the query's form with `pace`, and
/// giving `None` as soon as `pace` says the query must stop.
pub(crate) fn from_parameter_until(
    value: &Value,
    pace: &mut impl Pace,
) -> Result<Option<Datum>, Error> {
    match converted(value, &mut Vec::new(), pace, MAX_NESTING) {
        Ok(datum) => Ok(Some(datum)),
        Err(Unconverted::Stopped) => Ok(None),
        Err(Unconverted::TooDeep) => Err(nesting_too_deep()),
    }
}

enum Unconverted {
    Stopped,
    TooDeep,
}

/// Drops `values` one level at a time, so a value of any depth is dropped without recursing.
/// Only values that hold other values are held for later, so dropping many plain values takes no
/// more room.
pub(crate) fn dismantle(mut values: Vec<Value>) {
    while let Some(value) = values.pop() {
        match value {
            Value::List(items) => values.extend(items.into_iter().filter(holds_values)),
            Value::Map(entries) => values.extend(entries.into_values().filter(holds_values)),
            Value::Node(node) => values.extend(node.properties.into_values()),
            Value::Relationship(relationship) => {
                values.extend(relationship.properties.into_values());
            }
            Value::Path(path) => {
                let (nodes, relationships) = path.into_parts();
                values.extend(nodes.into_iter().map(Value::Node));
                values.extend(relationships.into_iter().map(Value::Relationship));
            }
            _ => {}
        }
    }
}

fn holds_values(value: &Value) -> bool {
    matches!(
        value,
        Value::List(_) | Value::Map(_) | Value::Node(_) | Value::Relationship(_) | Value::Path(_)
    )
}

fn converted(
    value: &Value,
    keys: &mut Vec<Arc<str>>,
    pace: &mut impl Pace,
    levels: usize,
) -> Result<Datum, Unconverted> {
    if pace.step() {
        return Err(Unconverted::Stopped);
    }
    Ok(match value {
        Value::Null => Datum::Null,
        Value::Boolean(value) => Datum::Boolean(*value),
        Value::Integer(value) => Datum::Integer(*value),
        Value::Float(value) => Datum::Float(*value),
        Value::String(value) => Datum::string(value.clone()),
        Value::Bytes(value) => Datum::bytes(value.clone()),
        Value::Temporal(value) => Datum::Temporal(value.clone()),
        Value::Point(value) => Datum::Point(*value),
        Value::Uuid(value) => Datum::Uuid(*value),
        Value::Vector(value) => Datum::Vector(Arc::new(value.clone())),
        Value::List(items) => {
            let inner = levels.checked_sub(1).ok_or(Unconverted::TooDeep)?;
            let mut list = Vec::with_capacity(items.len());
            for item in items {
                list.push(match item {
                    Value::Integer(_) | Value::Float(_) if pace.step() => {
                        return Err(Unconverted::Stopped);
                    }
                    Value::Integer(value) => Datum::Integer(*value),
                    Value::Float(value) => Datum::Float(*value),
                    other => converted(other, keys, pace, inner)?,
                });
            }
            Datum::list(list)
        }
        Value::Map(entries) => {
            let inner = levels.checked_sub(1).ok_or(Unconverted::TooDeep)?;
            let mut map = BTreeMap::new();
            for (key, value) in entries {
                map.insert(shared_key(keys, key), converted(value, keys, pace, inner)?);
            }
            Datum::map(map)
        }
        Value::Node(node) => Datum::Node(node.id),
        Value::Relationship(relationship) => Datum::Relationship(relationship.id),
        Value::Path(path) => Datum::Path(PathIds {
            nodes: path.nodes().iter().map(|node| node.id).collect(),
            relationships: path
                .relationships()
                .iter()
                .map(|relationship| relationship.id)
                .collect(),
        }),
    })
}

fn shared_key(keys: &mut Vec<Arc<str>>, key: &str) -> Arc<str> {
    if let Some(held) = keys.iter().find(|held| &***held == key) {
        return Arc::clone(held);
    }
    let key: Arc<str> = Arc::from(key);
    if keys.len() < SHARED_KEYS {
        keys.push(Arc::clone(&key));
    }
    key
}

/// What holds a value that [`heap_bytes`] counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Holder {
    /// A row a query holds, which counts each list and map in it as its slot alone, since rows
    /// share them without copying them.
    Row,
    /// An aggregate, which keeps each value whole, and counts each list and map it keeps in full.
    Kept,
    /// The result, which copies every value it takes, and counts everything in full.
    Result,
}

/// The bytes `value` holds beyond its own slot, as `holder` counts them: the text of a string,
/// the bytes of a byte string, and the IDs of a path, and every item and entry through each list
/// and map nested in a list or map. A row or an aggregate counts a shared string or byte string
/// in the [`Ledger`](super::string::Ledger) of its query instead, which counts each one once
/// however many values share it.
#[inline]
pub(crate) fn heap_bytes(value: &Datum, holder: Holder) -> usize {
    match value {
        Datum::String(text) => text.len(),
        Datum::LongString(text) if holder != Holder::Result && text.hold() => 0,
        Datum::LongString(text) => text.len(),
        Datum::Bytes(bytes) if holder != Holder::Result && bytes.hold() => 0,
        Datum::Bytes(bytes) => bytes.len(),
        Datum::Path(path) => (path.nodes.len() + path.relationships.len())
            .saturating_mul(std::mem::size_of::<NodeId>()),
        Datum::Vector(vector) => vector.byte_size(),
        Datum::List(_) | Datum::Map(_) if holder != Holder::Row => measure(value, MAX_NESTING)
            .map_or(0, |measure| {
                measure
                    .size
                    .items
                    .saturating_mul(std::mem::size_of::<Datum>())
                    .saturating_add(measure.size.bytes)
            }),
        _ => 0,
    }
}
