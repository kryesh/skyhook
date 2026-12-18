//! A job as the jobs table shows it: a row of its agent's list, read a page at a time in
//! the order a column sorts them, or of the jobs running now.
use skyhook_base::job::JobId;
use skyhook_display::JobAt;
use skyhook_display::identity::AgentId;
use skyhook_display::job::{JobEnvelope, JobState};

use crate::conversation::tools::ToolRow;

use super::Keyed;

impl Keyed for JobEnvelope {
    type Key = JobId;
    type Cursor = JobAt;

    fn key(&self) -> JobId {
        self.id
    }
}

/// Whether `job` is of `agent`'s list: its own, nesting under no parent.
pub fn listed(job: &JobEnvelope, agent: &AgentId) -> bool {
    job.agent == *agent && !job.spec.nests()
}

/// Whether `job` is one the Running filter holds: neither ended nor yet to start.
pub fn running(job: &JobEnvelope) -> bool {
    !job.state.is_terminal() && !matches!(job.state, JobState::Queued | JobState::Pending)
}

/// What a job's row says in its state column: how its result says it went, else what its
/// row notes, else its state's word.
pub fn said(job: &JobEnvelope, row: &ToolRow) -> String {
    (row.outcome.clone())
        .or_else(|| row.note.clone())
        .unwrap_or_else(|| job.state.word().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::tests::{job, root};

    /// The Running filter holds the agent's own jobs that run or wait for input, none queued
    /// or ended, nor one its script issued; a job a model call launched under the agent's
    /// own job is its own.
    #[test]
    fn the_running_filter_holds_the_agents_own_running_jobs() {
        let state = |state| JobEnvelope {
            state,
            ..job(1, 1, "call")
        };
        let shown: Vec<_> = [
            JobState::Queued,
            JobState::Pending,
            JobState::Running,
            JobState::WaitingInput,
            JobState::Completed,
        ]
        .map(|held| running(&state(held)) && listed(&state(held), &root()))
        .into();
        assert_eq!(shown, [false, false, true, true, false]);
        let issued = |origin: bool| {
            let mut spec = (*job(2, 1, "call").spec).clone();
            spec.parent = JobId::new(1).ok();
            if !origin {
                spec.origin = None;
            }
            JobEnvelope {
                spec: std::sync::Arc::new(spec),
                ..job(2, 1, "call")
            }
        };
        assert!(listed(&issued(true), &root()));
        assert!(!listed(&issued(false), &root()));
        let other = skyhook_display::identity::AgentId::root(
            skyhook_display::identity::SessionId::from_bytes([1; 16]),
        );
        assert!(!listed(&state(JobState::Running), &other));
    }
}
