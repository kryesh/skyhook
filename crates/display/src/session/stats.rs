//! Per-agent and per-model accounting over a session journal: where tokens went,
//! how model requests ended, what was delegated, and which tools were called. Each
//! is an aggregate the journal's indexes read, bounded in memory however long it is.
use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{agent_state::Outcome, requests::PhaseKind};
use crate::identity::SessionId;
use crate::{
    provider::{model::ModelRef, protocol::UsageTotals},
    session::FailureReport,
};
use skyhook_base::job::JobId;

/// One session in a statistics listing, with the totals from its report.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatsRow {
    pub session: SessionId,
    pub host: crate::identity::HostName,
    /// The first 60 characters of the root's initial prompt after collapsing
    /// whitespace, with an ellipsis if more followed.
    pub prompt: Option<String>,
    pub started: DateTime<Utc>,
    pub finished: DateTime<Utc>,
    pub agents: u64,
    /// Agent-purpose requests, irrespective of retries.
    pub requested: u64,
    pub completed: u64,
    pub tool_calls: u64,
    /// All reported tokens, including retries and compactions.
    pub usage: UsageTotals,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SessionStats {
    pub session: SessionId,
    pub host: crate::identity::HostName,
    /// The first text the user sent the root agent.
    pub initial_prompt: Option<String>,
    pub started: DateTime<Utc>,
    /// The latest journal entry.
    pub finished: DateTime<Utc>,
    /// Sorted by path, root first.
    pub agents: Vec<AgentStats>,
    pub models: BTreeMap<ModelRef, ModelStats>,
    /// Keyed by tool name, summed over every agent.
    pub tools: BTreeMap<String, ToolStats>,
    pub totals: Totals,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct AgentStats {
    /// Unix-like, from agent names: `/` for the root, then `/foo`, `/foo/bar`. A
    /// later sibling with the same name is suffixed with its index: `/foo#2`.
    pub path: String,
    pub name: String,
    pub depth: usize,
    /// The last applied model.
    pub model: Option<ModelRef>,
    pub parent: Option<String>,
    pub owner_job: Option<JobId>,
    /// The agent's final completion, interruption, or failure, with its time. A later
    /// model request makes the agent running again, so a resumed child reports only
    /// its last one.
    pub outcome: AgentOutcome,
    pub started: DateTime<Utc>,
    /// Every usage report of the agent, including compaction requests.
    pub usage: UsageTotals,
    pub requests: RequestStats,
    pub compactions: CompactionStats,
    pub tools: BTreeMap<String, ToolStats>,
    /// Jobs this agent created, by role.
    pub jobs: JobCounts,
    pub children: u64,
}

/// Shutdown interrupts every agent, so an interruption counts only for an agent in
/// the middle of a turn; an idle root's shutdown completes it instead.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AgentOutcome {
    #[default]
    Running,
    Completed {
        at: DateTime<Utc>,
    },
    Interrupted {
        at: DateTime<Utc>,
    },
    Failed {
        at: DateTime<Utc>,
        failure: FailureReport,
    },
}

impl AgentOutcome {
    /// How an agent's work last `ended`, journaled at `millis`.
    pub fn of(ended: Outcome, millis: i64) -> Self {
        let at = time(millis);
        match ended {
            Outcome::Completed => Self::Completed { at },
            Outcome::Interrupted => Self::Interrupted { at },
            Outcome::Failed(failure) => Self::Failed {
                at,
                failure: failure.into(),
            },
        }
    }

    pub fn finished_at(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Running => None,
            Self::Completed { at } | Self::Interrupted { at } | Self::Failed { at, .. } => {
                Some(*at)
            }
        }
    }
}

/// Agent-purpose model requests. A request counts once, by its last outcome; one
/// still open at the end of the journal counts under none of the outcomes, and one
/// whose agent was interrupted while it was pending counts as interrupted.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestStats {
    pub requested: u64,
    pub completed: u64,
    pub failed: u64,
    pub interrupted: u64,
    /// Every attempt, so `attempts - requested` is the number of retries.
    pub attempts: u64,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompactionStats {
    pub requested: u64,
    pub completed: u64,
    pub failed: u64,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolStats {
    pub calls: u64,
    pub errors: u64,
    /// Calls the journal holds no result for.
    pub unanswered: u64,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct JobCounts {
    pub tools: u64,
    pub agents: u64,
    pub scripts: u64,
    pub questions: u64,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelStats {
    pub usage: UsageTotals,
    pub requests: RequestStats,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Totals {
    pub agents: u64,
    pub usage: UsageTotals,
    pub requests: RequestStats,
    pub compactions: CompactionStats,
    pub tool_calls: ToolStats,
    pub jobs: JobCounts,
}

impl RequestStats {
    /// Count one request by its last outcome, including all of its attempts.
    pub fn of(phase: PhaseKind, attempts: u64) -> Self {
        let mut counts = Self {
            requested: 1,
            attempts,
            ..Self::default()
        };
        match phase {
            PhaseKind::Requested | PhaseKind::Open | PhaseKind::Retrying => {}
            PhaseKind::Completed => counts.completed = 1,
            PhaseKind::Failed => counts.failed = 1,
            PhaseKind::Interrupted => counts.interrupted = 1,
        }
        counts
    }

    pub fn add(&mut self, other: Self) {
        self.requested += other.requested;
        self.completed += other.completed;
        self.failed += other.failed;
        self.interrupted += other.interrupted;
        self.attempts += other.attempts;
    }
}

impl CompactionStats {
    pub fn add(&mut self, other: Self) {
        self.requested += other.requested;
        self.completed += other.completed;
        self.failed += other.failed;
    }
}

impl ToolStats {
    pub fn add(&mut self, other: Self) {
        self.calls += other.calls;
        self.errors += other.errors;
        self.unanswered += other.unanswered;
    }
}

impl JobCounts {
    pub fn add(&mut self, other: Self) {
        self.tools += other.tools;
        self.agents += other.agents;
        self.scripts += other.scripts;
        self.questions += other.questions;
    }
}

pub fn time(millis: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(millis).unwrap_or_default()
}
