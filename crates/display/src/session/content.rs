//! The durable conversation: what the session journals and projects. Providers
//! see it as context entries: runtime state as state, job events as runtime text,
//! so the renderers here are part of the session format.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::identity::AgentId;
use crate::job::JobName;
use crate::{
    job::{AgentMessage, AgentProgress, JobState, JobView, SentMessage},
    provider::protocol::{self, AssistantItem, Entry, StateLifetime, ToolResult},
    session::TodoItem,
};
use skyhook_base::enums::{Kinds, NamedEnum};
use skyhook_base::job::JobId;
use skyhook_config::target::TargetRef;
use skyhook_media::AttachmentRef;
use skyhook_tools::target::ExecutionLocation;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Kinds)]
#[serde(tag = "role", content = "content", rename_all = "snake_case")]
#[kinds(name = MessageRole)]
pub enum Message {
    User(Vec<UserPart>),
    Assistant(Vec<AssistantItem>),
    Tool(ToolResult),
    /// The agent's state at a request: the harness speaking, never conversation.
    State(RuntimeState),
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Kinds)]
#[serde(tag = "type", rename_all = "snake_case")]
#[kinds(name = UserPartKind)]
pub enum UserPart {
    Text {
        text: String,
    },
    Attachment {
        attachment: AttachmentRef,
    },
    /// Child replies and job views delivered since the last request.
    JobEvents {
        events: Vec<JobEvent>,
    },
    ParentInput {
        text: String,
    },
    Compaction {
        text: String,
    },
}

impl Message {
    /// An assistant message with neither nonblank text nor a tool call. Reasoning
    /// accompanies an action but is never one, so such a turn is refused before it
    /// is committed: a committed one would make every later request unencodable.
    pub fn is_content_free(&self) -> bool {
        match self {
            Self::Assistant(items) => items.iter().all(AssistantItem::is_content_free),
            Self::User(_) | Self::Tool(_) | Self::State(_) => false,
        }
    }

    /// An assistant message that makes no call, which answers its turn.
    pub fn answers(&self) -> bool {
        match self {
            Self::Assistant(items) => !items.iter().any(|item| item.call().is_some()),
            Self::User(_) | Self::Tool(_) | Self::State(_) => false,
        }
    }

    /// How far the host event it delivers went, if it delivers one.
    pub fn host_cursor(&self) -> Option<HostCursor> {
        let Self::User(parts) = self else {
            return None;
        };
        (parts.iter())
            .flat_map(|part| match part {
                UserPart::JobEvents { events } => events.as_slice(),
                _ => &[],
            })
            .find_map(|event| match event {
                JobEvent::Host(host) => Some(host.through),
                _ => None,
            })
    }

    /// Whether it tells of paths a person changed.
    pub fn tells_edits(&self) -> bool {
        let Self::User(parts) = self else {
            return false;
        };
        (parts.iter())
            .flat_map(|part| match part {
                UserPart::JobEvents { events } => events.as_slice(),
                _ => &[],
            })
            .any(|event| matches!(event, JobEvent::Edited { .. }))
    }

    /// Drop replay bound to the conversation that produced it, keeping display text. Changing
    /// that conversation, as compaction or a mode switch does, invalidates such replay; other
    /// replay is kept.
    #[must_use]
    pub fn without_bound_reasoning(mut self) -> Self {
        self.unbind();
        self
    }

    pub fn unbind(&mut self) {
        if let Self::Assistant(items) = self {
            items.iter_mut().for_each(AssistantItem::unbind);
        }
    }

    /// The context entry the message projects: its state with `lifetime`, or
    /// conversation, job events as runtime text and parent input and compaction
    /// summaries as user text.
    #[must_use]
    pub fn entry(&self, lifetime: StateLifetime) -> Entry {
        Entry::Message(match self {
            Self::User(parts) => {
                protocol::Message::User(parts.iter().map(UserPart::content).collect())
            }
            Self::Assistant(items) => protocol::Message::Assistant(items.clone()),
            Self::Tool(result) => protocol::Message::Tool(vec![result.clone()]),
            Self::State(state) => {
                let text = state.to_string();
                return Entry::State(protocol::State { text, lifetime });
            }
        })
    }
}

/// Who sent text to the agent whose transcript is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, NamedEnum)]
pub enum Sender {
    You,
    Parent,
}

/// A user message part as it appears in the recipient's transcript.
pub enum UserBlock<'a> {
    Input(Sender, &'a str),
    Attachment(&'a AttachmentRef),
    JobEvents(&'a [JobEvent]),
    Compaction(&'a str),
}

impl UserPart {
    /// A child's launch prompt is ordinary text. Only follow-ups are marked as
    /// parent input.
    pub fn block(&self, recipient: &AgentId) -> UserBlock<'_> {
        match self {
            Self::Text { text } if recipient.path().is_empty() => {
                UserBlock::Input(Sender::You, text)
            }
            Self::Text { text } | Self::ParentInput { text } => {
                UserBlock::Input(Sender::Parent, text)
            }
            Self::Attachment { attachment } => UserBlock::Attachment(attachment),
            Self::JobEvents { events } => UserBlock::JobEvents(events),
            Self::Compaction { text } => UserBlock::Compaction(text),
        }
    }

    pub fn is_image(&self) -> bool {
        matches!(
            self,
            Self::Attachment {
                attachment: AttachmentRef::Image(_)
            }
        )
    }

    fn content(&self) -> protocol::UserContent {
        match self {
            Self::Attachment { attachment } => protocol::UserContent::Attachment {
                attachment: attachment.clone(),
            },
            Self::Text { text } | Self::ParentInput { text } | Self::Compaction { text } => {
                protocol::UserContent::Text { text: text.clone() }
            }
            Self::JobEvents { events } => protocol::UserContent::Runtime {
                text: job_events_text(events),
            },
        }
    }
}

/// The agent's current state at a request.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct RuntimeState {
    /// When the request was made; the state shows it in UTC, to the second.
    pub time: chrono::DateTime<chrono::Utc>,
    pub jobs: Vec<StateJob>,
    /// The entire list in the order used for positional status updates.
    pub todos: Vec<TodoItem>,
    /// The agent's own location; a job shows a target or workspace only where it differs.
    pub location: ExecutionLocation,
    /// The host's section, rendered by the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<skyhook_base::newtype::Prose>,
}

impl RuntimeState {
    /// Whether `other` holds what this does, whenever each was taken.
    pub fn same_as(&self, other: &Self) -> bool {
        let Self {
            time: _,
            jobs,
            todos,
            location,
            host,
        } = self;
        *jobs == other.jobs
            && *todos == other.todos
            && *location == other.location
            && *host == other.host
    }
}

/// A live job in the state, with the active agent jobs it owns beneath it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct StateJob {
    pub job: JobId,
    pub kind: StateJobKind,
    pub name: Option<JobName>,
    pub state: JobState,
    /// None when the agent may not see targets.
    pub target: Option<TargetRef>,
    pub workspace: skyhook_base::path::TargetPath,
    pub age_seconds: u64,
    pub children: Vec<StateJob>,
}

/// What a live job runs: a child agent, which reports its progress, or a tool.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StateJobKind {
    Agent { progress: AgentProgress },
    Tool { tool: String },
}

impl StateJobKind {
    pub fn tool(&self) -> &str {
        match self {
            Self::Agent { .. } => crate::tool::names::AGENT,
            Self::Tool { tool } => tool,
        }
    }
}

/// One entry of a job-events notification: a child's reply, a job's presented view, what
/// the host had for the agent as its request was made, or the paths a person viewing the
/// session changed since the agent was last told.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Kinds)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[kinds(name = JobEventKind)]
pub enum JobEvent {
    Message(AgentMessage),
    Job(Box<JobView>),
    Host(HostEvent),
    /// Each affected path once, in path order, including both paths of a rename.
    Edited {
        paths: Vec<skyhook_base::path::TargetPath>,
    },
}

/// The job as identified in a delivered event, even if it has since resumed.
pub struct EventSource<'a> {
    pub tool: &'a str,
    pub id: Option<JobId>,
    pub name: Option<&'a JobName>,
}

impl JobEvent {
    /// The job it reports on.
    pub fn job(&self) -> Option<JobId> {
        self.source()?.id
    }

    pub fn source(&self) -> Option<EventSource<'_>> {
        match self {
            Self::Message(message) => Some(EventSource {
                tool: crate::tool::names::AGENT,
                id: Some(message.id),
                name: message.name.as_ref(),
            }),
            Self::Job(view) => Some(EventSource {
                tool: view.tool().unwrap_or("job"),
                id: view.id,
                name: view.meta.as_ref().and_then(|meta| meta.name.as_ref()),
            }),
            Self::Host(_) | Self::Edited { .. } => None,
        }
    }

    /// What happened at delivery, not what the job is doing now.
    pub fn description(&self) -> String {
        match self {
            Self::Message(message) => format!("Message #{}", message.message),
            Self::Job(view) => {
                let state = match view.state() {
                    JobState::WaitingInput => "Input requested",
                    state => state.word(),
                };
                if view
                    .presentation
                    .as_ref()
                    .is_some_and(|shown| !shown.truncated().is_empty())
                {
                    format!("{state} · Partial result")
                } else {
                    state.to_owned()
                }
            }
            Self::Host(_) => "Host event".to_owned(),
            Self::Edited { paths } => match paths.len() {
                1 => "Changed 1 path".to_owned(),
                count => format!("Changed {count} paths"),
            },
        }
    }
}

/// What the model reads with the paths a person changed.
const EDITED: &str = "A person changed these files or directories. Check their current state \
                      before relying on what you read earlier.";

/// A position in a host's own ordered log, opaque to the harness: a non-negative integer, which
/// the journal stores as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(try_from = "i64", into = "i64")]
pub struct HostCursor(i64);

impl HostCursor {
    pub const fn get(self) -> i64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("host cursor {0} is negative")]
pub struct NegativeCursor(pub i64);

impl TryFrom<i64> for HostCursor {
    type Error = NegativeCursor;

    fn try_from(position: i64) -> Result<Self, NegativeCursor> {
        match position {
            0.. => Ok(Self(position)),
            _ => Err(NegativeCursor(position)),
        }
    }
}

impl From<HostCursor> for i64 {
    fn from(cursor: HostCursor) -> Self {
        cursor.0
    }
}

/// What a host's log held for an agent through `through`, as the document the model reads.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct HostEvent {
    pub through: HostCursor,
    pub view: HostView,
}

/// A host event's document: an object sent beside `"kind": "host"`, so it names no `kind` of
/// its own.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(try_from = "serde_json::Map<String, serde_json::Value>")]
pub struct HostView(serde_json::Map<String, serde_json::Value>);

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a host event's view names a `kind` of its own")]
pub struct ViewNamesKind;

impl TryFrom<serde_json::Map<String, serde_json::Value>> for HostView {
    type Error = ViewNamesKind;

    fn try_from(view: serde_json::Map<String, serde_json::Value>) -> Result<Self, ViewNamesKind> {
        match view.contains_key("kind") {
            true => Err(ViewNamesKind),
            false => Ok(Self(view)),
        }
    }
}

impl HostView {
    pub fn fields(&self) -> &serde_json::Map<String, serde_json::Value> {
        &self.0
    }
}

/// An event as the model reads it: a reply without the sequence that delivers it, a
/// host event as its view alone.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Sent<'a> {
    Message(SentMessage<'a>),
    Job(&'a JobView),
    Host(&'a HostView),
    Edited {
        text: &'static str,
        paths: &'a [skyhook_base::path::TargetPath],
    },
}

impl<'a> From<&'a JobEvent> for Sent<'a> {
    fn from(event: &'a JobEvent) -> Self {
        match event {
            JobEvent::Message(message) => Self::Message(message.sent()),
            JobEvent::Job(view) => Self::Job(view),
            JobEvent::Host(host) => Self::Host(&host.view),
            JobEvent::Edited { paths } => Self::Edited {
                text: EDITED,
                paths,
            },
        }
    }
}

/// A tag the model reads a runtime section in, each body on lines of its own.
pub struct Tag(&'static str);

pub const STATE: Tag = Tag("state");
pub const JOB_EVENTS: Tag = Tag("job_events");
pub const PENDING_RESPONSE: Tag = Tag("pending_response");

impl Tag {
    pub fn open(&self) -> String {
        format!("<{}>", self.0)
    }

    pub fn close(&self) -> String {
        format!("</{}>", self.0)
    }

    pub fn wrap(&self, body: &str) -> String {
        format!("{}\n{body}\n{}", self.open(), self.close())
    }
}

/// The text a job-events notification sends the model.
fn job_events_text(events: &[JobEvent]) -> String {
    let sent: Vec<_> = events.iter().map(Sent::from).collect();
    JOB_EVENTS.wrap(&serde_json::to_string(&sent).expect("job events serialize"))
}

/// The line that begins the state's job table.
const JOB_COLUMNS: &str = "job parent tool name state age_s turns tool_calls";

/// This presentation is independent of the JSON used by tools and the journal.
impl fmt::Display for RuntimeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let time = (self.time).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        write!(f, "{}\ntime:{time}\n", STATE.open())?;
        let mut previous = None;
        for item in &self.todos {
            if previous != Some(item.status) {
                writeln!(f, "{}:", item.status)?;
                previous = Some(item.status);
            }
            writeln!(f, "  {}", line(item.text.as_str()))?;
        }
        if !self.jobs.is_empty() {
            writeln!(f, "{JOB_COLUMNS}")?;
            render_jobs(f, &self.jobs, None, &self.location)?;
        }
        if let Some(host) = &self.host {
            writeln!(f, "host:\n{}", host.as_str())?;
        }
        f.write_str(&STATE.close())
    }
}

fn render_jobs(
    f: &mut fmt::Formatter<'_>,
    jobs: &[StateJob],
    parent: Option<JobId>,
    location: &ExecutionLocation,
) -> fmt::Result {
    for job in jobs {
        write!(
            f,
            "{} {} {} {} {} {}",
            job.job,
            parent.map_or_else(|| "-".to_owned(), |id| id.to_string()),
            cell(job.kind.tool()),
            job.name.as_ref().map_or("-", JobName::as_str),
            job.state,
            job.age_seconds,
        )?;
        match &job.kind {
            StateJobKind::Agent { progress } => {
                write!(f, " {} {}", progress.turns, progress.tool_calls)?;
            }
            StateJobKind::Tool { .. } => f.write_str(" - -")?,
        }
        // Every row compares against the snapshot context, never its parent row.
        if let Some(target) = &job.target
            && target != &location.target
        {
            write!(f, " target={}", quoted(target.as_str()))?;
        }
        if job.workspace != location.workspace {
            write!(f, " workspace={}", quoted(job.workspace.as_str()))?;
        }
        f.write_str("\n")?;
        render_jobs(f, &job.children, Some(job.job), location)?;
    }
    Ok(())
}

fn quoted(value: &str) -> String {
    serde_json::to_string(value).expect("strings are serializable")
}

/// `value` as it is where `bare` holds, so nothing reads it as anything else, and
/// quoted otherwise.
fn shown(value: &str, bare: bool) -> String {
    if bare {
        value.to_owned()
    } else {
        quoted(value)
    }
}

/// Keep common tool/job names bare, but escape anything that could alter a row.
pub fn cell(value: &str) -> String {
    let bare = value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"_-./".contains(&byte));
    shown(value, !value.is_empty() && value != "-" && bare)
}

/// A path ending its line, bare unless a line break, a quote, or a space at either end
/// would hide where it ends; backslashes stay as they are.
pub fn path_cell(value: &str) -> String {
    shown(
        value,
        !value.contains(['\n', '\r', '"']) && value.trim() == value,
    )
}

/// Keep a line's text bare, but escape text that could end the line or the block, read
/// as a heading, the job table's columns or a quoted value, or hide its edges.
fn line(value: &str) -> String {
    let bare = !value.is_empty()
        && value.trim() == value
        && !value.starts_with('"')
        && !value.ends_with(':')
        && value != JOB_COLUMNS
        && !value.contains(&STATE.close())
        && !value.chars().any(char::is_control);
    shown(value, bare)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::SessionId;
    use crate::session::TodoStatus;

    #[test]
    fn a_prompt_is_from_you_at_root_and_from_the_parent_in_a_child() {
        let root = AgentId::root(SessionId::from_bytes([7; 16]));
        let child = root.child(1).child(2);
        let prompt = UserPart::Text { text: "go".into() };
        let later = UserPart::ParentInput {
            text: "more".into(),
        };
        assert!(matches!(
            prompt.block(&root),
            UserBlock::Input(Sender::You, "go")
        ));
        assert!(matches!(
            prompt.block(&child),
            UserBlock::Input(Sender::Parent, "go")
        ));
        assert!(matches!(
            later.block(&child),
            UserBlock::Input(Sender::Parent, "more")
        ));
    }

    /// A host event's view naming its own `kind` is refused where it is built and where the
    /// journal reads it back.
    #[test]
    fn a_host_view_names_no_kind() {
        let named = serde_json::json!({"kind": "notice", "changes": []});
        let serde_json::Value::Object(map) = named.clone() else {
            panic!("an object")
        };
        assert_eq!(HostView::try_from(map), Err(ViewNamesKind));
        assert!(serde_json::from_value::<HostView>(named).is_err());
    }

    /// A reply crosses to a viewer with the sequence it was committed at, which the model
    /// is not sent.
    #[test]
    fn a_reply_crosses_with_its_source_which_the_model_is_not_sent() {
        let events = vec![JobEvent::Message(AgentMessage {
            id: JobId::new(3).unwrap(),
            name: Some("worker".parse().unwrap()),
            message: 9.into(),
            text: "done".into(),
        })];
        let crossed = crate::codec::encode(&events).unwrap();
        let crossed: Vec<JobEvent> = crate::codec::decode(&crossed).unwrap();
        assert_eq!(crossed, events);
        let sent = r#"[{"kind":"message","id":3,"name":"worker","text":"done"}]"#;
        assert_eq!(job_events_text(&events), JOB_EVENTS.wrap(sent));
    }

    #[test]
    fn changed_paths_tell_the_model_to_check_their_current_state() {
        let paths = vec!["/work/a.rs".into(), "/work/folder".into()];
        let sent = r#"[{"kind":"edited","text":"A person changed these files or directories. Check their current state before relying on what you read earlier.","paths":["/work/a.rs","/work/folder"]}]"#;
        let events = [JobEvent::Edited { paths }];
        assert_eq!(job_events_text(&events), JOB_EVENTS.wrap(sent));
        assert_eq!(events[0].description(), "Changed 2 paths");
    }

    #[test]
    fn job_events_describe_the_recorded_question_and_partial_result() {
        let event = |value| serde_json::from_value::<JobEvent>(value).unwrap();
        let question = event(serde_json::json!({
            "kind": "job", "id": 7, "state": "waiting_input",
            "meta": {"tool": "agent", "name": "review"}
        }));
        let source = question.source().unwrap();
        assert_eq!(source.tool, "agent");
        assert_eq!(source.name.unwrap().as_str(), "review");
        assert_eq!(question.description(), "Input requested");
        let partial = event(serde_json::json!({
            "kind": "job", "id": 8, "result": {"stdout": "first"},
            "presentation": {"truncated": [{
                "field": "/result/stdout", "total_lines": 7, "next_start": 2
            }]}
        }));
        assert_eq!(partial.description(), "Completed · Partial result");
    }

    fn location() -> ExecutionLocation {
        ExecutionLocation::root("/project".into())
    }

    fn state(jobs: Vec<StateJob>, todos: Vec<TodoItem>, location: ExecutionLocation) -> String {
        RuntimeState {
            time: "2026-09-10T02:00:00.750Z".parse().unwrap(),
            jobs,
            todos,
            location,
            host: None,
        }
        .to_string()
    }

    fn job(id: u64, tool: &str, workspace: &str) -> StateJob {
        StateJob {
            job: JobId::new(id).unwrap(),
            kind: if tool == crate::tool::names::AGENT {
                StateJobKind::Agent {
                    progress: AgentProgress::default(),
                }
            } else {
                StateJobKind::Tool {
                    tool: tool.to_owned(),
                }
            },
            name: None,
            state: JobState::Running,
            target: Some(TargetRef::Root),
            workspace: workspace.into(),
            age_seconds: 12,
            children: Vec::new(),
        }
    }

    #[test]
    fn todos_group_only_consecutive_statuses_and_escape_text() {
        assert_eq!(
            state(vec![], vec![], location()),
            "<state>\ntime:2026-09-10T02:00:00Z\n</state>"
        );
        let todos = [
            (TodoStatus::InProgress, "Design"),
            (TodoStatus::InProgress, "Run the test suite"),
            (TodoStatus::Pending, "Implement"),
            (TodoStatus::Pending, "Test\n\"quoted\" \\ Unicode: λ"),
            (TodoStatus::InProgress, "Inspect"),
            // Text that reads as a heading is quoted, as is text that breaks a line.
            (TodoStatus::Pending, "pending:"),
            (TodoStatus::Pending, JOB_COLUMNS),
        ]
        .map(|(status, text)| TodoItem {
            status,
            text: text.parse().unwrap(),
        });
        assert_eq!(
            state(vec![], todos.to_vec(), location()),
            concat!(
                "<state>\ntime:2026-09-10T02:00:00Z\n",
                "in_progress:\n  Design\n  Run the test suite\n",
                "pending:\n  Implement\n  \"Test\\n\\\"quoted\\\" \\\\ Unicode: λ\"\n",
                "in_progress:\n  Inspect\npending:\n  \"pending:\"\n",
                "  \"job parent tool name state age_s turns tool_calls\"\n",
                "</state>"
            )
        );
        // Todos come before the job table.
        let both = state(
            vec![job(3, "exec", "/project")],
            todos[..1].to_vec(),
            location(),
        );
        assert_eq!(
            both,
            format!(
                "<state>\ntime:2026-09-10T02:00:00Z\nin_progress:\n  Design\n\
                 {JOB_COLUMNS}\n3 - exec - running 12 - -\n</state>"
            )
        );
    }

    #[test]
    fn job_rows_keep_snapshot_locations_exact_counters_and_row_structure() {
        // Nested jobs use their own snapshot location, not the parent's.
        let mut parent = job(7, "agent", "/other");
        parent.name = Some("runtime-review".parse().unwrap());
        parent.target = Some("remote".parse().unwrap());
        parent.kind = StateJobKind::Agent {
            progress: AgentProgress {
                turns: 3,
                tool_calls: 8,
            },
        };
        let mut child = job(9, "agent", "/project");
        child.state = JobState::WaitingInput;
        let mut grandchild = job(12, "agent", "/other");
        grandchild.target = Some("remote".parse().unwrap());
        child.children.push(grandchild);
        parent.children.push(child);
        // Target and workspace overrides are independent; hidden targets stay hidden.
        let mut target_only = job(1, "agent", "/project");
        target_only.target = Some("remote".parse().unwrap());
        let mut hidden_target = job(3, "exec", "/project");
        hidden_target.target = None;
        // A remote snapshot uses its own context as the default.
        let mut same = job(1, "agent", "/remote-project");
        same.target = Some("remote".parse().unwrap());
        let remote = ExecutionLocation::named("remote".parse().unwrap(), "/remote-project".into());
        // Arbitrary strings cannot change row structure.
        let item = job(1, "custom\n\"tool\"", "/other\n\"dir\"");
        let cases = [
            (
                location(),
                vec![parent, job(18, "exec", "/project")],
                concat!(
                    "7 - agent runtime-review running 12 3 8 target=\"remote\" workspace=\"/other\"\n",
                    "9 7 agent - waiting_input 12 0 0\n",
                    "12 9 agent - running 12 0 0 target=\"remote\" workspace=\"/other\"\n",
                    "18 - exec - running 12 - -\n",
                ),
            ),
            (
                location(),
                vec![target_only, job(2, "exec", "/other"), hidden_target],
                concat!(
                    "1 - agent - running 12 0 0 target=\"remote\"\n",
                    "2 - exec - running 12 - - workspace=\"/other\"\n",
                    "3 - exec - running 12 - -\n",
                ),
            ),
            (
                remote,
                vec![same, job(2, "exec", "/project")],
                concat!(
                    "1 - agent - running 12 0 0\n",
                    "2 - exec - running 12 - - target=\"root\" workspace=\"/project\"\n",
                ),
            ),
            (
                location(),
                vec![item],
                "1 - \"custom\\n\\\"tool\\\"\" - running 12 - - workspace=\"/other\\n\\\"dir\\\"\"\n",
            ),
        ];
        for (context, jobs, rows) in cases {
            let header = JOB_COLUMNS;
            let expected = format!("<state>\ntime:2026-09-10T02:00:00Z\n{header}\n{rows}</state>");
            assert_eq!(state(jobs, vec![], context), expected);
        }
        assert_eq!(cell("run-tests"), "run-tests");
        assert_eq!(cell("-"), "\"-\"");
        assert_eq!(cell(""), "\"\"");
        assert_eq!(cell("two words"), "\"two words\"");
        assert_eq!(cell("λ"), "\"λ\"");
    }

    /// A path ending its line is quoted only where its end would be unclear.
    #[test]
    fn line_ending_paths_are_bare_unless_their_end_is_ambiguous() {
        let cases = [
            (r"C:\Users\x", r"C:\Users\x"),
            ("/work space/a", "/work space/a"),
            ("/work ", r#""/work ""#),
            (" /work", r#"" /work""#),
            ("/a\nb", r#""/a\nb""#),
            (r#"/say "hi""#, r#""/say \"hi\"""#),
        ];
        for (raw, shown) in cases {
            assert_eq!(path_cell(raw), shown, "{raw:?}");
        }
    }

    use crate::provider::protocol::{Binding, ItemId, Position, Replay, ReplayFormat};
    use crate::tests::envelope;
    use serde_json::json;

    fn replay(binding: Binding) -> Replay {
        envelope(ReplayFormat::Messages, "model", json!({}), binding)
    }

    fn id(id: &str) -> ItemId {
        ItemId::try_from(id.to_owned()).unwrap()
    }

    /// Items whose blocks were all dropped, as a malformed decode would leave them.
    fn blockless_text() -> AssistantItem {
        AssistantItem::Text {
            id: id("text"),
            position: Position::try_from(0_usize).unwrap(),
            blocks: Vec::new(),
        }
    }

    fn blockless_reasoning(replay: Option<Replay>) -> AssistantItem {
        AssistantItem::Reasoning {
            id: id("reasoning"),
            position: Position::try_from(0_usize).unwrap(),
            blocks: Vec::new(),
            replay,
        }
    }

    /// Only nonblank text or a call makes an assistant turn; reasoning, with or
    /// without replay, and blank text ride along.
    #[test]
    fn content_free_means_no_nonblank_text_and_no_call() {
        assert!(Message::Assistant(Vec::new()).is_content_free());
        assert!(Message::Assistant(vec![blockless_text()]).is_content_free());
        assert!(Message::Assistant(vec![blockless_reasoning(None)]).is_content_free());
        let replayed = blockless_reasoning(Some(replay(Binding::Conversation)));
        assert!(Message::Assistant(vec![replayed]).is_content_free());
        let reasoning = AssistantItem::reasoning("r", 0, "thought", None);
        assert!(Message::Assistant(vec![reasoning]).is_content_free());
        for text in ["", " ", " \n", "\n\t "] {
            let item = AssistantItem::text("answer", 0, text);
            assert!(Message::Assistant(vec![item]).is_content_free(), "{text:?}");
        }
        let visible = AssistantItem::text("answer", 0, "hello");
        assert!(!Message::Assistant(vec![visible]).is_content_free());
        // Only assistant messages can be content-free.
        assert!(!Message::User(Vec::new()).is_content_free());
    }

    #[test]
    fn unbinding_drops_only_conversation_bound_replay() {
        let free = replay(Binding::Free);
        let message = Message::Assistant(vec![
            AssistantItem::reasoning("bound", 0, "visible", Some(replay(Binding::Conversation))),
            AssistantItem::reasoning("free", 1, "kept", Some(free.clone())),
            AssistantItem::text("said", 2, "answer"),
        ]);
        let Message::Assistant(items) = message.without_bound_reasoning() else {
            unreachable!()
        };
        assert_eq!(items[0].replay(), None);
        assert_eq!(items[1].replay(), Some(&free));
    }
}
