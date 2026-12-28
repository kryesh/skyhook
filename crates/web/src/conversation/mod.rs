//! What the conversation shows of one agent of a session: its transcript as the pages read
//! of it and the updates after them extend it, folded with what streams of its responses
//! into the items a person reads, in order. A window is opened from the transcript's last
//! page, read after the session is observed, so the updates that follow continue it; it is
//! extended at its start by the pages before it, and kept when the session is observed
//! again, the records it missed read into it from where it ends.
pub mod asking;
pub mod chat;
pub mod composer;
pub mod events;
pub mod pictures;
mod projection;
pub mod standing;
pub mod tools;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use skyhook_base::decode::Layer;
use skyhook_base::job::JobId;
use skyhook_config::target::TargetRef;
use skyhook_display::ChildPage;
use skyhook_display::config::effective::{Configuration, LoginShown, Origin, Signed};
use skyhook_display::config::row::Row;
use skyhook_display::identity::AgentId;
use skyhook_display::job::{JobEnvelope, JobRole, Nested};
use skyhook_display::provider::ProviderErrorKind;
use skyhook_display::provider::model::ProviderName;
use skyhook_display::provider::protocol::{AssistantItem, BlockRef, ItemKind};
use skyhook_display::reasoning::{self, ReasoningStatus};
use skyhook_display::session::{
    Applied, CompactionCheckpoint, CompactionFailure, ConversationPage, ConversationRecord,
    EventRecord, MessageSeq, ModelPurpose, ObservationSnapshot, ObservedResponse, PageFacts,
    Presented, RecordSeq, RequestFailure, RequestPhase, RequestRecord, RequestSeq, Sender,
    SessionEvent, Settlement, UserBlock,
};
use skyhook_media::AttachmentRef;

use events::Delivery;
pub use projection::{Changes, Items};
use tools::{RowKey, ToolRow};

/// Dismissals belong to a visit. Preparation can replace the opening warnings
/// with an updated list, so remember the messages, not their positions.
#[derive(Default)]
pub struct DismissedWarnings(HashSet<String>);

impl DismissedWarnings {
    pub fn dismiss(&mut self, lines: &[String]) {
        self.0.extend(lines.iter().cloned());
    }

    pub fn remaining(&self, lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .filter(|line| !self.0.contains(*line))
            .cloned()
            .collect()
    }
}

/// Windows read during this visit. Only the current one is drawn or streams responses.
/// Committed records already arrive for the whole session, so returning to a window
/// needs no read unless the session missed updates while it was away.
#[derive(Default)]
pub struct Windows {
    watched: Option<AgentId>,
    /// Lazily projected blocks of the watched agent's streaming responses.
    streams: HashMap<RequestSeq, Vec<Option<Vec<Item>>>>,
    held: HashMap<AgentId, Window>,
}

impl Windows {
    pub fn current(&self) -> Option<&Window> {
        self.held.get(self.watched.as_ref()?)
    }

    pub fn current_mut(&mut self) -> Option<&mut Window> {
        self.held.get_mut(self.watched.as_ref()?)
    }

    pub fn has(&self, agent: &AgentId) -> bool {
        self.held.contains_key(agent)
    }

    pub fn unheld(&mut self, jobs: Vec<JobEnvelope>) {
        for job in jobs {
            if let Some(window) = self.held.get_mut(&job.agent) {
                window.release(job);
            }
        }
    }

    pub fn observe(&mut self, record: &Arc<EventRecord>, applied: Applied, turn: Option<i64>) {
        if let Some(window) = self.held.get_mut(&record.agent) {
            window.observe(record, applied, turn);
        }
    }

    /// While following, wait for the requested window to reach the observation. Without
    /// a stream we can still return to any window we've read, as we last saw it.
    pub fn resume(&mut self, agent: &AgentId, entries: Option<u64>) -> bool {
        let Some(window) = self.held.get(agent) else {
            return false;
        };
        if entries.is_some_and(|entries| window.through() < entries) {
            return false;
        }
        self.watch(agent.clone());
        true
    }

    pub fn show(&mut self, fresh: Window) {
        let agent = fresh.agent.clone();
        let window = match self.held.remove(&agent) {
            Some(held) => held.rejoined(fresh),
            None => fresh,
        };
        self.held.insert(agent.clone(), window);
        self.watch(agent);
    }

    fn watch(&mut self, agent: AgentId) {
        if let Some(previous) = self.current_mut() {
            previous.index = None;
        }
        self.streams.clear();
        self.watched = Some(agent);
    }
}

/// One agent's transcript as it is held: consecutive records from an ordinal on, what
/// presenting them reads beyond them, and the jobs they name as they were read.
pub struct Window {
    agent: AgentId,
    /// The ordinal of the first record held.
    first: u64,
    records: VecDeque<ConversationRecord>,
    facts: PageFacts,
    jobs: HashMap<JobId, JobEnvelope>,
    /// The calls each script made, held apart from the records: what a streamed delta folds
    /// never reads them.
    calls: HashMap<JobId, Calls>,
    /// The records past those the window missed while its stream lagged, as the session
    /// observed again holds them, while the records missed are read.
    ahead: Option<Ahead>,
    /// Ranges already delivered to the watched pane.
    index: Option<projection::Index>,
}

/// Records past a gap in what a window holds: shown after it, joined to it once nothing is
/// missing between.
struct Ahead {
    /// The ordinal of its first record.
    first: u64,
    records: VecDeque<ConversationRecord>,
}

/// A prefix of a script's children in registration order (increasing job id). Pages
/// and live updates can overlap. A call appears once, never past a gap.
#[derive(Default)]
struct Calls {
    jobs: Vec<JobId>,
    more: bool,
    /// Calls told as they were made past what is held, while some before them are left to
    /// read: they join once none are.
    told: Vec<JobId>,
}

impl Calls {
    /// The calls of a script none of whose calls were read: all of them left to read.
    fn unread() -> Self {
        Self {
            more: true,
            ..Self::default()
        }
    }

    /// Take `jobs`, read after the call `after` (from the first where none), and whether any
    /// follow them. A page that does not begin at the first or at a call held is left; what
    /// is held keeps its own word on what follows where it reaches past the page.
    fn read(&mut self, after: Option<JobId>, jobs: impl IntoIterator<Item = JobId>, more: bool) {
        if after.is_some_and(|after| self.jobs.binary_search(&after).is_err()) {
            return;
        }
        let held = self.jobs.last().copied();
        let mut end = after;
        for job in jobs {
            end = Some(job);
            if self.jobs.last().is_none_or(|last| job > *last) {
                self.jobs.push(job);
            }
        }
        if end >= held {
            self.more = more;
        }
        self.settle();
    }

    /// A call told as the script made it.
    fn made(&mut self, job: JobId) {
        if let Err(at) = self.told.binary_search(&job) {
            self.told.insert(at, job);
        }
        self.settle();
    }

    /// A call told that is held already is the same call, and leaves what was told.
    fn settle(&mut self) {
        let last = self.jobs.last().copied();
        self.told.retain(|job| Some(*job) > last);
        if !self.more {
            self.jobs.append(&mut self.told);
        }
    }
}

/// The rows a script's calls were last drawn as, each with the job it was made from and
/// whether an approval was asked of it: a row is made again only as those change, and a row
/// that stands is the same row, compared by what it is.
#[derive(Default)]
pub struct Drawn(HashMap<JobId, (JobEnvelope, bool, Arc<ToolRow>)>);

/// What shows under a script's row: a row for each call held, as deep as calls show, and
/// where a script's calls are left to read, which reads them as it comes into view.
#[derive(Clone, Debug, PartialEq)]
pub enum Under {
    /// The script that issued this call and the call itself.
    Row(JobId, Arc<ToolRow>),
    /// The calls of the script with this job left to read, after the last one held.
    More(JobId, Option<JobId>),
}

impl Window {
    /// The window of `agent`'s transcript `page`, the last, holds, with the `jobs` read
    /// beside it and the first `calls` of each script among them.
    pub fn opened(
        agent: AgentId,
        page: ConversationPage,
        jobs: Vec<JobEnvelope>,
        calls: Vec<ChildPage>,
    ) -> Self {
        let ConversationPage {
            first,
            records,
            facts,
        } = page;
        let mut window = Self {
            agent,
            first,
            records: records.into(),
            facts,
            jobs: jobs.into_iter().map(|job| (job.id, job)).collect(),
            calls: HashMap::new(),
            ahead: None,
            index: None,
        };
        window.read_calls(calls);
        window
    }

    /// Merge pages into the prefix held for each script, whether read beside the transcript
    /// or the Jobs list. A job the observation let go of while a page was in flight already
    /// has its final state.
    pub fn read_calls(&mut self, pages: Vec<ChildPage>) {
        for ChildPage {
            parent,
            after,
            jobs,
            more,
        } in pages
        {
            let calls = self.calls.entry(parent).or_insert_with(Calls::unread);
            calls.read(after, jobs.iter().map(|job| job.id), more);
            for job in jobs {
                self.jobs.entry(job.id).or_insert(job);
            }
        }
    }

    /// The calls under a row, in job id order, and whether any are left to read. A script
    /// not served a page yet has all its calls left to read.
    pub fn children(&self, parent: &JobEnvelope) -> (&[JobId], bool) {
        match self.calls.get(&parent.id) {
            Some(calls) => (&calls.jobs, calls.more),
            None => (&[], parent.spec.role == JobRole::Script),
        }
    }

    /// Where the calls of the script with job `parent` are left to read from: after the
    /// last held, or from its first.
    pub fn calls_after(&self, parent: JobId) -> Option<Option<JobId>> {
        match self.calls.get(&parent) {
            Some(calls) if !calls.more => None,
            calls => Some(calls.and_then(|calls| calls.jobs.last().copied())),
        }
    }

    /// What shows under the row of the script with job `parent` as `live` stands, each row
    /// as `drawn` holds it where its job has not changed since.
    pub fn under(
        &self,
        live: &ObservationSnapshot,
        parent: JobId,
        drawn: &mut Drawn,
    ) -> Vec<Under> {
        let approving = live.views.approval_jobs().collect();
        let mut under = Vec::new();
        self.push_under(live, parent, 1, &approving, drawn, &mut under);
        under
    }

    fn push_under(
        &self,
        live: &ObservationSnapshot,
        parent: JobId,
        depth: usize,
        approving: &HashSet<JobId>,
        drawn: &mut Drawn,
        under: &mut Vec<Under>,
    ) {
        let Some(script) = self.job(live, parent) else {
            return;
        };
        let (calls, more) = self.children(script);
        for job in calls {
            let Some(envelope) = self.job(live, *job) else {
                continue;
            };
            let asks = approving.contains(job);
            let row = match drawn.0.get(job) {
                Some((made, asked, row)) if made == envelope && *asked == asks => row.clone(),
                _ => {
                    let row = Arc::new(ToolRow::job(envelope, depth, asks));
                    drawn.0.insert(*job, (envelope.clone(), asks, row.clone()));
                    row
                }
            };
            under.push(Under::Row(parent, row));
            if Nested::at(depth).children {
                self.push_under(live, *job, depth + 1, approving, drawn, under);
            }
        }
        if more {
            under.push(Under::More(parent, calls.last().copied()));
        }
    }

    pub fn agent(&self) -> &AgentId {
        &self.agent
    }

    /// The ordinal the page before the first held ends at, while one is left.
    pub fn earlier(&self) -> Option<u64> {
        (self.first > 0).then_some(self.first)
    }

    /// Whether it holds the record `record`.
    pub fn holds(&self, record: RecordSeq) -> bool {
        (self.records)
            .binary_search_by_key(&record, ConversationRecord::sequence)
            .is_ok()
    }

    /// Whether it holds no record.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty() && self.ahead.is_none()
    }

    /// The ordinal past the last record held before any gap.
    fn end(&self) -> u64 {
        self.first + self.records.len() as u64
    }

    /// The next ordinal, including records already held beyond a gap.
    fn through(&self) -> u64 {
        match &self.ahead {
            Some(ahead) => ahead.first + ahead.records.len() as u64,
            None => self.end(),
        }
    }

    /// Where the records it missed while its stream lagged are left to read from, while
    /// some are.
    pub fn missed(&self) -> Option<u64> {
        self.ahead.as_ref().map(|_| self.end())
    }

    /// Hold `page`, read from where the records it missed begin, with the `jobs` read
    /// beside it and the first `calls` of each script among them, joining what is ahead once
    /// nothing is missing between. A page that begins before its end was read already and
    /// is left; one that begins past it, or holds nothing, says the records missed are no
    /// longer there to read, so the window goes on from what is ahead.
    pub fn fill(&mut self, page: ConversationPage, jobs: Vec<JobEnvelope>, calls: Vec<ChildPage>) {
        let Some(ahead) = self.ahead.take() else {
            return;
        };
        let end = self.end();
        let ConversationPage {
            first,
            records,
            facts,
        } = page;
        if first < end {
            self.ahead = Some(ahead);
            return;
        }
        if first > end || records.is_empty() {
            self.index = None;
            (self.first, self.records) = (ahead.first, ahead.records);
            return;
        }
        let before = (ahead.first - first).min(records.len() as u64) as usize;
        self.reconcile(facts);
        self.records.extend(records.into_iter().take(before));
        for job in jobs {
            self.release(job);
        }
        self.read_calls(calls);
        if self.end() == ahead.first {
            self.records.extend(ahead.records);
        } else {
            self.ahead = Some(ahead);
        }
    }

    /// `fresh`, the last page read again as the session is joined again, after what this
    /// holds before it: where it starts within or at the end of what is held, the pages read
    /// before stay, so the reader keeps their place; past it, it holds `fresh` alone.
    pub fn rejoined(mut self, fresh: Self) -> Self {
        let end = self.end();
        if fresh.agent != self.agent || fresh.first < self.first {
            return fresh;
        }
        self.index = None;
        self.reconcile(fresh.facts);
        match fresh.first <= end {
            true => {
                self.records.truncate((fresh.first - self.first) as usize);
                self.records.extend(fresh.records);
                self.ahead = None;
            }
            // Records were missed between: what is held stays, and they are read into it.
            false => {
                self.ahead = Some(Ahead {
                    first: fresh.first,
                    records: fresh.records,
                })
            }
        }
        self.jobs.extend(fresh.jobs);
        // What the reader read of a script's calls stays; what the script made while nothing
        // was told is left to read past it, unless a fresh page reaches past it.
        for calls in self.calls.values_mut() {
            calls.more = true;
        }
        for (parent, fresh) in fresh.calls {
            let calls = self.calls.entry(parent).or_insert_with(Calls::unread);
            calls.read(None, fresh.jobs, fresh.more);
        }
        self
    }

    /// A missed record can settle a row in the retained prefix.
    fn reconcile(&mut self, facts: PageFacts) {
        if let Some(index) = &mut self.index {
            for &request in facts.requests.keys() {
                index.changed(request.into());
            }
            for (message, _) in facts.results.keys().chain(&facts.admitted) {
                index.changed((*message).into());
            }
        }
        self.facts.merge_conversation(facts);
    }

    /// Hold `page`, read before the first record held, ahead of what it holds, with the
    /// `jobs` read beside it and the first `calls` of each script among them. A page that
    /// does not end where the window starts is not the one before it, and is left.
    pub fn prepend(
        &mut self,
        page: ConversationPage,
        jobs: Vec<JobEnvelope>,
        calls: Vec<ChildPage>,
    ) {
        let ConversationPage {
            first,
            records,
            facts,
        } = page;
        if first + records.len() as u64 != self.first {
            return;
        }
        self.first = first;
        for record in records.into_iter().rev() {
            self.records.push_front(record);
        }
        self.facts.merge_conversation(facts);
        for job in jobs {
            self.jobs.entry(job.id).or_insert(job);
        }
        self.read_calls(calls);
    }

    /// Fold an update's `record`, which the observation applied as `applied` says, its
    /// agent's open turn having begun at `turn`: the next record of the agent's
    /// transcript is held, and what it decides of the records held is read.
    pub fn observe(&mut self, record: &Arc<EventRecord>, applied: Applied, turn: Option<i64>) {
        self.unheld(applied.unheld);
        if let Some(index) = &mut self.index {
            for request in applied.requests {
                index.changed(request.into());
            }
            if let Some((request, _)) = &applied.superseded {
                index.changed((*request).into());
            }
        }
        if let Some((request, superseded)) = applied.superseded {
            self.facts.requests.insert(request, superseded);
        }
        if record.agent != self.agent {
            return;
        }
        // A call a script makes joins its calls as they hold it; a new script has made none
        // yet.
        if let SessionEvent::JobCreated { job, spec, .. } = &record.event {
            if let Some(parent) = spec.parent.filter(|_| spec.nests()) {
                self.calls
                    .entry(parent)
                    .or_insert_with(Calls::unread)
                    .made(*job);
            }
            if spec.role == JobRole::Script {
                self.calls.entry(*job).or_default();
            }
        }
        // The next record joins what is ahead of a gap where there is one.
        if applied.entry != Some(self.through()) {
            return;
        }
        let from = self.records.front().map(ConversationRecord::sequence);
        let holds = |at: RecordSeq| self.first == 0 || from.is_some_and(|from| at >= from);
        let call = self
            .facts
            .observe_conversation(record, applied.fact, turn, holds);
        if let Some((message, _)) = call
            && let Some(index) = &mut self.index
        {
            index.changed(message.into());
        }
        let record = ConversationRecord::project(record);
        match &mut self.ahead {
            Some(ahead) => ahead.records.push_back(record),
            None => self.records.push_back(record),
        }
    }

    /// Keep `jobs`, which the session let go of, as they left them.
    pub fn unheld(&mut self, jobs: Vec<JobEnvelope>) {
        for job in jobs {
            self.release(job);
        }
    }

    fn release(&mut self, job: JobEnvelope) {
        if let Some(index) = &mut self.index {
            index.job(job.id);
        }
        self.jobs.insert(job.id, job);
    }

    fn request<'a>(
        &'a self,
        live: &'a ObservationSnapshot,
        request: RequestSeq,
    ) -> Option<&'a RequestRecord> {
        live.requests
            .freshest(request, self.facts.requests.get(&request))
    }

    /// A job as the session last showed it.
    pub fn job<'a>(&'a self, live: &'a ObservationSnapshot, job: JobId) -> Option<&'a JobEnvelope> {
        live.jobs.get(&job).or_else(|| self.jobs.get(&job))
    }

    fn source(
        &self,
        live: &ObservationSnapshot,
        at: u64,
        completions: &HashMap<MessageSeq, u64>,
        caller: Option<&TargetRef>,
        approving: impl Fn(JobId) -> bool,
    ) -> Source {
        let mut folded = Source::default();
        let record = self.record(at);
        let seq = record.sequence();
        match record.presented() {
            Presented::Job(job) => {
                let resident = live.jobs.get(&job);
                folded.resident = resident.is_some();
                if let Some(job) = resident.or_else(|| self.jobs.get(&job)) {
                    folded.row(ToolRow::job(job, 0, approving(job.id)));
                }
            }
            Presented::Request => {
                let request = seq.request();
                let Some(record) = self.request(live, request) else {
                    return folded;
                };
                if record.purpose == ModelPurpose::Agent {
                    // What streamed shows until the message it committed does.
                    let at = (self.agent.clone(), request);
                    let streaming = match record.phase {
                        RequestPhase::Open { message, .. } => message.is_none(),
                        RequestPhase::Completed { reply: Some(_), .. } => false,
                        _ => live.views.responses.contains_key(&at),
                    };
                    if streaming {
                        folded.stream = Some(Box::new(at));
                    }
                }
                if let Some(failure) = Failure::of_request(record) {
                    folded.push(Key::Failed(seq), Kind::Failure(failure));
                }
            }
            Presented::User(record, parts) => {
                let ran = std::cell::LazyCell::new(|| self.ran_after(live, at + 1..self.through()));
                for (index, part) in parts.iter().enumerate() {
                    let key = Key::Part(seq, index);
                    let kind = match part.block(&self.agent) {
                        UserBlock::Input(sender, text) => Kind::User {
                            sender,
                            text: text.into(),
                            at: record.timestamp_millis,
                            ran: (*ran).clone(),
                        },
                        UserBlock::Attachment(attachment) => Kind::Attachment(attachment.clone()),
                        UserBlock::JobEvents(events) => {
                            if !events.is_empty() {
                                folded.delivery(Delivery {
                                    record: Arc::clone(record),
                                    index,
                                });
                            }
                            continue;
                        }
                        UserBlock::Compaction(_) => continue,
                        UserBlock::Note(text) => Kind::Note(text),
                    };
                    folded.push(key, kind);
                }
            }
            Presented::Assistant(reply) => {
                let items = reply.items;
                let message = seq.message();
                let answer = self.facts.answers.get(&message);
                let completed =
                    completions
                        .get(&message)
                        .and_then(|&at| match self.record(at).presented() {
                            Presented::Completed { at, reasoning, .. } => Some((at, reasoning)),
                            _ => None,
                        });
                let spans = completed.map(|(_, reasoning)| reasoning);
                let source = answer.map_or(seq, |answer| answer.request.into());
                for item in items {
                    match item {
                        AssistantItem::Reasoning { id, blocks, .. } => {
                            let span =
                                spans.and_then(|spans| spans.iter().find(|span| span.item == *id));
                            // Timing belongs to the item, not each block in it.
                            let mut blocks = blocks
                                .iter()
                                .filter(|block| !block.text.trim().is_empty())
                                .peekable();
                            while let Some(block) = blocks.next() {
                                let timed = span.filter(|_| blocks.peek().is_none());
                                let ran =
                                    (timed.map(|span| span.began), timed.map(|span| span.ended));
                                let key = Key::Response(source, block.reference(id));
                                folded.reasoning(key, &block.text, ReasoningStatus::Complete, ran);
                            }
                        }
                        AssistantItem::Text { id, blocks, .. } => {
                            for block in blocks.iter().filter(|block| !block.text.trim().is_empty())
                            {
                                let key = Key::Response(source, block.reference(id));
                                folded.push(key, Kind::Text(block.text.as_str().into()));
                            }
                        }
                        AssistantItem::ToolCall { call, .. } => {
                            let made = (message, call.id().to_owned());
                            if !self.facts.admitted.contains(&made) {
                                let result = self.facts.results.get(&made);
                                folded.row(ToolRow::call(message, call, result, caller));
                            }
                        }
                    }
                }
                if reply.answers()
                    && let Some(request) =
                        answer.and_then(|answer| self.request(live, answer.request))
                {
                    // Settled, a request says how long it took; else its completion does.
                    let completed = completed.map(|(at, _)| at - request.requested_millis);
                    let took = request.took_millis().or(completed);
                    folded.push(
                        Key::Answered(seq),
                        Kind::Answered {
                            model: request.profile.name.to_string(),
                            took,
                            text: AnswerText(record.clone()),
                        },
                    );
                }
            }
            Presented::AgentFailed(failure, at) if !self.facts.reported.contains(&seq) => {
                let failure = Failure {
                    title: skyhook_display::words::TURN_FAILED,
                    summary: String::new(),
                    at,
                    lines: vec![(String::new(), failure.to_string())],
                    unauthenticated: None,
                };
                folded.push(Key::Failed(seq), Kind::Failure(failure));
            }
            Presented::Status(message) => {
                folded.push(Key::Part(seq, 0), Kind::Status(message.to_owned()));
            }
            Presented::Compaction(_) => {
                let checkpoint = Checkpoint(record.clone());
                folded.push(Key::Part(seq, 0), Kind::Compaction(checkpoint));
            }
            Presented::CompactionFailed(_) => {
                let said = CompactionFailure::STATUS.to_owned();
                folded.push(Key::Part(seq, 0), Kind::Status(said));
            }
            _ => {}
        }
        folded
    }

    /// The mode and model the turn of the user message at `at` ran on: its first request,
    /// or, before one is made, what the agent runs on now.
    fn ran_after(&self, live: &ObservationSnapshot, range: std::ops::Range<u64>) -> Option<Ran> {
        let after =
            self.ordinals(range)
                .map(|at| self.record(at))
                .find_map(|record| match record {
                    ConversationRecord::Request(seq) => {
                        let request = self.request(live, seq.request())?;
                        (request.purpose == ModelPurpose::Agent).then_some(request)
                    }
                    _ => None,
                });
        let request = after.or_else(|| {
            let latest = live.requests.latest(&self.agent)?;
            self.request(live, latest)
        })?;
        Some(Ran {
            mode: request.mode.as_ref().map(ToString::to_string),
            model: request.profile.name.to_string(),
        })
    }
}

/// What one record contributes. A request's response, if still live, precedes its failure.
#[derive(Default, PartialEq)]
struct Source {
    // Don't reserve an agent and request key in every historical source.
    stream: Option<Box<(AgentId, RequestSeq)>>,
    resident: bool,
    rows: Vec<Item>,
}

impl Source {
    fn empty(&self) -> bool {
        self.stream.is_none() && self.rows.is_empty()
    }

    fn unauthenticated(&self) -> bool {
        self.rows.iter().any(|item| matches!(&item.kind, Kind::Failure(failure) if failure.unauthenticated.is_some()))
    }

    fn push(&mut self, key: Key, kind: Kind) {
        self.append(Item { key, kind });
    }

    fn append(&mut self, item: Item) {
        // Most records and display ranges have one or two items. Don't
        // keep space for several extra items in every one of them.
        if self.rows.len() < 2 {
            self.rows.reserve_exact(1);
        }
        self.rows.push(item);
    }

    fn row(&mut self, row: ToolRow) {
        match self.rows.last_mut() {
            Some(Item {
                kind: Kind::Tools(rows),
                ..
            }) => rows.push(Arc::new(row)),
            _ => self.push(
                Key::Tools(row.key.clone()),
                Kind::Tools(vec![Arc::new(row)]),
            ),
        }
    }

    fn delivery(&mut self, batch: Delivery) {
        match self.rows.last_mut() {
            Some(Item {
                kind: Kind::Events(batches),
                ..
            }) => batches.push(batch),
            _ => self.push(batch.key(), Kind::Events(vec![batch])),
        }
    }

    fn extend(&mut self, rows: &[Item]) {
        for row in rows {
            match (self.rows.last_mut().map(|last| &mut last.kind), &row.kind) {
                (Some(Kind::Tools(run)), Kind::Tools(more)) => run.extend_from_slice(more),
                (Some(Kind::Events(run)), Kind::Events(more)) => run.extend_from_slice(more),
                _ => self.append(row.clone()),
            }
        }
    }

    fn response(
        &mut self,
        request: RequestSeq,
        response: &ObservedResponse,
        cached: Option<&mut Vec<Option<Vec<Item>>>>,
    ) {
        if matches!(response.settlement(), Some(Settlement::Committed(_))) {
            return;
        }
        let blocks = response.blocks();
        let project = |target: &mut Self, index: usize| {
            let block = &blocks[index];
            let key = Key::Response(request.into(), block.block.clone());
            let next = blocks.get(index + 1).map(|next| next.began);
            match block.kind {
                ItemKind::Reasoning => {
                    let status = match response.streaming(block) {
                        true => ReasoningStatus::Running { since: block.began },
                        false if response.incomplete() => ReasoningStatus::Incomplete,
                        false => ReasoningStatus::Complete,
                    };
                    let ran = (Some(block.began), next);
                    target.reasoning(key, &block.text, status, ran);
                }
                ItemKind::Text if !block.text.trim().is_empty() => {
                    target.push(key, Kind::Text(block.text.as_str().into()));
                }
                ItemKind::Text | ItemKind::ToolCall => {}
            }
        };
        if let Some(rows) = cached {
            rows.resize_with(blocks.len(), || None);
            for (index, held) in rows.iter_mut().enumerate() {
                let items = held.get_or_insert_with(|| {
                    let mut part = Source::default();
                    project(&mut part, index);
                    part.rows
                });
                self.rows.extend_from_slice(items);
            }
        } else {
            for index in 0..blocks.len() {
                project(self, index);
            }
        }
    }

    /// The block of reasoning `text` at `key` that stands as `status`, a part per section,
    /// its last part saying when the block began and ended as `ran` says.
    fn reasoning(
        &mut self,
        key: Key,
        text: &str,
        status: ReasoningStatus,
        (began, ended): (Option<i64>, Option<i64>),
    ) {
        let key = Arc::new(key);
        let parts = skyhook_display::reasoning::parts(text, status);
        let last = parts.len().saturating_sub(1);
        for (index, part) in parts.iter().enumerate() {
            let shown = match part.shown() {
                reasoning::Shown::Inline(line) => ReasoningShown::Inline(line.markdown()),
                reasoning::Shown::Folded { body, .. } => ReasoningShown::Folded {
                    title: (part.section.title_text())
                        .unwrap_or_else(|| skyhook_display::words::REASONING.to_owned()),
                    suffix: part.suffix(),
                    body: body.markdown(),
                },
            };
            let timed = index == last;
            let reasoning = Reasoning {
                shown,
                live: part.opens(),
                began: began.filter(|_| timed),
                ended: ended.filter(|_| timed),
            };
            let key = Key::Section(key.clone(), index);
            self.push(key, Kind::Reasoning(Arc::new(reasoning)));
        }
    }
}

/// One thing the conversation shows, named by what it was made from.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub key: Key,
    pub kind: Kind,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    /// A part of a record, at its place in it.
    Part(RecordSeq, usize),
    /// A native block, by its request or (without one) its committed message.
    Response(RecordSeq, BlockRef),
    /// A run of tool rows, by its first.
    Tools(RowKey),
    /// A section of a block of reasoning, by the block's key and the section's place in it.
    Section(Arc<Key>, usize),
    /// A chat summary has its own disclosure, independent of its first step.
    Steps(Box<Key>),
    /// The failure of a request, or of a turn no request's failure reports.
    Failed(RecordSeq),
    /// What answered a turn, after the message that did.
    Answered(RecordSeq),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// What the agent received, when, and the mode and model its turn ran on.
    User {
        sender: Sender,
        text: Arc<str>,
        at: i64,
        ran: Option<Ran>,
    },
    Attachment(AttachmentRef),
    Reasoning(Arc<Reasoning>),
    /// Text an agent wrote.
    Text(Arc<str>),
    Tools(Vec<Arc<ToolRow>>),
    /// Consecutive notifications as this agent received them.
    Events(Vec<Delivery>),
    /// A finished run of reasoning and tool rows in a chat.
    Steps {
        count: usize,
        steps: Vec<Item>,
    },
    Failure(Failure),
    /// What the session's host said, never part of any agent's context.
    Status(String),
    /// What the harness told the agent about the message below.
    Note(&'static str),
    /// A compaction: what triggered it, opening onto what its checkpoint holds.
    Compaction(Checkpoint),
    /// A turn's answer: the model that answered it, how long its request took, and its
    /// text.
    Answered {
        model: String,
        took: Option<i64>,
        text: AnswerText,
    },
}

/// A compaction's checkpoint, held by its record: comparing it need not walk its summary.
#[derive(Clone, Debug)]
pub struct Checkpoint(ConversationRecord);

impl PartialEq for Checkpoint {
    fn eq(&self, other: &Self) -> bool {
        self.0.sequence() == other.0.sequence()
    }
}

impl Checkpoint {
    pub fn get(&self) -> &CompactionCheckpoint {
        let Presented::Compaction(checkpoint) = self.0.presented() else {
            unreachable!("only a compaction holds a checkpoint")
        };
        checkpoint
    }
}

/// The copy action needs the whole answer, including whitespace-only blocks
/// between the visible ones. Join it only when the reader actually copies it.
#[derive(Clone, Debug)]
pub struct AnswerText(ConversationRecord);

impl PartialEq for AnswerText {
    fn eq(&self, other: &Self) -> bool {
        self.0.sequence() == other.0.sequence()
    }
}

impl AnswerText {
    pub fn joined(&self) -> String {
        let Presented::Assistant(reply) = self.0.presented() else {
            unreachable!("only a committed assistant message answers a request")
        };
        skyhook_display::provider::protocol::visible_text(reply.items)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ran {
    pub mode: Option<String>,
    pub model: String,
}

impl Ran {
    /// `general · anthropic/deep`, or the model alone.
    pub fn words(&self) -> String {
        match &self.mode {
            Some(mode) => format!("{mode} · {}", self.model),
            None => self.model.clone(),
        }
    }
}

/// A part of an agent's reasoning, whether it is still streaming and, on the last part,
/// when the block began and ended where that is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reasoning {
    pub shown: ReasoningShown,
    pub live: bool,
    pub began: Option<i64>,
    pub ended: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReasoningShown {
    /// One line of Markdown, with nothing to open.
    Inline(String),
    /// Folded under its title, what follows the title, then its body in Markdown.
    Folded {
        title: String,
        suffix: Option<&'static str>,
        body: String,
    },
}

impl Reasoning {
    /// How long it took, once it ended, or since when it has been going while it streams.
    pub fn time(&self) -> Option<Time> {
        match (self.began, self.ended, self.live) {
            (Some(began), Some(ended), _) => Some(Time::Took(ended - began)),
            (Some(began), None, true) => Some(Time::Since(began)),
            _ => None,
        }
    }
}

/// How long something took, in milliseconds, or the moment it has been running since
/// (epoch milliseconds), which a running clock counts up from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Time {
    Since(i64),
    Took(i64),
}

/// A turn that failed: its request, when, and what each run of its attempts returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub title: &'static str,
    /// The request's number, model and attempts where a request failed.
    pub summary: String,
    pub at: i64,
    pub lines: Vec<(String, String)>,
    /// The provider of the request, where its last attempt failed authenticating with it.
    pub unauthenticated: Option<ProviderName>,
}

/// A provider's sign-in that has lapsed, the layer of the configuration that keeps it, and
/// whether the reader can sign it in: their own layer's, or the system's to an admin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lapsed {
    pub provider: ProviderName,
    pub layer: Layer,
    pub signs_in: bool,
}

impl Failure {
    /// The failure of `request`, once it failed for good.
    fn of_request(request: &RequestRecord) -> Option<Self> {
        let RequestPhase::Failed { failure, at, .. } = &request.phase else {
            return None;
        };
        let lines = request
            .failures()
            .map(|run| (run.label(), run.error()))
            .collect();
        let unauthenticated = matches!(
            failure,
            RequestFailure::Model(skyhook_display::session::Failure::Provider(
                _,
                ProviderErrorKind::Authentication
            ))
        )
        .then(|| request.profile.name.provider.clone());
        let mut summary = format!("Request {} to {}", request.number, request.profile.name);
        if request.attempts > 1 {
            summary.push_str(&format!(", after {} attempts", request.attempts));
        }
        Some(Self {
            title: match request.purpose {
                ModelPurpose::Agent => skyhook_display::words::TURN_FAILED,
                ModelPurpose::Compaction => skyhook_display::words::REQUEST_FAILED,
            },
            summary,
            at: *at,
            lines,
            unauthenticated,
        })
    }

    /// The login it failed for lack of, where the configuration says now that the
    /// request's provider keeps none: the login of the layer the provider's entry is
    /// read from.
    pub fn lapsed(&self, configuration: &Configuration) -> Option<Lapsed> {
        let provider = self.unauthenticated.as_ref()?;
        let entry = (configuration.entries.iter()).find(|entry| match &entry.row {
            Row::Entry {
                machine: None,
                section,
                name,
            } => section.as_str() == "providers" && name.as_str() == provider.as_str(),
            _ => false,
        })?;
        let layer = match entry.layer {
            Origin::System => Layer::System,
            Origin::User => Layer::User,
            Origin::BuiltIn | Origin::Account(_) => return None,
        };
        let login = (configuration.logins.iter())
            .find(|login| login.layer == layer && login.provider == *provider)?;
        // A login the reader keeps is shown them whole; one shared with them, which only an
        // admin signs in, as whether it is usable.
        let signs_in = match login.login {
            LoginShown::Kept {
                signed: Signed::Out(_),
                ..
            } => true,
            LoginShown::Shared { usable: false } => false,
            LoginShown::Kept { .. } | LoginShown::Shared { .. } => return None,
        };
        Some(Lapsed {
            provider: provider.clone(),
            layer,
            signs_in,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use skyhook_display::identity::SessionId;
    use skyhook_display::job::{JobSpec, JobState, RunTiming};
    use skyhook_display::provider::model::ModelProfile;
    use skyhook_display::provider::protocol::{
        LiveResponse, ReasoningSpan, ResponseEvent, Step, Usage,
    };
    use skyhook_display::session::{
        AttemptRef, CompletedOutcome, Message, ProfileSnapshot, RequestNumber, UserPart,
    };
    use std::num::NonZeroU64;

    pub(crate) fn root() -> AgentId {
        AgentId::root(SessionId::from_bytes([7; 16]))
    }

    pub(crate) fn record(sequence: u64, event: SessionEvent) -> Arc<EventRecord> {
        Arc::new(EventRecord {
            sequence: RecordSeq::new(sequence),
            timestamp_millis: sequence as i64 * 1000,
            agent: root(),
            event,
        })
    }

    fn applied(entry: u64) -> Applied {
        Applied {
            entry: Some(entry),
            ..Applied::default()
        }
    }

    fn page(first: u64, records: Vec<Arc<EventRecord>>) -> ConversationPage {
        let mut facts = PageFacts::default();
        for record in &records {
            facts.observe_conversation(record, None, None, |_| true);
        }
        ConversationPage {
            first,
            records: records.iter().map(ConversationRecord::project).collect(),
            facts,
        }
    }

    fn user(text: &str) -> SessionEvent {
        SessionEvent::MessageCommitted {
            message: Message::User(vec![UserPart::Text { text: text.into() }]),
        }
    }

    fn assistant(items: Vec<AssistantItem>) -> SessionEvent {
        SessionEvent::MessageCommitted {
            message: Message::Assistant(items),
        }
    }

    fn completed(
        request: RequestSeq,
        message: MessageSeq,
        outcome: CompletedOutcome,
        span: Option<(i64, i64)>,
    ) -> SessionEvent {
        SessionEvent::ResponseCompleted {
            attempt: AttemptRef {
                request,
                attempt: 1,
            },
            message,
            outcome,
            reasoning: span
                .into_iter()
                .map(|(began, ended)| ReasoningSpan {
                    item: "r".parse().unwrap(),
                    began,
                    ended,
                })
                .collect(),
        }
    }

    fn tool_call(id: &str, position: u32, tool: &str) -> AssistantItem {
        let call = json!({"id": id, "name": tool, "arguments": {"path": "notes.txt"}});
        AssistantItem::tool_call(id, position, serde_json::from_value(call).unwrap())
    }

    fn requested() -> SessionEvent {
        SessionEvent::ModelRequested {
            context: RecordSeq::new(1),
            checkpoint: None,
            through: None,
            from: None,
            tail: Vec::new(),
            history_lifetime: Default::default(),
        }
    }

    /// A request of the root's in `phase`.
    pub(crate) fn request(phase: RequestPhase) -> RequestRecord {
        let limit = |tokens| NonZeroU64::new(tokens).unwrap();
        let model = "deep".parse().unwrap();
        let profile = ModelProfile::new(model, None, limit(128_000), limit(4096), false);
        RequestRecord {
            agent: root(),
            number: RequestNumber::FIRST,
            context: RecordSeq::new(1),
            purpose: ModelPurpose::Agent,
            profile: ProfileSnapshot {
                name: "stand/deep".parse().unwrap(),
                profile,
            },
            mode: Some("general".parse().unwrap()),
            through: None,
            requested_millis: 2_000,
            attempts: 1,
            usage: Usage::default(),
            retried: Vec::new(),
            phase,
            phased: RecordSeq::new(2),
        }
    }

    fn open_request() -> RequestRecord {
        request(RequestPhase::Open {
            attempt: 1,
            message: None,
            usage: None,
        })
    }

    fn completed_request(message: MessageSeq, at: i64) -> RequestRecord {
        request(RequestPhase::Completed {
            attempt: 1,
            at,
            usage: None,
            reply: Some(message),
        })
    }

    pub(crate) fn transition(job: &mut JobEnvelope, state: JobState, at: i64) {
        job.state = state;
        job.timing = job.timing.after(state, at);
    }

    /// The job a call `call` of the message at `message` started, done.
    pub(crate) fn job(number: u64, message: u64, call: &str) -> JobEnvelope {
        let spec: JobSpec = serde_json::from_value(json!({
            "parent": null,
            "origin": {"message": message, "call_id": call},
            "tool": "read",
            "role": "tool",
            "arguments": {"path": "notes.txt"},
            "output_schema": null,
            "accepts_input": false,
            "background": false,
            "location": {"target": "root", "workspace": "/w"},
        }))
        .unwrap();
        JobEnvelope {
            id: id(number),
            agent: root(),
            spec: Arc::new(spec),
            invocation: Default::default(),
            timing: RunTiming::Took {
                since: 3_000,
                until: 3_300,
            },
            state: JobState::Completed,
            images: Vec::new(),
            outcome: None,
            diagnostic: None,
            resumable: false,
            moved: None,
        }
    }

    fn id(value: u64) -> JobId {
        JobId::new(value).unwrap()
    }

    fn script(number: u64, message: u64) -> JobEnvelope {
        let mut script = job(number, message, "s");
        Arc::make_mut(&mut script.spec).role = JobRole::Script;
        script
    }

    fn nested(number: u64, parent: u64) -> JobEnvelope {
        let mut child = job(number, 0, "x");
        let spec = Arc::make_mut(&mut child.spec);
        spec.parent = Some(id(parent));
        spec.origin = None;
        child
    }

    fn created(job: &JobEnvelope) -> SessionEvent {
        SessionEvent::job_created(job.id, job.spec.clone())
    }

    fn projected(window: &mut Window, live: &ObservationSnapshot) -> Items {
        let mut changes = window.project(live, None);
        assert_eq!(changes.ranges.len(), 1);
        changes.ranges.pop().unwrap().1.into_items()
    }

    fn history(window: &mut Window, live: &ObservationSnapshot) -> Vec<Item> {
        window
            .project(live, None)
            .ranges
            .into_iter()
            .flat_map(|(_, patch)| patch.into_items().settled(false))
            .collect()
    }

    fn kinds(items: &[Item]) -> Vec<&'static str> {
        (items.iter())
            .map(|item| match &item.kind {
                Kind::User { .. } => "user",
                Kind::Attachment(_) => "attachment",
                Kind::Reasoning(_) => "reasoning",
                Kind::Text(_) => "text",
                Kind::Tools(_) => "tools",
                Kind::Events(_) => "events",
                Kind::Steps { .. } => "steps",
                Kind::Failure(_) => "failure",
                Kind::Status(_) => "status",
                Kind::Note(_) => "note",
                Kind::Compaction(_) => "compaction",
                Kind::Answered { .. } => "answered",
            })
            .collect()
    }

    #[test]
    fn dismissing_opening_warnings_leaves_new_messages_in_order() {
        let mut dismissed = DismissedWarnings::default();
        let first = ["route unavailable".to_owned(), "skill skipped".to_owned()];
        dismissed.dismiss(&first);
        let updated = [
            "server offline".to_owned(),
            first[1].clone(),
            "new warning".to_owned(),
            first[0].clone(),
        ];
        let shown = dismissed.remaining(&updated);
        assert_eq!(shown, ["server offline", "new warning"]);
        dismissed.dismiss(&shown);
        assert!(dismissed.remaining(&updated).is_empty());
    }

    /// The calls of a response and the jobs they started are one run of rows: a call a job
    /// ran shows as that job's row, a call none ran as itself; the user's turn says what
    /// it ran on, finished reasoning the titles of its sections and how long it streamed.
    #[test]
    fn a_turn_folds_into_its_message_reasoning_and_one_run_of_tool_rows() {
        let reasoning = AssistantItem::reasoning("r", 0, "**Reading**\n\nlooking", None);
        let first = tool_call("a", 1, "read");
        let second = tool_call("b", 1, "script");
        let message = RecordSeq::new(3).message();
        let request_at = RecordSeq::new(2).request();
        let completed = completed(
            request_at,
            message,
            CompletedOutcome::ToolUse,
            Some((2_000, 16_000)),
        );
        let read = job(1, 3, "a");
        let records = vec![
            record(1, user("read both")),
            record(2, requested()),
            record(3, assistant(vec![reasoning, first, second])),
            record(4, completed),
            record(5, created(&read)),
        ];
        let mut window = Window::opened(root(), page(0, records), vec![read], Vec::new());
        let requested = request(RequestPhase::Requested);
        window.facts.requests.insert(request_at, requested);
        let live = ObservationSnapshot::default();
        let items = history(&mut window, &live);
        assert_eq!(kinds(&items), ["user", "reasoning", "tools"]);
        let Kind::User { ran, .. } = &items[0].kind else {
            unreachable!()
        };
        let ran = ran.as_ref().map(Ran::words);
        assert_eq!(ran.as_deref(), Some("general · stand/deep"));
        let Kind::Reasoning(reasoning) = &items[1].kind else {
            unreachable!()
        };
        let folded = ReasoningShown::Folded {
            title: "Reading".into(),
            suffix: None,
            body: "looking".into(),
        };
        assert_eq!((&reasoning.shown, reasoning.live), (&folded, false));
        assert_eq!(reasoning.time(), Some(Time::Took(14_000)));
        let Kind::Tools(rows) = &items[2].kind else {
            unreachable!()
        };
        assert_eq!(
            rows[0].line.summary.subject,
            skyhook_display::tool::hints::Subject::Script
        );
        let rows: Vec<_> = rows
            .iter()
            .map(|row| (row.key.clone(), row.line.status.state))
            .collect();
        let job_row = (RowKey::Job(id(1)), JobState::Completed);
        let call_row = (RowKey::Call(message, "b".to_owned()), JobState::Queued);
        assert_eq!(rows, [call_row, job_row]);
    }

    /// One turn can span many requests without a line of prose breaking a
    /// tool run. The sources change independently even within that one run.
    #[test]
    fn a_long_script_run_updates_one_call_without_replaying_the_others() {
        use skyhook_display::session::{Fact, RecordedRun};

        let mut live = ObservationSnapshot::default();
        let mut window = Window::opened(
            root(),
            page(0, vec![record(1, user("inspect"))]),
            vec![],
            vec![],
        );
        let mut items = projected(&mut window, &live);
        let draw = |window: &mut Window, live: &ObservationSnapshot, items: &mut Items| {
            let mut changes = window.project(live, None);
            assert_eq!(changes.ranges.len(), 1);
            changes.ranges.pop().unwrap().1.apply(items);
        };
        let append = |window: &mut Window, event, requests, fact| {
            let entry = window.end();
            window.observe(
                &record(entry + 1, event),
                Applied {
                    requests,
                    fact,
                    ..applied(entry)
                },
                None,
            );
        };
        let mut scripts = Vec::new();
        for n in 0..64 {
            let at = RecordSeq::new(window.end() + 1).request();
            let message = RecordSeq::new(window.end() + 2).message();
            window.facts.requests.insert(at, open_request());
            append(&mut window, requested(), vec![at], None);
            draw(&mut window, &live, &mut items);
            assert!(items.streaming());
            let call = tool_call("s", 0, "script");
            append(
                &mut window,
                assistant(vec![call]),
                vec![at],
                Some(Fact::Answers(at)),
            );
            window
                .facts
                .requests
                .insert(at, completed_request(message, 5_000));
            append(
                &mut window,
                completed(at, message, CompletedOutcome::ToolUse, None),
                vec![at],
                None,
            );
            draw(&mut window, &live, &mut items);
            assert!(!items.streaming());
            let mut script = script(2 * n + 1, message.get());
            if n == 0 {
                transition(&mut script, JobState::Running, 3000);
                live.jobs.insert(script.id, script.clone());
            } else {
                window.unheld(vec![script.clone()]);
            }
            append(&mut window, created(&script), vec![], None);
            draw(&mut window, &live, &mut items);
            let child = nested(2 * n + 2, script.id.get());
            append(
                &mut window,
                SessionEvent::JobCreated {
                    job: child.id,
                    spec: child.spec.clone(),
                    recorded: Some(RecordedRun {
                        started: 3100,
                        ended: 3300,
                    }),
                },
                vec![],
                None,
            );
            assert_eq!(window.children(&script), (&[child.id][..], false));
            window.unheld(vec![child]);
            assert!(window.project(&live, None).ranges.is_empty());
            scripts.push(script.id);
        }
        let before = items.settled(false);
        assert_eq!(kinds(&before), ["user", "tools"]);
        assert!(matches!(before[0].kind, Kind::User { ran: Some(_), .. }));
        let Kind::Tools(rows) = &before[1].kind else {
            unreachable!()
        };
        assert_eq!(
            rows.iter()
                .filter_map(|row| row.job_id())
                .collect::<Vec<_>>(),
            scripts
        );
        assert!(items.resident());
        let mut first = live.jobs.remove(&scripts[0]).unwrap();
        transition(&mut first, JobState::Completed, 8000);
        window.unheld(vec![first]);
        draw(&mut window, &live, &mut items);
        assert!(!items.resident());
        let after = items.settled(false);
        let Kind::Tools(updated) = &after[1].kind else {
            unreachable!()
        };
        assert!(updated[0].line.status.state.is_terminal());
        assert_eq!(rows[1..], updated[1..]);
        window.index = None;
        assert_eq!(after, history(&mut window, &live));
        // A line of prose seals the run, so Chat can fold it even while
        // the agent is working. The disclosure key stays with the first job.
        let text = AssistantItem::text("note", 0, "Moving on.");
        append(&mut window, assistant(vec![text]), vec![], None);
        let changes = window.project(&live, None);
        let Ok([(_, seal), (_, next)]) = <[_; 2]>::try_from(changes.ranges) else {
            unreachable!()
        };
        seal.apply(&mut items);
        let next = next.into_items();
        assert!(!items.last && next.last);
        assert_eq!(kinds(&next.settled(false)), ["text"]);
        let chat = chat::fold(
            items.settled(true),
            items.last,
            &Default::default(),
            &Default::default(),
        );
        assert!(matches!(chat[1].kind, Kind::Steps { count: 64, .. }));
        assert_eq!(chat[1].key, Key::Steps(Box::new(before[1].key.clone())));
    }

    /// A background call can finish many turns later. Count the actual replacement
    /// rows rather than timing the test: no intervening reply goes back to the pane.
    #[test]
    fn a_late_job_and_new_text_replace_only_their_ranges_in_a_long_history() {
        use skyhook_display::session::{Answer, ObservedEvent, RuntimeEvent};

        let mut records = Vec::new();
        let mut facts = PageFacts::default();
        let mut live = ObservationSnapshot::default();
        let mut read = job(1, 3, "call");
        transition(&mut read, JobState::Running, 3_000);
        live.jobs.insert(read.id, read.clone());
        for turn in 0..500 {
            let first = 1 + turn * 6;
            let at = RecordSeq::new(first + 1).request();
            let message = RecordSeq::new(first + 4).message();
            let mut done = completed_request(message, 5_000);
            done.phased = RecordSeq::new(first + 5);
            facts.requests.insert(at, done);
            facts.answers.insert(
                message,
                Answer {
                    request: at,
                    turn: None,
                },
            );
            records.extend([
                record(first, user("review the changes")),
                record(first + 1, requested()),
            ]);
            if turn == 0 {
                let call = tool_call("call", 0, "read");
                records.push(record(3, assistant(vec![call])));
                records.push(record(4, created(&read)));
            }
            let reasoning =
                AssistantItem::reasoning("r", 0, "## Comparing\n\nLooking at both versions", None);
            let text = AssistantItem::text("t", 1, "**Findings**\n\n".repeat(40));
            records.push(record(first + 4, assistant(vec![reasoning, text])));
            records.push(record(
                first + 5,
                completed(at, message, CompletedOutcome::Answer, None),
            ));
        }
        // Load the first input and the last answer separately. The first input
        // absorbs the old leading range; the completion already follows the gap.
        let first = page(0, vec![records.remove(0)]);
        let completion = records.pop().unwrap();
        let answer = records.pop().unwrap();
        let message = answer.sequence.message();
        let mut missed = page(1 + records.len() as u64, vec![answer]);
        missed
            .facts
            .answers
            .insert(message, facts.answers.remove(&message).unwrap());
        let fresh = page(missed.first + 1, vec![completion]);
        let mut transcript = page(1, records);
        transcript.facts.requests = facts.requests;
        transcript.facts.answers = facts.answers;
        let window = Window::opened(root(), transcript, Vec::new(), Vec::new());
        let mut window = window.rejoined(Window::opened(root(), fresh, Vec::new(), Vec::new()));
        assert_eq!(window.project(&live, None).ranges.len(), 500);
        window.prepend(first, Vec::new(), Vec::new());
        let mut earlier = window.project(&live, None);
        assert!(!earlier.replace);
        assert_eq!(earlier.removed, [RecordSeq::new(2)]);
        assert_eq!(earlier.ranges.len(), 1);
        let (start, patch) = earlier.ranges.pop().unwrap();
        assert_eq!(start, RecordSeq::new(1));
        let mut old = patch.into_items();
        window.fill(missed, Vec::new(), Vec::new());
        let mut caught_up = window.project(&live, None);
        assert!(!caught_up.replace);
        assert_eq!(caught_up.ranges.len(), 1);
        let (end, patch) = caught_up.ranges.pop().unwrap();
        assert_eq!(end, RecordSeq::new(2995));
        let mut new = patch.into_items();
        assert_eq!(
            kinds(&new.settled(false)),
            ["user", "reasoning", "text", "answered"]
        );
        transition(&mut read, JobState::Completed, 3_000_000);
        let event = RuntimeEvent::Job(Box::new(read));
        let mut windows = Windows::default();
        windows.show(window);
        windows.apply(&mut live, ObservedEvent { revision: 1, event });
        let window = windows.current_mut().unwrap();
        let notice = SessionEvent::Status {
            message: "finished".into(),
        };
        window.observe(&record(3001, notice), applied(window.end()), None);
        let changed = window.project(&live, None);
        assert!(!changed.replace);
        let Ok([(first, earlier), (last, later)]) = <[_; 2]>::try_from(changed.ranges) else {
            unreachable!()
        };
        assert_eq!((first, last), (start, end));
        earlier.apply(&mut old);
        later.apply(&mut new);
        let history = old.settled(false);
        assert_eq!(
            kinds(&history),
            ["user", "tools", "reasoning", "text", "answered"]
        );
        assert!(old.resident());
        let Kind::Tools(rows) = &history[1].kind else {
            unreachable!()
        };
        assert_eq!(rows[0].line.status.state, JobState::Completed);
        assert_eq!(
            kinds(&new.settled(false)),
            ["user", "reasoning", "text", "answered", "status"]
        );
    }

    /// A block's parts are keyed by the block and the section's place, so a reader's choice
    /// opens one part and never the block's others; an untitled part folds under Reasoning,
    /// and only the block's last part says how long the block took.
    #[test]
    fn a_reasoning_blocks_parts_are_keyed_titled_and_timed_apart() {
        let reasoning = AssistantItem::reasoning("r", 0, "one\ntwo\n\n**Second**\n\nbody", None);
        let completed = completed(
            RecordSeq::new(0).request(),
            RecordSeq::new(1).message(),
            CompletedOutcome::Answer,
            Some((2_000, 16_000)),
        );
        let records = vec![record(1, assistant(vec![reasoning])), record(2, completed)];
        let mut window = Window::opened(root(), page(0, records), Vec::new(), Vec::new());
        let items = history(&mut window, &ObservationSnapshot::default());
        let block = Key::Response(RecordSeq::new(1), BlockRef::single("r"));
        let parts: Vec<_> = (items.iter())
            .map(|item| match &item.kind {
                Kind::Reasoning(reasoning) => {
                    (item.key.clone(), reasoning.shown.clone(), reasoning.time())
                }
                _ => unreachable!(),
            })
            .collect();
        let folded = |title: &str, body: &str| ReasoningShown::Folded {
            title: title.into(),
            suffix: None,
            body: body.into(),
        };
        let expected = [
            (
                Key::Section(Arc::new(block.clone()), 0),
                folded("Reasoning", "one\ntwo"),
                None,
            ),
            (
                Key::Section(Arc::new(block), 1),
                folded("Second", "body"),
                Some(Time::Took(14_000)),
            ),
        ];
        assert_eq!(parts, expected);
    }

    /// Overlapping pages and live updates preserve the prefix in job id order.
    /// A live update beyond a gap waits for the missing page; a page that starts
    /// beyond a gap or ends before the current prefix does not change it.
    #[test]
    fn a_scripts_calls_are_a_prefix_whatever_order_they_arrive_in() {
        let ids = |ids: &[u64]| ids.iter().map(|at| id(*at)).collect::<Vec<_>>();
        let mut calls = Calls::default();
        calls.read(None, ids(&[2, 3]), false);
        calls.made(id(3));
        calls.made(id(4));
        assert_eq!((calls.jobs.clone(), calls.more), (ids(&[2, 3, 4]), false));
        let mut calls = Calls::unread();
        calls.made(id(5));
        calls.read(None, ids(&[2, 3]), true);
        assert_eq!((calls.jobs.clone(), calls.more), (ids(&[2, 3]), true));
        calls.read(Some(id(9)), ids(&[10]), false);
        calls.read(Some(id(3)), ids(&[4]), false);
        assert_eq!(
            (calls.jobs.clone(), calls.more),
            (ids(&[2, 3, 4, 5]), false)
        );
        calls.read(None, ids(&[2]), true);
        assert_eq!(
            (calls.jobs.clone(), calls.more),
            (ids(&[2, 3, 4, 5]), false)
        );
    }

    /// The calls a script made show under its row as they are held, apart from the frame's
    /// rows: a first page in job id order with what is left to read after it, a script's
    /// own calls a level further in, a later page after the last held; a new script's calls
    /// as they are made; a script with no page served all left to read; a rejoin leaving
    /// what was made meanwhile to read; an earlier page leaving what is held.
    #[test]
    fn a_scripts_calls_show_under_its_row_a_page_at_a_time() {
        let first_script = script(1, 3);
        let records = vec![
            record(1, created(&first_script)),
            record(2, user("meanwhile")),
        ];
        let first = ChildPage {
            parent: id(1),
            after: None,
            jobs: vec![nested(2, 1), nested(3, 1)],
            more: true,
        };
        let theirs = ChildPage {
            parent: id(2),
            after: None,
            jobs: vec![nested(4, 2)],
            more: false,
        };
        let mut window = Window::opened(
            root(),
            page(0, records.clone()),
            vec![first_script.clone()],
            vec![first, theirs],
        );
        let live = ObservationSnapshot::default();
        assert_eq!(kinds(&history(&mut window, &live)), ["tools", "user"]);
        let shown = |window: &Window, parent| {
            (window
                .under(&live, id(parent), &mut Drawn::default())
                .into_iter())
            .map(|under| match under {
                Under::Row(parent, row) => format!(
                    "{:?} under {parent:?} at {}",
                    row.job_id().unwrap(),
                    row.depth
                ),
                Under::More(parent, after) => format!("more of {parent:?} after {after:?}"),
            })
            .collect::<Vec<_>>()
        };
        let row = |job, parent, depth| format!("{:?} under {:?} at {depth}", id(job), id(parent));
        let more = |parent, after: Option<u64>| {
            format!("more of {:?} after {:?}", id(parent), after.map(id))
        };
        assert_eq!(
            shown(&window, 1),
            [row(2, 1, 1), row(4, 2, 2), row(3, 1, 1), more(1, Some(3))]
        );
        assert_eq!(window.calls_after(id(1)), Some(Some(id(3))));
        // A row is made again only as its job changes or an approval is asked of it; any
        // other stands as the same row.
        let mut drawn = Drawn::default();
        let rows = |live: &ObservationSnapshot, window: &Window, drawn: &mut Drawn| {
            (window.under(live, id(1), drawn).into_iter())
                .filter_map(|under| match under {
                    Under::Row(_, row) => Some(row),
                    Under::More(..) => None,
                })
                .collect::<Vec<_>>()
        };
        let before = rows(&live, &window, &mut drawn);
        let mut changed = nested(3, 1);
        transition(&mut changed, JobState::Running, 3_400);
        window.jobs.insert(changed.id, changed);
        let mut asking = ObservationSnapshot::default();
        let approval = skyhook_display::tool::policy::AuthorizationRequest {
            agent: root(),
            job: id(2),
            parent: None,
            tool: "x".into(),
            permissions: Vec::new(),
            arguments: json!({}),
        };
        let asked = Arc::new(skyhook_display::interaction::Asked::Approval(approval));
        asking
            .views
            .prompts
            .insert(skyhook_display::interaction::PromptId(1), asked);
        let after = rows(&asking, &window, &mut drawn);
        let stood: Vec<_> = before
            .iter()
            .zip(&after)
            .map(|(was, is)| Arc::ptr_eq(was, is))
            .collect();
        assert_eq!(stood, [false, true, false]);
        window.read_calls(vec![ChildPage {
            parent: id(1),
            after: Some(id(3)),
            jobs: vec![nested(5, 1)],
            more: false,
        }]);
        // A script started live takes its calls as it makes them, none of them a row of the
        // frame's own.
        let live_script = script(6, 3);
        window.observe(&record(3, created(&live_script)), applied(2), None);
        window.jobs.insert(live_script.id, live_script);
        let mut inner = nested(7, 6);
        Arc::make_mut(&mut inner.spec).role = JobRole::Script;
        window.observe(&record(4, created(&inner)), applied(3), None);
        window.jobs.insert(inner.id, inner);
        let call = nested(8, 7);
        window.observe(&record(5, created(&call)), applied(4), None);
        window.unheld(vec![call]);
        assert_eq!(shown(&window, 6), [row(7, 6, 1), row(8, 7, 2)]);
        // A page read while the call still ran neither duplicates it nor replaces
        // the state the session let go of while that page was in flight.
        let mut stale = nested(8, 7);
        transition(&mut stale, JobState::Running, 3_000);
        window.read_calls(vec![ChildPage {
            parent: id(7),
            after: None,
            jobs: vec![stale],
            more: false,
        }]);
        assert!(window.job(&live, id(8)).unwrap().state.is_terminal());
        assert_eq!(
            shown(&window, 1),
            [row(2, 1, 1), row(4, 2, 2), row(3, 1, 1), row(5, 1, 1)]
        );
        assert_eq!(shown(&window, 6), [row(7, 6, 1), row(8, 7, 2)]);
        let rows: Vec<_> = (history(&mut window, &live).into_iter())
            .map(|item| match item.kind {
                Kind::Tools(rows) => rows.iter().filter_map(|row| row.job_id()).collect(),
                _ => Vec::new(),
            })
            .collect();
        // Neither the earlier script nor the intervening input changed.
        assert_eq!(rows, [vec![id(6)]]);
        // A script no page was served for has all its calls left to read.
        let unserved = Window::opened(
            root(),
            page(0, records.clone()),
            vec![first_script.clone()],
            Vec::new(),
        );
        assert_eq!(shown(&unserved, 1), [more(1, None)]);
        // Joined again, what every script held made meanwhile is left to read after the last
        // held, a first page that ends before it reaching no further; an earlier page leaves
        // what is held.
        let fresh = ChildPage {
            parent: id(1),
            after: None,
            jobs: vec![nested(2, 1)],
            more: true,
        };
        let fresh = Window::opened(root(), page(0, records), vec![first_script], vec![fresh]);
        let mut rejoined = window.rejoined(fresh);
        let held = [
            row(2, 1, 1),
            row(4, 2, 2),
            more(2, Some(4)),
            row(3, 1, 1),
            row(5, 1, 1),
        ];
        let left = |after| {
            held.iter()
                .cloned()
                .chain([more(1, Some(after))])
                .collect::<Vec<_>>()
        };
        assert_eq!(shown(&rejoined, 1), left(5));
        rejoined.prepend(
            page(0, Vec::new()),
            Vec::new(),
            vec![ChildPage {
                parent: id(1),
                after: None,
                jobs: vec![nested(2, 1)],
                more: true,
            }],
        );
        assert_eq!(shown(&rejoined, 1), left(5));
    }

    #[test]
    fn a_switch_waits_for_its_window_and_returns_to_the_pages_already_read() {
        let mut windows = Windows::default();
        let open =
            |agent, first, records| Window::opened(agent, page(first, records), vec![], vec![]);
        let child = root().child(1);
        windows.show(open(root(), 4, vec![record(5, user("last"))]));
        windows.current_mut().unwrap().prepend(
            page(3, vec![record(4, user("earlier"))]),
            vec![],
            vec![],
        );
        assert!(!windows.resume(&child, None));
        assert_eq!(windows.current().unwrap().agent(), &root());
        windows.show(open(child.clone(), 0, vec![]));
        windows.observe(&record(6, user("while away")), applied(5), None);
        assert!(windows.current().unwrap().is_empty());
        assert!(windows.resume(&root(), Some(6)));
        let back = windows.current().unwrap();
        assert_eq!(back.earlier(), Some(3));
        assert!(back.holds(RecordSeq::new(6)));

        // A re-observation can find records not delivered on the old stream.
        assert!(windows.resume(&child, Some(0)));
        assert!(!windows.resume(&root(), Some(8)));
        assert_eq!(windows.current().unwrap().agent(), &child);

        // Offline that same window is all we have, including its earlier pages.
        assert!(windows.resume(&root(), None));
        let back = windows.current().unwrap();
        assert_eq!(back.agent(), &root());
        assert!(back.holds(RecordSeq::new(4)));
        windows.show(open(root(), 7, vec![record(8, user("new last"))]));
        let back = windows.current().unwrap();
        assert_eq!((back.earlier(), back.missed()), (Some(3), Some(6)));
    }

    /// Deliveries keep their order across pages and merge until a response separates
    /// them. In chat the events stay beside the steps, not inside them.
    #[test]
    fn job_events_group_across_pages_and_split_around_a_stream() {
        use skyhook_display::job::AgentMessage;
        use skyhook_display::session::JobEvent;
        use tools::OutputPart::{Data, Label, Markdown};

        let delivered = |events| SessionEvent::MessageCommitted {
            message: Message::User(vec![UserPart::JobEvents { events }]),
        };
        let message = JobEvent::Message(AgentMessage {
            id: id(1),
            name: Some("review".parse().unwrap()),
            message: RecordSeq::new(1).message(),
            text: "**Checking**".into(),
        });
        let host: JobEvent =
            serde_json::from_value(json!({"kind":"host", "through":2, "view":{"note":"new"}}))
                .unwrap();
        let done: JobEvent = serde_json::from_value(
            json!({"kind":"job", "id":1, "meta":{"tool":"agent"}, "result":{"reply":"**Done**"}}),
        )
        .unwrap();
        let edited = JobEvent::Edited {
            paths: vec!["a.rs".into()],
        };
        let call = tool_call("c", 0, "read");
        let records = vec![
            record(3, delivered(vec![host.clone(), edited.clone()])),
            record(4, requested()),
            record(5, delivered(vec![done.clone()])),
            record(6, assistant(vec![call])),
            record(7, delivered(vec![edited.clone()])),
        ];
        let mut window = Window::opened(root(), page(1, records), Vec::new(), Vec::new());
        window.prepend(
            page(0, vec![record(2, delivered(vec![message.clone()]))]),
            Vec::new(),
            Vec::new(),
        );
        let at = RecordSeq::new(4).request();
        window.facts.requests.insert(at, open_request());
        let mut live = ObservationSnapshot::default();
        let items = projected(&mut window, &live);
        let tail = items.tail(&live, false, &mut Windows::default());
        assert!(items.settled(false).is_empty());
        assert_eq!(kinds(&tail), ["events", "tools", "events"]);
        let Kind::Events(latest) = &tail[2].kind else {
            unreachable!()
        };
        assert_eq!(events::summary(latest), "1 job event · Changed 1 path");
        let Kind::Events(batches) = &tail[0].kind else {
            unreachable!()
        };
        let events: Vec<_> = batches.iter().flat_map(Delivery::events).collect();
        assert_eq!(events, [&message, &host, &edited, &done]);
        assert_eq!(
            events
                .into_iter()
                .flat_map(events::output)
                .collect::<Vec<_>>(),
            [
                Markdown("**Checking**".into()),
                Data(json!({"note":"new"})),
                Data(json!(["a.rs"])),
                Label("Reply".into()),
                Markdown("**Done**".into()),
            ]
        );
        assert_eq!(
            kinds(&chat::fold(
                items.tail(&live, true, &mut Windows::default()),
                true,
                &Default::default(),
                &Default::default()
            )),
            ["events", "tools", "events"]
        );

        let delta = ResponseEvent::Delta {
            block: BlockRef::single("t"),
            kind: ItemKind::Text,
            text: "Meanwhile".into(),
        };
        let Step::Open(streaming) = LiveResponse::default().push(delta, 50_000) else {
            unreachable!()
        };
        live.views
            .responses
            .insert((root(), at), ObservedResponse::Streaming(streaming));
        assert_eq!(
            kinds(&items.tail(&live, false, &mut Windows::default())),
            ["events", "text", "events", "tools", "events"]
        );
    }

    /// A window takes each update's record of its agent that follows what it holds, and
    /// none it holds already or of another agent, and an earlier page only where it ends
    /// at the window's start; what streams of a request shows where the request is, its
    /// reasoning live under its title, shown alongside the preceding calls in chat.
    #[test]
    fn a_window_follows_its_agents_records_and_streams_in_place() {
        let mut window = Window::opened(
            root(),
            page(3, vec![record(9, user("go"))]),
            Vec::new(),
            Vec::new(),
        );
        window.observe(&record(9, user("go")), applied(3), None);
        let call = tool_call("c", 0, "read");
        window.observe(&record(10, assistant(vec![call])), applied(4), None);
        window.observe(&record(11, requested()), applied(5), None);
        let mut other = (*record(12, user("elsewhere"))).clone();
        other.agent = root().child(1);
        window.observe(&Arc::new(other), applied(6), None);
        assert_eq!((window.records.len(), window.earlier()), (3, Some(3)));
        let request_at = RecordSeq::new(11).request();
        window.facts.requests.insert(request_at, open_request());
        let delta = ResponseEvent::Delta {
            block: BlockRef::single("r"),
            kind: ItemKind::Reasoning,
            text: "## Deciding\n\nweighing it".into(),
        };
        let Step::Open(streaming) = LiveResponse::default().push(delta, 50_000) else {
            unreachable!()
        };
        let status = SessionEvent::Status {
            message: "notice".into(),
        };
        window.observe(&record(13, status), applied(6), None);
        let mut live = ObservationSnapshot::default();
        let items = projected(&mut window, &live);
        assert_eq!(kinds(&items.settled(false)), ["user", "tools"]);
        assert_eq!(
            kinds(&items.tail(&live, false, &mut Windows::default())),
            ["status"]
        );
        let streaming = ObservedResponse::Streaming(streaming);
        live.views.responses.insert((root(), request_at), streaming);
        let tail = items.tail(&live, false, &mut Windows::default());
        assert_eq!(kinds(&tail), ["reasoning", "status"]);
        let Kind::Reasoning(reasoning) = &tail[0].kind else {
            unreachable!()
        };
        let folded = ReasoningShown::Folded {
            title: "Deciding".into(),
            suffix: None,
            body: "weighing it".into(),
        };
        assert_eq!((&reasoning.shown, reasoning.live), (&folded, true));
        assert_eq!(reasoning.time(), Some(Time::Since(50_000)));
        assert_eq!(kinds(&items.settled(true)), ["user"]);
        let chat = chat::fold(
            items.tail(&live, true, &mut Windows::default()),
            true,
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(kinds(&chat), ["tools", "reasoning", "status"]);
        assert_eq!(chat[0].key, items.settled(false)[1].key);
        window.prepend(
            page(2, vec![record(5, user("first"))]),
            Vec::new(),
            Vec::new(),
        );
        window.prepend(
            page(0, vec![record(1, user("not next"))]),
            Vec::new(),
            Vec::new(),
        );
        assert_eq!((window.records.len(), window.earlier()), (5, Some(2)));
    }

    #[test]
    fn multipart_markdown_keeps_the_readers_disclosure_when_the_reply_reorders_blocks() {
        use skyhook_display::provider::protocol::TextBlock;
        use skyhook_display::session::{Answer, ResidentLedger};

        let at = RecordSeq::new(2).request();
        let mut live = ObservationSnapshot {
            requests: ResidentLedger::opened(
                [(at, open_request())].into(),
                Default::default(),
                Default::default(),
                Default::default(),
                Default::default(),
            ),
            ..ObservationSnapshot::default()
        };
        let block = |id: &str, position: u32, text: &str| TextBlock {
            id: id.parse().unwrap(),
            position: position.into(),
            text: text.into(),
        };
        let reasons = vec![
            block("a", 0, "## First\n\nleft"),
            block("b", 1, "## Second\n\nright"),
        ];
        let text = vec![block("a", 0, "**open"), block("b", 1, "close**")];
        let mut streaming = LiveResponse::default();
        for (id, kind, part) in [
            ("r", ItemKind::Reasoning, &reasons[1]),
            ("r", ItemKind::Reasoning, &reasons[0]),
            ("t", ItemKind::Text, &text[1]),
            ("t", ItemKind::Text, &text[0]),
        ] {
            let delta = ResponseEvent::Delta {
                block: BlockRef {
                    item: id.parse().unwrap(),
                    block: part.id.clone(),
                },
                kind,
                text: part.text.clone(),
            };
            let Step::Open(next) = streaming.push(delta, 2_500) else {
                unreachable!()
            };
            streaming = next;
        }
        live.views
            .responses
            .insert((root(), at), ObservedResponse::Streaming(streaming));
        let mut window = Window::opened(
            root(),
            page(0, vec![record(1, user("go")), record(2, requested())]),
            Vec::new(),
            Vec::new(),
        );
        let items = projected(&mut window, &live);
        let mut windows = Windows::default();
        let shown = items.tail(&live, false, &mut windows);
        assert_eq!(kinds(&shown), ["reasoning", "reasoning", "text", "text"]);
        // Growth can revisit an earlier block, or switch timing without adding text.
        let original = live.views.responses[&(root(), at)].clone();
        let held = original
            .blocks()
            .iter()
            .map(|block| block.text.len())
            .sum::<usize>();
        use skyhook_display::{Change, Growth, Piece, Streamed};
        let mut refresh = |change| {
            let streamed = Streamed {
                agent: root(),
                request: at,
                change,
            };
            assert!(windows.streamed(&mut live, streamed).unwrap());
            let updated = items.tail(&live, false, &mut windows);
            assert_eq!(updated, items.tail(&live, false, &mut Windows::default()));
            updated
        };
        let part = Piece::Appended {
            block: 2,
            at: text[1].text.len(),
            text: "!".into(),
        };
        let grown = refresh(Change::Grew(Growth {
            held,
            current: 2,
            pieces: vec![part],
        }));
        assert_eq!(shown[..2], grown[..2]);
        assert_ne!(grown[2], shown[2]);
        let active = refresh(Change::Grew(Growth {
            held: held + 1,
            current: 1,
            pieces: Vec::new(),
        }));
        assert!(matches!(&active[1].kind, Kind::Reasoning(part) if part.live));
        assert_eq!(refresh(Change::Whole(original)), shown);
        let chosen = HashMap::from([(shown[0].key.clone(), true), (shown[1].key.clone(), false)]);

        // The read sees the commit first. The observation is still streaming.
        let message = RecordSeq::new(3).message();
        let reply = assistant(vec![
            AssistantItem::Reasoning {
                id: "r".parse().unwrap(),
                position: 0.into(),
                blocks: reasons,
                replay: None,
            },
            AssistantItem::Text {
                id: "t".parse().unwrap(),
                position: 1.into(),
                blocks: text,
            },
        ]);
        let failed = SessionEvent::AgentFailed {
            failure: skyhook_display::session::Failure::Other("down".into()),
        };
        let completed = completed(at, message, CompletedOutcome::Answer, Some((2500, 3000)));
        let mut newer = page(
            2,
            vec![record(3, reply), record(4, completed), record(5, failed)],
        );
        // A failure reported on its request is not repeated after the message.
        newer.facts.reported.insert(RecordSeq::new(5));
        newer.facts.answers.insert(
            message,
            Answer {
                request: at,
                turn: None,
            },
        );
        let mut done = completed_request(message, 4_000);
        done.phased = RecordSeq::new(4);
        newer.facts.requests.insert(at, done);
        let mut window = window.rejoined(Window::opened(root(), newer, Vec::new(), Vec::new()));
        let committed = projected(&mut window, &live);
        let items = [
            committed.settled(false),
            committed.tail(&live, false, &mut Windows::default()),
        ]
        .concat();
        assert_eq!(
            kinds(&items),
            ["user", "reasoning", "reasoning", "text", "text", "answered"]
        );
        assert!(!chosen[&items[1].key]);
        assert!(chosen[&items[2].key]);
        let timings: Vec<_> = items
            .iter()
            .filter_map(|item| match &item.kind {
                Kind::Reasoning(reason) => reason.time(),
                _ => None,
            })
            .collect();
        assert_eq!(timings, [Time::Took(500)]);
        assert_eq!(items[3], shown[3]);
        assert_eq!(items[4], shown[2]);
        let Kind::Answered { model, took, text } = &items[5].kind else {
            unreachable!()
        };
        assert_eq!(
            (&**model, *took, text.joined().as_str()),
            ("stand/deep", Some(2_000), "**openclose**")
        );
    }

    /// A request that failed authenticating with its provider reads as that provider's
    /// login lapsed while the configuration says the login of the layer its shared entry is
    /// read from keeps none: one the reader keeps signs in, one only shared with them does
    /// not. Another layer's login, a machine's entry, a login kept and another failure read
    /// as none.
    #[test]
    fn a_failed_authentication_reads_as_a_lapsed_login_while_none_is_kept() {
        use skyhook_display::config::effective::{EffectiveEntry, EntryLogin, Shown as Written};
        use skyhook_display::provider::login::LoginReason;
        let failed = |kind| {
            let failure = RequestFailure::Model(skyhook_display::session::Failure::Provider(
                "refused".into(),
                kind,
            ));
            let phase = RequestPhase::Failed {
                attempt: Some(1),
                failure,
                at: 5_000,
            };
            Failure::of_request(&request(phase)).unwrap()
        };
        let provider: ProviderName = "stand".parse().unwrap();
        let entry = |machine: Option<&str>, layer| EffectiveEntry {
            row: serde_json::from_value(
                json!({"machine": machine, "section": "providers", "name": "stand"}),
            )
            .unwrap(),
            layer,
            replaces: false,
            shown: Written::BuiltIn(json!(null)),
            left_out: Vec::new(),
            starts: None,
            replaced: None,
        };
        let login = |layer, login| EntryLogin {
            layer,
            provider: provider.clone(),
            login,
        };
        let out = || LoginShown::Kept {
            signed: Signed::Out(LoginReason::LoggedOut),
            attempt: None,
        };
        let kept = || LoginShown::Kept {
            signed: Signed::In,
            attempt: None,
        };
        let lapsed = |entries, logins| {
            let configuration = Configuration {
                entries,
                logins,
                ..Configuration::default()
            };
            let lapsed = failed(ProviderErrorKind::Authentication).lapsed(&configuration);
            lapsed.map(|lapsed| (lapsed.layer, lapsed.signs_in))
        };
        let user = || entry(None, Origin::User);
        let system = || entry(None, Origin::System);
        assert_eq!(
            lapsed(vec![user()], vec![login(Layer::User, out())]),
            Some((Layer::User, true))
        );
        let signed_in_here = vec![login(Layer::System, out()), login(Layer::User, kept())];
        assert_eq!(lapsed(vec![user()], signed_in_here), None);
        assert_eq!(
            lapsed(vec![system()], vec![login(Layer::System, out())]),
            Some((Layer::System, true))
        );
        let shared = LoginShown::Shared { usable: false };
        assert_eq!(
            lapsed(vec![system()], vec![login(Layer::System, shared)]),
            Some((Layer::System, false))
        );
        let on_machine = vec![entry(Some("build-1"), Origin::User)];
        assert_eq!(lapsed(on_machine, vec![login(Layer::User, out())]), None);
        let other = Configuration {
            entries: vec![user()],
            logins: vec![login(Layer::User, out())],
            ..Configuration::default()
        };
        assert_eq!(failed(ProviderErrorKind::RateLimited).lapsed(&other), None);
    }

    /// Joined again, a window keeps what it holds. A last page that starts within or at the
    /// end of it continues it at once; one that starts past it waits ahead of the records
    /// missed, shown after what is held and joined by the session's updates, while the
    /// records missed are read into it and join the two. A record read so changes a row
    /// already drawn; an earlier page still goes before; where the records missed are no
    /// longer there to read, the window goes on from what is ahead; and the jobs let go of
    /// meanwhile stand as they last stood, those still open read again.
    #[test]
    fn a_window_joined_again_keeps_what_it_holds_and_reads_what_it_missed() {
        let held = || {
            let records = vec![record(5, user("one")), record(6, user("two"))];
            Window::opened(root(), page(4, records), Vec::new(), Vec::new())
        };
        let fresh = |first, sequence| {
            let records = vec![
                record(sequence, user("again")),
                record(sequence + 1, user("new")),
            ];
            Window::opened(root(), page(first, records), Vec::new(), Vec::new())
        };
        let shape = |window: &Window| (window.first, window.records.len(), window.missed());
        let overlapping = held().rejoined(fresh(5, 6));
        assert_eq!(shape(&overlapping), (4, 3, None));
        let mut past = held().rejoined(fresh(9, 10));
        assert_eq!(shape(&past), (4, 2, Some(6)));
        let live = ObservationSnapshot::default();
        assert_eq!(history(&mut past, &live).len(), 4);
        past.observe(&record(12, user("told")), applied(11), None);
        past.prepend(
            page(3, vec![record(4, user("before"))]),
            Vec::new(),
            Vec::new(),
        );
        let missed = (7..=9).map(|at| record(at, user("missed"))).collect();
        past.fill(page(6, missed), Vec::new(), Vec::new());
        assert_eq!(shape(&past), (3, 9, None));
        assert_eq!(history(&mut past, &live).len(), 9);
        let gone = held().rejoined(fresh(9, 10));
        let mut gone = gone;
        gone.fill(
            page(7, vec![record(8, user("later"))]),
            Vec::new(),
            Vec::new(),
        );
        assert_eq!(shape(&gone), (9, 2, None));
        // A call drawn as waiting is drawn as the job that took it up once the record that
        // made the job is read.
        let message = RecordSeq::new(3).message();
        let call = tool_call("a", 1, "read");
        let records = vec![
            record(1, user("read it")),
            record(2, requested()),
            record(3, assistant(vec![call])),
        ];
        let waiting = page(0, records);
        let mut window = Window::opened(root(), waiting.clone(), Vec::new(), Vec::new());
        let rows = |window: &mut Window| -> Vec<RowKey> {
            (history(window, &live).into_iter())
                .flat_map(|item| match item.kind {
                    Kind::Tools(rows) => rows.into_iter().map(|row| row.key.clone()).collect(),
                    _ => Vec::new(),
                })
                .collect()
        };
        assert_eq!(rows(&mut window), [RowKey::Call(message, "a".to_owned())]);
        let later = Window::opened(
            root(),
            page(6, vec![record(7, user("later"))]),
            Vec::new(),
            Vec::new(),
        );
        let mut window = window.rejoined(later);
        assert_eq!(rows(&mut window), [RowKey::Call(message, "a".to_owned())]);
        let made = job(1, 3, "a");
        let missed = page(
            3,
            vec![
                record(4, created(&made)),
                record(5, user("meanwhile")),
                record(6, user("still")),
            ],
        );
        let expected = [RowKey::Job(made.id)];
        let fresh = Window::opened(root(), missed.clone(), vec![made.clone()], Vec::new());
        let held = Window::opened(root(), waiting, Vec::new(), Vec::new());
        assert_eq!(rows(&mut held.rejoined(fresh)), expected);
        window.fill(missed, vec![made], Vec::new());
        assert_eq!(rows(&mut window), expected);
        // Jobs the session let go of while nothing was told stand as it last held them, newer
        // than a call read on a page before: a call read running that ended shows as it
        // ended, even when its creation is outside the transcript window.
        let script = script(1, 3);
        let call = nested(2, 1);
        let mut read_running = call.clone();
        transition(&mut read_running, JobState::Running, 3_000);
        let other = job(5, 0, "y");
        let records = vec![record(1, created(&script)), record(2, created(&other))];
        let first = ChildPage {
            parent: id(1),
            after: None,
            jobs: vec![read_running],
            more: false,
        };
        let jobs = vec![script, other];
        let mut held = Window::opened(root(), page(0, records.clone()), jobs.clone(), vec![first]);
        held.unheld(vec![call]);
        let fresh = Window::opened(root(), page(0, records), jobs, Vec::new());
        let rejoined = held.rejoined(fresh);
        let states: Vec<_> = (rejoined
            .under(&live, id(1), &mut Drawn::default())
            .into_iter())
        .filter_map(|under| match under {
            Under::Row(_, row) => Some(row.line.status.state),
            Under::More(..) => None,
        })
        .collect();
        assert_eq!(states, [JobState::Completed]);
    }

    #[test]
    fn catch_up_reports_a_superseded_failure_once_on_its_retained_request() {
        use skyhook_display::session::{AttemptFailure, Failure as Cause};

        let live = ObservationSnapshot::default();
        let at = RecordSeq::new(2);
        let attempt = AttemptRef {
            request: at.request(),
            attempt: 1,
        };
        let mut held = page(
            0,
            vec![
                record(1, user("go")),
                record(2, requested()),
                record(3, SessionEvent::ModelAttemptStarted(attempt)),
                record(4, user("another input")),
            ],
        );
        let mut open = open_request();
        open.phased = RecordSeq::new(3);
        held.facts.requests.insert(at.request(), open);
        let held = Window::opened(root(), held, Vec::new(), Vec::new());
        let fresh = page(7, vec![record(8, user("later"))]);
        let mut window = held.rejoined(Window::opened(root(), fresh, Vec::new(), Vec::new()));
        window.project(&live, None);

        let failure = Cause::Provider("expired".into(), ProviderErrorKind::Authentication);
        let failed = SessionEvent::ModelFailed {
            attempt,
            failure: AttemptFailure::Final(failure.clone()),
        };
        let ended = SessionEvent::AgentFailed {
            failure: failure.clone(),
        };
        let mut missed = page(
            4,
            vec![record(5, failed), record(6, ended), record(7, requested())],
        );
        missed.facts.reported.insert(RecordSeq::new(6));
        let mut settled = request(RequestPhase::Failed {
            attempt: Some(1),
            at: 5000,
            failure: failure.into(),
        });
        settled.phased = RecordSeq::new(5);
        missed.facts.requests.insert(at.request(), settled);
        missed.facts.requests.insert(
            RecordSeq::new(7).request(),
            request(RequestPhase::Requested),
        );
        window.fill(missed, Vec::new(), Vec::new());
        let changes = window.project(&live, None);
        assert!(changes.unauthenticated);
        let items = changes
            .ranges
            .into_iter()
            .flat_map(|(_, patch)| patch.into_items().settled(false))
            .collect::<Vec<_>>();
        let failures: Vec<_> = items
            .iter()
            .filter_map(|item| match &item.kind {
                Kind::Failure(failure) => Some((&item.key, failure.summary.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(failures, [(&Key::Failed(at), "Request 1 to stand/deep")]);
    }

    /// A failure names its request, its model and how many attempts it took, and each run
    /// of attempts that failed alike.
    #[test]
    fn a_failure_reads_its_request_and_each_run_of_attempts() {
        let mut record = request(RequestPhase::Failed {
            attempt: Some(5),
            at: 0,
            failure: skyhook_display::session::Failure::Other("not logged in".into()).into(),
        });
        record.attempts = 5;
        record.retried.push(skyhook_display::session::FailureRun {
            first: 1,
            last: 4,
            failure: ProviderErrorKind::Unavailable.error("overloaded"),
            delays: Vec::new(),
        });
        let failure = Failure::of_request(&record).unwrap();
        assert_eq!(failure.summary, "Request 1 to stand/deep, after 5 attempts");
        let lines = failure.lines;
        let ranges: Vec<_> = lines.iter().map(|(range, _)| range.as_str()).collect();
        assert_eq!(ranges, ["attempts 1–4", "attempt 5"]);
    }
}
