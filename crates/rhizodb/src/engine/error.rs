use std::error::Error;
use std::fmt;
use std::io;

use super::block_file::RangeLockHeldError;
use super::changes::EpochId;
use crate::error::ErrorKind;
use crate::storage::StorageError;

/// A failure of the engine. Corruption and an unsupported format are told apart from I/O so the
/// storage layer can report damaged data as such.
#[derive(Debug)]
pub(crate) enum EngineError {
    Io(io::Error),
    /// Stored bytes fail a checksum or do not decode.
    Corrupt(String),
    /// The file or log was written by a newer engine format, or uses a feature this build lacks.
    Unsupported(String),
    /// The header says the log holds commits, but no log segment is there.
    WalMissing,
    /// An earlier write or sync failed, so the engine refuses every write until it is reopened.
    Poisoned,
    /// A key, value, or count exceeds what the engine can encode.
    TooLarge,
    /// A write transaction's changes pass what one log record holds. The engine refuses it
    /// before writing anything.
    TransactionTooLarge,
    /// A failure that already crossed the storage trait, such as one a scan's visitor raised.
    Storage(StorageError),
    /// Changes, a promotion, or a write that replication refuses.
    Replication(Box<Refusal>),
    /// A write, a checkpoint, or another change asked of a database opened read-only, naming
    /// what was asked.
    ReadOnly(&'static str),
}

/// Why replication refused something, as the kind the host branches on, a message, and the
/// positions or LSNs behind it.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub(crate) kind: ErrorKind,
    pub(crate) message: String,
    pub(crate) failure: Option<Failure>,
}

/// The facts behind a refusal, for the host to act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    Fenced {
        seen_term: u64,
    },
    Diverged {
        database: u128,
        local: (EpochId, u64, u64),
        remote: (EpochId, u64, u64),
        fork_lsn: u64,
    },
    TooFarBehind {
        oldest_lsn: u64,
    },
    Gap {
        expected_lsn: u64,
    },
    DifferentDatabase {
        local: u128,
        remote: u128,
    },
}

impl EngineError {
    pub(crate) fn corrupt(message: impl Into<String>) -> Self {
        Self::Corrupt(message.into())
    }

    pub(crate) fn is_corrupt(&self) -> bool {
        match self {
            Self::Corrupt(_) | Self::WalMissing => true,
            Self::Storage(error) => error.is_corrupt(),
            Self::Io(error) => error.kind() == io::ErrorKind::UnexpectedEof,
            _ => false,
        }
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "I/O error: {error}"),
            Self::Corrupt(message) => write!(formatter, "corrupt database: {message}"),
            Self::Unsupported(message) => write!(formatter, "unsupported database: {message}"),
            Self::WalMissing => formatter.write_str(
                "write-ahead log missing: the database was not closed cleanly and its log segments \
                 are gone",
            ),
            Self::Poisoned => formatter.write_str(
                "an earlier write failed, so the database refuses writes until it is opened again",
            ),
            Self::TooLarge => formatter.write_str("a key, value, or count is too large"),
            Self::TransactionTooLarge => formatter.write_str(
                "the transaction's changes pass the 1 GiB one log record holds, so nothing was \
                 written; split it into smaller transactions",
            ),
            Self::Storage(error) => write!(formatter, "{error}"),
            Self::Replication(refusal) => formatter.write_str(&refusal.message),
            Self::ReadOnly(what) => {
                write!(formatter, "a database opened read-only cannot {what}")
            }
        }
    }
}

impl Error for EngineError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Storage(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for EngineError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<StorageError> for EngineError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<EngineError> for StorageError {
    fn from(error: EngineError) -> Self {
        if let EngineError::Storage(error) = error {
            return error;
        }
        if let EngineError::Replication(refusal) = &error {
            StorageError::of_kind(refusal.kind, error)
        } else if error.is_corrupt() {
            StorageError::corrupt(error)
        } else if matches!(&error, EngineError::Io(io) if io.kind() == io::ErrorKind::WouldBlock
            || io.get_ref().is_some_and(|inner| inner.is::<RangeLockHeldError>()))
        {
            StorageError::of_kind(ErrorKind::DatabaseAlreadyOpen, error)
        } else if matches!(&error, EngineError::TransactionTooLarge) {
            StorageError::of_kind(ErrorKind::TransactionTooLarge, error)
        } else if matches!(&error, EngineError::ReadOnly(_)) {
            StorageError::of_kind(ErrorKind::ReadOnly, error)
        } else if matches!(&error, EngineError::Unsupported(_)) {
            StorageError::of_kind(ErrorKind::UnsupportedFormatVersion, error)
        } else if let EngineError::Io(error) = error {
            StorageError::io(
                ErrorKind::Storage,
                "the storage engine cannot read or write its files",
                error,
            )
        } else {
            StorageError::new(error)
        }
    }
}
