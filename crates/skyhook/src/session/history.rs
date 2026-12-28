//! One agent's model-visible history: the journal's committed messages after its
//! latest checkpoint, each with the state its request sent.
use skyhook_display::identity::AgentId;
use skyhook_display::{
    provider::protocol::{AssistantItem, Entry, State, StateLifetime, ToolResult, Usage},
    session::{Message, RuntimeState, UserPart},
};
use std::sync::Arc;

use super::{SessionError, SessionStore, db};
use skyhook_display::session::CheckpointError;
use skyhook_display::session::{EntryKind, EventRecord, SessionEvent};
use skyhook_display::session::{MessageSeq, RecordSeq, RequestSeq};

/// One agent's model-visible history: its latest checkpoint's sequence, if any, and
/// the messages in order, the checkpoint's own message first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Projection {
    pub checkpoint: Option<RecordSeq>,
    /// Only append through the fold. Order is stable for each run of results
    /// except when a later commit extends that run.
    pub(super) messages: Vec<Projected>,
}

/// A message of an agent's projected history.
#[derive(Clone, Debug)]
pub struct Projected {
    /// The record that carries it: a commit, or the checkpoint.
    pub sequence: RecordSeq,
    pub message: Message,
    /// The rendered state the request that produced this response sent. Later requests
    /// send it again before the response while reasoning bound to that conversation is
    /// kept: after the latest checkpoint and mode switch.
    pub sent: Option<String>,
    prepared: Prepared,
}

/// Only the parts that require rendering or matching. Journal order and typed
/// job views still govern trimming, retention and the identity of the history.
#[derive(Clone, Debug)]
enum Prepared {
    None,
    /// Indices relative to this run's first result, in call order.
    Order(Box<[usize]>),
    /// Persisted state or a job notification, not ordinary user input.
    Runtime(Arc<Entry>),
}

impl PartialEq for Projected {
    fn eq(&self, other: &Self) -> bool {
        self.sequence == other.sequence && self.message == other.message && self.sent == other.sent
    }
}

impl Projected {
    /// A message whose bound reasoning and sent state are gone, as before a checkpoint
    /// or a mode switch.
    #[must_use]
    pub fn unbound(sequence: RecordSeq, message: Message) -> Self {
        Self {
            sequence,
            message: message.without_bound_reasoning(),
            sent: None,
            prepared: Prepared::None,
        }
    }
}

impl Projection {
    /// Whether a message requires a model that takes images, including tool results.
    pub(crate) fn has_images(message: &Message) -> bool {
        match message {
            Message::User(content) => content.iter().any(UserPart::is_image),
            Message::Tool(result) => !result.images.is_empty(),
            Message::Assistant(_) | Message::State(_) => false,
        }
    }

    /// In journal order, including the opening checkpoint if present.
    pub fn messages(&self) -> &[Projected] {
        &self.messages
    }

    /// A summary treats an unanswered assistant turn as evidence, not native
    /// calls. This only removes the last turn, never part of an exchange.
    pub(crate) fn take_pending(&mut self) -> Option<Vec<AssistantItem>> {
        if let Some(last) = self.messages.last_mut()
            && let Message::Assistant(items) = &mut last.message
            && items.iter().any(|item| item.call().is_some())
        {
            let items = std::mem::take(items);
            self.messages.pop();
            Some(items)
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(crate) fn from_commits(messages: Vec<Projected>) -> Self {
        Self {
            checkpoint: None,
            messages,
        }
    }

    /// The messages the agent committed: those after the checkpoint's own.
    pub fn commits(&self) -> &[Projected] {
        &self.messages[usize::from(self.checkpoint.is_some())..]
    }

    /// The last committed message after the checkpoint, which bounds a request's history.
    pub fn through(&self) -> Option<MessageSeq> {
        Some(self.commits().last()?.sequence.message())
    }

    /// Each message with the state sent before it.
    pub fn history(&self) -> impl Iterator<Item = (&Message, Option<&str>)> {
        (self.messages.iter()).map(|projected| (&projected.message, projected.sent.as_deref()))
    }

    /// The latest state committed to the history.
    pub fn last_state(&self) -> Option<&RuntimeState> {
        self.messages
            .iter()
            .rev()
            .find_map(|projected| match &projected.message {
                Message::State(state) => Some(state),
                _ => None,
            })
    }

    /// Reduce roughly the older half after the opening exchange to dialogue. Return
    /// where full history resumes, choosing the exchange boundary nearest the middle
    /// (the older one on a tie) so tool results never lose their call.
    pub(crate) fn trim(&mut self) -> Option<MessageSeq> {
        let opening = self.opening();
        let middle = (opening + self.messages.len()) / 2;
        let cut = (opening + 1..self.messages.len())
            .filter(|index| self.is_cut(*index))
            .min_by_key(|index| (index.abs_diff(middle), *index))?;
        let from = self.messages[cut].sequence.message();
        self.keep_dialogue(opening..cut).then_some(from)
    }

    /// Keep the speakers and original order, including visible replies beside calls
    /// and the note on a message sent before one.
    /// Only an actual omission invalidates the earlier occupancy report.
    fn keep_dialogue(&mut self, range: std::ops::Range<usize>) -> bool {
        let mut shortened = false;
        let removed = self
            .messages
            .extract_if(range, |source| match &mut source.message {
                Message::User(parts) => {
                    source.prepared = Prepared::None;
                    let before = parts.len();
                    let mut dialogue = false;
                    parts.retain(|part| match part {
                        UserPart::Text { text } | UserPart::ParentInput { text } => {
                            dialogue |= !text.trim().is_empty();
                            true
                        }
                        UserPart::SentBeforeReply => true,
                        _ => false,
                    });
                    shortened |= parts.len() != before;
                    !dialogue
                }
                Message::Assistant(items) => {
                    let before = items.len();
                    items.retain(|item| matches!(item, AssistantItem::Text { .. }));
                    shortened |= items.len() != before;
                    items.iter().all(AssistantItem::is_content_free)
                }
                Message::State(_) | Message::Tool(_) => true,
            });
        removed.count() != 0 || shortened
    }

    /// Where the history after the opening exchange begins.
    fn opening(&self) -> usize {
        let results = self.messages.iter().skip(1);
        let results = results.take_while(|projected| matches!(projected.message, Message::Tool(_)));
        (1 + results.count()).min(self.messages.len())
    }

    fn is_cut(&self, index: usize) -> bool {
        matches!(
            self.messages[index].message,
            Message::User(_) | Message::Assistant(_)
        )
    }

    /// Fold one of the agent's records of a kind its history folds, after its
    /// checkpoint's frontier; `requested` carries its latest request and the state that
    /// ended its tail, which that request's response was sent with.
    pub(crate) fn apply(&mut self, requested: &mut Requested, record: &EventRecord) {
        match &record.event {
            SessionEvent::ModelRequested { tail, .. } => {
                let sent = match tail.last() {
                    Some(Message::State(state)) => Some(state.to_string()),
                    _ => None,
                };
                *requested = Some((record.sequence.request(), sent));
            }
            SessionEvent::MessageCommitted { message } => self.messages.push(Projected {
                sequence: record.sequence,
                message: message.clone(),
                sent: None,
                prepared: Prepared::None,
            }),
            SessionEvent::ResponseCompleted {
                attempt, message, ..
            } if let Some((request, state)) = requested
                && state.is_some()
                && *request == attempt.request
                && let Some(response) = (self.messages.iter_mut().rev())
                    .find(|projected| projected.sequence == RecordSeq::from(*message)) =>
            {
                response.sent = state.take();
            }
            SessionEvent::ModeChanged { .. } => self.unbind(),
            _ => {}
        }
    }

    /// A changed conversation invalidates bound reasoning, and the state sent for it.
    pub(crate) fn unbind(&mut self) {
        for projected in &mut self.messages {
            projected.message.unbind();
            projected.sent = None;
        }
    }

    /// The request context: superseded state before the response it belongs to,
    /// then the tail as the request's own state. Results are committed as calls
    /// finish, but sent as one message per exchange, in call order.
    #[must_use]
    pub fn context<'a>(&mut self, tail: impl IntoIterator<Item = &'a Message>) -> Vec<Entry> {
        use skyhook_display::provider::protocol::Message as Sent;
        let mut context = Vec::with_capacity(self.messages.len() + 1);
        let mut calls: &[_] = &[];
        let same_exchange = |left: &Projected, right: &Projected| {
            matches!(left.message, Message::Tool(_))
                && matches!(right.message, Message::Tool(_))
                && right.sent.is_none()
        };
        for batch in self.messages.chunk_by_mut(same_exchange) {
            if let Some(text) = &batch[0].sent {
                context.push(Entry::State(State {
                    text: text.clone(),
                    lifetime: StateLifetime::Superseded,
                }));
            }
            if matches!(batch[0].message, Message::Tool(_)) {
                let results = ordered_results(batch, calls);
                context.push(Entry::Message(Sent::Tool(results)));
                continue;
            }
            let source = &mut batch[0];
            let message = &mut source.message;
            if let Message::Assistant(items) = message {
                for item in &mut *items {
                    if let AssistantItem::ToolCall { call, .. } = item {
                        call.release_arguments();
                    }
                }
                context.push(Entry::Message(Sent::Assistant(items.clone())));
                calls = items;
                continue;
            }
            if let Prepared::Runtime(entry) = &source.prepared {
                context.push((**entry).clone());
                continue;
            }
            let entry = message.entry(StateLifetime::Persisted);
            if matches!(&entry, Entry::State(_))
                || matches!(&entry, Entry::Message(Sent::User(parts)) if parts.iter().any(|part| part.is_runtime()))
            {
                source.prepared = Prepared::Runtime(Arc::new(entry.clone()));
            }
            context.push(entry);
        }
        context.extend(
            tail.into_iter()
                .map(|message| message.entry(StateLifetime::Current)),
        );
        context
    }
}

fn ordered_results(batch: &mut [Projected], calls: &[AssistantItem]) -> Vec<ToolResult> {
    for source in &mut *batch {
        if let Message::Tool(result) = &mut source.message {
            result.result.release_tree();
        }
    }
    fn result(source: &Projected) -> &ToolResult {
        let Message::Tool(result) = &source.message else {
            unreachable!()
        };
        result
    }
    if batch.len() == 1 {
        return vec![result(&batch[0]).clone()];
    }
    // Only a new or extended exchange needs to match calls to results.
    let collect = |indices: &[usize]| indices.iter().map(|&i| result(&batch[i]).clone()).collect();
    if let Prepared::Order(indices) = &batch[0].prepared
        && indices.len() == batch.len()
    {
        return collect(indices);
    }
    let order: indexmap::IndexSet<_> = calls
        .iter()
        .filter_map(|item| item.call().map(|call| call.id()))
        .collect();
    let mut indices: Vec<_> = (0..batch.len()).collect();
    indices.sort_by_cached_key(|i| {
        order
            .get_index_of(result(&batch[*i]).call_id.as_str())
            .unwrap_or(usize::MAX)
    });
    let results = collect(&indices);
    batch[0].prepared = Prepared::Order(indices.into_boxed_slice());
    results
}

/// What a history fold carries between records: the agent's latest request, and the
/// state ending its tail.
pub(crate) type Requested = Option<(RequestSeq, Option<String>)>;

/// What an agent's journal holds as its context opens: its history through `through`,
/// the newest record applied then, and a feed of every record of the agent its history
/// folds, and of its checkpoints, applied after it.
pub(crate) struct OpenedHistory {
    pub(crate) projection: Projection,
    pub(crate) images: bool,
    pub(crate) through: RecordSeq,
    pub(crate) feed: std::sync::mpsc::Receiver<Arc<EventRecord>>,
}

/// A request of an agent that completed: the model context it was sent under, the last
/// message its history held, and what its completing attempt reported.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CompletedRequest {
    pub(crate) context: RecordSeq,
    pub(crate) through: Option<MessageSeq>,
    pub(crate) usage: Option<Usage>,
}

/// What compaction reads of an agent's journal to retain: its requests completed since
/// its checkpoint, and the exchanges its origins open.
#[derive(Default)]
pub(crate) struct Retention {
    pub(crate) requests: Vec<CompletedRequest>,
    pub(crate) exchanges: Vec<(MessageSeq, Message)>,
}

impl SessionStore {
    /// Open `agent`'s history as its journal holds it now, feeding every record of the
    /// agent its history folds, and its checkpoints, applied afterwards.
    pub(crate) async fn open_history(
        &self,
        agent: &AgentId,
    ) -> Result<OpenedHistory, SessionError> {
        let kinds = |kind: EntryKind| kind.history_folded() || kind == EntryKind::Compaction;
        let (through, feed) = self.inner.shared.observed().subscribe(agent, kinds);
        let (projection, images) = self.history(agent, through).await?;
        Ok(OpenedHistory {
            projection,
            images,
            through,
            feed,
        })
    }

    /// The newest record applied to the observation: an open history's feed has taken
    /// every record of its agent through it that the agent's history folds.
    pub fn applied(&self) -> RecordSeq {
        self.inner.shared.observed().applied()
    }

    /// `agent`'s history through `through` and whether it contains images.
    pub(crate) async fn history(
        &self,
        agent: &AgentId,
        through: RecordSeq,
    ) -> Result<(Projection, bool), SessionError> {
        let session = self.id();
        let read = move |db: &crate::db::Db, row| {
            let checkpoint = db::history::latest(db, row, EntryKind::Compaction, through)?;
            db::history::project(db, session, row, checkpoint, through)
        };
        self.read_agent(agent, Default::default(), read).await
    }

    /// What compaction retains from: `agent`'s requests after `checkpoint` that completed
    /// by `frontier`, and the exchanges `origins` open by then, unless one of them is not
    /// a message the agent committed.
    pub(crate) async fn retention(
        &self,
        agent: &AgentId,
        checkpoint: RecordSeq,
        frontier: RecordSeq,
        origins: Vec<MessageSeq>,
    ) -> Result<Result<Retention, CheckpointError>, SessionError> {
        let unstarted = if origins.is_empty() {
            Ok(Retention::default())
        } else {
            Err(CheckpointError::RetainedSource)
        };
        let read = move |db: &crate::db::Db, row| {
            let Some(exchanges) = db::history::exchanges(db, row, &origins, frontier)? else {
                return Ok(Err(CheckpointError::RetainedSource));
            };
            let requests = db::history::completed_requests(db, row, checkpoint, frontier)?;
            Ok(Ok(Retention {
                requests,
                exchanges,
            }))
        };
        self.read_agent(agent, unstarted, read).await
    }

    /// Run `read` for `agent`'s row in one snapshot off the async workers, or return
    /// `unstarted` when the agent has no row yet.
    pub(super) async fn read_agent<T: Send + 'static>(
        &self,
        agent: &AgentId,
        unstarted: T,
        read: impl FnOnce(&crate::db::Db, i64) -> Result<T, crate::db::DbError> + Send + 'static,
    ) -> Result<T, SessionError> {
        let agent = agent.clone();
        self.snapshot(move |db| match db::agent_row(db, &agent)? {
            Some(row) => Ok(read(db, row)?),
            None => Ok(unstarted),
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::params;
    use crate::{
        provider::codec::common::tests::envelope,
        session::tests::{
            committed, context, projected, requested_history, sequences, text_message,
        },
        tests::TestRuntime,
    };
    use serde_json::json;
    use skyhook_display::{identity::SessionId, provider::model::ModelRef};
    use skyhook_display::{
        provider::protocol::{Binding, HistoryLifetime, ModelRequest, ReplayFormat, ToolCall},
        session::{
            AttemptRef, CompactionCheckpoint, CompactionTrigger, ModelPurpose, SessionEvent,
        },
    };
    use std::assert_matches;

    /// Why a `ModelRequested` record cannot be replayed.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum ReplayError {
        NotFound,
        NotRequest,
        /// Full history must resume at an exchange boundary after the opening.
        From,
    }

    impl Projection {
        /// Apply the recorded dialogue boundary, rather than choosing a new cut.
        fn trim_from(&mut self, from: MessageSeq) -> bool {
            let from = RecordSeq::from(from);
            let opening = self.opening();
            let cut = (self.messages.iter()).position(|projected| projected.sequence == from);
            match cut.filter(|cut| *cut > opening && self.is_cut(*cut)) {
                Some(cut) => self.keep_dialogue(opening..cut),
                None => false,
            }
        }
    }

    /// The model the request journaled at `sequence` was issued under, and the exact
    /// request, as `db` holds them.
    fn reconstruct(
        db: &crate::db::Db,
        session: SessionId,
        sequence: RequestSeq,
    ) -> Result<(ModelRef, ModelRequest), ReplayError> {
        let entry = RecordSeq::from(sequence);
        let row = db.query_row(
            "SELECT agent FROM entry WHERE seq = ?1",
            params![entry],
            |row| Ok(row.get::<i64>(0)?),
        );
        let row = row.unwrap().ok_or(ReplayError::NotFound)?;
        let context = db.query_row(
            "SELECT context FROM model_request WHERE entry = ?1",
            params![entry],
            |row| Ok(RecordSeq::new(db::u64_of(row.get(0)?))),
        );
        let context = context.unwrap().ok_or(ReplayError::NotRequest)?;
        let records = db::decode_records(db, session, db::Entries::Only(&[context, entry]));
        let [context, request] = records.unwrap().try_into().unwrap();
        let (
            SessionEvent::ModelContext { context },
            SessionEvent::ModelRequested {
                checkpoint,
                through,
                from,
                tail,
                history_lifetime,
                ..
            },
        ) = (&context.event, &request.event)
        else {
            panic!("a request's context is missing");
        };
        let before = entry.preceding().unwrap_or_default();
        let (mut history, _) = db::history::project(db, session, row, *checkpoint, before).unwrap();
        // The history ends at `through`, after its checkpoint's opening.
        let opening = checkpoint.map_or(0, |checkpoint| {
            let records = db::decode_records(db, session, db::Entries::Only(&[checkpoint]));
            let SessionEvent::Compaction { checkpoint } = &records.unwrap()[0].event else {
                panic!("a request's checkpoint is not a compaction");
            };
            1 + checkpoint.retained.len()
        });
        let through = through.map(RecordSeq::from);
        let kept = history.messages[opening..].partition_point(|projected| {
            through.is_some_and(|through| projected.sequence <= through)
        });
        history.messages.truncate(opening + kept);
        // A summary drops tools, which changes the conversation for all of it.
        if context.purpose == ModelPurpose::Compaction {
            history.unbind();
        }
        if let Some(from) = *from
            && !history.trim_from(from)
        {
            return Err(ReplayError::From);
        }
        let request = ModelRequest {
            context: history.context(tail),
            history_lifetime: *history_lifetime,
            ..context.template()
        };
        Ok((context.profile.name.clone(), request))
    }

    impl SessionStore {
        /// The model a `model_requested` record's request was issued under, and the exact
        /// request, read from the journal: the oracle for exact per-request recording.
        /// Attachment and image references keep their blob digests; `load_blobs` loads
        /// their contents for provider encoding.
        pub(crate) async fn reconstruct_model_request(
            &self,
            sequence: RequestSeq,
        ) -> Result<(ModelRef, ModelRequest), ReplayError> {
            let session = self.id();
            let read = self.snapshot(move |db| Ok(reconstruct(db, session, sequence)));
            read.await.unwrap()
        }
    }

    /// Sequences the projection fixture journals, by role.
    struct Journaled {
        plan: RecordSeq,
        research: RecordSeq,
        first_summary: RecordSeq,
        steering: RecordSeq,
        first: RecordSeq,
        continued: RecordSeq,
        second_summary: RecordSeq,
        second: RecordSeq,
    }

    async fn append(runtime: &TestRuntime, event: SessionEvent) -> RecordSeq {
        let append = runtime.store.append(runtime.agent.clone(), event);
        append.await.unwrap().sequence
    }

    /// A plan opening the history, research, and two checkpoints: the first retains
    /// the plan while steering arrives during its summary, the second retains both.
    async fn projection_fixture(plan: Message) -> (TestRuntime, Journaled) {
        let runtime = TestRuntime::new().await;
        let plan = append(&runtime, committed(plan)).await;
        let research = append(&runtime, committed(text_message("research"))).await;
        append(
            &runtime,
            context(ModelPurpose::Agent, "provider", "model", "system"),
        )
        .await;
        let summarizes = context(ModelPurpose::Compaction, "provider", "model", "system");
        let summarizes = append(&runtime, summarizes).await;
        let summary = |checkpoint: Option<RecordSeq>, history: &[RecordSeq], tail| {
            let detached = HistoryLifetime::Detached;
            requested_history(summarizes, checkpoint, history, tail, detached)
        };
        let attempt = |request: RecordSeq| AttemptRef {
            request: request.request(),
            attempt: 1,
        };
        let first_summary = append(&runtime, summary(None, &[plan, research], "summarize")).await;
        let started = SessionEvent::ModelAttemptStarted(attempt(first_summary));
        append(&runtime, started).await;
        let steering = append(&runtime, committed(text_message("concurrent steering"))).await;
        let checkpoint = CompactionCheckpoint {
            todos: Vec::new(),
            frontier: research,
            summary: Default::default(),
            handover: Vec::new(),
            launched: Vec::new(),
            retained: vec![plan.message()],
            attempt: attempt(first_summary),
            trigger: CompactionTrigger::Occupancy(100),
        };
        let compaction = SessionEvent::Compaction {
            checkpoint: checkpoint.clone(),
        };
        let first = append(&runtime, compaction).await;
        let continued = append(&runtime, committed(text_message("continued work"))).await;
        let history = [plan, steering, continued];
        let second_summary = summary(Some(first), &history, "state at request time");
        let second_summary = append(&runtime, second_summary).await;
        let started = SessionEvent::ModelAttemptStarted(attempt(second_summary));
        append(&runtime, started).await;
        let second = SessionEvent::Compaction {
            checkpoint: CompactionCheckpoint {
                frontier: continued,
                retained: vec![plan.message(), steering.message()],
                attempt: attempt(second_summary),
                ..checkpoint
            },
        };
        let second = append(&runtime, second).await;
        let journaled = Journaled {
            plan,
            research,
            first_summary,
            steering,
            first,
            continued,
            second_summary,
            second,
        };
        (runtime, journaled)
    }

    /// A switch to a mode first defined by it.
    fn switch_mode() -> SessionEvent {
        let definition = skyhook_display::config::mode::Edition {
            capabilities: skyhook_display::tool::policy::CapabilitySet::empty()
                .try_into()
                .unwrap(),
            instructions: None,
            hint: None,
        };
        let mode = skyhook_display::session::ModeSelection {
            name: "plan".parse().unwrap(),
            definition: Some(definition),
        };
        let capabilities = skyhook_display::tool::policy::CapabilitySet::empty();
        SessionEvent::ModeChanged { mode, capabilities }
    }

    fn get(sequences: &[RecordSeq]) -> Vec<u64> {
        sequences.iter().map(|sequence| sequence.get()).collect()
    }

    #[tokio::test]
    async fn projection_preserves_concurrent_messages_and_repeated_compaction() {
        let (runtime, journaled) = projection_fixture(text_message("verbatim plan")).await;
        let Journaled {
            plan,
            research,
            steering,
            first,
            continued,
            second,
            ..
        } = journaled;
        let (store, agent) = (&runtime.store, &runtime.agent);
        let (early, _) = store.history(agent, steering).await.unwrap();
        assert_eq!(
            (early.checkpoint, sequences(&early)),
            (None, get(&[plan, research, steering]))
        );
        assert_eq!(early.through(), Some(steering.message()));
        let (projected_first, _) = store.history(agent, continued).await.unwrap();
        assert_eq!(
            (projected_first.checkpoint, sequences(&projected_first)),
            (Some(first), get(&[first, plan, steering, continued]))
        );
        assert_eq!(projected_first.through(), Some(continued.message()));
        assert_eq!(
            (
                &projected_first.messages[1].message,
                &projected_first.messages[2].message
            ),
            (
                &text_message("verbatim plan"),
                &text_message("concurrent steering")
            )
        );
        let projected_second = projected(store, agent).await;
        assert_eq!(
            (projected_second.checkpoint, sequences(&projected_second)),
            (Some(second), get(&[second, plan, steering]))
        );
        assert_eq!(
            projected_second.messages[1].message,
            text_message("verbatim plan")
        );
        assert!(projected(store, &agent.child(1)).await.messages.is_empty());
    }

    /// A response carries the state its request sent, whatever its outcome, alike in
    /// projection and reconstruction: only the state, never the rest of that tail;
    /// nothing for a request no response answered or whose state something followed,
    /// and nothing before a mode switch.
    #[tokio::test]
    async fn responses_carry_the_state_their_request_sent() {
        let runtime = TestRuntime::new().await;
        let (store, agent) = (&runtime.store, &runtime.agent);
        let answer = Message::Assistant(vec![AssistantItem::text("said", 0, "answer")]);
        // Each state is told apart by its time, in seconds.
        let state = |marker: i64| skyhook_display::session::RuntimeState {
            time: chrono::DateTime::from_timestamp(marker, 0).unwrap(),
            jobs: Vec::new(),
            todos: Vec::new(),
            host: None,
        };
        // The runtime ends a request with its state; a state followed by anything was
        // never sent.
        const STALE: i64 = 3;
        let tail = |marker: i64| {
            let state = Message::State(state(marker));
            match marker {
                STALE => vec![state, text_message("request only")],
                _ => vec![text_message("request only"), state],
            }
        };
        let hello = append(&runtime, committed(text_message("hello"))).await;
        let agent_context = context(ModelPurpose::Agent, "provider", "model", "system");
        let agent_context = append(&runtime, agent_context).await;
        let requested = |through: RecordSeq, marker: i64| SessionEvent::ModelRequested {
            context: agent_context,
            checkpoint: None,
            through: Some(through.message()),
            from: None,
            tail: tail(marker),
            history_lifetime: HistoryLifetime::Extends,
        };
        let attempt = |request: RecordSeq| AttemptRef {
            request: request.request(),
            attempt: 1,
        };
        let respond = async |request: RecordSeq, outcome| {
            append(
                &runtime,
                SessionEvent::ModelAttemptStarted(attempt(request)),
            )
            .await;
            let message = append(&runtime, committed(answer.clone())).await;
            let completed = SessionEvent::ResponseCompleted {
                attempt: attempt(request),
                message: message.message(),
                outcome,
                reasoning: Vec::new(),
            };
            append(&runtime, completed).await;
            message
        };
        let one = append(&runtime, requested(hello, 1)).await;
        let answered = respond(one, skyhook_display::session::CompletedOutcome::Answer).await;
        let more = append(&runtime, committed(text_message("more"))).await;
        append(&runtime, requested(more, 2)).await;
        let stale = append(&runtime, requested(more, STALE)).await;
        let cut = skyhook_display::session::CompletedOutcome::Cut(
            skyhook_display::session::Truncation::MaxTokens,
        );
        let cut = respond(stale, cut).await;
        let three = append(&runtime, requested(cut, 4)).await;
        let mut projection = projected(store, agent).await;
        let sent: Vec<_> = (projection.messages.iter())
            .map(|projected| projected.sent.clone())
            .collect();
        assert_eq!(sent, [None, Some(state(1).to_string()), None, None]);
        assert_eq!(get(&[hello, answered, more, cut]), sequences(&projection));
        let request = store.reconstruct_model_request(three.request());
        let (_, request) = request.await.unwrap();
        assert_eq!(request.context, projection.context(&tail(4)));
        let lifetimes: Vec<_> = crate::tests::states(&request)
            .map(|state| state.lifetime)
            .collect();
        use skyhook_display::provider::protocol::StateLifetime::*;
        assert_eq!(lifetimes, [Superseded, Current]);
        let only = serde_json::to_string(&request.context).unwrap();
        assert_eq!(only.matches("request only").count(), 1);
        // After a mode switch only later responses carry their request's state.
        append(&runtime, switch_mode()).await;
        let four = append(&runtime, requested(cut, 5)).await;
        respond(four, skyhook_display::session::CompletedOutcome::Answer).await;
        let switched = projected(store, agent).await;
        let sent: Vec<_> = switched.history().filter_map(|(_, sent)| sent).collect();
        assert_eq!(sent, [state(5).to_string()]);
    }

    #[test]
    fn reducing_a_previously_sent_message_keeps_only_its_dialogue() {
        let user = Message::User(vec![
            UserPart::Text {
                text: "keep".into(),
            },
            UserPart::JobEvents {
                events: vec![skyhook_display::session::JobEvent::Edited {
                    paths: vec!["file".into()],
                }],
            },
        ]);
        let mut history =
            Projection::from_commits(vec![Projected::unbound(RecordSeq::new(1), user.clone())]);
        for _ in 0..2 {
            assert_eq!(
                history.context(None),
                [user.entry(StateLifetime::Persisted)]
            );
        }
        assert!(history.keep_dialogue(0..1));
        assert_eq!(
            history.context(None),
            [text_message("keep").entry(StateLifetime::Persisted)]
        );
    }

    #[test]
    fn trimming_keeps_a_queued_note_only_with_its_message() {
        use crate::provider::codec::common::tests::notes;

        let noted = |text: &str| {
            vec![
                UserPart::SentBeforeReply,
                UserPart::Text { text: text.into() },
            ]
        };
        let queued = |sequence, text: &str| {
            let mut parts = noted(text);
            parts.push(UserPart::Attachment {
                attachment: skyhook_media::AttachmentRef::Text(notes()),
            });
            Projected::unbound(RecordSeq::new(sequence), Message::User(parts))
        };
        let next = text_message("unrelated");
        let mut history = Projection::from_commits(vec![
            queued(1, "keep"),
            queued(2, ""),
            queued(3, " \n"),
            Projected::unbound(RecordSeq::new(4), next.clone()),
        ]);
        assert!(history.keep_dialogue(0..3));
        let kept = [Message::User(noted("keep")), next];
        assert_eq!(
            history.context(None),
            kept.map(|message| message.entry(StateLifetime::Persisted))
        );
    }

    /// The trim keeps the opening exchange and resumes at the user or assistant message
    /// nearest the middle of the rest, never at tool results, and finds no cut when one
    /// exchange holds everything after the opening. Reconstruction accepts only its cuts.
    #[test]
    fn trimming_keeps_the_opening_exchange_and_cuts_nearest_the_middle() {
        let calls = |ids: &[&str]| {
            let items = ids.iter().enumerate().map(|(position, &id)| {
                let call = ToolCall::new(id, "read", json!({})).unwrap();
                AssistantItem::tool_call(id, position as u32, call)
            });
            Message::Assistant(items.collect())
        };
        let result = |id: &str| {
            Message::Tool(ToolResult {
                call_id: id.into(),
                name: "read".into(),
                result: json!("ok").into(),
                images: vec![],
                is_error: false,
            })
        };
        let projection = |messages: &[Message]| Projection {
            checkpoint: None,
            messages: (1u64..)
                .zip(messages.iter().cloned())
                .map(|(sequence, message)| Projected::unbound(RecordSeq::new(sequence), message))
                .collect(),
        };
        let trimmed = |messages: &[Message]| {
            let mut projection = projection(messages);
            let from = projection.trim().map(|from| RecordSeq::from(from).get());
            let kept: Vec<_> = (projection.messages.iter())
                .map(|kept| kept.sequence.get())
                .collect();
            (from, kept)
        };
        // The older side holds only a distant cut; the nearer one is newer.
        let ids = ["d", "b", "a", "c", "g", "f", "h", "e"];
        let mut long = vec![
            text_message("prompt"),
            text_message("Do not publish"),
            calls(&ids),
        ];
        long.extend(ids.iter().rev().map(|id| result(id)));
        long.extend([calls(&["i"]), result("i"), text_message("late")]);
        // Extending a partial exchange changes provider order, never the journal
        // sequence or any earlier request that a provider might still hold.
        let mut live = projection(&long[..5]);
        let first = live.context(None);
        let complete = projection(&long);
        live.messages.extend_from_slice(&complete.messages[5..]);
        let rendered = live.context(None);
        assert_eq!(rendered, live.context(None));
        assert_eq!(live, complete);
        assert_eq!(first, projection(&long[..5]).context(None));
        let batches = rendered.iter().filter_map(|entry| match entry {
            Entry::Message(skyhook_display::provider::protocol::Message::Tool(batch)) => Some(
                batch
                    .iter()
                    .map(|item| item.call_id.as_str())
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        });
        assert_eq!(batches.collect::<Vec<_>>(), [ids.to_vec(), vec!["i"]]);
        assert_eq!(trimmed(&long), (Some(12), vec![1, 2, 12, 13, 14]));
        // A call that opens the history keeps its results.
        let opened = [
            calls(&["a"]),
            result("a"),
            calls(&["b"]),
            result("b"),
            text_message("last"),
        ];
        assert_eq!(trimmed(&opened), (Some(5), vec![1, 2, 5]));
        // One exchange after the opening message cannot be split.
        let single = [
            text_message("prompt"),
            calls(&["a", "b"]),
            result("a"),
            result("b"),
        ];
        assert_eq!(trimmed(&single), (None, vec![1, 2, 3, 4]));
        // Reconstruction resumes only where a trim could have cut.
        for from in [2u64, 3, 4] {
            assert!(!projection(&opened).trim_from(RecordSeq::new(from).message()));
        }
        assert!(projection(&opened).trim_from(RecordSeq::new(5).message()));
    }

    #[tokio::test]
    async fn replay_preserves_context_boundaries_and_image_payloads() {
        use crate::session::Schema;
        use crate::session::tests::host;
        use skyhook_display::provider::protocol::StateLifetime;
        use skyhook_display::session::UserPart;
        let TestRuntime {
            root: directory,
            store,
            agent,
            ..
        } = TestRuntime::new().await;
        let child = agent.child(1);
        let child_start = crate::session::tests::agent_started(directory.path());
        store.append(child.clone(), child_start).await.unwrap();
        let png = crate::tests::png(b"image payload").await;
        let image = store
            .store_image(Some("test.png".into()), png.clone())
            .await
            .unwrap();
        let notes = skyhook_media::AttachmentRef::Text(skyhook_media::TextRef {
            file: Some("notes.txt".into()),
            blob: store.store_blob(b"notes").await.unwrap(),
        });
        let user = Message::User(vec![
            UserPart::Text {
                text: "inspect".into(),
            },
            UserPart::Attachment {
                attachment: skyhook_media::AttachmentRef::Image(image.clone()),
            },
            UserPart::Attachment {
                attachment: notes.clone(),
            },
        ]);
        // Opaque to the journal: nesting, key order, numbers and escapes must survive.
        let payload =
            json!({"signature":"pre\"serve\u{e9}","a":[1.5,{"z":null,"b":-0.0}],"n":1e300});
        let replay = envelope(
            ReplayFormat::Messages,
            "original-model",
            payload.clone(),
            Binding::Free,
        );
        let reasoning = AssistantItem::reasoning("reasoning-item", 0, "reasoning", Some(replay));
        let read = ToolCall::new("read-1", "read", json!({})).unwrap();
        let assistant = Message::Assistant(vec![
            reasoning,
            AssistantItem::tool_call("read-item", 1, read),
        ]);
        let tool = Message::Tool(ToolResult {
            call_id: "read-1".into(),
            name: "read".into(),
            result: payload.into(),
            images: vec![image.clone()],
            is_error: false,
        });
        let append =
            async |agent: &AgentId, event| store.append(agent.clone(), event).await.unwrap();
        let mut sources = Vec::new();
        for message in [&user, &assistant, &tool] {
            sources.push(append(&agent, committed(message.clone())).await.sequence);
        }
        let original = context(
            ModelPurpose::Agent,
            "original-provider",
            "original-model",
            "original instructions",
        );
        let SessionEvent::ModelContext { context: template } = &original else {
            unreachable!()
        };
        let template = template.template();
        let context_record = append(&agent, original.clone()).await;
        let child_context = append(&child, original).await;
        append(&child, committed(text_message("child only"))).await;
        let history_lifetime = HistoryLifetime::Detached;
        let request = requested_history(
            context_record.sequence,
            None,
            &sources,
            "exact call-time state",
            history_lifetime,
        );
        let call = append(&agent, request).await;
        let changed = context(
            ModelPurpose::Agent,
            "new-provider",
            "new-model",
            "new instructions",
        );
        append(&agent, changed).await;
        append(&agent, committed(text_message("future message"))).await;
        let id = store.id();
        drop(store);
        let sessions = directory.path().join("sessions");
        let store = SessionStore::open(&sessions, id, &host(), Schema::JOURNAL)
            .await
            .unwrap();
        let restored = store.reconstruct_model_request(call.sequence.request());
        let (model, mut restored) = restored.await.unwrap();
        assert_eq!(model.to_string(), "original-provider/test");
        let mut expected = template;
        let messages = [
            &user,
            &assistant,
            &tool,
            &text_message("exact call-time state"),
        ];
        expected.context = (messages.into_iter())
            .map(|message| message.entry(StateLifetime::Persisted))
            .collect();
        expected.history_lifetime = history_lifetime;
        assert_eq!(restored, expected);
        // Value equality ignores key order and the sign of zero; the wire bytes must not.
        let wire = |request: &ModelRequest| serde_json::to_string(&request.context).unwrap();
        assert_eq!(wire(&restored), wire(&expected));
        let mut cache = skyhook_media::LoadedBlobs::default();
        store.load_blobs(&mut restored, &mut cache).await.unwrap();
        store.load_blobs(&mut expected, &mut cache).await.unwrap();
        assert_eq!(restored, expected);
        assert_eq!(restored.blobs.get(&image.blob).unwrap(), png.bytes());
        let skyhook_media::AttachmentRef::Text(notes) = notes else {
            panic!("text attachment")
        };
        assert_eq!(restored.blobs.text(&notes).unwrap(), "notes");

        for (sequence, expected) in [
            (RecordSeq::new(0).request(), ReplayError::NotFound),
            (child_context.sequence.request(), ReplayError::NotRequest),
        ] {
            assert_matches!(store.reconstruct_model_request(sequence).await, Err(reason) if reason == expected);
        }
    }

    #[tokio::test]
    async fn bound_reasoning_does_not_survive_compaction() {
        let replay = |binding| {
            envelope(
                ReplayFormat::Messages,
                "model",
                json!({"signature":"opaque"}),
                binding,
            )
        };
        let (portable, bound) = (replay(Binding::Free), replay(Binding::Conversation));
        let message = |replay| {
            Message::Assistant(vec![
                AssistantItem::reasoning("bound", 0, "visible", replay),
                AssistantItem::reasoning("portable", 1, "kept", Some(portable.clone())),
                AssistantItem::text("said", 2, "answer"),
            ])
        };
        let (signed, stripped) = (message(Some(bound)), message(None));
        let (runtime, journaled) = projection_fixture(signed.clone()).await;
        let (store, agent) = (&runtime.store, &runtime.agent);
        let replayed = async |request: RecordSeq| {
            let replayed = store.reconstruct_model_request(request.request());
            replayed.await.unwrap().1
        };
        // Retained after each checkpoint, and sent without it by both summary requests.
        assert_eq!(projected(store, agent).await.messages[1].message, stripped);
        for (request, index) in [(journaled.first_summary, 0), (journaled.second_summary, 1)] {
            assert_eq!(
                replayed(request).await.context[index],
                stripped.entry(StateLifetime::Persisted)
            );
        }
        // Bound reasoning after the latest checkpoint is kept; replay matches projection.
        let latest = append(&runtime, committed(signed.clone())).await;
        let agent_context = context(ModelPurpose::Agent, "provider", "model", "system");
        let agent_context = append(&runtime, agent_context).await;
        let lifetime = HistoryLifetime::Extends;
        let (plan, steering) = (journaled.plan, journaled.steering);
        let state = |sources: &[RecordSeq]| {
            requested_history(
                agent_context,
                Some(journaled.second),
                sources,
                "state",
                lifetime,
            )
        };
        let before = append(&runtime, state(&[plan, steering, latest])).await;
        let projection = projected(store, agent).await;
        assert_eq!(projection.messages[3].message, signed);
        let replays = |request: &ModelRequest, projection: &Projection| {
            (request.context).starts_with(&projection.clone().context(None))
        };
        assert!(replays(&replayed(before).await, &projection));
        // A mode switch changes the conversation too: bound reasoning before it is
        // dropped from later requests, while the earlier request replays as sent.
        append(&runtime, switch_mode()).await;
        let after = append(&runtime, committed(signed.clone())).await;
        let switched_request = state(&[plan, steering, latest, after]);
        let switched_request = append(&runtime, switched_request).await;
        let switched = projected(store, agent).await;
        assert_eq!(
            (&switched.messages[3].message, &switched.messages[4].message),
            (&stripped, &signed)
        );
        assert!(replays(&replayed(switched_request).await, &switched));
        assert!(replays(&replayed(before).await, &projection));
    }
}
