use std::fmt;
use std::io;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;

use crate::engine::any_fs::AnyFs;
use crate::engine::snapshot::Export;
use crate::error::Error;
use crate::replication::Position;
use crate::storage::StorageError;

/// A copy of the database as its last checkpoint left it, from [`Database::snapshot`], read as
/// a stream of bytes that [`Database::install_snapshot`] turns into a database on another node.
///
/// The stream is cut into chunks that each carry a checksum, so a damaged or misplaced chunk
/// fails the install instead of becoming data. [`Snapshot::read_at`] returns the same bytes for
/// an offset every time, so a transfer cut off part way resumes from the offset it reached.
///
/// While a `Snapshot` lives, up to
/// [`OpenOptions::snapshot_time_limit`](crate::OpenOptions::snapshot_time_limit), the database
/// keeps every page of its checkpoint and the log after its [position](Snapshot::position), so
/// writes, deletes, and compaction go on without changing the copy. Drop it once the transfer
/// ends, after acknowledging the receiver's position with [`Database::acknowledge`] so the log
/// after it stays for the receiver.
///
/// [`Database::snapshot`]: crate::Database::snapshot
/// [`Database::install_snapshot`]: crate::Database::install_snapshot
/// [`Database::acknowledge`]: crate::Database::acknowledge
pub struct Snapshot<'db> {
    export: Export<'db, AnyFs>,
}

impl<'db> Snapshot<'db> {
    pub(crate) fn new(export: Export<'db, AnyFs>) -> Self {
        Self { export }
    }

    /// The position of the newest change the snapshot holds. A database installed from it
    /// holds every change up to this one and follows its writer's changes from the next.
    pub fn position(&self) -> Position {
        Position::of(
            self.export.epoch().clone(),
            self.export.position(),
            self.export.chain(),
        )
        .in_database(self.export.database())
    }

    /// The bytes of the whole stream.
    #[expect(
        clippy::len_without_is_empty,
        reason = "a snapshot stream is never empty"
    )]
    pub fn len(&self) -> u64 {
        self.export.len()
    }

    /// Copies the stream's bytes from `offset` on into `buffer` and returns how many it copied,
    /// which is less than the buffer only at the end of the stream, and zero at or past it.
    ///
    /// Fails with [`ErrorKind::SnapshotExpired`](crate::ErrorKind::SnapshotExpired) once the
    /// database released the snapshot after
    /// [`OpenOptions::snapshot_time_limit`](crate::OpenOptions::snapshot_time_limit).
    pub fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, Error> {
        Ok(self
            .export
            .read_at(offset, buffer)
            .map_err(StorageError::from)?)
    }

    /// A reader of the stream from its start, to pass to [`std::io::copy`], to a network
    /// writer, or straight to [`Database::install_snapshot`](crate::Database::install_snapshot).
    /// It seeks, so a transfer cut off part way resumes from the offset it reached.
    ///
    /// A read fails with an [`io::Error`] whose source is the [`Error`] that
    /// [`Snapshot::read_at`] returns, so
    /// [`ErrorKind::SnapshotExpired`](crate::ErrorKind::SnapshotExpired) is found by downcasting
    /// its inner error.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::Parameters;
    ///
    /// let folder = tempfile::tempdir()?;
    /// let db = Database::open(folder.path().join("a.rhizodb"))?;
    /// db.execute("INSERT (:City {name: 'Seoul'})", &Parameters::new())?;
    /// db.compact()?;
    /// let snapshot = db.snapshot()?;
    /// let copy = Database::install_snapshot(folder.path().join("b.rhizodb"), snapshot.reader())?;
    /// let found = copy.execute("MATCH (c:City) RETURN c.name", &Parameters::new())?;
    /// assert_eq!(found.single().and_then(|name| name.as_str()), Some("Seoul"));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn reader(&self) -> SnapshotReader<'_, 'db> {
        SnapshotReader {
            snapshot: self,
            offset: 0,
        }
    }
}

/// Reads a [`Snapshot`]'s stream in order, from [`Snapshot::reader`].
#[derive(Debug)]
pub struct SnapshotReader<'snapshot, 'db> {
    snapshot: &'snapshot Snapshot<'db>,
    offset: u64,
}

impl Read for SnapshotReader<'_, '_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self
            .snapshot
            .read_at(self.offset, buffer)
            .map_err(io::Error::other)?;
        self.offset += read as u64;
        Ok(read)
    }
}

impl Seek for SnapshotReader<'_, '_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let offset = match to {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => self.snapshot.len().checked_add_signed(delta),
            SeekFrom::Current(delta) => self.offset.checked_add_signed(delta),
        };
        let offset = offset.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "a seek before the start of a snapshot stream",
            )
        })?;
        self.offset = offset;
        Ok(offset)
    }
}

impl fmt::Debug for Snapshot<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Snapshot")
            .field("position", &self.position())
            .field("len", &self.len())
            .finish()
    }
}
