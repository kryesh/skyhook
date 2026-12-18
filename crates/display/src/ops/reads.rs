//! What a viewer reads of its session beside observing it.
use crate::config::mode::ModeName;
use crate::identity::AgentId;
use crate::job::output::{PageLimit, PageUnit};
use crate::job::{FieldFile, JobEnvelope, JobState, JobView};
use crate::session::requests::PhaseKind;
use crate::session::{
    AgentsPage, EventRecord, JobEvent, Message, Page, RecordSeq, RequestRow, RequestSeq,
    SessionEvent, SortedPage, TranscriptPage, UserPart,
};
use crate::tool::policy::CapabilitySet;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use skyhook_base::enums::Kinds;
use skyhook_base::job::JobId;
use skyhook_tools::output::FieldPointer;

/// Every agent the session started, as a front end shows each, with the jobs that own
/// them.
#[derive(Serialize, Deserialize)]
pub struct Outline;

#[derive(Serialize, Deserialize)]
pub struct Outlined {
    pub agents: AgentsPage,
    pub owners: Vec<JobEnvelope>,
}

/// The jobs a viewer needs to refresh, without reading their transcript pages.
#[derive(Serialize, Deserialize)]
pub struct JobViews(pub Vec<JobId>);

/// Root jobs in source order, without fetching a page of each script's calls.
#[derive(Serialize, Deserialize)]
pub struct JobRows {
    pub agent: AgentId,
    pub sorted: SortedPage<JobColumn, JobAt>,
    pub count: usize,
}

/// What the child a job runs told its owner, in delivery order.
#[derive(Serialize, Deserialize)]
pub struct Replies(pub JobId);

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
    /// The agent's transcript from the entry `record` is: where a completed request's
    /// reply stands, say. A record that is no entry of the agent's reads from its first.
    TranscriptAt(RecordSeq),
    Requests(SortedPage<RequestColumn, RequestAt>),
    /// The agent's jobs that nest under no parent.
    Roots(SortedPage<JobColumn, JobAt>),
    /// Parents' children, each after its key, or its first.
    Children(Vec<(JobId, Option<JobId>)>),
}

/// A job's place in a list of its agent's jobs, as the index read it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobAt {
    pub value: JobValue,
    pub job: JobId,
}

/// A job's sort key in a [column](JobColumn). Missing times sort first ascending.
#[derive(Clone, Debug, PartialEq, Eq, Kinds, Serialize, Deserialize)]
#[kinds(name = JobColumn)]
pub enum JobValue {
    /// The job's id itself.
    Number,
    Tool(String),
    State(JobState),
    Started(Option<i64>),
    Took(Option<i64>),
}

impl From<Page<JobId>> for SortedPage<JobColumn, JobAt> {
    fn from(page: Page<JobId>) -> Self {
        page.ascending(JobColumn::Number, |job| JobAt {
            value: JobValue::Number,
            job,
        })
    }
}

/// A request's place in a list of its agent's requests, as the index read it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestAt {
    pub value: RequestValue,
    pub request: RequestSeq,
}

/// A request's sort key in a [column](RequestColumn). Unreported counts sort as zero,
/// unsettled requests before settled ones by time ascending.
#[derive(Clone, Debug, PartialEq, Eq, Kinds, Serialize, Deserialize)]
#[kinds(name = RequestColumn)]
pub enum RequestValue {
    /// The number follows the request's own order.
    Number,
    State(PhaseKind),
    Attempts(u64),
    Input(u64),
    Output(u64),
    Took(Option<i64>),
}

impl From<Page<RequestSeq>> for SortedPage<RequestColumn, RequestAt> {
    fn from(page: Page<RequestSeq>) -> Self {
        page.ascending(RequestColumn::Number, |request| RequestAt {
            value: RequestValue::Number,
            request,
        })
    }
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

/// What a load read of its own kind, each page's rows in its order.
#[derive(Serialize, Deserialize)]
pub enum Read {
    Transcript(Page<u64>, Box<TranscriptPage>),
    /// The page asked for by key, its rows and where to continue, if more follow.
    Requests(Page<RequestSeq>, Vec<RequestRow>, Option<RequestAt>),
    /// The roots are the jobs it read. The continuation is where the index placed the
    /// last one read, even when the job itself was read more recently.
    Roots(Page<JobId>, Option<JobAt>),
    Children,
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

/// The title the session list shows the session under.
#[derive(Serialize, Deserialize)]
pub struct Title;

/// How `job` ended, and why where its end says. The call answers once the job has
/// ended, at once where it already has, whether the session still holds the job or its
/// journal alone tells of it, and for a session its failed journal stopped, as its
/// reopen reads the job: what a front end that started the job learns its end from,
/// whatever it observed meanwhile. Only a connection that went leaves it unanswered.
#[derive(Serialize, Deserialize)]
pub struct Outcome {
    pub job: JobId,
}

/// A job's output as a host inspects it, with the files holding its fields: the whole
/// of it, or a page of one field selected as a model's read of it selects one. Reading
/// it claims nothing and consumes no notification.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Output {
    pub job: JobId,
    pub field: Option<FieldPointer>,
    /// The page's first line, element, member or match, from 1.
    pub start: Option<usize>,
    /// What `start` counts, as the page it continues counted it.
    pub unit: Option<PageUnit>,
    /// Bytes into the `start` line, where the page it continues cut it.
    pub offset: Option<usize>,
    /// Where in the field's bytes the page starts, as the page it continues said: what a
    /// page of a field its root keeps is then read from, its own bytes alone.
    pub byte: Option<u64>,
    pub limit: Option<PageLimit>,
    /// A regular expression the lines, elements or members it keeps match.
    pub pattern: Option<String>,
}

impl Output {
    /// The whole of `job`'s output.
    pub fn whole(job: JobId) -> Self {
        Self {
            job,
            field: None,
            start: None,
            unit: None,
            offset: None,
            byte: None,
            limit: None,
            pattern: None,
        }
    }
}

/// A job's output as [`Output`] read it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Inspected {
    pub view: JobView,
    /// The files holding the job's fields.
    pub files: Vec<FieldFile>,
    /// Where in the field's bytes the page that follows starts, where a page of a field
    /// its root keeps was read there: what the next page passes as [`Output::byte`].
    pub next_byte: Option<u64>,
}

/// What changed of a job's output a viewer follows, after what it first held. A
/// subscription to the whole of it is pushed the whole again as the job writes output
/// or moves; one to a page of a field, each page that follows the last it holds, from
/// where that page said the field goes on, until the job ends and the field with it.
#[derive(Serialize, Deserialize)]
pub enum OutputPush {
    /// What it holds now, in place of all it held: the whole as it stands, or, for one
    /// that lagged, the page it first asked for.
    Replaced(Inspected),
    /// The page that follows the last it holds.
    Followed(Inspected),
    /// The read of what follows the last it holds was refused, for good: the job has
    /// ended, or what follows is past what the session holds of a field kept on a target
    /// past its root ([`Unheld`](crate::Refusal::Unheld)). Nothing more is pushed.
    Ended(crate::Refusal),
}

/// The bytes of a blob the session's records reference, an attachment's or an image's,
/// checked against `blob`.
#[derive(Serialize, Deserialize)]
pub struct Blob {
    pub blob: skyhook_media::BlobRef,
}
