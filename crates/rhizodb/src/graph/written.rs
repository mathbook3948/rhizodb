use std::collections::BTreeSet;

use crate::storage::Entry;
use crate::storage::Peek;
use crate::storage::ReadTransaction;
use crate::storage::StorageError;
use crate::storage::Table;
use crate::storage::WriteTransaction;

use super::columns;
use super::meta;

/// A storage transaction that records the row groups whose property columns or node meta its
/// writes touch, whatever code makes them, so a commit tells readers that share committed
/// state of those groups about every change it makes to them.
#[derive(Debug)]
pub(crate) struct Recorded<T> {
    transaction: T,
    written: Written,
}

/// The row groups whose property columns and whose node meta a transaction wrote, and whether
/// it wrote a range of either that spans more than one group.
#[derive(Debug, Default)]
pub(crate) struct Written {
    pub(crate) columns: BTreeSet<u64>,
    pub(crate) meta: BTreeSet<u64>,
    pub(crate) spanning: bool,
}

impl<T> Recorded<T> {
    pub(crate) fn new(transaction: T) -> Self {
        Self {
            transaction,
            written: Written::default(),
        }
    }

    /// What the transaction wrote so far, leaving nothing recorded.
    pub(crate) fn take_written(&mut self) -> Written {
        std::mem::take(&mut self.written)
    }

    fn record(&mut self, table: Table, key: &[u8]) {
        match table {
            Table::NodeColumns => match columns::group_of_key(key) {
                Some(group) => {
                    self.written.columns.insert(group);
                }
                None => self.written.spanning = true,
            },
            Table::NodeChunks => {
                if let Some(group) = meta::group_of_key(key) {
                    self.written.meta.insert(group);
                }
            }
            _ => {}
        }
    }

    fn record_range(&mut self, table: Table, start: &[u8], end: &[u8]) {
        match table {
            Table::NodeColumns => {
                match (columns::group_of_key(start), columns::group_of_key(end)) {
                    (Some(first), Some(last)) if first == last => {
                        self.written.columns.insert(first);
                    }
                    _ => self.written.spanning = true,
                }
            }
            Table::NodeChunks => self.written.spanning = true,
            _ => {}
        }
    }
}

impl<T: ReadTransaction> ReadTransaction for Recorded<T> {
    const SEES_ONLY_COMMITTED: bool = T::SEES_ONLY_COMMITTED;

    fn get(&self, table: Table, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        self.transaction.get(table, key)
    }

    fn position(&self) -> Option<u64> {
        self.transaction.position()
    }

    fn scan_prefix(&self, table: Table, prefix: &[u8]) -> Result<Vec<Entry>, StorageError> {
        self.transaction.scan_prefix(table, prefix)
    }

    #[cfg(test)]
    fn scan_range(
        &self,
        table: Table,
        start: &[u8],
        end: &[u8],
    ) -> Result<Vec<Entry>, StorageError> {
        self.transaction.scan_range(table, start, end)
    }

    fn get_with<R, E: From<StorageError>>(
        &self,
        table: Table,
        key: &[u8],
        read: impl FnOnce(&[u8]) -> Result<R, E>,
    ) -> Result<Option<R>, E> {
        self.transaction.get_with(table, key, read)
    }

    fn visit_prefix<E: From<StorageError>>(
        &self,
        table: Table,
        prefix: &[u8],
        visit: impl FnMut(&[u8], &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        self.transaction.visit_prefix(table, prefix, visit)
    }

    fn visit_range<E: From<StorageError>>(
        &self,
        table: Table,
        start: &[u8],
        end: &[u8],
        visit: impl FnMut(&[u8], &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        self.transaction.visit_range(table, start, end, visit)
    }

    fn visit_prefix_peek<E: From<StorageError>>(
        &self,
        table: Table,
        prefix: &[u8],
        visit: impl FnMut(&[u8], Peek<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.transaction.visit_prefix_peek(table, prefix, visit)
    }

    fn visit_range_peek<E: From<StorageError>>(
        &self,
        table: Table,
        start: &[u8],
        end: &[u8],
        visit: impl FnMut(&[u8], Peek<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.transaction.visit_range_peek(table, start, end, visit)
    }
}

impl<T: WriteTransaction> WriteTransaction for Recorded<T> {
    fn put(&mut self, table: Table, key: &[u8], value: &[u8]) -> Result<(), StorageError> {
        self.record(table, key);
        self.transaction.put(table, key, value)
    }

    fn delete(&mut self, table: Table, key: &[u8]) -> Result<(), StorageError> {
        self.record(table, key);
        self.transaction.delete(table, key)
    }

    fn delete_range(&mut self, table: Table, start: &[u8], end: &[u8]) -> Result<(), StorageError> {
        self.record_range(table, start, end);
        self.transaction.delete_range(table, start, end)
    }

    fn commit(self) -> Result<(), StorageError> {
        self.transaction.commit()
    }

    fn commit_at(self) -> Result<Option<u64>, StorageError> {
        self.transaction.commit_at()
    }

    fn rollback(self) -> Result<(), StorageError> {
        self.transaction.rollback()
    }
}
