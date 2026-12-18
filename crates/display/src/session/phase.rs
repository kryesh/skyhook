//! Where a session is in its life.
use std::sync::Arc;

/// Where an open session is in its life.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum SessionPhase {
    /// Reopened to read: nothing runs or is journaled until the first command
    /// that changes it activates it.
    Viewing,
    #[default]
    Running,
    /// Stopping its work: what runs may finish and record that, but nothing
    /// new starts or resumes.
    ShuttingDown,
    /// Stopped by a write its journal could not take, as a crash stops it:
    /// nothing more is journaled, and every later write reports the failure. Its
    /// state is replaced by what reopening shows, which no update carries: a
    /// viewer's stream ends as lagged in its place, and an observation of the
    /// session's own that folds it no longer follows the session.
    Failed(JournalFailure),
    /// Its writer is closed and its lock released.
    Closed,
}

impl std::fmt::Display for SessionPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Viewing => "viewing",
            Self::Running => "running",
            Self::ShuttingDown => "shutting down",
            Self::Failed(_) => "failed",
            Self::Closed => "closed",
        })
    }
}

impl SessionPhase {
    /// The failure that stopped the session, if its journal failed.
    pub fn failure(&self) -> Option<&JournalFailure> {
        match self {
            Self::Failed(failure) => Some(failure),
            Self::Viewing | Self::Running | Self::ShuttingDown | Self::Closed => None,
        }
    }

    /// Whether its work may still run and journal what it does, as that of a
    /// viewed, failed or closed session does not.
    pub fn runs(&self) -> bool {
        matches!(self, Self::Running | Self::ShuttingDown)
    }

    /// When the work a session that no longer runs left going stopped, as it is
    /// read: at its last activity.
    pub fn stopped_at(&self, last_activity: Option<i64>) -> Option<i64> {
        (!self.runs()).then(|| last_activity.unwrap_or_default())
    }
}

/// The first writer failure, which stopped the session, as it reads: every later write
/// reports it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct JournalFailure(Arc<str>);

impl From<String> for JournalFailure {
    fn from(text: String) -> Self {
        Self(text.into())
    }
}

impl std::fmt::Display for JournalFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
