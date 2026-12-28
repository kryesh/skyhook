//! Project each record independently. The pane owns the projected rows and
//! groups them for display: adjacent jobs can share a disclosure without
//! having to be projected together. Only split where both presentations can
//! break a run, keeping inputs together until a request names their model.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;

use skyhook_display::interaction::Asked;
use skyhook_display::session::{ObservedEvent, RuntimeEvent};
use skyhook_display::{Missed, Refresh, Streamed};

use super::*;

/// Each range is named by its first record. Joining pages can absorb an
/// earlier range boundary; only a new view replaces the whole set.
pub struct Changes {
    pub replace: bool,
    pub removed: Vec<RecordSeq>,
    pub unauthenticated: bool,
    pub ranges: Vec<(RecordSeq, Patch)>,
}

/// The records in one independently drawn range. A later observation can
/// replace a single source without replacing the run it contributes to.
#[derive(Default, PartialEq)]
pub struct Items {
    pub last: bool,
    sources: BTreeMap<RecordSeq, Source>,
    streams: BTreeSet<RecordSeq>,
    residents: usize,
}

/// A page join can move a range boundary. Ordinary updates only change the
/// records they settle, including records which no longer show anything.
pub struct Patch {
    reset: bool,
    last: bool,
    rows: Vec<(RecordSeq, Source)>,
}

impl Patch {
    pub fn apply(self, items: &mut Items) -> bool {
        let mut changed = self.reset || items.last != self.last;
        if self.reset {
            *items = Items::default();
        }
        items.last = self.last;
        for (at, source) in self.rows {
            let empty = source.empty();
            let streaming = source.stream.is_some();
            let resident = source.resident;
            match items.sources.entry(at) {
                Entry::Vacant(_) if empty => continue,
                Entry::Vacant(row) => {
                    row.insert(source);
                }
                Entry::Occupied(row) if *row.get() == source => continue,
                Entry::Occupied(mut row) => {
                    items.residents -= usize::from(row.get().resident);
                    if empty {
                        row.remove();
                    } else {
                        row.insert(source);
                    }
                }
            }
            changed = true;
            items.residents += usize::from(resident);
            if streaming {
                items.streams.insert(at);
            } else {
                items.streams.remove(&at);
            }
        }
        changed
    }

    pub fn into_items(self) -> Items {
        let mut items = Items::default();
        self.apply(&mut items);
        items
    }
}

impl Items {
    /// Only resident jobs can have live descendants or a prompt card.
    pub fn resident(&self) -> bool {
        self.residents != 0
    }

    pub fn streaming(&self) -> bool {
        !self.streams.is_empty()
    }

    /// A stream can extend the last run of steps, or separate two runs of
    /// calls or events. Walk back just that run, even on a long turn.
    fn split(&self, chat: bool) -> Option<(RecordSeq, usize)> {
        let &first = self.streams.first()?;
        let mut split = (first, 0);
        let mut before = self
            .sources
            .range(..first)
            .rev()
            .flat_map(|(&seq, source)| {
                source
                    .rows
                    .iter()
                    .enumerate()
                    .rev()
                    .map(move |(i, row)| ((seq, i), row))
            })
            .peekable();
        if let Some(next) = self
            .sources
            .range(first..)
            .find_map(|(_, source)| source.rows.first())
        {
            while let Some((at, _)) = before.next_if(|(_, last)| {
                matches!(
                    (&last.kind, &next.kind),
                    (Kind::Tools(_), Kind::Tools(_)) | (Kind::Events(_), Kind::Events(_))
                )
            }) {
                split = at;
            }
        }
        if chat {
            while let Some((at, _)) = before.next_if(|(_, row)| chat::step(row)) {
                split = at;
            }
        }
        Some(split)
    }

    pub fn settled(&self, chat: bool) -> Vec<Item> {
        let split = self.split(chat);
        let mut settled = Source::default();
        for (&seq, source) in &self.sources {
            if let Some((at, offset)) = split
                && at == seq
            {
                settled.extend(&source.rows[..offset]);
                break;
            }
            settled.extend(&source.rows);
        }
        settled.rows
    }

    pub fn tail(&self, live: &ObservationSnapshot, chat: bool, windows: &mut Windows) -> Vec<Item> {
        let Some((at, offset)) = self.split(chat) else {
            return Vec::new();
        };
        let mut tail = Source::default();
        for (&seq, source) in self.sources.range(at..) {
            if let Some(key) = source.stream.as_deref()
                && let Some(response) = live.views.responses.get(key)
            {
                let cached = matches!(response, ObservedResponse::Streaming(_))
                    .then(|| windows.streams.entry(key.1).or_default());
                tail.response(key.1, response, cached);
            }
            let start = if seq == at { offset } else { 0 };
            tail.extend(&source.rows[start..]);
        }
        tail.rows
    }
}

#[derive(Default)]
pub(super) struct Index {
    /// Transcript ordinals stay put when pages join on either side of a range.
    starts: BTreeMap<RecordSeq, u64>,
    gap: Option<Range<u64>>,
    through: u64,
    waiting: bool,
    jobs: HashMap<JobId, RecordSeq>,
    completions: HashMap<MessageSeq, u64>,
    dirty: BTreeMap<RecordSeq, Dirty>,
    removed: Vec<RecordSeq>,
    unauthenticated: HashSet<RecordSeq>,
}

#[derive(Default)]
struct Dirty {
    reset: bool,
    sources: BTreeSet<RecordSeq>,
}

impl Index {
    pub(super) fn changed(&mut self, at: RecordSeq) {
        if let Some((&range, _)) = self.starts.range(..=at).next_back() {
            let dirty = self.dirty.entry(range).or_default();
            if !dirty.reset {
                dirty.sources.insert(at);
            }
        }
    }

    pub(super) fn job(&mut self, job: JobId) {
        if let Some(&at) = self.jobs.get(&job) {
            self.changed(at);
        }
    }

    fn prompt(&mut self, asked: &Asked) {
        if let Some(job) = asked.approval_job() {
            self.job(job);
        }
    }

    fn extend(&mut self, window: &Window, live: &ObservationSnapshot) {
        let first = self.starts.first_key_value().map(|(_, &first)| first);
        let through = window.through();
        let append = self.through.max(window.first);
        if append < through {
            self.scan(window, live, append..through, true);
        }
        if let Some(gap) = &self.gap
            && window.end() > gap.start
        {
            // Restart at the turn straddling the gap, not at the first held turn.
            let at = window.record(gap.start).sequence();
            let start = self
                .starts
                .range(..at)
                .next_back()
                .map_or(window.first, |(_, &ordinal)| ordinal);
            self.scan(window, live, start..window.end().min(gap.end), false);
        }
        if let Some(first) = first
            && window.first < first
        {
            self.scan(window, live, window.first..first, false);
        }
        self.through = through;
        self.gap = window.ahead.as_ref().map(|ahead| window.end()..ahead.first);
    }

    /// Start at a range boundary (or continue the tail). After the insertion,
    /// the first split shared with the old index resets the input grouping, so
    /// all later ranges and their job and completion lookups still stand.
    fn scan(
        &mut self,
        window: &Window,
        live: &ObservationSnapshot,
        added: Range<u64>,
        append: bool,
    ) {
        let mut waiting = append && self.waiting;
        let mut current = if append {
            self.starts.last_key_value().map(|(&key, _)| key)
        } else {
            None
        };
        if let Some(tail) = current {
            self.dirty.entry(tail).or_default();
        }
        for ordinal in window.ordinals(added.start..window.through()) {
            let record = window.record(ordinal);
            let at = record.sequence();
            let mut split = false;
            match record.presented() {
                Presented::Request => {
                    if waiting && let Some(range) = current {
                        // Refresh the queued inputs' model. Until an agent request
                        // takes them up they follow the latest request instead.
                        self.dirty.entry(range).or_default().reset = true;
                        waiting = window
                            .request(live, at.request())
                            .is_none_or(|r| r.purpose != ModelPurpose::Agent);
                    }
                }
                Presented::User(_, parts) => {
                    split = !waiting
                        && parts.first().is_some_and(|part| {
                            matches!(
                                part.block(&window.agent),
                                UserBlock::Input(..)
                                    | UserBlock::Attachment(_)
                                    | UserBlock::Note(_)
                            )
                        });
                    waiting |= parts
                        .iter()
                        .any(|part| matches!(part.block(&window.agent), UserBlock::Input(..)));
                }
                Presented::Assistant(reply) => {
                    // A message leading with visible prose breaks both the
                    // Conversation and Chat runs, even mid-turn.
                    if !waiting && let Some(AssistantItem::Text { blocks, .. }) = reply.first() {
                        split = blocks.iter().any(|block| !block.text.trim().is_empty());
                    }
                }
                Presented::Completed { message, .. } => {
                    self.completions.insert(message, ordinal);
                    self.changed(message.into());
                }
                _ => {}
            }
            if current.is_none() || split {
                if ordinal >= added.end && self.starts.contains_key(&at) {
                    return;
                }
                self.starts.insert(at, ordinal);
                self.dirty.entry(at).or_default().reset = true;
                current = Some(at);
            } else if !append && self.starts.remove(&at).is_some() {
                self.dirty.remove(&at);
                self.removed.push(at);
            }
            if let ConversationRecord::Job(_, job) = record {
                self.jobs.insert(*job, at);
            }
        }
        self.waiting = waiting;
    }
}

impl Window {
    /// Iterate just the held ordinals on either side of a gap.
    pub(super) fn ordinals(&self, range: Range<u64>) -> impl Iterator<Item = u64> {
        let ahead = self.ahead.as_ref().map_or(range.end, |ahead| ahead.first);
        (range.start..range.end.min(self.end())).chain(range.start.max(ahead)..range.end)
    }

    pub(super) fn record(&self, ordinal: u64) -> &ConversationRecord {
        match &self.ahead {
            Some(ahead) if ordinal >= ahead.first => {
                &ahead.records[(ordinal - ahead.first) as usize]
            }
            _ => &self.records[(ordinal - self.first) as usize],
        }
    }

    /// Project the new records and the earlier sources this batch settled. A
    /// page join can regroup whole ranges; no intervening range needs a visit.
    pub fn project(&mut self, live: &ObservationSnapshot, caller: Option<&TargetRef>) -> Changes {
        let replace = self.index.is_none();
        let mut index = self.index.take().unwrap_or_default();
        let append = index.through;
        let tail = index.starts.last_key_value().map(|(&at, _)| at);
        index.extend(self, live);
        let approving =
            std::cell::LazyCell::new(|| live.views.approval_jobs().collect::<HashSet<_>>());
        let mut ranges = Vec::with_capacity(index.dirty.len());
        for (range, dirty) in std::mem::take(&mut index.dirty) {
            let next = index.starts.range(range..).nth(1);
            let end = next.map_or(index.through, |(_, &ordinal)| ordinal);
            let mut patch = Patch {
                reset: dirty.reset,
                last: next.is_none(),
                rows: Vec::new(),
            };
            let mut project = |ordinal, existing| {
                let at = self.record(ordinal).sequence();
                let source = self.source(live, ordinal, &index.completions, caller, |id| {
                    approving.contains(&id)
                });
                if source.unauthenticated() {
                    index.unauthenticated.insert(at);
                } else {
                    index.unauthenticated.remove(&at);
                }
                if existing || !source.empty() {
                    patch.rows.push((at, source));
                }
            };
            let start = if dirty.reset {
                index.starts[&range]
            } else {
                for at in dirty.sources {
                    if let Some(ordinal) = self.ordinal(at)
                        && ordinal < append
                    {
                        project(ordinal, true);
                    }
                }
                append
            };
            for ordinal in self.ordinals(start..end) {
                project(ordinal, false);
            }
            // Even a range with no new rows can stop being last. Chat is
            // then free to fold its trailing steps while the agent works.
            if dirty.reset || !patch.rows.is_empty() || (tail == Some(range) && !patch.last) {
                ranges.push((range, patch));
            }
        }
        let unauthenticated = !index.unauthenticated.is_empty();
        let removed = std::mem::take(&mut index.removed);
        self.index = Some(index);
        Changes {
            replace,
            removed,
            unauthenticated,
            ranges,
        }
    }

    fn ordinal(&self, at: RecordSeq) -> Option<u64> {
        let find = |first: u64, records: &VecDeque<ConversationRecord>| {
            records
                .binary_search_by_key(&at, |record| record.sequence())
                .ok()
                .map(|i| first + i as u64)
        };
        find(self.first, &self.records).or_else(|| {
            let ahead = self.ahead.as_ref()?;
            find(ahead.first, &ahead.records)
        })
    }
}

impl Windows {
    pub fn streamed(
        &mut self,
        live: &mut ObservationSnapshot,
        streamed: Streamed,
    ) -> Result<bool, Missed> {
        let Streamed {
            agent,
            request,
            change,
        } = streamed;
        let refresh = live.streamed(agent, request, change)?;
        let visible = refresh.visible();
        match refresh {
            Refresh::Whole => {
                self.streams.remove(&request);
            }
            Refresh::Blocks(changed) => {
                if let Some(rows) = self.streams.get_mut(&request) {
                    for index in changed {
                        if let Some(row) = rows.get_mut(index) {
                            *row = None;
                        }
                    }
                }
            }
        }
        Ok(visible)
    }

    /// Note rows affected by an event before it releases any prompt, and those
    /// interrupted without a new record when the observation stops.
    pub fn apply(&mut self, live: &mut ObservationSnapshot, event: ObservedEvent) -> Applied {
        match &event.event {
            RuntimeEvent::ResponseSettled { request, .. } => {
                self.streams.remove(request);
            }
            RuntimeEvent::Record(record) => {
                if let SessionEvent::ModelAttemptStarted(attempt)
                | SessionEvent::ModelFailed { attempt, .. } = &record.event
                {
                    self.streams.remove(&attempt.request);
                }
            }
            RuntimeEvent::Phase(phase) if !phase.runs() => self.streams.clear(),
            _ => {}
        }
        let Some(window) = self.current_mut() else {
            return live.apply(event);
        };
        let Some(index) = &mut window.index else {
            return live.apply(event);
        };
        match &event.event {
            RuntimeEvent::Job(job) => index.job(job.id),
            RuntimeEvent::Asked { asked, .. } => index.prompt(asked),
            RuntimeEvent::Unasked(id) => {
                if let Some(asked) = live.views.prompts.get(id) {
                    index.prompt(asked);
                }
            }
            RuntimeEvent::ResponseSettled { agent, request, .. } if *agent == window.agent => {
                index.changed((*request).into());
            }
            _ => {}
        }
        let applied = live.apply(event);
        for &job in &applied.stopped.jobs {
            index.job(job);
        }
        for &request in &applied.stopped.requests {
            index.changed(request.into());
        }
        applied
    }
}
