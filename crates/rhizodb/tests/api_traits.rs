//! The auto traits and standard traits the public types promise, checked at compile time so a
//! change of an internal type cannot drop one unnoticed.

use std::error::Error as StdError;
use std::fmt::Debug;

use rhizodb::Changes;
use rhizodb::Database;
use rhizodb::DatabaseStats;
use rhizodb::Date;
use rhizodb::DateTime;
use rhizodb::Duration;
use rhizodb::Error;
use rhizodb::ErrorKind;
use rhizodb::History;
use rhizodb::HistoryEntry;
use rhizodb::IndexDetails;
use rhizodb::IndexInfo;
use rhizodb::IndexTarget;
use rhizodb::Lineage;
use rhizodb::LocalDateTime;
use rhizodb::LocalTime;
use rhizodb::Node;
use rhizodb::NodeId;
use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::Path;
use rhizodb::Position;
use rhizodb::Procedure;
use rhizodb::ProcedureOutput;
use rhizodb::QueryResult;
use rhizodb::ReadTransaction;
use rhizodb::Relationship;
use rhizodb::RelationshipId;
use rhizodb::ReplicationFailure;
use rhizodb::Role;
use rhizodb::Rows;
use rhizodb::Snapshot;
use rhizodb::SnapshotReader;
use rhizodb::Statement;
use rhizodb::SyntaxErrorKind;
use rhizodb::Temporal;
use rhizodb::Time;
use rhizodb::Value;
use rhizodb::ValueType;
use rhizodb::VectorMetric;

fn shared<T: Send + Sync + Debug>() {}

fn sent<T: Send + Debug>() {}

fn debug<T: Debug>() {}

fn error<T: StdError + Send + Sync + 'static>() {}

#[test]
fn values_and_handles_move_and_share_across_threads() {
    shared::<Database>();
    shared::<OpenOptions>();
    shared::<DatabaseStats>();
    shared::<Position>();
    shared::<Snapshot<'static>>();
    shared::<SnapshotReader<'static, 'static>>();
    shared::<Changes>();
    shared::<History>();
    shared::<HistoryEntry>();
    shared::<Lineage>();
    shared::<ReplicationFailure>();
    shared::<Role>();
    shared::<Parameters>();
    shared::<QueryResult>();
    shared::<Value>();
    shared::<Node>();
    shared::<Relationship>();
    shared::<Path>();
    shared::<NodeId>();
    shared::<RelationshipId>();
    shared::<Temporal>();
    shared::<Date>();
    shared::<LocalTime>();
    shared::<Time>();
    shared::<LocalDateTime>();
    shared::<DateTime>();
    shared::<Duration>();
    shared::<Procedure>();
    shared::<ProcedureOutput>();
    shared::<ValueType>();
    shared::<IndexInfo>();
    shared::<IndexDetails>();
    shared::<IndexTarget<'static>>();
    shared::<VectorMetric>();
    shared::<ErrorKind>();
    shared::<SyntaxErrorKind>();
    shared::<ReadTransaction<'static>>();
}

#[test]
fn a_statement_moves_across_threads_and_its_rows_stay_on_one() {
    sent::<Statement<'static>>();
    debug::<Rows<'static>>();
}

#[test]
fn the_error_is_a_standard_error_that_crosses_threads() {
    error::<Error>();
}
