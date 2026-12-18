//! How the session store fails.

use std::sync::Arc;
use thiserror::Error;

use super::BlobError;
use crate::db::DbError;
use skyhook_display::identity::{AgentId, HostName, SessionId};
use skyhook_display::session::{RecordSeq, SessionPhase};

/// What makes a saved session one this build does not open.
#[derive(Debug)]
pub enum Foreign {
    /// Not a session database of this lineage.
    Application(i64),
    /// A session format this build cannot read.
    Version(i64),
    /// The product that made it.
    Product(HostName),
    /// The host matches, but the journal expects a different table extension.
    Extension,
}

impl std::fmt::Display for Foreign {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Application(id) => write!(f, "application ID {id:#x}"),
            Self::Version(version) => write!(f, "version {version}"),
            Self::Product(host) => write!(f, "of {host}"),
            Self::Extension => f.write_str("with a different table extension"),
        }
    }
}

/// What a session stopped by its journal's failure reports.
pub(crate) const JOURNAL_FAILED: &str = "Skyhook could not write the session journal and stopped the session (a Skyhook bug or a storage problem)";

#[derive(Debug, Error)]
pub enum SessionError {
    /// Committed, or it may have: the database's report when the commit itself
    /// failed.
    #[error("the journal could not confirm an accepted append")]
    Unconfirmed(#[source] Option<DbError>),
    /// The first writer failure, which stopped the session: every later write reports
    /// it.
    #[error("{JOURNAL_FAILED}: {0}")]
    JournalFailed(Arc<SessionError>),
    #[error("the session is {0}")]
    Refused(SessionPhase),
    #[error("session writer was lost before accepting the append")]
    WriterLost,
    #[error("session {0} was not found")]
    NotFound(SessionId),
    #[error("session I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Database(DbError),
    #[error("session identifier generation failed: {0}")]
    Random(#[from] getrandom::Error),
    #[error("session {0} is already open")]
    AlreadyOpen(SessionId),
    #[error("unsupported session {0}")]
    Unsupported(Foreign),
    /// An entry names an agent the session has not started, nor starts with it: the
    /// caller's wrong name, refused with nothing journaled, never a journal failure.
    #[error("the session has started no agent {0}")]
    NoAgent(AgentId),
    #[error("journal entry {sequence} changes a job's phase illegally")]
    IllegalTransition { sequence: RecordSeq },
    #[error("blob `{digest}` {reason}")]
    Blob {
        digest: skyhook_media::BlobDigest,
        reason: BlobError,
    },
}

impl From<DbError> for SessionError {
    fn from(error: DbError) -> Self {
        match error {
            DbError::Unsupported(version) => Self::Unsupported(Foreign::Version(version)),
            error => Self::Database(error),
        }
    }
}
