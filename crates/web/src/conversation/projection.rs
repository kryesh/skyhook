//! The ranges the transcript can draw independently. A new input separates both
//! tool/event runs and Chat steps. Keep consecutive inputs together until they
//! have a request: their headers name the first model that took them up.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;

use skyhook_display::interaction::Asked;
use skyhook_display::session::{ObservedEvent, RuntimeEvent};

use super::*;

/// Each range is named by its first record. Joining pages can absorb an
/// earlier range boundary; only a new view replaces the whole set.
pub struct Changes {
    pub replace: bool,
    pub removed: Vec<RecordSeq>,
    pub unauthenticated: bool,
    pub ranges: Vec<(RecordSeq, Items)>,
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
    dirty: BTreeSet<RecordSeq>,
    removed: Vec<RecordSeq>,
    unauthenticated: HashSet<RecordSeq>,
}

impl Index {
    pub(super) fn changed(&mut self, at: RecordSeq) {
        if let Some((&key, _)) = self.starts.range(..=at).next_back() {
            self.dirty.insert(key);
        }
    }

    pub(super) fn job(&mut self, job: JobId) {
        if let Some(&range) = self.jobs.get(&job) {
            self.dirty.insert(range);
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
            let at = window.record(gap.start).sequence;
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
        // The previous tail either grows or stops being last, allowing Chat
        // to fold its trailing steps even while the new turn is working.
        if let Some(tail) = current {
            self.dirty.insert(tail);
        }
        for ordinal in window.ordinals(added.start..window.through()) {
            let record = window.record(ordinal);
            let at = record.sequence;
            let mut split = false;
            match &record.event {
                SessionEvent::MessageCommitted {
                    message: Message::User(parts),
                } => {
                    split = !waiting
                        && parts.first().is_some_and(|part| {
                            matches!(
                                part.block(&window.agent),
                                UserBlock::Input(..) | UserBlock::Attachment(_)
                            )
                        });
                    waiting |= parts
                        .iter()
                        .any(|part| matches!(part.block(&window.agent), UserBlock::Input(..)));
                }
                SessionEvent::ModelRequested { .. } => {
                    if window
                        .request(live, at.request())
                        .is_some_and(|r| r.purpose == ModelPurpose::Agent)
                    {
                        waiting = false;
                    }
                }
                SessionEvent::ResponseCompleted { message, .. } => {
                    self.completions.insert(*message, ordinal);
                    self.changed((*message).into());
                }
                _ => {}
            }
            if current.is_none() || split {
                if ordinal >= added.end && self.starts.contains_key(&at) {
                    return;
                }
                self.starts.insert(at, ordinal);
                self.dirty.insert(at);
                current = Some(at);
            } else if !append && self.starts.remove(&at).is_some() {
                self.dirty.remove(&at);
                self.unauthenticated.remove(&at);
                self.removed.push(at);
            }
            if let SessionEvent::JobCreated { job, spec } = &record.event
                && !spec.nests()
            {
                self.jobs.insert(*job, current.unwrap());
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

    pub(super) fn record(&self, ordinal: u64) -> &Arc<EventRecord> {
        match &self.ahead {
            Some(ahead) if ordinal >= ahead.first => {
                &ahead.records[(ordinal - ahead.first) as usize]
            }
            _ => &self.records[(ordinal - self.first) as usize],
        }
    }

    /// Fold each changed range once, however many updates landed together.
    pub fn project(&mut self, live: &ObservationSnapshot, caller: Option<&TargetRef>) -> Changes {
        let replace = self.index.is_none();
        let mut index = self.index.take().unwrap_or_default();
        index.extend(self, live);
        let approving = std::cell::LazyCell::new(|| live.views.approval_jobs().collect());
        let mut ranges = Vec::with_capacity(index.dirty.len());
        for range in std::mem::take(&mut index.dirty) {
            let start = index.starts[&range];
            let next = index.starts.range(range..).nth(1);
            let end = next.map_or(index.through, |(_, &ordinal)| ordinal);
            let mut items = self.items(live, start..end, &index.completions, caller, &approving);
            items.last = next.is_none();
            if items.unauthenticated() {
                index.unauthenticated.insert(range);
            } else {
                index.unauthenticated.remove(&range);
            }
            ranges.push((range, items));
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
}

impl Windows {
    /// Note rows affected by an event before it releases any prompt, and those
    /// interrupted without a new record when the observation stops.
    pub fn apply(&mut self, live: &mut ObservationSnapshot, event: ObservedEvent) -> Applied {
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
