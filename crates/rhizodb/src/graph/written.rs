use std::collections::BTreeSet;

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

    crate::storage::forward_reads!(
        transaction: get position scan_prefix scan_range get_with
        visit_prefix visit_range visit_prefix_peek visit_range_peek
    );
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

    crate::storage::forward_writes!(transaction: commit commit_at rollback);
}
