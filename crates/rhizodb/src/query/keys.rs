use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::hash::BuildHasherDefault;
use std::hash::Hash;
use std::hash::Hasher;

use twox_hash::XxHash3_64;

use crate::error::Error;
use crate::graph::Cell;
use crate::graph::Text;

use super::compare::Key;
use super::compare::order;
use super::datum::Datum;
use super::packed::Packed;

const TWO_TO_63: f64 = 9_223_372_036_854_775_808.0;

/// Rows of values of one width, each kept once up to equivalence, which [`order`] decides, and
/// numbered in the order they were added. The rows are [`Packed`], so holding one costs no
/// allocation of its own. A row is found by a hash that equivalent values share, and a row whose
/// hash a different row took first is also kept in order, which a seeded 64-bit hash makes rare.
#[derive(Debug, Default)]
pub(crate) struct KeyIndex {
    state: Seed,
    rows: Packed,
    hashed: HashMap<u64, usize, BuildHasherDefault<Hashed>>,
    ordered: BTreeMap<Key, usize>,
}

#[derive(Debug, Default)]
struct Hashed(u64);

impl Hasher for Hashed {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(*byte);
        }
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
}

/// What seeds the hashes of one index, so no input gives the same hashes in every index.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Seed(u64);

impl Seed {
    /// A hasher for the values of one row, which [`Probe::hash`] adds in order.
    pub(crate) fn hasher(self) -> Mixer {
        self.build_hasher()
    }
}

impl Default for Seed {
    fn default() -> Self {
        Self(RandomState::new().build_hasher().finish())
    }
}

impl BuildHasher for Seed {
    type Hasher = Mixer;

    fn build_hasher(&self) -> Mixer {
        Mixer(self.0)
    }
}

/// The hasher that a [`Seed`] makes.
#[derive(Debug)]
pub(crate) struct Mixer(u64);

const MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;

fn fold(value: u64) -> u64 {
    let full = u128::from(value) * u128::from(MULTIPLIER);
    full as u64 ^ (full >> 64) as u64
}

impl Hasher for Mixer {
    fn finish(&self) -> u64 {
        fold(self.0)
    }

    fn write(&mut self, bytes: &[u8]) {
        self.0 = XxHash3_64::oneshot_with_seed(self.0, bytes);
    }

    fn write_u8(&mut self, value: u8) {
        self.write_u64(u64::from(value));
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = fold(self.0.rotate_left(29) ^ value);
    }

    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
}

/// One value of a row looked up in a [`KeyIndex`], borrowed from where it is stored. Stored
/// text is checked as UTF-8 only when a row is kept.
#[derive(Clone, Debug)]
pub(crate) enum Probe<'a> {
    Text(Text<'a>),
    Value(Cow<'a, Datum>),
}

impl<'a> Probe<'a> {
    /// The stored value in `cell`.
    pub(crate) fn of_cell(cell: Cell<'a>) -> Result<Self, Error> {
        Ok(match cell {
            Cell::Str(text) => Self::Text(text),
            cell => Self::Value(Cow::Owned(Datum::of_cell(cell)?)),
        })
    }

    /// Adds the value to `hasher`, which equivalent values change alike.
    pub(crate) fn hash(&self, hasher: &mut impl Hasher) {
        match self {
            Self::Text(text) => hash_text(text.bytes(), hasher),
            Self::Value(value) => hash_value(value, hasher),
        }
    }

    fn matches(&self, held: &Datum) -> bool {
        match self {
            Probe::Text(text) => held
                .text()
                .is_some_and(|held| held.as_bytes() == text.bytes()),
            Probe::Value(value) => order(held, value) == Ordering::Equal,
        }
    }

    pub(crate) fn owned(&self) -> Result<Datum, Error> {
        Ok(match self {
            Probe::Text(text) => Datum::string(text.to_str()?.to_owned()),
            Probe::Value(value) => value.as_ref().clone(),
        })
    }
}

impl<'a> From<&'a Datum> for Probe<'a> {
    fn from(value: &'a Datum) -> Self {
        Self::Value(Cow::Borrowed(value))
    }
}

impl KeyIndex {
    /// The number of the row equivalent to `key`.
    pub(crate) fn get(&self, key: &[Datum]) -> Option<usize> {
        let mut hasher = self.state.build_hasher();
        key.iter().for_each(|value| hash_value(value, &mut hasher));
        let position = *self.hashed.get(&hasher.finish())?;
        if equivalent(self.rows.row(position), key) {
            return Some(position);
        }
        self.ordered.get(&Key(key.to_vec())).copied()
    }

    /// The number of the row equivalent to `probe`.
    pub(crate) fn probe(&self, probe: &[Probe<'_>]) -> Result<Option<usize>, Error> {
        let mut hasher = self.state.build_hasher();
        probe.iter().for_each(|value| value.hash(&mut hasher));
        let Some(&position) = self.hashed.get(&hasher.finish()) else {
            return Ok(None);
        };
        let row = self.rows.row(position);
        if row.len() == probe.len()
            && row
                .iter()
                .zip(probe)
                .all(|(held, value)| value.matches(held))
        {
            return Ok(Some(position));
        }
        if self.ordered.is_empty() {
            return Ok(None);
        }
        let key = probe.iter().map(Probe::owned).collect::<Result<_, _>>()?;
        Ok(self.ordered.get(&Key(key)).copied())
    }

    /// Adds `key`, which no row held is equivalent to and which is as wide as every row added
    /// before it, and gives its number.
    pub(crate) fn insert(&mut self, key: impl IntoIterator<Item = Datum>) -> usize {
        let position = self.rows.push(key);
        let row = self.rows.row(position);
        let mut hasher = self.state.build_hasher();
        row.iter().for_each(|value| hash_value(value, &mut hasher));
        match self.hashed.entry(hasher.finish()) {
            Entry::Vacant(free) => {
                free.insert(position);
            }
            Entry::Occupied(_) => {
                self.ordered.insert(Key(row.to_vec()), position);
            }
        }
        position
    }

    /// How many rows it holds.
    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    /// The row numbered `position`.
    pub(crate) fn row(&self, position: usize) -> &[Datum] {
        self.rows.row(position)
    }

    /// The values of its rows, one row after another in the order they were added.
    pub(crate) fn into_values(self) -> std::vec::IntoIter<Datum> {
        self.rows.into_values()
    }
}

/// Rows of values, each kept once up to equivalence.
#[derive(Debug, Default)]
pub(crate) struct KeySet {
    index: KeyIndex,
}

impl KeySet {
    /// Keeps `key` and says whether no equivalent row was kept before.
    pub(crate) fn insert(&mut self, key: &[Datum]) -> bool {
        if self.index.get(key).is_some() {
            return false;
        }
        self.index.insert(key.iter().cloned());
        true
    }

    /// [`insert`](Self::insert) for a row of borrowed values, which are copied only when kept.
    pub(crate) fn insert_probe(&mut self, probe: &[Probe<'_>]) -> Result<bool, Error> {
        if self.index.probe(probe)?.is_some() {
            return Ok(false);
        }
        let key: Vec<Datum> = probe.iter().map(Probe::owned).collect::<Result<_, _>>()?;
        self.index.insert(key);
        Ok(true)
    }
}

fn equivalent(a: &[Datum], b: &[Datum]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| order(x, y) == Ordering::Equal)
}

fn hash_text(bytes: &[u8], hasher: &mut impl Hasher) {
    3u8.hash(hasher);
    hasher.write(bytes);
    hasher.write_u8(0xff);
}

fn hash_value(value: &Datum, hasher: &mut impl Hasher) {
    match value {
        Datum::Null => 0u8.hash(hasher),
        Datum::Boolean(value) => (1u8, value).hash(hasher),
        Datum::Integer(value) => (2u8, value).hash(hasher),
        Datum::Float(value) => float(*value, hasher),
        Datum::String(value) => hash_text(value.as_bytes(), hasher),
        Datum::LongString(value) => hash_text(value.as_bytes(), hasher),
        Datum::Bytes(value) => (4u8, value).hash(hasher),
        Datum::Node(id) => (5u8, id.0).hash(hasher),
        Datum::Relationship(id) => (6u8, id.0).hash(hasher),
        Datum::List(items) => {
            (9u8, items.len()).hash(hasher);
            items.iter().for_each(|item| hash_value(item, hasher));
        }
        Datum::Map(entries) => {
            (10u8, entries.len()).hash(hasher);
            for (key, value) in entries.iter() {
                hash_text(key.as_bytes(), hasher);
                hash_value(value, hasher);
            }
        }
        Datum::Path(path) => (11u8, &path.nodes, &path.relationships).hash(hasher),
        Datum::Temporal(value) => {
            12u8.hash(hasher);
            value.hash_order(hasher);
        }
        Datum::Point(value) => {
            13u8.hash(hasher);
            value.hash_order(hasher);
        }
        Datum::Uuid(value) => (14u8, value).hash(hasher),
        Datum::Vector(value) => {
            15u8.hash(hasher);
            value.hash_order(hasher);
        }
    }
}

#[cfg(test)]
fn hash(state: &Seed, key: &[Datum]) -> u64 {
    let mut hasher = state.build_hasher();
    key.iter().for_each(|value| hash_value(value, &mut hasher));
    hasher.finish()
}

fn float(value: f64, hasher: &mut impl Hasher) {
    if value.is_nan() {
        7u8.hash(hasher);
    } else if value.trunc() == value && (-TWO_TO_63..TWO_TO_63).contains(&value) {
        (2u8, value as i64).hash(hasher);
    } else {
        (8u8, value.to_bits()).hash(hasher);
    }
}

#[cfg(test)]
#[path = "keys.test.rs"]
mod tests;
