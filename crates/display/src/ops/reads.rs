//! What a viewer reads of its session beside observing it.
use crate::Direction;
use crate::config::mode::ModeName;
use crate::identity::AgentId;
use crate::job::output::{PageLimit, PageUnit};
use crate::job::{FieldFile, JobEnvelope, JobState, JobView, RunTiming};
use crate::session::requests::PhaseKind;
use crate::session::{
    AgentsPage, ConversationPage, EventRecord, JobEvent, Message, Page, RecordSeq, RequestRow,
    RequestSeq, SessionEvent, SortedPage, TranscriptPage, UserPart,
};
use crate::tool::policy::CapabilitySet;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use skyhook_base::enums::Kinds;
use skyhook_base::job::JobId;
use skyhook_tools::output::FieldPointer;
use std::cmp::Ordering;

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
    /// Transcript ordinals with only the content needed to present the conversation.
    Conversation(Page<u64>),
}

/// A row and the boundary it would leave on a sorted page. Live changes and
/// index scans use the same order, including the key that resolves ties.
pub trait SortedRow: Clone + PartialEq + 'static {
    type Key: Copy + std::hash::Hash + Eq;
    type Column: Copy + Eq + Send + Sync + 'static;
    type Cursor: Clone + 'static;
    const NUMBER: Self::Column;
    fn want(page: SortedPage<Self::Column, Self::Cursor>) -> Want;
    fn rows(loaded: Loaded) -> (Vec<Self>, Option<Self::Cursor>);
    fn key(&self) -> Self::Key;
    fn position(&self, column: Self::Column) -> Self::Cursor;
    fn compare(a: &Self::Cursor, b: &Self::Cursor, direction: Direction) -> Ordering;
}

/// Time is measured once for the whole order, including continuations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Kinds, Serialize, Deserialize)]
#[kinds(name = JobHeading)]
pub enum JobColumn {
    Number,
    Tool,
    State,
    Started,
    Took(i64),
}

impl JobHeading {
    pub fn at(self, now: i64) -> JobColumn {
        match self {
            Self::Number => JobColumn::Number,
            Self::Tool => JobColumn::Tool,
            Self::State => JobColumn::State,
            Self::Started => JobColumn::Started,
            Self::Took => JobColumn::Took(now),
        }
    }
}

/// A job's place in a list of its agent's jobs, as the index read it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobAt {
    pub value: JobValue,
    pub job: JobId,
}

/// In ascending order, unstarted jobs precede even zero-duration jobs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobValue {
    Number,
    Tool(String),
    State(JobState),
    Started(Option<i64>),
    Took { now: i64, millis: Option<i64> },
}

impl JobValue {
    pub fn column(&self) -> JobColumn {
        match self {
            Self::Number => JobColumn::Number,
            Self::Tool(_) => JobColumn::Tool,
            Self::State(_) => JobColumn::State,
            Self::Started(_) => JobColumn::Started,
            Self::Took { now, .. } => JobColumn::Took(*now),
        }
    }
}

impl SortedRow for JobEnvelope {
    type Key = JobId;
    type Column = JobColumn;
    type Cursor = JobAt;
    const NUMBER: JobColumn = JobColumn::Number;

    fn want(page: SortedPage<JobColumn, JobAt>) -> Want {
        Want::Roots(page)
    }

    fn rows(loaded: Loaded) -> (Vec<Self>, Option<JobAt>) {
        let Read::Roots(_, next) = loaded.read else {
            return (Vec::new(), None);
        };
        (loaded.jobs, next)
    }

    fn key(&self) -> JobId {
        self.id
    }

    fn position(&self, column: JobColumn) -> JobAt {
        let value = match column {
            JobColumn::Number => JobValue::Number,
            JobColumn::Tool => JobValue::Tool(self.spec.tool.clone()),
            JobColumn::State => JobValue::State(self.state),
            JobColumn::Started => JobValue::Started(match self.timing {
                RunTiming::Unstarted => None,
                RunTiming::Since(since) | RunTiming::Took { since, .. } => Some(since),
            }),
            JobColumn::Took(now) => JobValue::Took {
                now,
                millis: self.timing.duration(now),
            },
        };
        JobAt {
            job: self.id,
            value,
        }
    }

    fn compare(a: &JobAt, b: &JobAt, direction: Direction) -> Ordering {
        use JobValue::*;
        let order = match (&a.value, &b.value) {
            (Number, Number) => Ordering::Equal,
            (Tool(a), Tool(b)) => a.cmp(b),
            (State(a), State(b)) => a.as_str().cmp(b.as_str()),
            (Started(a), Started(b)) | (Took { millis: a, .. }, Took { millis: b, .. }) => a.cmp(b),
            _ => unreachable!("one column per order"),
        };
        direction.applied(order.then_with(|| a.job.cmp(&b.job)))
    }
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

impl SortedRow for RequestRow {
    type Key = RequestSeq;
    type Column = RequestColumn;
    type Cursor = RequestAt;
    const NUMBER: RequestColumn = RequestColumn::Number;

    fn want(page: SortedPage<RequestColumn, RequestAt>) -> Want {
        Want::Requests(page)
    }

    fn rows(loaded: Loaded) -> (Vec<Self>, Option<RequestAt>) {
        match loaded.read {
            Read::Requests(_, rows, next) => (rows, next),
            _ => (Vec::new(), None),
        }
    }

    fn key(&self) -> RequestSeq {
        self.0
    }

    fn position(&self, column: RequestColumn) -> RequestAt {
        let (request, row) = self;
        let value = match column {
            RequestColumn::Number => RequestValue::Number,
            RequestColumn::State => RequestValue::State(row.phase.kind()),
            RequestColumn::Attempts => RequestValue::Attempts(row.attempts),
            RequestColumn::Input => RequestValue::Input(row.usage.input_tokens.unwrap_or_default()),
            RequestColumn::Output => {
                RequestValue::Output(row.usage.output_tokens.unwrap_or_default())
            }
            RequestColumn::Took => RequestValue::Took(row.took_millis()),
        };
        RequestAt {
            request: *request,
            value,
        }
    }

    fn compare(a: &RequestAt, b: &RequestAt, direction: Direction) -> Ordering {
        use RequestValue::*;
        let order = match (&a.value, &b.value) {
            (Number, Number) => Ordering::Equal,
            (State(a), State(b)) => a.as_str().cmp(b.as_str()),
            (Attempts(a), Attempts(b)) | (Input(a), Input(b)) | (Output(a), Output(b)) => a.cmp(b),
            (Took(a), Took(b)) => a.cmp(b),
            _ => unreachable!("one column per order"),
        };
        direction.applied(order.then_with(|| a.request.cmp(&b.request)))
    }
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
    Conversation(Page<u64>, Box<ConversationPage>),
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
