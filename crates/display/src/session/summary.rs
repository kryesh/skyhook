//! The session list's summary and title.
use super::{AgentActivity, TitleSource, TurnFailure};

/// A session list row, read without decoding the session.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionSummary {
    /// The user's title, else the newest automatic one, else the first text the
    /// user sent the root agent, as a `Prompt` title.
    pub title: Option<SessionTitle>,
    /// When the session last did something: its newest record that
    /// [`is_activity`](crate::session::SessionEvent::is_activity).
    pub last_millis: i64,
    /// How many entries the journal holds.
    pub entries: u64,
    /// The root agent's applied mode.
    pub mode: Option<crate::config::mode::ModeName>,
    pub turn: RootTurn,
    /// Whether the session has a prompt nobody has answered, which only a session open
    /// where the list is read has.
    pub asking: bool,
}

/// Where the root agent's turn stands.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RootTurn {
    /// Between turns. A root that closed idle with deliveries pending is, yet resumes
    /// interrupted.
    #[default]
    Idle,
    /// Mid-turn, which only a session open where the list is read is.
    Working,
    /// Its turn stopped, which resuming continues.
    Stopped(TurnFailure),
}

impl RootTurn {
    /// The turn of a root whose activity is `activity`.
    pub fn of(activity: Option<&AgentActivity>) -> Self {
        match activity {
            Some(AgentActivity::Stopped(failure)) => Self::Stopped(failure.clone()),
            Some(activity) if activity.is_busy() => Self::Working,
            _ => Self::Idle,
        }
    }
}

/// A session's title and where it came from.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionTitle {
    pub text: String,
    pub source: TitleSource,
}
