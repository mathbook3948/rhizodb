use std::hash::Hasher;
use std::ops::Range;
use std::sync::OnceLock;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::Relaxed;

use super::compare::equals;
use super::datum::Datum;
use super::keys::Probe;
use super::keys::Seed;
use super::string::Counter;

/// The shortest list that `IN` keeps a [`Table`] for. A shorter one is searched item by item
/// every time.
pub(crate) const SOUGHT_ITEMS: usize = 128;

/// What `IN` keeps with a list it searched: how many items the searches so far tried one by
/// one, and the [`Table`] made once they tried twice as many as the list holds, so that making
/// it costs no more than the searches already did. A copy of the list starts with neither.
#[derive(Default)]
pub(crate) struct Sought {
    tried: AtomicUsize,
    table: OnceLock<Box<Table>>,
}

impl Clone for Sought {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl Sought {
    /// Drops what was kept, for a list that is about to change.
    #[inline]
    pub(crate) fn forget(&mut self) {
        if *self.tried.get_mut() != 0 {
            *self = Self::default();
        }
    }

    /// The table kept, if any.
    pub(crate) fn table(&self) -> Option<&Table> {
        self.table.get().map(|table| &**table)
    }

    /// Counts `items` more items that a search tried one by one.
    pub(crate) fn tried(&self, items: usize) {
        let before = self.tried.load(Relaxed);
        self.tried.store(before.saturating_add(items), Relaxed);
    }

    /// Whether the searches so far tried twice as many items as the `items` the list holds.
    pub(crate) fn due(&self, items: usize) -> bool {
        self.tried.load(Relaxed) / 2 >= items
    }

    /// Keeps `table`, unless another thread kept one first, and gives the one kept.
    pub(crate) fn keep(&self, table: Table) -> &Table {
        self.table.get_or_init(|| Box::new(table))
    }
}

/// Where each value of a list first stands, by its hash, for a needle that is neither null, a
/// list, nor a map. Such a needle equals no list or map and no NaN, so the table leaves those
/// out, and of the nulls it keeps only whether there is one.
pub(crate) struct Table {
    seed: Seed,
    slots: Box<[u32]>,
    null: bool,
    counter: Counter,
}

impl Table {
    /// The bytes a table for a list of `items` items takes, or nothing for a list too long to
    /// have one.
    pub(crate) fn bytes(items: usize) -> Option<usize> {
        let slots = u32::try_from(items).ok()?.checked_mul(2)?;
        Some(slots.next_power_of_two() as usize * size_of::<u32>())
    }

    /// An empty table for a list that takes `bytes` as [`Table::bytes`] gives them.
    pub(crate) fn new(bytes: usize) -> Self {
        Self {
            seed: Seed::default(),
            slots: vec![0; bytes / size_of::<u32>()].into(),
            null: false,
            counter: Counter::new(bytes),
        }
    }

    fn slot(&self, value: &Datum) -> usize {
        let mut hasher = self.seed.hasher();
        Probe::from(value).hash(&mut hasher);
        hasher.finish() as usize & (self.slots.len() - 1)
    }

    /// Adds the items of `items` in `range`, after every item before them.
    pub(crate) fn add(&mut self, items: &[Datum], range: Range<usize>) {
        for at in range {
            let item = &items[at];
            match item {
                Datum::Null => {
                    self.null = true;
                    continue;
                }
                Datum::List(_) | Datum::Map(_) => continue,
                Datum::Float(value) if value.is_nan() => continue,
                _ => {}
            }
            let mut slot = self.slot(item);
            loop {
                match self.slots[slot] {
                    0 => {
                        self.slots[slot] = at as u32 + 1;
                        break;
                    }
                    held if equals(&items[held as usize - 1], item) == Some(true) => break,
                    _ => slot = (slot + 1) & (self.slots.len() - 1),
                }
            }
        }
    }

    /// Counts the table's bytes toward what the query holds until the table drops.
    pub(crate) fn count(&self) {
        self.counter.hold();
    }

    /// What `needle IN items` gives, for the `items` the table was made of.
    pub(crate) fn holds(&self, needle: &Datum, items: &[Datum]) -> Datum {
        let mut slot = self.slot(needle);
        loop {
            match self.slots[slot] {
                0 => break,
                held if equals(needle, &items[held as usize - 1]) == Some(true) => {
                    return Datum::Boolean(true);
                }
                _ => slot = (slot + 1) & (self.slots.len() - 1),
            }
        }
        if self.null {
            Datum::Null
        } else {
            Datum::Boolean(false)
        }
    }
}

#[cfg(test)]
#[path = "members.test.rs"]
mod tests;
