use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use super::blob::BlobRef;
use super::blob::Role;
use super::cache::Access;
use super::cache::CachedPage;
use super::catalog::Root;
use super::error::EngineError;
use super::layout::BLOCK;
use super::layout::TableId;
#[cfg(test)]
use super::memtable::Bytes;
use super::node::CellKey;
use super::node::CellValue;
use super::node::ChildRef;
use super::node::Node;
use super::node::compare_parts;
use super::page::PageKind;
use super::pages::PageSource;
use super::pages::load_blob;
use super::view::Visit;
use crate::storage::StorageError;

/// The deepest tree the engine reads, so a damaged pointer cycle cannot recurse forever.
pub(crate) const MAX_LEVEL: u8 = 40;

const KEY_ROOM: usize = 64;

/// The tables as the database file holds them at one checkpoint.
#[derive(Debug)]
pub(crate) struct Tree {
    /// The header generation that published this tree.
    pub(crate) generation: u64,
    pub(crate) roots: BTreeMap<TableId, Root>,
    pub(crate) source: Arc<dyn PageSource>,
    pinned: BTreeMap<TableId, OnceLock<Pinned>>,
    /// How many point lookups have read this tree, for tests that bound what a commit reads.
    #[cfg(test)]
    pub(crate) lookups: std::sync::atomic::AtomicU64,
}

#[derive(Debug)]
struct Pinned {
    root: CachedPage,
    children: Box<[OnceLock<CachedPage>]>,
}

fn lift<E: From<StorageError>>(error: EngineError) -> E {
    E::from(StorageError::from(error))
}

/// The leaf the last scan of one view started in, with the bounds of the keys it may hold, so
/// a scan that starts within them skips the descent.
#[derive(Debug, Default)]
pub(crate) struct Finger(Mutex<Option<Leaf>>);

#[derive(Debug)]
struct Leaf {
    table: TableId,
    page: CachedPage,
    bounds: Bounds,
}

#[derive(Debug, Default)]
struct Bounds {
    low: Option<Edge>,
    high: Option<Edge>,
}

#[derive(Debug)]
struct Edge {
    page: CachedPage,
    index: usize,
}

impl Edge {
    fn with_key<R>(
        &self,
        table: TableId,
        read: impl FnOnce(&[u8], &[u8]) -> R,
    ) -> Result<Option<R>, EngineError> {
        let node = Node::parse(&self.page.header, &self.page.bytes, table)?;
        Ok(match node.key(self.index)? {
            CellKey::Inline { prefix, suffix } => Some(read(prefix, suffix)),
            CellKey::Long { .. } => None,
        })
    }
}

impl Bounds {
    fn covers(&self, table: TableId, target: &[u8]) -> Result<bool, EngineError> {
        if let Some(edge) = &self.low
            && edge.with_key(table, |prefix, suffix| {
                compare_parts(prefix, suffix, target) != Ordering::Greater
            })? != Some(true)
        {
            return Ok(false);
        }
        Ok(match &self.high {
            Some(edge) => {
                edge.with_key(table, |prefix, suffix| {
                    compare_parts(prefix, suffix, target) == Ordering::Greater
                })? == Some(true)
            }
            None => true,
        })
    }

    fn high(&self, table: TableId) -> Result<Option<Vec<u8>>, EngineError> {
        match &self.high {
            Some(edge) => edge.with_key(table, |prefix, suffix| [prefix, suffix].concat()),
            None => Ok(None),
        }
    }
}

#[derive(Debug, Default)]
struct Seek {
    bounds: Bounds,
    leaf: Option<CachedPage>,
}

impl Seek {
    fn narrow(&mut self, page: &CachedPage, node: &Node<'_>, index: usize) {
        if index > 0 {
            self.bounds.low = Some(Edge {
                page: Arc::clone(page),
                index,
            });
        }
        if index + 1 < node.cells() {
            self.bounds.high = Some(Edge {
                page: Arc::clone(page),
                index: index + 1,
            });
        }
    }

    fn into_leaf(self, table: TableId) -> Option<Leaf> {
        Some(Leaf {
            table,
            page: self.leaf?,
            bounds: self.bounds,
        })
    }
}

fn ends_before(end: Bound<&[u8]>, key: &[u8]) -> bool {
    match end {
        Bound::Unbounded => false,
        Bound::Included(end) => end < key,
        Bound::Excluded(end) => end <= key,
    }
}

#[derive(Clone, Copy, Debug)]
struct Range<'a> {
    start: Bound<&'a [u8]>,
    end: Bound<&'a [u8]>,
    long_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flow {
    Continue,
    Done,
}

/// Reads the page `page` as a node of `table` at `level`, and fails as corruption unless the
/// page is of that kind, level, table, and the LSN its pointer recorded.
pub(crate) fn fetch(
    source: &dyn PageSource,
    table: TableId,
    page: ChildRef,
    level: u8,
    access: Access,
) -> Result<CachedPage, EngineError> {
    if level > MAX_LEVEL {
        return Err(EngineError::corrupt(
            "a tree is deeper than any the engine writes",
        ));
    }
    let cached = source.page(page.at, access)?;
    let kind = if level == 0 {
        PageKind::Leaf
    } else {
        PageKind::Branch
    };
    cached.header.expect(kind, page.lsn)?;
    if cached.header.level != level || cached.header.table != table {
        return Err(EngineError::corrupt(format!(
            "the page at {:?} is at level {} of table {:#x} where level {level} of {:#x} was expected",
            page.at, cached.header.level, cached.header.table.0, table.0
        )));
    }
    Ok(cached)
}

impl Tree {
    pub(crate) fn new(
        generation: u64,
        roots: BTreeMap<TableId, Root>,
        source: Arc<dyn PageSource>,
    ) -> Self {
        let pinned = roots
            .keys()
            .map(|table| (*table, OnceLock::new()))
            .collect();
        Self {
            generation,
            roots,
            source,
            pinned,
            #[cfg(test)]
            lookups: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn pinned(&self, table: TableId, root: &Root) -> Result<Option<&Pinned>, EngineError> {
        let Some(slot) = self.pinned.get(&table) else {
            return Ok(None);
        };
        if slot.get().is_none() {
            let page = fetch(&*self.source, table, root.page, root.level, Access::Point)?;
            let children = if root.level > 0 {
                Node::parse(&page.header, &page.bytes, table)?.cells()
            } else {
                0
            };
            let _ = slot.set(Pinned {
                root: page,
                children: (0..children).map(|_| OnceLock::new()).collect(),
            });
        }
        Ok(slot.get())
    }

    fn pinned_child<'p>(
        &self,
        pinned: &'p Pinned,
        table: TableId,
        index: usize,
        child: ChildRef,
        level: u8,
    ) -> Result<Option<&'p CachedPage>, EngineError> {
        let Some(slot) = pinned.children.get(index) else {
            return Ok(None);
        };
        if slot.get().is_none() {
            let _ = slot.set(fetch(&*self.source, table, child, level, Access::Point)?);
        }
        Ok(slot.get())
    }

    /// The value stored in `blob`, a run of a value cell a read of this tree met.
    pub(crate) fn load_value(
        &self,
        blob: &BlobRef,
        access: Access,
    ) -> Result<Arc<[u8]>, EngineError> {
        self.source.value(blob, access)
    }

    pub(crate) fn load_key(&self) -> impl Fn(&BlobRef) -> Result<Vec<u8>, EngineError> + '_ {
        |blob| load_blob(&*self.source, blob, Role::Key)
    }

    #[cfg(test)]
    pub(crate) fn get(&self, table: TableId, key: &[u8]) -> Result<Option<Bytes>, EngineError> {
        self.get_with(table, key, |value| Bytes::from(value))
    }

    /// Calls `read` with the value stored under `key`, borrowed from its page when it is inline.
    pub(crate) fn get_with<T>(
        &self,
        table: TableId,
        key: &[u8],
        read: impl FnOnce(&[u8]) -> T,
    ) -> Result<Option<T>, EngineError> {
        #[cfg(test)]
        self.lookups
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Some(root) = self.roots.get(&table) else {
            return Ok(None);
        };
        let load = self.load_key();
        let mut page = root.page;
        let mut level = root.level;
        let pinned = self.pinned(table, root)?;
        let mut held = pinned.map(|pinned| &pinned.root);
        let mut at_root = true;
        loop {
            let fetched;
            let cached = match held.take() {
                Some(cached) => cached,
                None => {
                    fetched = fetch(&*self.source, table, page, level, Access::Point)?;
                    &fetched
                }
            };
            let node = Node::parse(&cached.header, &cached.bytes, table)?;
            let (index, exact) = node.find(key, &load)?;
            if node.is_leaf() {
                if !exact {
                    return Ok(None);
                }
                return match node.value(index)? {
                    CellValue::Inline(value) => Ok(Some(read(value))),
                    CellValue::External(blob) => {
                        Ok(Some(read(&self.source.value(&blob, Access::Point)?)))
                    }
                };
            }
            page = node.child(index)?;
            level -= 1;
            if let Some(pinned) = pinned.filter(|_| at_root) {
                held = self.pinned_child(pinned, table, index, page, level)?;
            }
            at_root = false;
        }
    }

    /// Calls `visit` with every entry between the bounds, in key order.
    pub(crate) fn scan<E: From<StorageError>>(
        &self,
        table: TableId,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        visit: Visit<'_, E>,
    ) -> Result<(), E> {
        let Some(root) = self.roots.get(&table) else {
            return Ok(());
        };
        self.descend(
            table,
            root,
            Range {
                start,
                end,
                long_only: false,
            },
            visit,
            &mut Vec::new(),
            None,
            &mut 0,
        )
    }

    /// Visits every entry of `table` whose value is stored apart from its key, in key order,
    /// without copying the key of any other entry.
    pub(crate) fn scan_long_values<E: From<StorageError>>(
        &self,
        table: TableId,
        visit: Visit<'_, E>,
    ) -> Result<(), E> {
        let Some(root) = self.roots.get(&table) else {
            return Ok(());
        };
        self.descend(
            table,
            root,
            Range {
                start: Bound::Unbounded,
                end: Bound::Unbounded,
                long_only: true,
            },
            visit,
            &mut Vec::new(),
            None,
            &mut 0,
        )
    }

    /// [`Tree::scan`], starting from the leaf `finger` holds when the start lies within it, and
    /// leaving in `finger` the leaf the start lay in.
    pub(crate) fn scan_near<E: From<StorageError>>(
        &self,
        table: TableId,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        visit: Visit<'_, E>,
        finger: &Finger,
    ) -> Result<(), E> {
        let Some(root) = self.roots.get(&table) else {
            return Ok(());
        };
        let mut key = Vec::with_capacity(KEY_ROOM);
        let mut read = 0;
        let Ok(mut held) = finger.0.try_lock() else {
            return self.descend(
                table,
                root,
                Range {
                    start,
                    end,
                    long_only: false,
                },
                visit,
                &mut key,
                None,
                &mut read,
            );
        };
        let target = match start {
            Bound::Included(target) | Bound::Excluded(target) => Some(target),
            Bound::Unbounded => None,
        };
        let mut resume = None;
        let near = match (held.as_ref(), target) {
            (Some(leaf), Some(target)) if leaf.table == table => {
                leaf.bounds.covers(table, target).map_err(lift)?
            }
            _ => false,
        };
        if let Some(leaf) = held.as_ref().filter(|_| near) {
            let range = Range {
                start,
                end,
                long_only: false,
            };
            if self.scan_page(
                table, &leaf.page, 0, None, range, visit, &mut key, None, &mut read,
            )? == Flow::Done
            {
                return Ok(());
            }
            match leaf.bounds.high(table).map_err(lift)? {
                Some(high) if !ends_before(end, &high) => resume = Some(high),
                _ => return Ok(()),
            }
        }
        let start = resume.as_deref().map_or(start, Bound::Included);
        let mut seek = Seek::default();
        let outcome = self.descend(
            table,
            root,
            Range {
                start,
                end,
                long_only: false,
            },
            visit,
            &mut key,
            Some(&mut seek),
            &mut read,
        );
        *held = seek.into_leaf(table);
        outcome
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the scan's whole state starts here"
    )]
    fn descend<E: From<StorageError>>(
        &self,
        table: TableId,
        root: &Root,
        range: Range<'_>,
        visit: Visit<'_, E>,
        key: &mut Vec<u8>,
        seek: Option<&mut Seek>,
        read: &mut u64,
    ) -> Result<(), E> {
        match self.pinned(table, root).map_err(lift)? {
            Some(pinned) => self.scan_page(
                table,
                &pinned.root,
                root.level,
                Some(pinned),
                range,
                visit,
                key,
                seek,
                read,
            ),
            None => {
                let access = Access::of_scan(read, BLOCK);
                let page =
                    fetch(&*self.source, table, root.page, root.level, access).map_err(lift)?;
                self.scan_page(
                    table, &page, root.level, None, range, visit, key, seek, read,
                )
            }
        }
        .map(|_| ())
    }

    fn past_end(&self, key: &CellKey<'_>, end: Bound<&[u8]>) -> Result<bool, EngineError> {
        let load = self.load_key();
        Ok(match end {
            Bound::Unbounded => false,
            Bound::Included(end) => key.compare(end, &load)? == Ordering::Greater,
            Bound::Excluded(end) => key.compare(end, &load)? != Ordering::Less,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the recursion carries the scan's whole state"
    )]
    fn scan_page<E: From<StorageError>>(
        &self,
        table: TableId,
        cached: &CachedPage,
        level: u8,
        pinned: Option<&Pinned>,
        range: Range<'_>,
        visit: Visit<'_, E>,
        key: &mut Vec<u8>,
        seek: Option<&mut Seek>,
        read: &mut u64,
    ) -> Result<Flow, E> {
        let Range {
            start,
            end,
            long_only,
        } = range;
        let load = self.load_key();
        let node = Node::parse(&cached.header, &cached.bytes, table).map_err(lift)?;
        let first = match start {
            Bound::Unbounded => 0,
            Bound::Included(start) | Bound::Excluded(start) => {
                node.search(start, &load).map_err(lift)?
            }
        };
        if node.is_leaf() {
            if let Some(seek) = seek {
                seek.leaf = Some(Arc::clone(cached));
            }
            if long_only {
                for index in 0..node.cells() {
                    if !node.stores_apart(index).map_err(lift)? {
                        continue;
                    }
                    let value = node.value(index).map_err(lift)?;
                    if let CellValue::External(_) = value {
                        key.clear();
                        key.extend(node.key(index).map_err(lift)?.full(&load).map_err(lift)?);
                        visit(key, value)?;
                    }
                }
                return Ok(Flow::Continue);
            }
            let ends_inside = match node.cells().checked_sub(1) {
                Some(last) if last >= first => !self
                    .past_end(&node.key(last).map_err(lift)?, end)
                    .map_err(lift)?,
                _ => false,
            };
            let mut prefixed = false;
            for index in first..node.cells() {
                let cell = node.key(index).map_err(lift)?;
                if let Bound::Excluded(start) = start
                    && cell.compare(start, &load).map_err(lift)? == Ordering::Equal
                {
                    continue;
                }
                if !ends_inside && self.past_end(&cell, end).map_err(lift)? {
                    return Ok(Flow::Done);
                }
                match cell {
                    CellKey::Inline { prefix, suffix } => {
                        if prefixed {
                            key.truncate(prefix.len());
                        } else {
                            key.clear();
                            key.extend_from_slice(prefix);
                            prefixed = true;
                        }
                        key.extend_from_slice(suffix);
                    }
                    CellKey::Long { .. } => {
                        key.clear();
                        key.extend(cell.full(&load).map_err(lift)?);
                        prefixed = false;
                    }
                }
                visit(key, node.value(index).map_err(lift)?)?;
            }
            return Ok(Flow::Continue);
        }
        let mut seek = seek;
        for index in first..node.cells() {
            if index > first
                && self
                    .past_end(&node.key(index).map_err(lift)?, end)
                    .map_err(lift)?
            {
                return Ok(Flow::Done);
            }
            let child = node.child(index).map_err(lift)?;
            let from = Range {
                start: if index == first {
                    start
                } else {
                    Bound::Unbounded
                },
                end,
                long_only,
            };
            let mut child_seek = seek.take();
            if let Some(seek) = child_seek.as_deref_mut() {
                seek.narrow(cached, &node, index);
            }
            let held = match pinned {
                Some(pinned) => self
                    .pinned_child(pinned, table, index, child, level - 1)
                    .map_err(lift)?,
                None => None,
            };
            let flow = match held {
                Some(page) => self.scan_page(
                    table,
                    page,
                    level - 1,
                    None,
                    from,
                    visit,
                    key,
                    child_seek,
                    read,
                )?,
                None => {
                    let access = Access::of_scan(read, BLOCK);
                    let page =
                        fetch(&*self.source, table, child, level - 1, access).map_err(lift)?;
                    self.scan_page(
                        table,
                        &page,
                        level - 1,
                        None,
                        from,
                        visit,
                        key,
                        child_seek,
                        read,
                    )?
                }
            };
            if flow == Flow::Done {
                return Ok(Flow::Done);
            }
        }
        Ok(Flow::Continue)
    }
}
