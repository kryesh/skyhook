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
pub mod standing;
pub mod tools;

use std::collections::HashMap;
use std::sync::Arc;

use skyhook_base::decode::Layer;
use skyhook_base::job::JobId;
use skyhook_display::ChildPage;
use skyhook_display::config::effective::{Configuration, LoginShown, Origin, Signed};
use skyhook_display::config::row::Row;
use skyhook_display::identity::AgentId;
use skyhook_display::job::{JobEnvelope, JobRole, Nested};
use skyhook_display::provider::ProviderErrorKind;
use skyhook_display::provider::model::ProviderName;
use skyhook_display::provider::protocol::{AssistantItem, ItemKind, ReasoningSpan};
use skyhook_display::reasoning::{self, ReasoningStatus};
use skyhook_display::session::{
    Applied, CompactionFailure, EventRecord, Message, MessageSeq, ModelPurpose,
    ObservationSnapshot, ObservedResponse, PageFacts, RecordSeq, RequestFailure, RequestPhase,
    RequestRecord, RequestSeq, SessionEvent, Settlement, TranscriptPage, UserPart,
};
use skyhook_media::AttachmentRef;

use events::Delivery;
use tools::{RowKey, ToolRow};

/// Windows read during this visit. Only the current one is drawn or streams responses.
/// Committed records already arrive for the whole session, so returning to a window
/// needs no read unless the session missed updates while it was away.
#[derive(Default)]
pub struct Windows {
    watched: Option<AgentId>,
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
                window.jobs.insert(job.id, job);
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
        self.watched = Some(agent.clone());
        true
    }

    pub fn show(&mut self, fresh: Window) {
        let agent = fresh.agent.clone();
        let window = match self.held.remove(&agent) {
            Some(held) => held.rejoined(fresh),
            None => fresh,
        };
        self.held.insert(agent.clone(), window);
        self.watched = Some(agent);
    }
}

/// One agent's transcript as it is held: consecutive records from an ordinal on, what
/// presenting them reads beyond them, and the jobs they name as they were read.
pub struct Window {
    agent: AgentId,
    /// The ordinal of the first record held.
    first: u64,
    records: Vec<Arc<EventRecord>>,
    facts: PageFacts,
    jobs: HashMap<JobId, JobEnvelope>,
    /// The calls each script made, held apart from the records: what a streamed delta folds
    /// never reads them.
    calls: HashMap<JobId, Calls>,
    /// The records past those the window missed while its stream lagged, as the session
    /// observed again holds them, while the records missed are read.
    ahead: Option<Ahead>,
}

/// Records past a gap in what a window holds: shown after it, joined to it once nothing is
/// missing between.
struct Ahead {
    /// The ordinal of its first record.
    first: u64,
    records: Vec<Arc<EventRecord>>,
}

/// A script's calls as held: a prefix of its job's children in the order it made them, and
/// whether its source holds any past them. A call is a job, whose id rises in the order the
/// script makes them, so a call read and the same call told as it was made are one, and no
/// call joins past one not yet held.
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
    Row(Arc<ToolRow>),
    /// The calls of the script with this job left to read, after the last one held.
    More(JobId, Option<JobId>),
}

impl Window {
    /// The window of `agent`'s transcript `page`, the last, holds, with the `jobs` read
    /// beside it and the first `calls` of each script among them.
    pub fn opened(
        agent: AgentId,
        page: TranscriptPage,
        jobs: Vec<JobEnvelope>,
        calls: Vec<ChildPage>,
    ) -> Self {
        let TranscriptPage {
            first,
            records,
            facts,
        } = page;
        let mut window = Self {
            agent,
            first,
            records,
            facts,
            jobs: jobs.into_iter().map(|job| (job.id, job)).collect(),
            calls: HashMap::new(),
            ahead: None,
        };
        window.read_calls(calls);
        window
    }

    /// Hold `pages` of scripts' calls: a first page in place of what was held of its
    /// script's, a page after the last call held after it, any other left.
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
            self.jobs.extend(jobs.into_iter().map(|job| (job.id, job)));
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
        let prompts: Vec<_> = live.views.prompts.values().map(|asked| &**asked).collect();
        let mut under = Vec::new();
        self.push_under(live, parent, 1, &prompts, drawn, &mut under);
        under
    }

    fn push_under(
        &self,
        live: &ObservationSnapshot,
        parent: JobId,
        depth: usize,
        prompts: &[&skyhook_display::interaction::Asked],
        drawn: &mut Drawn,
        under: &mut Vec<Under>,
    ) {
        // A script none of whose calls were read has them all left to read.
        let unread = Calls::unread();
        let calls = match self.calls.get(&parent) {
            Some(calls) => calls,
            None if self
                .job(live, parent)
                .is_some_and(|job| job.spec.role == JobRole::Script) =>
            {
                &unread
            }
            None => return,
        };
        for job in &calls.jobs {
            let Some(envelope) = self.job(live, *job) else {
                continue;
            };
            let asks = tools::asks_approval(*job, prompts.iter().copied());
            let row = match drawn.0.get(job) {
                Some((made, asked, row)) if made == envelope && *asked == asks => row.clone(),
                _ => {
                    let row = Arc::new(ToolRow::job(envelope, depth, prompts.iter().copied()));
                    drawn.0.insert(*job, (envelope.clone(), asks, row.clone()));
                    row
                }
            };
            under.push(Under::Row(row));
            if Nested::at(depth).children {
                self.push_under(live, *job, depth + 1, prompts, drawn, under);
            }
        }
        if calls.more {
            under.push(Under::More(parent, calls.jobs.last().copied()));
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
            .binary_search_by_key(&record, |held| held.sequence)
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
    pub fn fill(&mut self, page: TranscriptPage, jobs: Vec<JobEnvelope>, calls: Vec<ChildPage>) {
        let Some(ahead) = self.ahead.take() else {
            return;
        };
        let end = self.end();
        let TranscriptPage {
            first,
            records,
            facts,
        } = page;
        if first < end {
            self.ahead = Some(ahead);
            return;
        }
        if first > end || records.is_empty() {
            (self.first, self.records) = (ahead.first, ahead.records);
            return;
        }
        let before = (ahead.first.saturating_sub(first) as usize).min(records.len());
        self.records.extend(records.into_iter().take(before));
        self.facts.merge(facts);
        self.jobs.extend(jobs.into_iter().map(|job| (job.id, job)));
        self.read_calls(calls);
        let end = self.end();
        match end >= ahead.first {
            true => {
                let past = (end - ahead.first) as usize;
                self.records.extend(ahead.records.into_iter().skip(past));
            }
            false => self.ahead = Some(ahead),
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
        self.facts.merge(fresh.facts);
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

    /// Hold `page`, read before the first record held, ahead of what it holds, with the
    /// `jobs` read beside it and the first `calls` of each script among them. A page that
    /// does not end where the window starts is not the one before it, and is left.
    pub fn prepend(&mut self, page: TranscriptPage, jobs: Vec<JobEnvelope>, calls: Vec<ChildPage>) {
        let TranscriptPage {
            first,
            records,
            facts,
        } = page;
        if first + records.len() as u64 != self.first {
            return;
        }
        self.first = first;
        self.records.splice(0..0, records);
        self.facts.merge(facts);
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
        if let Some((request, superseded)) = applied.superseded {
            self.facts.requests.insert(request, superseded);
        }
        if record.agent != self.agent {
            return;
        }
        // A call a script makes joins its calls as they hold it; a new script has made none
        // yet.
        if let SessionEvent::JobCreated { job, spec } = &record.event {
            match spec.parent.filter(|_| spec.nests()) {
                Some(parent) => {
                    if let Some(calls) = self.calls.get_mut(&parent) {
                        calls.made(*job);
                    }
                }
                None if spec.role == JobRole::Script => {
                    self.calls.entry(*job).or_default();
                }
                None => {}
            }
        }
        // The next record joins what is ahead of a gap where there is one.
        if applied.entry != Some(self.through()) {
            return;
        }
        let from = self.records.first().map(|first| first.sequence);
        let holds = |at: RecordSeq| self.first == 0 || from.is_some_and(|from| at >= from);
        self.facts.observe(record, applied.fact, turn, holds);
        match &mut self.ahead {
            Some(ahead) => ahead.records.push(record.clone()),
            None => self.records.push(record.clone()),
        }
    }

    /// Keep `jobs`, which the session let go of, as they left them.
    pub fn unheld(&mut self, jobs: Vec<JobEnvelope>) {
        for job in jobs {
            self.jobs.insert(job.id, job);
        }
    }

    /// `request` as the session reads it now: each agent's newest as the observation
    /// holds it, any other as the pages read it.
    fn request<'a>(
        &'a self,
        live: &'a ObservationSnapshot,
        request: RequestSeq,
    ) -> Option<&'a RequestRecord> {
        (live.requests.get(request)).or_else(|| self.facts.requests.get(&request))
    }

    /// A job as the session last showed it.
    fn job<'a>(&'a self, live: &'a ObservationSnapshot, job: JobId) -> Option<&'a JobEnvelope> {
        live.jobs.get(&job).or_else(|| self.jobs.get(&job))
    }

    /// What it shows, in order, as `live` stands: the agent's own messages, its child's
    /// from `parent`, whose agent it is.
    pub fn items(&self, live: &ObservationSnapshot, parent: Option<&str>) -> Items {
        // What is held, then what is ahead of any gap.
        let ahead = self.ahead.iter().flat_map(|ahead| &ahead.records);
        let records: Vec<_> = self.records.iter().chain(ahead).collect();
        let completions = completions(&records);
        let prompts = live.views.prompts.values().map(|asked| &**asked);
        let mut folded = Items::default();
        for (at, record) in records.iter().enumerate() {
            let seq = record.sequence;
            match &record.event {
                SessionEvent::MessageCommitted {
                    message: Message::User(parts),
                } => {
                    let ran = std::cell::LazyCell::new(|| self.ran_after(live, &records, at));
                    for (index, part) in parts.iter().enumerate() {
                        let key = Key::Part(seq, index);
                        let kind = match (part, parent) {
                            (UserPart::Text { text }, None) => Kind::User {
                                text: text.clone(),
                                at: record.timestamp_millis,
                                ran: (*ran).clone(),
                            },
                            (UserPart::Text { text } | UserPart::ParentInput { text }, _) => {
                                Kind::Brief {
                                    from: parent.unwrap_or("root").to_owned(),
                                    text: text.clone(),
                                }
                            }
                            (UserPart::Attachment { attachment }, _) => {
                                Kind::Attachment(attachment.clone())
                            }
                            (UserPart::JobEvents { events }, _) => {
                                if !events.is_empty() {
                                    folded.delivery(Delivery {
                                        record: Arc::clone(record),
                                        index,
                                    });
                                }
                                continue;
                            }
                            (UserPart::Compaction { .. }, _) => continue,
                        };
                        folded.push(key, kind);
                    }
                }
                SessionEvent::MessageCommitted {
                    message: reply @ Message::Assistant(items),
                } => {
                    let message = seq.message();
                    let answer = self.facts.answers.get(&message);
                    let completed = completions.get(&message);
                    let spans = completed.map(|(_, spans)| *spans);
                    for (index, item) in items.iter().enumerate() {
                        let key = match answer {
                            Some(answer) => Key::Response(answer.request, index),
                            None => Key::Part(seq, index),
                        };
                        match item {
                            AssistantItem::Reasoning { id, blocks, .. } => {
                                let text: String = blocks.iter().map(|b| b.text.as_str()).collect();
                                let span = spans
                                    .and_then(|spans| spans.iter().find(|span| span.item == *id));
                                let ran =
                                    (span.map(|span| span.began), span.map(|span| span.ended));
                                folded.reasoning(key, &text, ReasoningStatus::Complete, ran);
                            }
                            AssistantItem::Text { blocks, .. } => {
                                let text: String = blocks.iter().map(|b| b.text.as_str()).collect();
                                if !text.trim().is_empty() {
                                    folded.push(key, Kind::Text(text));
                                }
                            }
                            AssistantItem::ToolCall { call, .. } => {
                                let made = (message, call.id().to_owned());
                                if !self.facts.admitted.contains(&made) {
                                    let result = self.facts.results.get(&made);
                                    folded.row(ToolRow::call(message, call, result));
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
                        let text = skyhook_display::provider::protocol::visible_text(items);
                        folded.push(
                            Key::Answered(seq),
                            Kind::Answered {
                                model: request.profile.name.to_string(),
                                took,
                                text,
                            },
                        );
                    }
                }
                SessionEvent::JobCreated { job, spec } if !spec.nests() => {
                    if let Some(job) = self.job(live, *job) {
                        folded.row(ToolRow::job(job, 0, prompts.clone()));
                    }
                }
                SessionEvent::ModelRequested { .. } => {
                    let request = seq.request();
                    let Some(record) = self.request(live, request) else {
                        continue;
                    };
                    if record.purpose != ModelPurpose::Agent {
                        continue;
                    }
                    // What streamed shows until the message it committed does.
                    let at = (self.agent.clone(), request);
                    let streaming = match record.phase {
                        RequestPhase::Open { message, .. } => message.is_none(),
                        RequestPhase::Completed { reply: Some(_), .. } => false,
                        _ => live.views.responses.contains_key(&at),
                    };
                    if streaming {
                        folded.streams.push((at, Vec::new()));
                    }
                    if let Some(failure) = Failure::of_request(record) {
                        folded.push(Key::Failed(seq), Kind::Failure(failure));
                    }
                }
                SessionEvent::AgentFailed { failure } if !self.facts.reported.contains(&seq) => {
                    let failure = Failure {
                        request: None,
                        at: record.timestamp_millis,
                        attempts: vec![Attempts {
                            first: 0,
                            last: 0,
                            error: failure.to_string(),
                        }],
                        unauthenticated: None,
                    };
                    folded.push(Key::Failed(seq), Kind::Failure(failure));
                }
                SessionEvent::Status { message } => {
                    folded.push(Key::Part(seq, 0), Kind::Status(message.clone()));
                }
                SessionEvent::Compaction { checkpoint } => {
                    folded.push(Key::Part(seq, 0), Kind::Status(checkpoint.trigger.status()));
                }
                SessionEvent::CompactionFailed { .. } => {
                    let said = CompactionFailure::STATUS.to_owned();
                    folded.push(Key::Part(seq, 0), Kind::Status(said));
                }
                _ => {}
            }
        }
        folded
    }

    /// The mode and model the turn of the user message at `at` ran on: its first request,
    /// or, before one is made, what the agent runs on now.
    fn ran_after(
        &self,
        live: &ObservationSnapshot,
        records: &[&Arc<EventRecord>],
        at: usize,
    ) -> Option<Ran> {
        let after = records[at + 1..]
            .iter()
            .find_map(|record| match record.event {
                SessionEvent::ModelRequested { .. } => {
                    let request = self.request(live, record.sequence.request())?;
                    (request.purpose == ModelPurpose::Agent).then_some(request)
                }
                _ => None,
            });
        let request = after.or_else(|| {
            let latest = live.requests.latest(&self.agent)?;
            live.requests.get(latest)
        })?;
        Some(Ran {
            mode: request.mode.as_ref().map(ToString::to_string),
            model: request.profile.name.to_string(),
        })
    }
}

/// When each committed message's response completed, and the span each of its reasoning
/// items streamed for, as the record that completed it tells them.
fn completions<'a>(
    records: &[&'a Arc<EventRecord>],
) -> HashMap<MessageSeq, (i64, &'a [ReasoningSpan])> {
    (records.iter())
        .filter_map(|record| match &record.event {
            SessionEvent::ResponseCompleted {
                message, reasoning, ..
            } => Some((*message, (record.timestamp_millis, reasoning.as_slice()))),
            _ => None,
        })
        .collect()
}

/// The records decide where a response shows, even when more records follow it. Only
/// what starts there needs folding again as it streams.
#[derive(Default, PartialEq)]
pub struct Items {
    history: Vec<Item>,
    /// Each response and what the records show after it, up to the next response.
    streams: Vec<((AgentId, RequestSeq), Vec<Item>)>,
}

impl Items {
    /// A stream can extend the last run of steps, or separate two runs of calls or events.
    pub fn settled(&self, chat: bool) -> &[Item] {
        if self.streams.is_empty() {
            return &self.history;
        }
        let mut settled = self.history.as_slice();
        if let Some((last, rest)) = settled.split_last()
            && let Some(next) = self.streams.iter().find_map(|(_, after)| after.first())
            && matches!(
                (&last.kind, &next.kind),
                (Kind::Tools(_), Kind::Tools(_)) | (Kind::Events(_), Kind::Events(_))
            )
        {
            settled = rest;
        }
        if chat {
            while let Some((_, rest)) = settled.split_last().filter(|(last, _)| chat::step(last)) {
                settled = rest;
            }
        }
        settled
    }

    pub fn tail(&self, live: &ObservationSnapshot, chat: bool) -> Vec<Item> {
        let mut tail = Self::default();
        tail.history
            .extend_from_slice(&self.history[self.settled(chat).len()..]);
        for (at, after) in &self.streams {
            if let Some(response) = live.views.responses.get(at) {
                tail.response(at.1, response);
            }
            for item in after {
                match &item.kind {
                    Kind::Tools(rows) => rows.iter().for_each(|row| tail.row(row.clone())),
                    Kind::Events(batches) => batches
                        .iter()
                        .for_each(|batch| tail.delivery(batch.clone())),
                    _ => tail.history.push(item.clone()),
                }
            }
        }
        tail.history
    }

    pub fn unauthenticated(&self) -> bool {
        self.history.iter().chain(self.streams.iter().flat_map(|(_, after)| after))
            .any(|item| matches!(&item.kind, Kind::Failure(failure) if failure.unauthenticated.is_some()))
    }

    fn current(&mut self) -> &mut Vec<Item> {
        self.streams
            .last_mut()
            .map_or(&mut self.history, |(_, after)| after)
    }

    fn push(&mut self, key: Key, kind: Kind) {
        self.current().push(Item { key, kind });
    }

    fn row(&mut self, row: ToolRow) {
        match self.current().last_mut() {
            Some(Item {
                kind: Kind::Tools(rows),
                ..
            }) => rows.push(row),
            _ => self.push(Key::Tools(row.key.clone()), Kind::Tools(vec![row])),
        }
    }

    fn delivery(&mut self, batch: Delivery) {
        match self.current().last_mut() {
            Some(Item {
                kind: Kind::Events(batches),
                ..
            }) => batches.push(batch),
            _ => self.push(batch.key(), Kind::Events(vec![batch])),
        }
    }

    fn response(&mut self, request: RequestSeq, response: &ObservedResponse) {
        if matches!(response.settlement(), Some(Settlement::Committed(_))) {
            return;
        }
        let blocks = response.blocks();
        for (index, block) in blocks.iter().enumerate() {
            let key = Key::Response(request, index);
            let next = blocks.get(index + 1).map(|next| next.began);
            match block.kind {
                ItemKind::Reasoning => {
                    let status = match response.streaming(block) {
                        true => ReasoningStatus::Running { since: block.began },
                        false if response.incomplete() => ReasoningStatus::Incomplete,
                        false => ReasoningStatus::Complete,
                    };
                    let ran = (Some(block.began), next);
                    self.reasoning(key, &block.text, status, ran);
                }
                ItemKind::Text if !block.text.trim().is_empty() => {
                    self.push(key, Kind::Text(block.text.clone()));
                }
                ItemKind::Text | ItemKind::ToolCall => {}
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
            let key = Key::Section(Box::new(key.clone()), index);
            self.push(key, Kind::Reasoning(reasoning));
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
    /// A block of a request's response, streaming or committed, at its place in it.
    Response(RequestSeq, usize),
    /// A run of tool rows, by its first.
    Tools(RowKey),
    /// A section of a block of reasoning, by the block's key and the section's place in it.
    Section(Box<Key>, usize),
    /// The failure of a request, or of a turn no request's failure reports.
    Failed(RecordSeq),
    /// What answered a turn, after the message that did.
    Answered(RecordSeq),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// What a person wrote, when, and the mode and model its turn ran on.
    User {
        text: String,
        at: i64,
        ran: Option<Ran>,
    },
    /// What a child agent was told by its parent.
    Brief {
        from: String,
        text: String,
    },
    Attachment(AttachmentRef),
    Reasoning(Reasoning),
    /// Text an agent wrote.
    Text(String),
    Tools(Vec<ToolRow>),
    /// Consecutive notifications as this agent received them.
    Events(Vec<Delivery>),
    /// A chat folds a run of reasoning and tool rows under its first item's key.
    Steps {
        count: usize,
        progress: chat::Progress,
        steps: Vec<Item>,
    },
    Failure(Failure),
    /// What the session's host said, never part of any agent's context.
    Status(String),
    /// A turn's answer: the model that answered it, how long its request took, and its
    /// text.
    Answered {
        model: String,
        took: Option<i64>,
        text: String,
    },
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

/// A part of an agent's reasoning, as the display crate's rule shows it: whether it is still
/// streaming, which it is open while, and, the last part of its block, when the block began
/// and ended where that is known.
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
    /// The request's number and the model it went to, where a request failed.
    pub request: Option<(u64, String)>,
    pub at: i64,
    pub attempts: Vec<Attempts>,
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

/// Attempts `first` through `last` that failed alike, none where the turn failed with no
/// attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempts {
    pub first: u64,
    pub last: u64,
    pub error: String,
}

impl Failure {
    /// The failure of `request`, once it failed for good.
    fn of_request(request: &RequestRecord) -> Option<Self> {
        let RequestPhase::Failed {
            attempt,
            failure,
            at,
        } = &request.phase
        else {
            return None;
        };
        let mut attempts: Vec<_> = (request.retried.iter())
            .map(|run| Attempts {
                first: run.first,
                last: run.last,
                error: run.failure.to_string(),
            })
            .collect();
        let last = attempt.unwrap_or(0);
        attempts.push(Attempts {
            first: last,
            last,
            error: failure.to_string(),
        });
        let unauthenticated = matches!(
            failure,
            RequestFailure::Model(skyhook_display::session::Failure::Provider(
                _,
                ProviderErrorKind::Authentication
            ))
        )
        .then(|| request.profile.name.provider.clone());
        Some(Self {
            request: Some((request.number.0.get(), request.profile.name.to_string())),
            at: *at,
            attempts,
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

    /// `Request 9 to codex/deep, after 5 attempts`.
    pub fn summary(&self) -> Option<String> {
        let (number, model) = self.request.as_ref()?;
        let tries = self.attempts.last().map_or(0, |attempts| attempts.last);
        Some(match tries > 1 {
            true => format!("Request {number} to {model}, after {tries} attempts"),
            false => format!("Request {number} to {model}"),
        })
    }

    /// Each run of attempts as its line says it: `attempts 1–4`, `attempt 5`, nothing for
    /// a failure no attempt made.
    pub fn lines(&self) -> Vec<(String, String)> {
        (self.attempts.iter())
            .map(|run| {
                let range = match run.first {
                    0 => String::new(),
                    first => skyhook_display::words::attempts(first, run.last),
                };
                (range, run.error.clone())
            })
            .collect()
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
        BlockRef, LiveResponse, ResponseEvent, Step, ToolCall, Usage,
    };
    use skyhook_display::session::{AttemptRef, CompletedOutcome, ProfileSnapshot, RequestNumber};
    use std::num::NonZeroU64;
    use tools::RowState;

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

    fn page(first: u64, records: Vec<Arc<EventRecord>>) -> TranscriptPage {
        TranscriptPage {
            first,
            records,
            facts: PageFacts::default(),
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

    fn tool_call(id: &str, tool: &str) -> ToolCall {
        let call = json!({"id": id, "name": tool, "arguments": {"path": "notes.txt"}});
        serde_json::from_value(call).unwrap()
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

    /// The job a call `call` of the message at `message` started, done.
    pub(crate) fn job(id: u64, message: u64, call: &str) -> JobEnvelope {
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
            id: JobId::new(id).unwrap(),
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

    fn kinds(items: &[Item]) -> Vec<&'static str> {
        (items.iter())
            .map(|item| match &item.kind {
                Kind::User { .. } => "user",
                Kind::Brief { .. } => "brief",
                Kind::Attachment(_) => "attachment",
                Kind::Reasoning(_) => "reasoning",
                Kind::Text(_) => "text",
                Kind::Tools(_) => "tools",
                Kind::Events(_) => "events",
                Kind::Steps { .. } => "steps",
                Kind::Failure(_) => "failure",
                Kind::Status(_) => "status",
                Kind::Answered { .. } => "answered",
            })
            .collect()
    }

    /// The calls of a response and the jobs they started are one run of rows: a call a job
    /// ran shows as that job's row, a call none ran as itself; the user's turn says what
    /// it ran on, finished reasoning the titles of its sections and how long it streamed,
    /// and a child's first message is its brief from its parent.
    #[test]
    fn a_turn_folds_into_its_message_reasoning_and_one_run_of_tool_rows() {
        let reasoning = AssistantItem::reasoning("r", 0, "**Reading**\n\nlooking", None);
        let calls = [("a", "read"), ("b", "lookup")]
            .map(|(id, tool)| AssistantItem::tool_call(id, 1, tool_call(id, tool)));
        let message = RecordSeq::new(3).message();
        let completed = SessionEvent::ResponseCompleted {
            attempt: AttemptRef {
                request: RecordSeq::new(2).request(),
                attempt: 1,
            },
            message,
            outcome: CompletedOutcome::ToolUse,
            reasoning: vec![ReasoningSpan {
                item: "r".parse().unwrap(),
                began: 2_000,
                ended: 16_000,
            }],
        };
        let started = SessionEvent::JobCreated {
            job: JobId::new(1).unwrap(),
            spec: job(1, 3, "a").spec,
        };
        let [first, second] = calls;
        let records = vec![
            record(1, user("read both")),
            record(2, requested()),
            record(3, assistant(vec![reasoning, first, second])),
            record(4, completed),
            record(5, started),
        ];
        let mut window = Window::opened(root(), page(0, records), vec![job(1, 3, "a")], Vec::new());
        window.facts.admitted.insert((message, "a".to_owned()));
        let request_at = RecordSeq::new(2).request();
        let requested = request(RequestPhase::Requested);
        window.facts.requests.insert(request_at, requested);
        let live = ObservationSnapshot::default();
        let items = window.items(&live, None).history;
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
        let rows: Vec<_> = rows
            .iter()
            .map(|row| (row.key.clone(), row.state))
            .collect();
        let job_row = (RowKey::Job(JobId::new(1).unwrap()), RowState::Done);
        let call_row = (RowKey::Call(message, "b".to_owned()), RowState::Queued);
        assert_eq!(rows, [call_row, job_row]);
        let child = window.items(&live, Some("profile-query")).history;
        let Kind::Brief { from, .. } = &child[0].kind else {
            unreachable!()
        };
        assert_eq!(from, "profile-query");
    }

    /// A block's parts are keyed by the block and the section's place, so a reader's choice
    /// opens one part and never the block's others; an untitled part folds under Reasoning,
    /// and only the block's last part says how long the block took.
    #[test]
    fn a_reasoning_blocks_parts_are_keyed_titled_and_timed_apart() {
        let reasoning = AssistantItem::reasoning("r", 0, "one\ntwo\n\n**Second**\n\nbody", None);
        let completed = SessionEvent::ResponseCompleted {
            attempt: AttemptRef {
                request: RecordSeq::new(0).request(),
                attempt: 1,
            },
            message: RecordSeq::new(1).message(),
            outcome: CompletedOutcome::Answer,
            reasoning: vec![ReasoningSpan {
                item: "r".parse().unwrap(),
                began: 2_000,
                ended: 16_000,
            }],
        };
        let records = vec![record(1, assistant(vec![reasoning])), record(2, completed)];
        let window = Window::opened(root(), page(0, records), Vec::new(), Vec::new());
        let items = window.items(&ObservationSnapshot::default(), None).history;
        let block = Key::Part(RecordSeq::new(1), 0);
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
                Key::Section(Box::new(block.clone()), 0),
                folded("Reasoning", "one\ntwo"),
                None,
            ),
            (
                Key::Section(Box::new(block), 1),
                folded("Second", "body"),
                Some(Time::Took(14_000)),
            ),
        ];
        assert_eq!(parts, expected);
    }

    /// What holds a script's calls is a prefix of them in the order made, whatever order
    /// pages and the calls told as they are made arrive in: a call read and then told is
    /// one; a call told while calls before it are left to read waits for them, then joins;
    /// a page that begins at no call held is left; a page that ends before what is held
    /// leaves what is held saying what follows.
    #[test]
    fn a_scripts_calls_are_a_prefix_whatever_order_they_arrive_in() {
        let id = |id| JobId::new(id).unwrap();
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
    /// rows: a first page in the order made with what is left to read after it, a script's
    /// own calls a level further in, a later page after the last held; a new script's calls
    /// as they are made; a script with no page served all left to read; a rejoin leaving
    /// what was made meanwhile to read; an earlier page leaving what is held.
    #[test]
    fn a_scripts_calls_show_under_its_row_a_page_at_a_time() {
        let nested = |id: u64, parent: u64| {
            let mut job = job(id, 0, "x");
            let mut spec = (*job.spec).clone();
            (spec.parent, spec.origin) = (JobId::new(parent).ok(), None);
            job.spec = Arc::new(spec);
            job
        };
        let script = |id: u64| {
            let mut job = job(id, 3, "s");
            let mut spec = (*job.spec).clone();
            spec.role = JobRole::Script;
            job.spec = Arc::new(spec);
            job
        };
        let id = |id| JobId::new(id).unwrap();
        let created = |job: &JobEnvelope| SessionEvent::JobCreated {
            job: job.id,
            spec: job.spec.clone(),
        };
        let records = vec![record(1, created(&script(1))), record(2, user("meanwhile"))];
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
            vec![script(1)],
            vec![first, theirs],
        );
        let live = ObservationSnapshot::default();
        assert_eq!(kinds(&window.items(&live, None).history), ["tools", "user"]);
        let shown = |window: &Window, parent| {
            (window
                .under(&live, id(parent), &mut Drawn::default())
                .into_iter())
            .map(|under| match under {
                Under::Row(row) => format!("{:?} at {}", row.job_id().unwrap(), row.depth),
                Under::More(parent, after) => format!("more of {parent:?} after {after:?}"),
            })
            .collect::<Vec<_>>()
        };
        let row = |job, depth| format!("{:?} at {depth}", id(job));
        let more = |parent, after: Option<u64>| {
            format!("more of {:?} after {:?}", id(parent), after.map(id))
        };
        assert_eq!(
            shown(&window, 1),
            [row(2, 1), row(4, 2), row(3, 1), more(1, Some(3))]
        );
        assert_eq!(window.calls_after(id(1)), Some(Some(id(3))));
        // A row is made again only as its job changes or an approval is asked of it; any
        // other stands as the same row.
        let mut drawn = Drawn::default();
        let rows = |live: &ObservationSnapshot, window: &Window, drawn: &mut Drawn| {
            (window.under(live, id(1), drawn).into_iter())
                .filter_map(|under| match under {
                    Under::Row(row) => Some(row),
                    Under::More(..) => None,
                })
                .collect::<Vec<_>>()
        };
        let before = rows(&live, &window, &mut drawn);
        let mut changed = nested(3, 1);
        changed.state = skyhook_display::job::JobState::Running;
        window.jobs.insert(id(3), changed);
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
        let applied = |entry| Applied {
            entry: Some(entry),
            ..Applied::default()
        };
        // A script started live takes its calls as it makes them, none of them a row of the
        // frame's own.
        window.observe(&record(3, created(&script(6))), applied(2), None);
        window.jobs.insert(id(6), script(6));
        window.observe(&record(4, created(&nested(7, 6))), applied(3), None);
        window.jobs.insert(id(7), nested(7, 6));
        assert_eq!(
            shown(&window, 1),
            [row(2, 1), row(4, 2), row(3, 1), row(5, 1)]
        );
        assert_eq!(shown(&window, 6), [row(7, 1)]);
        let rows: Vec<_> = (window.items(&live, None).history.into_iter())
            .map(|item| match item.kind {
                Kind::Tools(rows) => rows.iter().filter_map(ToolRow::job_id).collect(),
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(rows, [vec![id(1)], Vec::new(), vec![id(6)]]);
        // A script no page was served for has all its calls left to read.
        let unserved = Window::opened(
            root(),
            page(0, records.clone()),
            vec![script(1)],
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
        let fresh = Window::opened(root(), page(0, records), vec![script(1)], vec![fresh]);
        let mut rejoined = window.rejoined(fresh);
        let held = [row(2, 1), row(4, 2), more(2, Some(4)), row(3, 1), row(5, 1)];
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
        windows.observe(
            &record(6, user("while away")),
            Applied {
                entry: Some(5),
                ..Applied::default()
            },
            None,
        );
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

        let delivered = |events| SessionEvent::MessageCommitted {
            message: Message::User(vec![UserPart::JobEvents { events }]),
        };
        let id = JobId::new(1).unwrap();
        let message = JobEvent::Message(AgentMessage {
            id,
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
        let call = AssistantItem::tool_call("c", 0, tool_call("c", "read"));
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
        window.facts.requests.insert(
            at,
            request(RequestPhase::Open {
                attempt: 1,
                message: None,
                usage: None,
            }),
        );
        let mut live = ObservationSnapshot::default();
        let items = window.items(&live, None);
        let tail = items.tail(&live, false);
        assert!(items.settled(false).is_empty());
        assert_eq!(kinds(&tail), ["events", "tools", "events"]);
        let Kind::Events(batches) = &tail[0].kind else {
            unreachable!()
        };
        let events: Vec<_> = batches.iter().flat_map(Delivery::events).collect();
        assert_eq!(events, [&message, &host, &edited, &done]);
        let JobEvent::Job(view) = &done else {
            unreachable!()
        };
        assert_eq!(events::reply(view), Some("**Done**"));
        assert_eq!(
            kinds(&chat::fold(items.tail(&live, true), true)),
            ["events", "steps", "events"]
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
            kinds(&items.tail(&live, false)),
            ["events", "text", "events", "tools", "events"]
        );
    }

    /// A window takes each update's record of its agent that follows what it holds, and
    /// none it holds already or of another agent, and an earlier page only where it ends
    /// at the window's start; what streams of a request shows where the request is, its
    /// reasoning live under the title it streams under, joining the preceding steps in chat.
    #[test]
    fn a_window_follows_its_agents_records_and_streams_in_place() {
        let mut window = Window::opened(
            root(),
            page(3, vec![record(9, user("go"))]),
            Vec::new(),
            Vec::new(),
        );
        let applied = |entry| Applied {
            entry: Some(entry),
            ..Applied::default()
        };
        window.observe(&record(9, user("go")), applied(3), None);
        let call = AssistantItem::tool_call("c", 0, tool_call("c", "read"));
        window.observe(&record(10, assistant(vec![call])), applied(4), None);
        window.observe(&record(11, requested()), applied(5), None);
        let mut other = (*record(12, user("elsewhere"))).clone();
        other.agent = root().child(1);
        window.observe(&Arc::new(other), applied(6), None);
        assert_eq!((window.records.len(), window.earlier()), (3, Some(3)));
        let request_at = RecordSeq::new(11).request();
        let open = RequestPhase::Open {
            attempt: 1,
            message: None,
            usage: None,
        };
        window.facts.requests.insert(request_at, request(open));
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
        let items = window.items(&live, None);
        assert_eq!(kinds(items.settled(false)), ["user", "tools"]);
        assert_eq!(kinds(&items.tail(&live, false)), ["status"]);
        let streaming = ObservedResponse::Streaming(streaming);
        live.views.responses.insert((root(), request_at), streaming);
        let tail = items.tail(&live, false);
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
        assert_eq!(kinds(items.settled(true)), ["user"]);
        let chat = chat::fold(items.tail(&live, true), true);
        assert_eq!(kinds(&chat), ["steps", "status"]);
        assert_eq!(chat[0].key, items.settled(false)[1].key);
        assert!(matches!(chat[0].kind, Kind::Steps { count: 2, .. }));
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

    /// What streamed of a request gives way to the message it committed, which ends under
    /// its foot, the model and how long the request took; a failed turn the request's own
    /// card reports is not shown again.
    #[test]
    fn a_reply_takes_over_from_its_stream_and_its_failure_shows_once() {
        let message = RecordSeq::new(3).message();
        let request_at = RecordSeq::new(2).request();
        let completed = SessionEvent::ResponseCompleted {
            attempt: AttemptRef {
                request: request_at,
                attempt: 1,
            },
            message,
            outcome: CompletedOutcome::Answer,
            reasoning: Vec::new(),
        };
        let failed = SessionEvent::AgentFailed {
            failure: skyhook_display::session::Failure::Other("down".into()),
        };
        let records = vec![
            record(1, user("go")),
            record(2, requested()),
            record(3, assistant(vec![AssistantItem::text("t", 0, "done")])),
            record(4, completed),
            record(5, failed),
        ];
        let mut window = Window::opened(root(), page(0, records), Vec::new(), Vec::new());
        let answer = skyhook_display::session::Answer {
            request: request_at,
            turn: Some(1_000),
        };
        window.facts.answers.insert(message, answer);
        window.facts.reported.insert(RecordSeq::new(5));
        let replied = RequestPhase::Completed {
            attempt: 1,
            at: 5_000,
            usage: None,
            reply: Some(message),
        };
        window.facts.requests.insert(request_at, request(replied));
        let delta = ResponseEvent::Delta {
            block: BlockRef::single("t"),
            kind: ItemKind::Text,
            text: "don".into(),
        };
        let Step::Open(streaming) = LiveResponse::default().push(delta, 2_500) else {
            unreachable!()
        };
        let mut live = ObservationSnapshot::default();
        let streaming = ObservedResponse::Streaming(streaming);
        live.views.responses.insert((root(), request_at), streaming);
        let items = window.items(&live, None);
        let items = [items.settled(true), &items.tail(&live, true)].concat();
        assert_eq!(kinds(&items), ["user", "text", "answered"]);
        let Kind::Text(text) = &items[1].kind else {
            unreachable!()
        };
        let Kind::Answered { model, took, .. } = &items[2].kind else {
            unreachable!()
        };
        assert_eq!(
            (&**text, &**model, *took),
            ("done", "stand/deep", Some(3_000))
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
        assert_eq!(past.items(&live, None).history.len(), 4);
        let applied = |entry| Applied {
            entry: Some(entry),
            ..Applied::default()
        };
        past.observe(&record(12, user("told")), applied(11), None);
        past.prepend(
            page(3, vec![record(4, user("before"))]),
            Vec::new(),
            Vec::new(),
        );
        let missed = (7..=9).map(|at| record(at, user("missed"))).collect();
        past.fill(page(6, missed), Vec::new(), Vec::new());
        assert_eq!(shape(&past), (3, 9, None));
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
        let call = AssistantItem::tool_call("a", 1, tool_call("a", "read"));
        let records = vec![
            record(1, user("read it")),
            record(2, requested()),
            record(3, assistant(vec![call])),
        ];
        let window = Window::opened(root(), page(0, records), Vec::new(), Vec::new());
        let rows = |window: &Window| -> Vec<RowKey> {
            (window.items(&live, None).history.into_iter())
                .flat_map(|item| match item.kind {
                    Kind::Tools(rows) => rows.into_iter().map(|row| row.key).collect(),
                    _ => Vec::new(),
                })
                .collect()
        };
        assert_eq!(rows(&window), [RowKey::Call(message, "a".to_owned())]);
        let later = Window::opened(
            root(),
            page(6, vec![record(7, user("later"))]),
            Vec::new(),
            Vec::new(),
        );
        let mut window = window.rejoined(later);
        let made = job(1, 3, "a");
        let mut missed = page(
            3,
            vec![
                record(
                    4,
                    SessionEvent::JobCreated {
                        job: made.id,
                        spec: made.spec.clone(),
                    },
                ),
                record(5, user("meanwhile")),
                record(6, user("still")),
            ],
        );
        missed.facts.admitted.insert((message, "a".to_owned()));
        window.fill(missed, vec![made], Vec::new());
        assert_eq!(rows(&window), [RowKey::Job(JobId::new(1).unwrap())]);
        // Jobs the session let go of while nothing was told stand as it last held them, newer
        // than a call read on a page before: a call read running that ended shows as it
        // ended, even when its creation is outside the transcript window.
        let id = |id| JobId::new(id).unwrap();
        let script = {
            let mut job = job(1, 3, "s");
            let mut spec = (*job.spec).clone();
            spec.role = JobRole::Script;
            job.spec = Arc::new(spec);
            job
        };
        let call = {
            let mut job = job(2, 0, "x");
            let mut spec = (*job.spec).clone();
            (spec.parent, spec.origin) = (Some(id(1)), None);
            job.spec = Arc::new(spec);
            job
        };
        let mut read_running = call.clone();
        read_running.state = JobState::Running;
        let other = job(5, 0, "y");
        let created = |job: &JobEnvelope| SessionEvent::JobCreated {
            job: job.id,
            spec: job.spec.clone(),
        };
        let records = vec![record(1, created(&script)), record(2, created(&other))];
        let first = ChildPage {
            parent: id(1),
            after: None,
            jobs: vec![read_running],
            more: false,
        };
        let jobs = vec![script.clone(), other.clone()];
        let mut held = Window::opened(root(), page(0, records.clone()), jobs.clone(), vec![first]);
        held.unheld(vec![call]);
        let fresh = Window::opened(root(), page(0, records), jobs, Vec::new());
        let rejoined = held.rejoined(fresh);
        let states: Vec<_> = (rejoined
            .under(&live, id(1), &mut Drawn::default())
            .into_iter())
        .filter_map(|under| match under {
            Under::Row(row) => Some(row.state),
            Under::More(..) => None,
        })
        .collect();
        assert_eq!(states, [RowState::Done]);
    }

    /// A failure names its request, its model and how many attempts it took, and each run
    /// of attempts that failed alike.
    #[test]
    fn a_failure_reads_its_request_and_each_run_of_attempts() {
        let run = |first, last, error: &str| Attempts {
            first,
            last,
            error: error.into(),
        };
        let failure = Failure {
            request: Some((9, "codex/deep".into())),
            at: 0,
            attempts: vec![run(1, 4, "Overloaded"), run(5, 5, "not logged in")],
            unauthenticated: None,
        };
        let summary = failure.summary();
        assert_eq!(
            summary.as_deref(),
            Some("Request 9 to codex/deep, after 5 attempts")
        );
        let lines = failure.lines();
        let ranges: Vec<_> = lines.iter().map(|(range, _)| range.as_str()).collect();
        assert_eq!(ranges, ["attempts 1–4", "attempt 5"]);
    }
}
