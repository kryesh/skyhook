//! Which run of a job is current, and when it ran.
use super::JobState;

/// Which invocation of a job is current; each restart of a finished job starts the next.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Invocation(u32);

impl Invocation {
    pub fn nth(n: u32) -> Self {
        Self(n)
    }

    pub fn number(self) -> u32 {
        self.0
    }
}

/// When a job's current invocation ran, in epoch milliseconds: from its first
/// run, through waits for input, to its end.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RunTiming {
    /// It has not run.
    #[default]
    Unstarted,
    Since(i64),
    Took {
        since: i64,
        until: i64,
    },
}

impl RunTiming {
    /// Elapsed or finished milliseconds, even if the clock stepped back.
    pub fn duration(self, now: i64) -> Option<i64> {
        let (since, until) = match self {
            Self::Unstarted => return None,
            Self::Since(since) => (since, now),
            Self::Took { since, until } => (since, until),
        };
        Some(until.saturating_sub(since).max(0))
    }

    /// The timing once the job entered `state` at `at`.
    pub fn after(self, state: JobState, at: i64) -> Self {
        match (state, self) {
            (JobState::Running | JobState::WaitingInput, Self::Since(_)) => self,
            (JobState::Running | JobState::WaitingInput, _) => Self::Since(at),
            (state, Self::Since(since)) if state.is_terminal() => Self::Took { since, until: at },
            (_, timing) => timing,
        }
    }
}
