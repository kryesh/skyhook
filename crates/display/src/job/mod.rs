//! What a front end and a model read of a session's jobs.
use std::collections::HashSet;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::identity::AgentId;
use crate::session::MessageSeq;
use skyhook_base::enums::NamedEnum;
use skyhook_base::job::JobId;
use skyhook_media::ImageRef;
use skyhook_tools::diagnostic::Diagnostic;
use skyhook_tools::target::ExecutionLocation;

mod entry;
mod name;
pub mod output;
mod schema;
pub mod shown;
mod views;

pub use entry::{Invocation, RunTiming};
pub use name::{InvalidJobName, JobName, NAME_PATTERN};
pub use output::{
    CaptureDescriptor, Continuation, ElementPage, FieldFile, FilePlace, LinePage, Match, MatchPage,
    MemberPage, OutputPreview, OutputTruncation, PageUnit,
};
pub use views::{
    JOB_VIEW_SCHEMAS, JobEnvelope, JobListing, JobMetadata, JobOwner, JobStatus, JobView,
    JobViewSchemas, MoveTrigger, Notice, Presentation, Release, ViewKind, Waiting,
};

#[derive(Clone, Copy, Debug, JsonSchema, Serialize, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    #[schemars(skip)]
    Pending,
    Running,
    WaitingInput,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl JobState {
    /// Agent-facing projection; authorization remains a host concern.
    #[must_use]
    pub const fn presented(self) -> Self {
        match self {
            Self::Pending => Self::Queued,
            state => state,
        }
    }

    /// What a person reads of it.
    pub const fn word(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Pending => "Pending",
            Self::Running => "Running",
            Self::WaitingInput => "Waiting for input",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
            Self::Interrupted => "Interrupted",
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Interrupted
        )
    }
}

/// A live state a job is journaled entering; `Queued` is only ever created into.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum JobTransition {
    Pending,
    Running,
    WaitingInput,
}

/// How a job's invocation ended.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum JobEnd {
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

/// How a job ended, with the failure facts its end left, which every viewer renders
/// under its own capabilities.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ended {
    pub end: JobEnd,
    pub diagnostic: Option<Diagnostic>,
}

impl From<JobTransition> for JobState {
    fn from(transition: JobTransition) -> Self {
        match transition {
            JobTransition::Pending => Self::Pending,
            JobTransition::Running => Self::Running,
            JobTransition::WaitingInput => Self::WaitingInput,
        }
    }
}

impl From<JobEnd> for JobState {
    fn from(end: JobEnd) -> Self {
        match end {
            JobEnd::Completed => Self::Completed,
            JobEnd::Failed => Self::Failed,
            JobEnd::Cancelled => Self::Cancelled,
            JobEnd::Interrupted => Self::Interrupted,
        }
    }
}

/// A visible child reply identified by its source MessageCommitted sequence.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct AgentMessage {
    pub id: JobId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<JobName>,
    /// Delivery bookkeeping for the journal and the TUI, which the model is not
    /// [sent](Self::sent).
    pub message: MessageSeq,
    pub text: String,
}

/// A reply as its owner's model reads it: without the sequence it was committed at.
#[derive(Serialize)]
pub struct SentMessage<'a> {
    id: JobId,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a JobName>,
    text: &'a str,
}

impl AgentMessage {
    pub fn sent(&self) -> SentMessage<'_> {
        SentMessage {
            id: self.id,
            name: self.name.as_ref(),
            text: &self.text,
        }
    }
}

/// Semantic execution role, independent of extensible tool names.
#[derive(Clone, Copy, Debug, Default, JsonSchema, Serialize, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum JobRole {
    #[default]
    Tool,
    Agent,
    Script,
    Question,
    /// A `wait`: the agent pauses for events rather than doing work.
    Wait,
}

/// What a job is created with; its owner and when are its record's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSpec {
    pub parent: Option<JobId>,
    pub origin: Option<crate::session::ModelCallOrigin>,
    pub tool: String,
    pub role: JobRole,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<JobName>,
    pub arguments: Value,
    #[serde(default, with = "schema")]
    pub output_schema: Option<Arc<Value>>,
    pub accepts_input: bool,
    /// Launched in the background, which is not whether it still is.
    pub background: bool,
    pub location: ExecutionLocation,
}

/// How a job shows `depth` levels under the job it shows under, the job a run of nested
/// jobs starts from being at 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nested {
    /// The levels it is indented by.
    pub indent: usize,
    /// Whether the jobs its script issued show under it.
    pub children: bool,
}

/// The most levels a nested job is indented by.
const INDENTED: usize = 8;

impl Nested {
    pub fn at(depth: usize) -> Self {
        Self {
            indent: depth.min(INDENTED),
            children: depth < 2 * INDENTED,
        }
    }
}

impl JobSpec {
    /// Whether it shows under its parent, as one its owner's script issued: a job a
    /// model call launched names the calling agent's own job as its parent, so it is a
    /// root of the calling agent's view, as is one without a parent.
    pub fn nests(&self) -> bool {
        self.parent.is_some() && self.origin.is_none()
    }

    /// Whether its owner's script issued it and that script has ended, given
    /// whether the job it runs under still runs: nothing waits on it then, so it
    /// reports to nobody until its owner sends it input, and no continue
    /// restarts it.
    pub fn orphaned(&self, under_running: bool) -> bool {
        self.nests() && !under_running
    }
}

/// What a continue takes on of `jobs`, each given parent before child as its id,
/// spec, state and whether a continue may take it on: one failed or interrupted
/// that something can restart, or one running whose first invocation an
/// interrupt stopped before it began. What an agent launched itself is taken on;
/// what a script issued only while that script runs and, ended, only if
/// interrupted, as the script reads any other end at once. Nothing is taken on
/// beneath what a script issued that the continue leaves ended, nor beneath one
/// whose script has ended.
pub fn continued<'a>(
    jobs: impl IntoIterator<Item = (JobId, &'a JobSpec, JobState, bool)>,
) -> impl Iterator<Item = JobId> {
    let (mut running, mut cut) = (HashSet::new(), HashSet::new());
    jobs.into_iter()
        .filter_map(move |(id, spec, state, takeable)| {
            let under = |jobs: &HashSet<JobId>| spec.parent.is_some_and(|job| jobs.contains(&job));
            let (cut_off, ended, issued) = (under(&cut), state.is_terminal(), spec.nests());
            let read = issued && ended && state != JobState::Interrupted;
            let taken = takeable && !cut_off && !read && !spec.orphaned(under(&running));
            if !ended {
                running.insert(id);
            }
            let orphaned = spec.orphaned(under(&running));
            if cut_off || (issued && !taken && (ended || orphaned)) {
                cut.insert(id);
            }
            taken.then_some(id)
        })
}

/// What a finished job's row shows of its result, where its tool's hints name a
/// field of the result that says how it went.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    /// How the process a command ran ended.
    Exit(skyhook_base::process::ExitStatus),
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use skyhook_base::process::ExitStatus::{Exited, Terminated};
        match self {
            Self::Exit(Exited(code)) => write!(f, "Exit {code}"),
            Self::Exit(Terminated(signal)) => write!(f, "Signal {signal}"),
        }
    }
}

/// A child agent's durable progress: committed turns and jobs it created.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct AgentProgress {
    pub turns: u64,
    pub tool_calls: u64,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A tool job of `tool` at the root, with no arguments.
    pub(crate) fn spec(tool: impl Into<String>) -> JobSpec {
        JobSpec {
            origin: None,
            output_schema: None,
            parent: None,
            tool: tool.into(),
            role: JobRole::Tool,
            name: None,
            arguments: Value::Object(serde_json::Map::new()),
            accepts_input: false,
            background: false,
            location: ExecutionLocation::root(".".into()),
        }
    }

    /// A nested job indents a level per depth up to eight, and the jobs its script issued
    /// show under it down to sixteen levels, none below.
    #[test]
    fn nested_jobs_indent_to_eight_levels_and_show_to_sixteen() {
        let at = |depth| {
            let Nested { indent, children } = Nested::at(depth);
            (indent, children)
        };
        let shown: Vec<_> = [0, 1, 8, 9, 15, 16].into_iter().map(at).collect();
        let expected = [
            (0, true),
            (1, true),
            (8, true),
            (8, true),
            (8, true),
            (8, false),
        ];
        assert_eq!(shown, expected);
    }

    /// A continue restarts what an agent launched whatever its parent's end; of
    /// what a script issued, only an interruption while the script runs. Beneath
    /// what a script issued that it leaves ended, or that runs on after its script
    /// ended, it restarts nothing; beneath one its running script waits on, as it
    /// would anywhere.
    #[test]
    fn a_continue_restarts_nothing_beneath_a_script_job_it_leaves_ended() {
        use JobState::{Completed, Failed, Interrupted, Running};
        let id = |job: u64| JobId::new(job).unwrap();
        let origin = crate::session::ModelCallOrigin {
            message: 1.into(),
            call_id: "call".into(),
        };
        let called = |parent: Option<u64>| JobSpec {
            parent: parent.map(id),
            origin: Some(origin.clone()),
            ..spec("agent")
        };
        let issued = |parent: u64| JobSpec {
            parent: Some(id(parent)),
            ..spec("agent")
        };
        let script = spec("script");
        let jobs = [
            (script.clone(), Running, false),
            (issued(1), Interrupted, true),
            (issued(1), Failed, true),
            (called(Some(2)), Interrupted, true),
            (script, Completed, false),
            (issued(5), Interrupted, true),
            (called(Some(6)), Interrupted, true),
            (called(None), Failed, true),
            (called(Some(8)), Interrupted, true),
            (called(None), Running, false),
            (called(Some(10)), Interrupted, true),
            (called(None), Completed, false),
            (called(Some(12)), Failed, true),
            (issued(1), Completed, false),
            (called(Some(14)), Failed, true),
            (issued(1), Running, false),
            (called(Some(16)), Failed, true),
            (issued(5), Running, false),
            (called(Some(18)), Interrupted, true),
        ];
        let jobs = (jobs.iter().zip(1..))
            .map(|((spec, state, retryable), job)| (id(job), spec, *state, *retryable));
        let restarted: Vec<_> = continued(jobs).map(JobId::get).collect();
        assert_eq!(restarted, [2, 4, 8, 9, 11, 13, 17]);
    }
}
