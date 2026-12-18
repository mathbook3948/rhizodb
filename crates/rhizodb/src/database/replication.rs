use std::io::Read;
use std::path::Path;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::replication::Position;
use crate::snapshot::Snapshot;
use crate::storage::StorageError;

use super::Database;
use super::PEER_ID_LIMIT;
use super::Peer;
use super::options::OpenOptions;

fn peer_id(peer: &[u8]) -> Result<&[u8], Error> {
    if (1..=PEER_ID_LIMIT).contains(&peer.len()) {
        return Ok(peer);
    }
    Err(Error::new(
        ErrorKind::InvalidPeerId,
        format!(
            "a peer id holds 1 to {PEER_ID_LIMIT} bytes, not {}",
            peer.len()
        ),
    ))
}

impl Database {
    /// Pins the database as its last checkpoint left it and returns it as a [`Snapshot`] to
    /// stream to another node, which installs it with [`Database::install_snapshot`] and then
    /// follows the log from the snapshot's position. Commits after that checkpoint stay out of
    /// the snapshot and reach the receiver through the log. Taking a snapshot forces no
    /// checkpoint, and readers and writers carry on while it is read.
    ///
    /// While the snapshot lives, the database keeps every page of its checkpoint and the log
    /// after its position, as [`OpenOptions::max_retained_bytes`] bounds, so the file and the log
    /// grow by what commits rewrite meanwhile. A database that serves as a replica takes
    /// snapshots the same way, so a replica can seed further replicas.
    ///
    /// On a database opened read-only it fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) while a crash has left its last
    /// checkpoint cut between its stages, until an open that writes finishes it.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::Parameters;
    /// use rhizodb::Value;
    ///
    /// let directory = tempfile::tempdir()?;
    /// let source = Database::open(directory.path().join("source.rhizodb"))?;
    /// source.execute("INSERT (:Person {name: 'Ada'})", &Parameters::new())?;
    /// source.compact()?;
    ///
    /// let snapshot = source.snapshot()?;
    /// let mut stream = vec![0; snapshot.len() as usize];
    /// let mut offset = 0;
    /// while offset < stream.len() {
    ///     offset += snapshot.read_at(offset as u64, &mut stream[offset..])?;
    /// }
    ///
    /// let replica = Database::install_snapshot(directory.path().join("replica.rhizodb"), stream.as_slice())?;
    /// let result = replica.execute("MATCH (p:Person) RETURN p.name", &Parameters::new())?;
    /// assert_eq!(result.rows(), [vec![Value::String("Ada".to_owned())]]);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn snapshot(&self) -> Result<Snapshot<'_>, Error> {
        let export = self
            .graph
            .storage()
            .export(&[])
            .map_err(StorageError::from)?;
        Ok(Snapshot::new(export))
    }

    /// Writes the snapshot that `input` streams, as [`Snapshot::read_at`] reads it, to the
    /// database file at `path`, and opens that file as a replica with the default settings, as
    /// [`OpenOptions::replica`] describes, since it holds its writer's changes up to the
    /// snapshot's position and follows them from there.
    ///
    /// The snapshot is written under a staging name beside `path`, synced, and checked page by
    /// page before it is renamed over `path`, so after a crash or a failure `path` holds the
    /// database it held before, or none, or the whole snapshot. A database at `path` is replaced
    /// together with its log, and must not be open: the install then fails with
    /// [`ErrorKind::DatabaseAlreadyOpen`](crate::ErrorKind::DatabaseAlreadyOpen) and leaves it as
    /// it was.
    ///
    /// It fails with [`ErrorKind::CorruptData`](crate::ErrorKind::CorruptData) when a chunk of
    /// the stream fails its checksum, comes from another offset or another snapshot, or the
    /// stream ends early, or when the database at `path` or its log is too damaged to tell
    /// which terms it has seen, which [`OpenOptions::force_install`] resyncs, with
    /// [`ErrorKind::UnsupportedFormatVersion`](crate::ErrorKind::UnsupportedFormatVersion) when
    /// the stream is in a snapshot format this build cannot read, and with
    /// [`ErrorKind::Io`](crate::ErrorKind::Io) when reading `input` fails. It fails with
    /// [`ErrorKind::Fenced`](crate::ErrorKind::Fenced) when the database at `path` has seen a
    /// newer term than the snapshot holds, and with
    /// [`ErrorKind::DifferentDatabase`](crate::ErrorKind::DifferentDatabase) when it holds the
    /// changes of another database, which only [`OpenOptions::force_install`] replaces. A
    /// transfer that was cut off can be retried with a reader that resumes from the
    /// offset it reached, since the snapshot gives the same bytes at every offset.
    ///
    /// On Unix the rename is synced into its directory before this returns. On other platforms
    /// the directory cannot be synced, so a crash right after an install may leave the database
    /// that was there before, and on Windows another open may take the file between the rename
    /// and this open, which then fails with
    /// [`ErrorKind::DatabaseAlreadyOpen`](crate::ErrorKind::DatabaseAlreadyOpen).
    ///
    /// It is the same as [`OpenOptions::new`] followed by [`OpenOptions::install_snapshot`].
    pub fn install_snapshot(path: impl AsRef<Path>, input: impl Read) -> Result<Self, Error> {
        OpenOptions::new().install_snapshot(path, input)
    }

    /// Keeps the write-ahead log after `position` for the peer named `peer`, replacing the
    /// position it kept for that peer before, so the peer can read the changes after it with
    /// `changes_since`. Call it with the position a peer reports once it holds the changes up to
    /// there, and with a snapshot's position before that snapshot is dropped.
    /// Peers are named by 1 to 64 bytes the host chooses. The database file records each
    /// peer's position with every checkpoint and when it closes, so the peers and the log kept
    /// for them survive a restart. After a crash the file keeps each peer at the position the
    /// last checkpoint recorded, and a peer first acknowledged after it is forgotten. The log
    /// after a recorded position is kept until a later checkpoint records a newer one, so a crash
    /// never leaves a peer recorded at a position whose changes are gone.
    ///
    /// The kept log is bounded by [`OpenOptions::max_retained_bytes`], past which the peers
    /// furthest behind are released and need a new snapshot. Call
    /// [`Database::forget_peer`] for a peer that is gone, so it keeps nothing.
    ///
    /// A position of a newer term than this database has seen tells it that another writer
    /// took over, so a writer becomes fenced, as [`Database::promote`] describes for a newer
    /// term.
    ///
    /// Fails with [`ErrorKind::InvalidPeerId`](crate::ErrorKind::InvalidPeerId) for an empty
    /// peer id or one longer than 64 bytes, and with
    /// [`ErrorKind::TooManyPeers`](crate::ErrorKind::TooManyPeers) for a new peer when 32 are
    /// kept. It fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only, and
    /// with
    /// [`ErrorKind::WriteTransactionOnThisThread`](crate::ErrorKind::WriteTransactionOnThisThread)
    /// for a position of a newer term on the thread that holds a write transaction, once it has
    /// fenced the writer, since the term cannot become durable before that transaction ends.
    pub fn acknowledge(&self, peer: &[u8], position: &Position) -> Result<(), Error> {
        let peer = peer_id(peer)?;
        let storage = self.graph.storage();
        storage
            .observe_term(position.term())
            .map_err(StorageError::from)?;
        Ok(storage
            .acknowledge(peer, position.lsn())
            .map_err(StorageError::from)?)
    }

    /// Stops keeping the write-ahead log for the peer named `peer`, and returns whether it kept
    /// any.
    ///
    /// Fails with [`ErrorKind::InvalidPeerId`](crate::ErrorKind::InvalidPeerId) for an empty
    /// peer id or one longer than 64 bytes. It fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only.
    pub fn forget_peer(&self, peer: &[u8]) -> Result<bool, Error> {
        let peer = peer_id(peer)?;
        let storage = self.graph.storage();
        storage
            .writable("forget a peer")
            .map_err(StorageError::from)?;
        Ok(storage.forget(peer))
    }

    /// Lists the peers that the database keeps write-ahead log for, by name, as
    /// [`Database::acknowledge`] recorded them and [`Database::forget_peer`] leaves them, so a
    /// host can find a peer it lost track of, see which peer holds the log, and forget one that
    /// is gone. In a multi-process session it lists the peers of every process, and on a
    /// database opened read-only the peers its file recorded.
    ///
    /// ```
    /// use rhizodb::Database;
    ///
    /// let db = Database::in_memory()?;
    /// db.acknowledge(b"replica-1", &db.position())?;
    ///
    /// let peers = db.peers()?;
    /// assert_eq!(peers.len(), 1);
    /// assert_eq!(peers[0].name, b"replica-1");
    /// assert_eq!(peers[0].acknowledged_lsn, db.position().lsn());
    /// assert_eq!(peers[0].retained_bytes, 0);
    ///
    /// db.forget_peer(b"replica-1")?;
    /// assert!(db.peers()?.is_empty());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn peers(&self) -> Result<Vec<Peer>, Error> {
        self.graph.catch_up()?;
        let peers = self.graph.storage().peers().map_err(StorageError::from)?;
        Ok(peers
            .into_iter()
            .map(|(name, acknowledged_lsn, retained_bytes)| Peer {
                name,
                acknowledged_lsn,
                retained_bytes,
            })
            .collect())
    }
}
