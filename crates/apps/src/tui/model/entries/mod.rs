//! Tab selection and ordered conversation projection, including call/result provenance.
//!
//! History is a fold over sources in place order: the loaded records of the viewed
//! agent's transcript, unsaved statuses, requests, jobs with the children loaded under
//! them, and what is not loaded past either end. Each source owns a contiguous segment of
//! entries, rebuilt only when something it was built from changes, so a new record
//! costs its own entries, not the history's.
mod build;
pub(super) use build::presents;

use crate::tui::model::OutputStore;

use super::changes::Changes;
use super::live::{live_tail, live_tail_responses};
use super::window::{Content, Window};
use super::{Entry, EntryKey, EntryView, Focus, Gap, Projection, Surface, Tab, UnsavedStatus};
use skyhook_base::job::JobId;
use skyhook_display::Catalog;
use skyhook_display::job::JobRole;
use skyhook_display::job::{JobEnvelope, Nested};
use skyhook_display::session::ObservationSnapshot;
use skyhook_display::session::{
    ConversationRecord, MessageSeq, RecordSeq, RequestRecord, RequestSeq,
};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolGroup {
    Response(MessageSeq),
    /// A job no response called, with its children.
    Job(JobId),
    Notification(RecordSeq, usize),
}

/// Something history entries are built from besides their own source.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Dep {
    /// A model request's ledger record or observed response.
    Request(RequestSeq),
    /// A job's state, output or owning agent.
    Job(JobId),
    /// A tool call's result, or the job it admitted.
    Call(MessageSeq, String),
    /// The view's expansion of the entry with this key.
    Entry(EntryKey),
}

/// What a segment is built from. Sources sort by place: transcript entries by
/// ordinal, unsaved statuses before the entries after their anchor, and a parent's
/// children after it, then its next page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Source {
    /// The draft's scope panel, ahead of everything the window holds.
    Scope,
    /// What lies before the first entry a list loaded.
    Earlier,
    Unsaved(usize),
    /// A transcript entry by ordinal.
    Transcript(u64),
    Request(RequestSeq),
    Job(JobId),
    /// A parent's children after those loaded.
    More(JobId),
    /// What lies after the last entry a list loaded.
    Later,
}

impl Source {
    /// What the window has not loaded at this source.
    fn gap(self) -> Option<Gap> {
        match self {
            Self::Earlier => Some(Gap::Earlier),
            Self::More(parent) => Some(Gap::More(parent)),
            Self::Later => Some(Gap::Later),
            _ => None,
        }
    }
}

/// Where a source's segment sorts: its parent's place, then its own source, so a
/// script's children sit directly under it even while scripts run in parallel.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Place(Vec<Source>);
impl Place {
    fn under(parent: Option<&Self>, source: Source) -> Self {
        let mut path = parent.map_or_else(Vec::new, |parent| parent.0.clone());
        path.push(source);
        Self(path)
    }

    fn source(&self) -> Source {
        *self.0.last().expect("a place ends with its own source")
    }

    fn depth(&self) -> usize {
        self.0.len() - 1
    }

    /// The cells a card at this place is indented by.
    fn indent(&self) -> u16 {
        (Nested::at(self.depth()).indent * NEST_INDENT) as u16
    }

    /// The tab's own entry this place belongs to, which anchors the view.
    fn focus(&self) -> Option<Focus> {
        match *self.0.first()? {
            Source::Transcript(ordinal) => Some(Focus::Ordinal(ordinal)),
            Source::Request(request) => Some(Focus::Request(request)),
            Source::Job(job) => Some(Focus::Job(job)),
            _ => None,
        }
    }
}

struct Segment {
    place: Place,
    start: usize,
    len: usize,
    /// What it was built from.
    deps: Vec<Dep>,
}

/// Job cards indent this many cells per level.
const NEST_INDENT: usize = 2;

/// One source's entries, their tool groups, and what they were built from.
#[derive(Default)]
struct Built {
    entries: Vec<Entry>,
    groups: Vec<Option<ToolGroup>>,
    deps: Vec<Dep>,
}
impl Built {
    fn push(&mut self, entry: Entry, group: Option<ToolGroup>) {
        self.deps.push(Dep::Entry(entry.key().clone()));
        self.entries.push(entry);
        self.groups.push(group);
    }
}

/// Everything history is built from.
#[derive(Clone, Copy)]
pub struct Inputs<'a> {
    pub live: &'a ObservationSnapshot,
    pub window: &'a Window,
    pub projection: &'a Projection,
    pub presentation: EntryView<'a>,
    pub outputs: &'a OutputStore,
    pub unsaved: &'a [UnsavedStatus],
    /// What the launch is configured with now.
    pub catalog: &'a Catalog,
}

impl<'a> Inputs<'a> {
    pub fn request(&self, request: RequestSeq) -> Option<&'a RequestRecord> {
        self.live
            .requests
            .freshest(request, self.window.request(request))
    }

    /// A job as the session last showed it.
    pub fn job(&self, job: &JobId) -> Option<&'a JobEnvelope> {
        self.projection.job(self.live, job)
    }

    /// What decides which places there are.
    fn shape(&self) -> (u64, usize, bool) {
        (
            self.window.shape,
            self.unsaved.len(),
            self.presentation.scope.is_some(),
        )
    }

    /// Every source the window holds for the viewed tab, in place order.
    fn places(&self) -> Vec<Place> {
        let mut places = Vec::new();
        let content = &self.window.content;
        let (earlier, later) = content.ends();
        places.extend((self.presentation.scope).map(|_| Place::under(None, Source::Scope)));
        places.extend(earlier.then(|| Place::under(None, Source::Earlier)));
        places.extend(later.then(|| Place::under(None, Source::Later)));
        match content {
            Content::Conversation(transcript) => {
                for (ordinal, record) in transcript.records() {
                    let place = Place::under(None, Source::Transcript(ordinal));
                    places.push(place.clone());
                    if let ConversationRecord::Job(_, job) = record {
                        self.children(&place, *job, &mut places);
                    }
                }
                // A status shows where its anchor is read.
                let agent = self.presentation.agent;
                let unsaved = self.unsaved.iter().enumerate();
                let unsaved = unsaved.filter(|(_, status)| {
                    &status.agent == agent
                        && status
                            .after
                            .map_or(!earlier, |after| transcript.run.holds(after))
                });
                places.extend(unsaved.map(|(index, status)| {
                    let anchor =
                        (status.after).map(|after| Place::under(None, Source::Transcript(after)));
                    Place::under(anchor.as_ref(), Source::Unsaved(index))
                }));
            }
            Content::Requests(list, _) => {
                let requests = list.kept().iter();
                places
                    .extend(requests.map(|request| Place::under(None, Source::Request(*request))));
            }
            Content::Jobs(list) => {
                for job in list.kept() {
                    let place = Place::under(None, Source::Job(*job));
                    places.push(place.clone());
                    self.children(&place, *job, &mut places);
                }
            }
        }
        places.sort_unstable();
        places.dedup();
        places
    }

    /// The places of `job`'s loaded children under `parent`, and theirs, then of what
    /// is left to load of them: a script's whose children were not read yet included.
    fn children(&self, parent: &Place, job: JobId, places: &mut Vec<Place>) {
        let Some(children) = self.window.children.get(&job) else {
            let script = self
                .job(&job)
                .is_some_and(|job| job.spec.role == JobRole::Script);
            places.extend(script.then(|| Place::under(Some(parent), Source::More(job))));
            return;
        };
        for child in children.kept() {
            let place = Place::under(Some(parent), Source::Job(*child));
            places.push(place.clone());
            if Nested::at(place.depth()).children {
                self.children(&place, *child, places);
            }
        }
        if children.later {
            places.push(Place::under(Some(parent), Source::More(job)));
        }
    }
}

/// Retained history for one agent and tab.
#[derive(Default)]
pub struct History {
    segments: Vec<Segment>,
    index: HashMap<Source, usize>,
    deps: HashMap<Dep, Vec<Source>>,
    /// Each entry's tool group, for the spacing between siblings.
    groups: Vec<Option<ToolGroup>>,
    /// The window shape, how many unsaved statuses there were and whether a scope
    /// panel showed when the places were last read.
    shape: Option<(u64, usize, bool)>,
}

impl History {
    pub fn len(&self) -> usize {
        self.groups.len()
    }

    /// A fresh history and its entries.
    pub fn build(inputs: Inputs<'_>) -> (Self, Vec<Entry>) {
        let mut history = Self {
            shape: Some(inputs.shape()),
            ..Self::default()
        };
        let mut entries = Vec::new();
        for place in inputs.places() {
            let built = build::source(&place, inputs);
            history.push(place, built, &mut entries);
        }
        let all = 0..entries.len();
        history.compact(inputs, &mut entries, all, &mut Changes::default());
        (history, entries)
    }

    pub(super) fn same_places(&self, inputs: Inputs<'_>) -> bool {
        self.shape == Some(inputs.shape())
    }

    /// Bring the places up to the window's and rebuild what `changed` names, reporting
    /// to `changes`. `entries` holds exactly this history's entries.
    pub fn update(
        &mut self,
        inputs: Inputs<'_>,
        entries: &mut Vec<Entry>,
        changed: HashSet<Dep>,
        changes: &mut Changes,
    ) {
        let shape = inputs.shape();
        let reshaped = self.shape != Some(shape);
        let mut rebuilt: Vec<_> = changed
            .iter()
            .filter_map(|dep| self.deps.get(dep))
            .flatten()
            .filter_map(|source| self.index.get(source).copied())
            .collect();
        rebuilt.sort_unstable();
        rebuilt.dedup();
        let places = reshaped.then(|| inputs.places());
        self.shape = Some(shape);
        self.apply(inputs, entries, rebuilt, places, changes);
    }

    /// Rebuild the segments at `rebuilt`, and when `places` is given, take its places:
    /// a rebuilt segment that keeps its length is replaced in place; the rest merge in
    /// one pass from the first segment that moves.
    fn apply(
        &mut self,
        inputs: Inputs<'_>,
        entries: &mut Vec<Entry>,
        rebuilt: Vec<usize>,
        places: Option<Vec<Place>>,
        changes: &mut Changes,
    ) {
        let mut touched = Vec::new();
        let mut resized = HashMap::new();
        for position in rebuilt {
            let place = self.segments[position].place.clone();
            let built = build::source(&place, inputs);
            let segment = &mut self.segments[position];
            let (start, len) = (segment.start, segment.len);
            touched.push(place.source());
            if built.entries.len() != len {
                resized.insert(position, built);
                continue;
            }
            self.register(position, built.deps);
            let old = entries[start..start + len].iter_mut();
            for (offset, (old, mut new)) in old.zip(built.entries).enumerate() {
                // Compaction below decides this from the neighbours as they end up.
                new.compact_after = old.compact_after;
                if *old != new {
                    *old = new;
                    changes.changed(start + offset);
                }
            }
            self.groups[start..start + len].copy_from_slice(&built.groups);
        }
        // The first segment whose place the window no longer holds there.
        let moved = places.as_ref().map(|places| {
            let same = self.segments.iter().zip(places);
            let same = same
                .take_while(|(segment, place)| segment.place == **place)
                .count();
            (same < self.segments.len().max(places.len())).then_some(same)
        });
        let from = resized.keys().copied().chain(moved.flatten()).min();
        if let Some(from) = from {
            let places =
                places.unwrap_or_else(|| self.segments.iter().map(|s| s.place.clone()).collect());
            let new = places[from.min(places.len())..].to_vec();
            touched.extend(new.iter().map(Place::source));
            // The entry before one removed may no longer sit tight against what follows.
            for at in self.merge(from, new, resized, inputs, entries, changes) {
                self.compact(inputs, entries, at.saturating_sub(1)..at, changes);
            }
        }
        for source in touched {
            if let Some(segment) = self.index.get(&source).map(|index| &self.segments[*index]) {
                let range = segment.start.saturating_sub(1)..segment.start + segment.len;
                self.compact(inputs, entries, range, changes);
            }
        }
    }

    /// Lay the segments from position `from` out again as `places` lists them, with
    /// `resized` rebuilt to another length, moving those kept and dropping the rest.
    /// Returns where entries were dropped.
    fn merge(
        &mut self,
        from: usize,
        places: Vec<Place>,
        mut resized: HashMap<usize, Built>,
        inputs: Inputs<'_>,
        entries: &mut Vec<Entry>,
        changes: &mut Changes,
    ) -> Vec<usize> {
        let mut dropped = Vec::new();
        let start = self.segments.get(from).map_or(entries.len(), |s| s.start);
        let mut moved_entries = entries.split_off(start).into_iter();
        let mut moved_groups = self.groups.split_off(start).into_iter();
        let old = self.segments.split_off(from);
        for segment in &old {
            self.index.remove(&segment.place.source());
        }
        let mut old = (from..).zip(old).peekable();
        let mut places = places.into_iter().peekable();
        loop {
            // Old segments before the next place are gone; one at it is kept.
            let step = match (places.peek(), old.peek()) {
                (None, None) => break dropped,
                (Some(place), Some((_, segment))) => place.cmp(&segment.place),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
            };
            let at = entries.len();
            match step {
                std::cmp::Ordering::Greater => {
                    let (_, segment) = old.next().expect("peeked");
                    moved_entries.by_ref().take(segment.len).for_each(drop);
                    moved_groups.by_ref().take(segment.len).for_each(drop);
                    self.unregister(&segment);
                    changes.splice(at, segment.len, 0);
                    dropped.push(at);
                }
                std::cmp::Ordering::Less => {
                    let place = places.next().expect("peeked");
                    let built = build::source(&place, inputs);
                    changes.splice(at, 0, built.entries.len());
                    self.push(place, built, entries);
                }
                std::cmp::Ordering::Equal => {
                    let (position, segment) = old.next().expect("peeked");
                    let place = places.next().expect("peeked");
                    let old_entries = moved_entries.by_ref().take(segment.len);
                    let old_groups = moved_groups.by_ref().take(segment.len);
                    match resized.remove(&position) {
                        Some(built) => {
                            old_entries.for_each(drop);
                            old_groups.for_each(drop);
                            self.unregister(&segment);
                            changes.splice(at, segment.len, built.entries.len());
                            self.push(place, built, entries);
                        }
                        None => {
                            entries.extend(old_entries);
                            self.groups.extend(old_groups);
                            self.index.insert(place.source(), self.segments.len());
                            self.segments.push(Segment {
                                start: at,
                                ..segment
                            });
                        }
                    }
                }
            }
        }
    }

    /// Append a segment built for `place`.
    fn push(&mut self, place: Place, built: Built, entries: &mut Vec<Entry>) {
        let (start, len) = (entries.len(), built.entries.len());
        entries.extend(built.entries);
        self.groups.extend(built.groups);
        let position = self.segments.len();
        self.index.insert(place.source(), position);
        let source = place.source();
        for dep in &built.deps {
            let sources = self.deps.entry(dep.clone()).or_default();
            if !sources.contains(&source) {
                sources.push(source);
            }
        }
        self.segments.push(Segment {
            place,
            start,
            len,
            deps: built.deps,
        });
    }

    /// Register the segment at `position` under `deps` instead of what it had.
    fn register(&mut self, position: usize, deps: Vec<Dep>) {
        let segment = std::mem::take(&mut self.segments[position].deps);
        let source = self.segments[position].place.source();
        self.forget(source, &segment);
        for dep in &deps {
            let sources = self.deps.entry(dep.clone()).or_default();
            if !sources.contains(&source) {
                sources.push(source);
            }
        }
        self.segments[position].deps = deps;
    }

    fn unregister(&mut self, segment: &Segment) {
        self.forget(segment.place.source(), &segment.deps);
    }

    fn forget(&mut self, source: Source, deps: &[Dep]) {
        for dep in deps {
            if let Some(sources) = self.deps.get_mut(dep) {
                sources.retain(|kept| *kept != source);
                if sources.is_empty() {
                    self.deps.remove(dep);
                }
            }
        }
    }

    /// An entry sits tight against the next when both share a tool group. It is
    /// stored on the entry so equality-based invalidation also relays out a
    /// neighbour when a sibling arrives or leaves.
    fn compact(
        &self,
        inputs: Inputs<'_>,
        entries: &mut [Entry],
        range: Range<usize>,
        changes: &mut Changes,
    ) {
        if inputs.presentation.tab != Tab::Conversation {
            return;
        }
        for index in range.start..range.end.min(entries.len()) {
            let next = self.groups.get(index + 1).copied().flatten();
            let compact = self.groups[index].is_some_and(|group| next == Some(group));
            if entries[index].compact_after != compact {
                entries[index].compact_after = compact;
                changes.changed(index);
            }
        }
    }

    /// The entries the loaded tab's own entry `focus` shows, with those placed under
    /// it.
    pub fn place(&self, focus: Focus) -> Option<Range<usize>> {
        let (at, own) = self.segment(focus);
        let under = &self.segments[at..];
        let count = under.partition_point(|segment| segment.place.0[0] == own);
        let last = under[..count].last()?;
        Some(self.segments[at].start..last.start + last.len)
    }

    /// The entry where `focus` shows, or would.
    pub fn at(&self, focus: Focus) -> usize {
        let (at, _) = self.segment(focus);
        self.segments
            .get(at)
            .map_or(self.len(), |segment| segment.start)
    }

    /// The first segment placed at or after `focus`, and its source.
    fn segment(&self, focus: Focus) -> (usize, Source) {
        let own = match focus {
            Focus::Ordinal(ordinal) => Source::Transcript(ordinal),
            Focus::Request(request) => Source::Request(request),
            Focus::Job(job) => Source::Job(job),
        };
        (
            self.segments
                .partition_point(|segment| segment.place.0[0] < own),
            own,
        )
    }

    /// The tab's own entry the entry at `index` belongs to.
    pub fn place_of(&self, index: usize) -> Option<Focus> {
        let at = self
            .segments
            .partition_point(|segment| segment.start + segment.len <= index);
        self.segments.get(at)?.place.focus()
    }
}

pub(super) fn status_entry(key: EntryKey, message: &dyn std::fmt::Display) -> Entry {
    Entry::new(key, format!("Status · {message}"), Surface::Status)
}

/// Shared by retained UI content and fresh export construction.
pub fn entries(inputs: Inputs<'_>, include_live: bool) -> Vec<Entry> {
    let (_, mut entries) = History::build(inputs);
    if include_live && inputs.presentation.tab == Tab::Conversation {
        let requests = live_tail_responses(inputs, inputs.presentation.agent);
        live_tail(inputs, requests, &mut entries);
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::super::tests::replay;
    use super::*;
    use crate::tests::bounded;
    use crate::tui::app::tests::{observe_seen_until, seen};
    use crate::tui::app::{
        App,
        tests::{
            activity, answered, ask, call, count, journal, latest_request, model_failed,
            observe_until, played_fixture, read, recorded, requested, stopped, streamed,
            whole_entries,
        },
    };
    use serde_json::json;
    use skyhook_display::Continue;
    use skyhook_display::provider::ProviderErrorKind;
    use skyhook_display::provider::protocol::{AssistantItem, Completion, CutReason, ItemKind};
    use skyhook_display::session::SessionEvent;
    use skyhook_display::session::{AgentActivity, AttemptFailure};

    #[tokio::test]
    async fn whitespace_only_turns_neither_create_agent_cards_nor_steal_the_answer_footer() {
        use crate::tui::format::span;
        let (_root, mut app, mut model, _session) = played_fixture().await;
        let asked = ask(app.viewer().unwrap(), "look");
        let reasoning = "Inspect the repository.";
        let whitespace = ["\n\n", "\n\n\n", " \t\r\n", "\u{2003}"];
        for (index, whitespace) in whitespace.into_iter().enumerate() {
            let read = call(&format!("read-{index}"), "read", json!({"path": "."}), 2);
            model.turn().await.end(vec![
                AssistantItem::reasoning("reasoning", 0, reasoning, Some(replay())),
                AssistantItem::text("separator", 1, whitespace),
                read,
            ]);
        }
        let answer = "  Actual answer with spacing.\n";
        model.turn().await.end(vec![
            AssistantItem::text("answer", 0, answer),
            AssistantItem::text("separator", 1, "\n\n"),
        ]);
        bounded(asked).await.unwrap().unwrap();
        // A standalone answer moves the tool turn out of the live request slice.
        let next = ask(app.viewer().unwrap(), "again");
        model.turn().await.answer("Another answer");
        bounded(next).await.unwrap().unwrap();
        let records = journal(app.viewer().unwrap()).await;
        let last = records.last().unwrap().sequence;
        observe_until(&mut app, |app| app.snapshot.applied >= last).await;

        let replayed = read(&app, &app.selected).await;
        let cards = replayed.entries(&app.outputs, true);
        let surfaced = |surface, text| {
            let cards = cards.iter();
            cards
                .filter(|card| card.surface == surface && card.text().contains(text))
                .count()
        };
        assert_eq!(surfaced(Surface::Reasoning, reasoning), whitespace.len());
        assert_eq!(surfaced(Surface::Tool, "read"), whitespace.len());
        // Only the last visible answer block gets the response time, and a longer
        // turn also gets its time from the first request, both live and on replay.
        let times = |event: fn(&SessionEvent) -> bool| {
            records
                .iter()
                .filter(move |r| event(&r.event))
                .map(|r| r.timestamp_millis)
        };
        let mut starts = times(requested);
        let turn = starts.next().unwrap();
        let single = starts.next_back().unwrap();
        let response = starts.next_back().unwrap();
        let mut ends = times(answered);
        let (first, second) = (ends.next().unwrap(), ends.next().unwrap());
        let mut tool_footer = format!("fixture · {}", span(response, first));
        if turn < response {
            tool_footer.push_str(&format!(" · turn {}", span(turn, first)));
        }
        let single_footer = format!("fixture · {}", span(single, second));
        let replay = replayed.entries(&app.outputs, false);
        for entries in [app.entries(), &replay] {
            let mut answers = entries
                .iter()
                .filter(|entry| entry.surface == Surface::Agent);
            assert!(answers.next().unwrap().text().ends_with(answer));
            assert_eq!(answers.count(), 1);
            let footers = entries.iter().filter_map(|entry| entry.footer.as_deref());
            assert_eq!(
                footers.collect::<Vec<_>>(),
                [tool_footer.as_str(), single_footer.as_str()]
            );
        }
    }

    #[tokio::test]
    async fn refusals_reach_the_transcript_as_errors_through_the_real_projection() {
        // Guards the journal-to-card wiring: rendering a refusal as an ordinary
        // failure would restore the silent-failure UX this classification exists
        // to prevent.
        let (_root, mut app, mut model, _session) = played_fixture().await;
        let failed = async |app: &mut App, failures: usize| {
            observe_seen_until(app, |_, seen| count(seen, model_failed) == failures).await;
            let request = latest_request(&seen(app).await).unwrap();
            let entries = whole_entries(app, false).await;
            let card = entries
                .into_iter()
                .find(|entry| entry.key() == &EntryKey::Retry(request));
            card.expect("a failure is presented in the conversation")
        };
        let asked = ask(app.viewer().unwrap(), "question");
        let refusal = Completion::cut(Vec::new(), CutReason::Refusal).unwrap();
        model.turn().await.complete(refusal);
        let _ = bounded(asked).await.unwrap();
        let card = failed(&mut app, 1).await;
        assert_eq!(card.surface, Surface::Error);
        assert!(card.text().contains(&super::super::retry::refusal_hint()));
        // An ordinary failure is an error too.
        let asked = ask(app.viewer().unwrap(), "again");
        let rejected = ProviderErrorKind::Protocol.error("rejected");
        model.turn().await.fail(rejected);
        let _ = bounded(asked).await.unwrap();
        let card = failed(&mut app, 2).await;
        assert_eq!(card.surface, Surface::Error);
    }

    /// A partial attempt shows where it settled until its agent's next turn begins,
    /// which lets go of it as a reopen does; the current stream stays last.
    #[tokio::test]
    async fn partial_attempts_show_until_the_next_turn_while_the_current_stream_stays_last() {
        let (_root, mut app, mut model, session) = played_fixture().await;
        let agent = app.root_agent().clone();
        let shown = async |app: &mut App| {
            let entries = whole_entries(app, false).await;
            let text = entries.iter().map(Entry::text).collect::<Vec<_>>();
            (text.join("\n"), entries)
        };
        let asked = ask(app.viewer().unwrap(), "first");
        let turn = model.turn().await;
        turn.delta("text", ItemKind::Text, "failed partial");
        observe_until(&mut app, |app| streamed(&app.snapshot, "failed partial")).await;
        turn.fail(ProviderErrorKind::Protocol.error("stream lost"));
        let _ = bounded(asked).await.unwrap();
        observe_seen_until(&mut app, |_, seen| count(seen, model_failed) == 1).await;
        assert_eq!(shown(&mut app).await.0.matches("failed partial").count(), 1);
        let (choice, mode) = (app.choice.clone().unwrap(), app.mode.clone());
        let retry = || Continue {
            choice: choice.clone(),
            mode: mode.clone(),
        };
        bounded(app.viewer().unwrap().call(retry())).await.unwrap();
        model.turn().await.answer("successful retry");
        observe_until(&mut app, |app| {
            activity(&app.snapshot, &agent) == Some(&AgentActivity::Idle)
        })
        .await;
        let asked = ask(app.viewer().unwrap(), "new followup");
        let turn = model.turn().await;
        turn.delta("reasoning", ItemKind::Reasoning, "interrupted thinking");
        turn.delta("text", ItemKind::Text, "interrupted partial");
        observe_until(&mut app, |app| {
            streamed(&app.snapshot, "interrupted partial")
        })
        .await;
        session.interrupt().await;
        let _ = bounded(asked).await.unwrap();
        observe_until(&mut app, |app| stopped(&app.snapshot, &agent)).await;
        let (text, _) = shown(&mut app).await;
        let order = [
            "successful retry",
            "new followup",
            "interrupted thinking",
            "Incomplete response\ninterrupted partial",
        ];
        for &[a, b] in order.array_windows() {
            assert!(
                text.find(a).unwrap() < text.find(b).unwrap(),
                "{a} must precede {b}: {text}"
            );
        }
        assert!(!text.contains("failed partial"), "{text}");
        bounded(app.viewer().unwrap().call(retry())).await.unwrap();
        let turn = model.turn().await;
        turn.delta("text", ItemKind::Text, "current stream");
        observe_until(&mut app, |app| streamed(&app.snapshot, "current stream")).await;
        let (text, entries) = shown(&mut app).await;
        assert!(!text.contains("interrupted partial"), "{text}");
        let last = entries
            .iter()
            .rev()
            .find(|entry| !matches!(entry.key(), EntryKey::Working(_)));
        assert!(last.unwrap().text().contains("current stream"));
    }

    /// An open retrying card lists its attempts' whole failures, a run per change,
    /// and still discloses them once an interrupt ends the retry.
    #[tokio::test]
    async fn retry_card_lists_each_attempts_whole_failure() {
        let (_root, mut app, mut model, session) = played_fixture().await;
        let _asked = ask(app.viewer().unwrap(), "question");
        let soon = Some(std::time::Duration::from_millis(10));
        for _ in 1..=2 {
            let busy = ProviderErrorKind::Unavailable.error("upstream busy");
            model.turn().await.fail(busy.with_retry_after(soon));
        }
        let error = format!("HTTP 429 slow down\n\u{1b}[31m{}", "x".repeat(1000));
        // A pending retry must outlast the reads; the interrupt below ends it.
        let hour = Some(std::time::Duration::from_secs(3600));
        let limited = ProviderErrorKind::RateLimited.error(error.clone());
        model.turn().await.fail(limited.with_retry_after(hour));
        let scheduled = |event: &SessionEvent| {
            matches!(
                event,
                SessionEvent::ModelFailed {
                    failure: AttemptFailure::Retrying { .. },
                    ..
                }
            )
        };
        observe_seen_until(&mut app, |_, seen| count(seen, scheduled) == 3).await;
        let records = seen(&app).await;
        let key = EntryKey::Retry(latest_request(&records).unwrap());
        // Safe to paint: the escape is cleaned away.
        let failures = format!(
            "attempts 1–2  Unavailable: upstream busy\n\
             attempt 3     RateLimited: HTTP 429 slow down\n{:14}[31m{}",
            "",
            "x".repeat(1000)
        );
        let whole = format!("http://127.0.0.1:1 · chat_completions\n{failures}");
        let stored = |event: &SessionEvent| {
            matches!(event, SessionEvent::ModelFailed {
                failure: AttemptFailure::Retrying { message, .. }, ..
            } if *message == error)
        };
        assert!(recorded(&records, stored));
        let check = async |app: &App, title: &str| {
            let shown = app
                .entries()
                .iter()
                .find(|card| card.key() == &key)
                .unwrap();
            assert!(shown.expandable());
            let replay = read(app, &app.selected).await;
            let closed = replay.entries(&app.outputs, false);
            let mut retries = closed.iter().filter(|card| card.key() == &key);
            assert_eq!(retries.next().unwrap().text(), format!("▸ {title}"));
            assert!(retries.next().is_none());
            let cards = replay.entries(&app.outputs, true);
            let card = cards.iter().find(|card| card.key() == &key).unwrap();
            assert_eq!(card.text(), format!("▾ {title}\n{whole}"));
            assert_eq!(card.body(), whole);
        };
        let retrying = "Retrying · attempt 4 · RateLimited · test/first (fixture)";
        check(&app, retrying).await;
        // Interrupting the backoff ends the turn, and with it the retry's countdown.
        session.interrupt().await;
        let ended = |event: &SessionEvent| matches!(event, SessionEvent::AgentInterrupted);
        observe_seen_until(&mut app, |_, seen| recorded(seen, ended)).await;
        check(&app, "Interrupted · attempt 3 · test/first (fixture)").await;
    }
}
