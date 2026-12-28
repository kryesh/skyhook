//! Presentation state and the stable interface to journal-derived content.

mod cache;
mod changes;
mod checkpoint;
mod entries;
mod jobs;
mod live;
mod notifications;
mod outputs;
mod projection;
mod requests;
mod retry;
mod transcript;
mod window;

pub use cache::ContentCache;
pub use changes::{Changes, Splice};
pub use checkpoint::todo_mark;
pub use entries::entries;
pub use jobs::{state_glyph, state_role, target_suffix};
pub use outputs::{LoadedOutput, MAX_LOADS, OutputAttempt, OutputStore};
pub use projection::{AgentInfo, Projection};
pub use requests::RequestRow;
pub use skyhook_display::session::{AgentDisplayState, WaitReason};
pub use window::{Budget, Direction, Edge, Focus, Near, Window};

use super::format::{Clean, Timing};
use super::tool_view::{Document, Run};
pub use entries::Inputs;
use skyhook_base::job::JobId;
use skyhook_display::identity::AgentId;
use skyhook_display::provider::protocol::BlockRef;
use skyhook_display::session::{MessageSeq, RecordSeq, RequestSeq};
use std::collections::HashMap;

/// Pointer identity of one local asynchronous attempt, such as a composer draft's
/// attachment reads. Fresh on `default()`, equal only to its clones, and never
/// reconstructible from a later request with identical content.
#[derive(Clone, Default)]
pub struct Ticket(std::sync::Arc<()>);
impl Ticket {
    pub fn matches(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Tab {
    #[default]
    Conversation,
    Requests,
    Jobs,
}
/// The response a native block belongs to: its request, so the block keeps its
/// identity from live streaming through journal commit, or the committed message
/// when no request claims it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResponseRef {
    Request(RequestSeq),
    Message(MessageSeq),
}

/// Structural identity, independent of display prose and provider ID delimiters.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum EntryKey {
    Record(RecordSeq),
    UserBlock {
        record: RecordSeq,
        index: usize,
    },
    Block {
        response: ResponseRef,
        block: BlockRef,
    },
    /// A reasoning block's `section`th part, split at its standalone titles.
    Reasoning {
        response: ResponseRef,
        block: BlockRef,
        section: usize,
    },
    ToolCall {
        message: MessageSeq,
        call: String,
    },
    Notification {
        record: RecordSeq,
        block: usize,
        event: usize,
    },
    Request(RequestSeq),
    Retry(RequestSeq),
    Job(JobId),
    Working(AgentId),
    /// The status at this index of the app's unsaved statuses.
    UnsavedStatus(usize),
    /// The draft's scope panel, first in the root's conversation.
    Scope,
    /// The failure that stopped the session.
    JournalFailed,
    /// What the window has not loaded there.
    Gap(Gap),
}

/// Where a tab's history is not loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Gap {
    /// What lies before a list's first loaded entry.
    Earlier,
    /// What lies after a list's last loaded entry.
    Later,
    /// A parent card's children after those loaded.
    More(JobId),
}

/// A status shown but never journaled. It follows its agent's entry that was newest
/// when it arrived, by ordinal, so it scrolls away with the history around it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsavedStatus {
    pub agent: AgentId,
    pub after: Option<u64>,
    pub message: String,
}

/// A reading position that holds across layouts: on an entry by key, rows into it,
/// and on the tab's own entry it belongs to (a transcript entry, a request or a root
/// job), rows into what that shows, so it is found again when the entry is not; one
/// that belongs to none lies before or after them all. One with no key is a place not
/// loaded, which is read where it is.
#[derive(Clone, Debug)]
pub struct Anchor {
    pub key: Option<EntryKey>,
    pub offset: usize,
    pub place: Edge<(Focus, usize)>,
}

impl Anchor {
    /// The top of the transcript entry `ordinal`.
    pub fn ordinal(ordinal: u64) -> Self {
        Self {
            key: None,
            offset: 0,
            place: Edge::At((Focus::Ordinal(ordinal), 0)),
        }
    }

    /// The top of the tab, before its first entry.
    pub fn start() -> Self {
        Self {
            key: None,
            offset: 0,
            place: Edge::Start,
        }
    }

    /// Where a window loads to show the anchor.
    pub fn focus(&self) -> Edge {
        self.place.map(|(focus, _)| focus)
    }
}

#[derive(Default)]
pub struct View {
    /// Where the view's top sits; none while it follows the newest entries.
    pub top: Option<Anchor>,
    /// The selected entry.
    pub selected: Option<EntryKey>,
    /// Explicit expansion overrides; absent keys follow the caller's default.
    overrides: HashMap<EntryKey, bool>,
}
impl View {
    pub fn is_expanded(&self, key: &EntryKey, default: bool) -> bool {
        self.overrides.get(key).copied().unwrap_or(default)
    }

    pub fn set_expanded(&mut self, key: EntryKey, expanded: bool) {
        self.overrides.insert(key, expanded);
    }

    fn clear_collapsed(&mut self) {
        self.overrides.retain(|_, expanded| *expanded);
    }
}
/// Each agent's reading state, kept apart per inspector tab.
#[derive(Default)]
pub struct Views(HashMap<AgentId, HashMap<Tab, View>>);
impl Views {
    pub fn get(&self, agent: &AgentId, tab: Tab) -> Option<&View> {
        self.0.get(agent)?.get(&tab)
    }

    pub fn get_mut(&mut self, agent: &AgentId, tab: Tab) -> &mut View {
        let tabs = self.0.entry(agent.clone()).or_default();
        tabs.entry(tab).or_default()
    }

    /// Every tab's view of `from` becomes `to`'s.
    pub fn transfer(&mut self, from: &AgentId, to: AgentId) {
        if let Some(tabs) = self.0.remove(from) {
            self.0.insert(to, tabs);
        }
    }

    pub fn clear_collapsed(&mut self) {
        let views = self.0.values_mut().flat_map(HashMap::values_mut);
        views.for_each(View::clear_collapsed);
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    User,
    Agent,
    Reasoning,
    Tool,
    Muted,
    Status,
    Error,
    /// A host panel on its own background, such as the scope panel.
    Panel,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disclosure {
    Open,
    Closed,
}
impl Disclosure {
    pub(crate) fn new(open: bool) -> Self {
        if open { Self::Open } else { Self::Closed }
    }

    pub fn glyph(self) -> &'static str {
        match self {
            Self::Open => "▾ ",
            Self::Closed => "▸ ",
        }
    }
}

/// A heading above an entry's body. A disclosure makes the entry
/// expandable and is drawn as its glyph; the spinner gutter is a render decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Title {
    pub label: Label,
    /// Plain text after the label, outside any Markdown styling.
    pub suffix: Option<&'static str>,
    pub disclosure: Option<Disclosure>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Label {
    Plain(Clean),
    /// Source rendered with the body's Markdown styling; `definitions` are link
    /// definitions its references resolve against without being part of it.
    Markdown {
        source: Clean,
        definitions: Clean,
    },
}

impl Title {
    fn new(label: Label, disclosure: Option<Disclosure>) -> Self {
        Self {
            label,
            suffix: None,
            disclosure,
        }
    }

    pub fn plain(label: impl Into<Clean>) -> Self {
        Self::new(Label::Plain(label.into()), None)
    }

    pub fn disclosed(label: impl Into<Clean>, open: bool) -> Self {
        Self::new(Label::Plain(label.into()), Some(Disclosure::new(open)))
    }

    pub fn markdown(source: impl Into<Clean>, definitions: impl Into<Clean>, open: bool) -> Self {
        let label = Label::Markdown {
            source: source.into(),
            definitions: definitions.into(),
        };
        Self::new(label, Some(Disclosure::new(open)))
    }

    /// What precedes the label; `gutter` reserves the spinner's two cells.
    pub fn prefix(&self, gutter: bool) -> String {
        let glyph = self.disclosure.map_or("", Disclosure::glyph);
        let gutter = if gutter { "  " } else { "" };
        format!("{glyph}{gutter}")
    }

    /// The label as source, and its suffix: the heading after its prefix.
    pub fn heading(&self) -> String {
        let (Label::Plain(label) | Label::Markdown { source: label, .. }) = &self.label;
        format!("{}{}", &**label, self.suffix.unwrap_or_default())
    }

    /// The heading as plain text, its label as source.
    pub fn line(&self) -> String {
        format!("{}{}", self.prefix(false), self.heading())
    }
}

#[derive(Clone, PartialEq, Eq)]
enum EntryBody {
    Text {
        title: Option<Title>,
        body: Clean,
    },
    Request(RequestRow),
    Card {
        header: Vec<Run>,
        body: Option<Document>,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub struct Entry {
    key: EntryKey,
    body: EntryBody,
    pub surface: Surface,
    pub timing: Timing,
    pub footer: Option<Clean>,
    pub indent: u16,
    /// Omit the separator before a related sibling tool or this script's first child.
    pub compact_after: bool,
}
impl Entry {
    pub fn key(&self) -> &EntryKey {
        &self.key
    }

    pub fn job_id(&self) -> Option<JobId> {
        match self.key {
            EntryKey::Job(id) => Some(id),
            _ => None,
        }
    }

    /// Export from the same parts the terminal draws. No plain copy is kept.
    pub fn text(&self) -> String {
        match &self.body {
            EntryBody::Text { title: None, body } => body.to_string(),
            EntryBody::Text {
                title: Some(title),
                body,
            } => {
                let mut text = title.line();
                if !body.is_empty() {
                    text.push('\n');
                    text.push_str(body);
                }
                text
            }
            EntryBody::Request(row) => row.metadata().join(" · "),
            EntryBody::Card { header, body } => {
                let mut text = Disclosure::new(body.is_some()).glyph().to_owned();
                for run in header {
                    text.push_str(run.text());
                }
                if let Some(body) = body
                    && !body.sections.is_empty()
                {
                    text.push('\n');
                    text.push_str(&body.plain_text());
                }
                text
            }
        }
    }

    pub fn title(&self) -> Option<&Title> {
        match &self.body {
            EntryBody::Text { title, .. } => title.as_ref(),
            _ => None,
        }
    }

    /// Text under a title or on its own, not a card or request row.
    pub fn body(&self) -> &str {
        match &self.body {
            EntryBody::Text { body, .. } => body,
            _ => "",
        }
    }

    pub fn request(&self) -> Option<&RequestRow> {
        match &self.body {
            EntryBody::Request(row) => Some(row),
            _ => None,
        }
    }

    pub fn header(&self) -> Option<&[Run]> {
        match &self.body {
            EntryBody::Card { header, .. } => Some(header),
            _ => None,
        }
    }

    pub fn document(&self) -> Option<&Document> {
        match &self.body {
            EntryBody::Card { body, .. } => body.as_ref(),
            _ => None,
        }
    }

    pub fn disclosure(&self) -> Option<Disclosure> {
        match &self.body {
            EntryBody::Text { title, .. } => title.as_ref()?.disclosure,
            // The scope panel is edited through its fields, never folded.
            EntryBody::Card { body, .. } if self.key != EntryKey::Scope => {
                Some(Disclosure::new(body.is_some()))
            }
            _ => None,
        }
    }

    pub fn expandable(&self) -> bool {
        self.disclosure().is_some()
    }

    pub fn open(&self) -> bool {
        self.disclosure() == Some(Disclosure::Open)
    }

    /// Inline reasoning, the working indicator, the scope panel and what stands for
    /// entries not loaded are not navigable or copyable.
    pub fn selectable(&self) -> bool {
        self.expandable()
            || !(self.surface == Surface::Reasoning
                || matches!(
                    self.key,
                    EntryKey::Working(_) | EntryKey::Gap(_) | EntryKey::Scope
                ))
    }

    fn with(key: EntryKey, body: EntryBody, surface: Surface) -> Self {
        Self {
            key,
            body,
            surface,
            timing: Timing::Untimed,
            footer: None,
            indent: 0,
            compact_after: false,
        }
    }

    pub(crate) fn new(key: EntryKey, body: String, surface: Surface) -> Self {
        Self::with(
            key,
            EntryBody::Text {
                title: None,
                body: body.into(),
            },
            surface,
        )
    }

    pub(crate) fn titled(key: EntryKey, title: Title, body: String, surface: Surface) -> Self {
        Self::with(
            key,
            EntryBody::Text {
                title: Some(title),
                body: body.into(),
            },
            surface,
        )
    }

    /// A collapsible entry under a plain label, its body built only while open.
    pub(crate) fn disclosed(
        key: EntryKey,
        label: impl Into<Clean>,
        open: bool,
        surface: Surface,
        body: impl FnOnce() -> String,
    ) -> Self {
        let body = if open { body() } else { String::new() };
        Self::titled(key, Title::disclosed(label, open), body, surface)
    }

    pub(crate) fn card(key: EntryKey, header: Vec<Run>, body: Option<Document>) -> Self {
        Self::with(key, EntryBody::Card { header, body }, Surface::Tool)
    }

    pub(crate) fn request_entry(row: RequestRow) -> Self {
        let key = EntryKey::Request(row.sequence);
        Self {
            timing: row.timing,
            ..Self::with(key, EntryBody::Request(row), Surface::Tool)
        }
    }
}

#[derive(Clone, Copy)]
pub struct EntryView<'a> {
    pub agent: &'a AgentId,
    pub tab: Tab,
    pub view: &'a View,
    pub all_details: bool,
    /// The local day, on which times show without their date.
    pub today: chrono::NaiveDate,
    /// Builds the scope panel's entry as it reads now, shown first in the root's
    /// conversation.
    pub scope: Option<&'a dyn Fn() -> Entry>,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::tool_view::Run;
    pub(crate) use super::projection::AgentLifecycle;
    use super::*;
    use crate::tui::{model::OutputStore, tool_view::tests::view};
    use skyhook_display::identity::SessionId;
    use skyhook_display::job::{JobEnvelope, JobRole, JobSpec, JobState};
    use skyhook_display::provider::protocol::{Binding, Provenance, Replay, ReplayFormat, Scope};

    pub(super) fn job(id: u64, role: JobRole, state: JobState) -> JobEnvelope {
        JobEnvelope {
            id: JobId::new(id).unwrap(),
            agent: root(1),
            spec: JobSpec {
                parent: None,
                origin: None,
                tool: if role == JobRole::Tool {
                    "exec"
                } else {
                    role.as_str()
                }
                .into(),
                role,
                name: None,
                arguments: serde_json::json!({}),
                output_schema: None,
                accepts_input: false,
                background: false,
                location: skyhook_tools::target::ExecutionLocation::root("/work".into()),
            }
            .into(),
            invocation: Default::default(),
            timing: Default::default(),
            state,
            images: Vec::new(),
            outcome: None,
            diagnostic: None,
            resumable: false,
            moved: None,
        }
    }

    /// Install a job view of `fields` as `job`'s output through the store's refresh path.
    pub(super) fn loaded(outputs: &mut OutputStore, job: JobId, fields: serde_json::Value) {
        let attempt = outputs.begin(job).unwrap();
        let read = skyhook_display::Inspected {
            view: view(fields),
            files: Vec::new(),
            next_byte: None,
        };
        outputs.complete(attempt, Ok(read));
    }

    pub(super) fn header_text(runs: &[Run]) -> String {
        runs.iter().map(Run::text).collect()
    }

    pub(super) fn root(seed: u8) -> AgentId {
        AgentId::root(SessionId::from_bytes([seed; 16]))
    }

    pub(super) fn replay() -> Replay {
        Replay {
            provenance: Provenance {
                format: ReplayFormat::Messages,
                model: "fixture".into(),
                scope: Scope::try_from("reasoning".to_owned()).unwrap(),
            },
            payload: serde_json::json!({"signature": "opaque"}),
            binding: Binding::Free,
        }
    }
}
