//! What a viewer reads of its session beside observing it.
use crate::Operation;
use crate::config::mode::ModeName;
use crate::identity::AgentId;
use crate::job::{Ended, FieldFile, JobEnvelope, JobView};
use crate::session::{
    AgentsPage, EventRecord, JobEvent, Message, Page, RequestRecord, RequestSeq, SessionEvent,
    SessionTitle, TranscriptPage, UserPart,
};
use crate::tool::policy::CapabilitySet;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use skyhook_worker::job::JobId;

/// Every agent the session started, as a front end shows each, with the jobs that own
/// them.
#[derive(Serialize, Deserialize)]
pub struct Outline;

#[derive(Serialize, Deserialize)]
pub struct Outlined {
    pub agents: AgentsPage,
    pub owners: Vec<JobEnvelope>,
}

impl Operation for Outline {
    type Reply = Outlined;
}

/// A page of `agent`'s history with what showing it reads: the jobs it names and the
/// first children of each script among them, and theirs. A transcript page holds `page`
/// records at most; a page of requests or jobs, `list`.
#[derive(Serialize, Deserialize)]
pub struct Load {
    pub agent: AgentId,
    pub want: Want,
    pub page: usize,
    pub list: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Want {
    Transcript(Page<u64>),
    Requests(Page<RequestSeq>),
    /// The agent's jobs that nest under no parent.
    Roots(Page<JobId>),
    /// Parents' children, each after its key, or its first.
    Children(Vec<(JobId, Option<JobId>)>),
}

/// A page of a parent's children, read after `after`, and whether more follow.
#[derive(Serialize, Deserialize)]
pub struct ChildPage {
    pub parent: JobId,
    pub after: Option<JobId>,
    pub jobs: Vec<JobEnvelope>,
    pub more: bool,
}

/// What a load read: its own part, the jobs it shows, and the first children of each
/// script among them.
#[derive(Serialize, Deserialize)]
pub struct Loaded {
    pub read: Read,
    pub jobs: Vec<JobEnvelope>,
    pub children: Vec<ChildPage>,
}

/// What a load read of its own kind.
#[derive(Serialize, Deserialize)]
pub enum Read {
    Transcript(Page<u64>, Box<TranscriptPage>),
    Requests(Page<RequestSeq>, Vec<(RequestSeq, RequestRecord)>),
    /// The roots are the jobs it read.
    Roots(Page<JobId>),
    Children,
}

impl Operation for Load {
    type Reply = Loaded;
}

/// The jobs `record` shows: one it creates, and those its notifications name.
pub fn shown(record: &EventRecord) -> Vec<JobId> {
    match &record.event {
        SessionEvent::JobCreated { job, .. } => vec![*job],
        SessionEvent::MessageCommitted {
            message: Message::User(parts),
        } => {
            let events = parts.iter().flat_map(|part| match part {
                UserPart::JobEvents { events } => events.as_slice(),
                _ => &[],
            });
            events.filter_map(JobEvent::job).collect()
        }
        _ => Vec::new(),
    }
}

/// What `agent` holds, as the session holds it now. The answer stands until the agent
/// starts or changes mode.
#[derive(Serialize, Deserialize)]
pub struct Grants {
    pub agent: AgentId,
}

#[derive(Serialize, Deserialize)]
pub struct AgentGrants {
    /// What it holds now: its journaled capabilities, narrowed by the session's ceiling
    /// and depth limit. None for an agent the session did not start.
    pub running: Option<CapabilitySet>,
    /// For the root, what each mode the catalog offers would grant it, where sending
    /// its next message in that mode changes what it runs: another mode, a configured
    /// redefinition of its own, or different grants.
    pub sent: IndexMap<ModeName, CapabilitySet>,
}

impl Operation for Grants {
    type Reply = AgentGrants;
}

/// The title the session list shows the session under.
#[derive(Serialize, Deserialize)]
pub struct Title;

impl Operation for Title {
    type Reply = Option<SessionTitle>;
}

/// How `job` ended, and why where its end says. The call answers once the job has
/// ended, at once where it already has, whether the session still holds the job or its
/// journal alone tells of it, and for a session its failed journal stopped, as its
/// reopen reads the job: what a front end that started the job learns its end from,
/// whatever it observed meanwhile. Only a connection that went leaves it unanswered.
#[derive(Serialize, Deserialize)]
pub struct Outcome {
    pub job: JobId,
}

impl Operation for Outcome {
    type Reply = Ended;
}

/// A job's output as a host inspects it, with the files holding its fields. Reading it
/// claims nothing and consumes no notification.
#[derive(Serialize, Deserialize)]
pub struct Output {
    pub job: JobId,
}

impl Operation for Output {
    type Reply = (JobView, Vec<FieldFile>);
}
