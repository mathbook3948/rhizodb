#![doc = include_str!("guide.md")]
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![deny(missing_docs)]

mod database;
mod dump;
mod engine;
mod error;
mod gql;
mod graph;
mod procedure;
mod query;
mod replication;
mod result;
mod snapshot;
mod spatial;
mod statement;
mod storage;
mod temporal;
#[cfg(test)]
mod test_scale;
mod transaction;
mod uuid;
mod value;
mod vector;

#[cfg(all(test, windows))]
#[global_allocator]
static TEST_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub use database::Database;
pub use database::DatabaseStats;
pub use database::OpenOptions;
pub use database::Peer;
pub use error::Error;
pub use error::ErrorKind;
pub use gql::error::SyntaxErrorKind;
#[cfg(fuzzing)]
#[doc(hidden)]
pub use gql::parse_for_fuzzing;
pub use graph::IndexDetails;
pub use graph::IndexInfo;
pub use graph::IndexTarget;
pub use graph::NodeId;
pub use graph::RelationshipId;
pub use graph::VectorMetric;
pub use procedure::Procedure;
pub use procedure::ProcedureError;
pub use procedure::ProcedureOutput;
pub use procedure::ValueType;
pub use replication::Changes;
pub use replication::History;
pub use replication::HistoryEntry;
pub use replication::Lineage;
pub use replication::Position;
pub use replication::ReplicationFailure;
pub use replication::Role;
pub use result::Node;
pub use result::Parameters;
pub use result::Path;
pub use result::QueryResult;
pub use result::Relationship;
pub use result::Value;
pub use snapshot::Snapshot;
pub use snapshot::SnapshotReader;
pub use spatial::Crs;
pub use spatial::Point;
pub use spatial::PointError;
pub use statement::Rows;
pub use statement::Statement;
pub use temporal::Date;
pub use temporal::DateTime;
pub use temporal::Duration;
pub use temporal::LocalDateTime;
pub use temporal::LocalTime;
pub use temporal::Temporal;
pub use temporal::Time;
pub use transaction::ReadTransaction;
pub use transaction::WriteTransaction;
pub use uuid::ParseUuidError;
pub use uuid::Uuid;
#[cfg(fuzzing)]
#[doc(hidden)]
pub use value::read_value_for_fuzzing;
pub use vector::CoordinateType;
pub use vector::MAX_VECTOR_DIMENSION;
pub use vector::Vector;
pub use vector::VectorError;

/// How many times a write of this process to a database file has waited behind a lock that
/// another process holds on the file, as a reader of RhizoDB 0.2.0 takes on Windows, for the
/// crate's own tests. Only the `test-hooks` feature, which is not part of the stable API, has it.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn write_retries_for_testing() -> u64 {
    engine::os_fs::write_retries()
}

/// The README, whose example runs as a doctest.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub struct Readme;

/// Runs the storage engine's decoders on `bytes` for the fuzzer, and fails when a decoded value
/// encodes to other bytes.
#[cfg(fuzzing)]
#[doc(hidden)]
pub fn decode_engine_formats_for_fuzzing(bytes: &[u8]) -> Result<(), String> {
    engine::fuzz::decode_formats(bytes)
}

/// Damages a database file of RhizoDB's own engine by `bytes`, opens it, and reads every entry,
/// for the fuzzer. Fails when the damage changed what reads return without an error.
#[cfg(fuzzing)]
#[doc(hidden)]
pub fn open_damaged_engine_file_for_fuzzing(bytes: &[u8]) -> Result<(), String> {
    engine::fuzz::open_damaged_file(bytes)
}

/// Damages a database file of RhizoDB's own engine by `bytes`, writes every page's checksum
/// again, opens it, reads every entry, and checks it, for the fuzzer. A panic is the failure.
#[cfg(fuzzing)]
#[doc(hidden)]
pub fn open_resealed_engine_file_for_fuzzing(bytes: &[u8]) -> Result<(), String> {
    engine::fuzz::open_resealed_file(bytes)
}

/// Damages one stored entry of a small graph by `bytes`, writes its checksum again, and reads,
/// writes, and checks the graph, for the fuzzer. A panic is the failure.
#[cfg(fuzzing)]
#[doc(hidden)]
pub fn read_resealed_graph_entries_for_fuzzing(bytes: &[u8]) -> Result<(), String> {
    graph::fuzz::read_resealed_entries(bytes)
}

/// Runs a fixed set of queries over a small graph with two parameters built from `bytes`, for
/// the fuzzer. A panic is the failure.
#[cfg(fuzzing)]
#[doc(hidden)]
pub fn run_with_parameters_for_fuzzing(bytes: &[u8]) -> Result<(), String> {
    query::fuzz::run_with_parameters(bytes)
}

/// Damages a snapshot stream by `bytes`, seals it again, installs it, and reads every entry,
/// for the fuzzer. Fails when the damage changed what reads return without an error.
#[cfg(fuzzing)]
#[doc(hidden)]
pub fn install_damaged_snapshot_for_fuzzing(bytes: &[u8]) -> Result<(), String> {
    engine::fuzz::install_damaged_stream(bytes)
}

/// Damages a snapshot stream by `bytes`, writes the checksum of every page it carries again,
/// seals it again, installs it, reads every entry, and checks it, for the fuzzer. A panic is the
/// failure.
#[cfg(fuzzing)]
#[doc(hidden)]
pub fn install_resealed_snapshot_for_fuzzing(bytes: &[u8]) -> Result<(), String> {
    engine::fuzz::install_resealed_stream(bytes)
}

/// Every page of an undamaged database file, found by its checksum, so that the fuzzer can
/// write the checksums of a damaged copy again and reach the decoders behind them.
#[cfg(fuzzing)]
#[doc(hidden)]
#[derive(Debug)]
pub struct SealedPagesForFuzzing(engine::fuzz::Pages);

#[cfg(fuzzing)]
impl SealedPagesForFuzzing {
    /// Finds every page of the undamaged database `file`.
    pub fn find(file: &[u8]) -> Result<Self, String> {
        engine::fuzz::find_pages_in(file).map(Self)
    }

    /// Writes the checksum of every page found again in `file`, a damaged copy, leaving out
    /// the pages a shortened copy no longer holds whole.
    pub fn reseal(&self, file: &mut [u8]) {
        engine::fuzz::reseal_pages(&self.0, file);
    }
}

/// Damages the stored relationship chunks of a small graph by `bytes`, past the storage engine's
/// own checks, and reads every relationship, for the fuzzer. Fails when a damaged chunk reads
/// without an error or passes the check.
#[cfg(fuzzing)]
#[doc(hidden)]
pub fn read_damaged_relationship_chunks_for_fuzzing(bytes: &[u8]) -> Result<(), String> {
    graph::fuzz::read_damaged_relationship_chunks(bytes)
}

/// Damages a batch of replication changes by `bytes`, reseals it, decodes it, applies it to a
/// replica, and reads the replica, for the fuzzer. Fails when decoded changes keep other bytes.
#[cfg(fuzzing)]
#[doc(hidden)]
pub fn apply_changes_for_fuzzing(bytes: &[u8]) -> Result<(), String> {
    replication::apply_changes_for_fuzzing(bytes)
}
