use super::changes::Changes;
use super::entries::{Dep, History, Inputs};
use super::live::{Live, grow_tail, live_tail, live_tail_responses};
use super::{Entry, EntryKey, EntryView, Tab};
use skyhook_base::job::JobId;
use skyhook_display::Refresh;
use skyhook_display::identity::AgentId;
use skyhook_display::session::RequestSeq;
use std::collections::{HashMap, HashSet, hash_map};

/// Retains rendered journal content across journal records and streaming events.
/// History folds new records and rebuilds only the entries whose sources changed;
/// the tail patches just the blocks that grew or changed timing. The caller
/// invalidates it for presentation changes, which rebuild everything, as do a
/// new agent, tab or detail setting, and a new day, since earlier times then show
/// their date; a toggled entry rebuilds only its source.
///
/// Entries and all indices share one owner. Render/export borrow the entries;
/// historical strings and documents are never cloned at the update boundary.
#[derive(Default)]
pub struct ContentCache {
    entries: Vec<Entry>,
    identity: Option<BuiltFor>,
    history: History,
    /// Requests whose responses form the live tail.
    live: Vec<Live>,
    /// The built agent's requests whose responses changed since.
    dirty_responses: HashMap<RequestSeq, Refresh>,
    invalid: HashSet<Dep>,
    /// What changed since the renderer last took the changes.
    changes: Changes,
}

/// What every entry was built for; any change rebuilds them all.
#[derive(PartialEq)]
struct BuiltFor {
    window: u64,
    agent: AgentId,
    tab: Tab,
    all_details: bool,
    today: chrono::NaiveDate,
}

impl ContentCache {
    /// Note that `agent`'s response to `request` changed as it streamed: what streams
    /// can replace content, reorder blocks, or end a block without changing its text.
    /// Never infer cache validity from string lengths.
    /// Another agent's are built afresh when it shows.
    pub fn streamed(&mut self, agent: &AgentId, request: RequestSeq, refresh: Refresh) {
        if (self.identity.as_ref()).is_some_and(|built| &built.agent == agent) {
            match self.dirty_responses.entry(request) {
                hash_map::Entry::Vacant(slot) => {
                    slot.insert(refresh);
                }
                hash_map::Entry::Occupied(mut slot) => slot.get_mut().include(refresh),
            }
        }
    }

    /// Refresh downloaded output for one tool without invalidating history.
    pub fn invalidate_job(&mut self, job: JobId) {
        self.invalid.insert(Dep::Job(job));
    }

    /// Rebuild every entry on the next update.
    pub fn invalidate(&mut self) {
        self.identity = None;
    }

    /// Rebuild the entry after its expansion changed.
    pub fn invalidate_entry(&mut self, key: EntryKey) {
        self.invalid.insert(Dep::Entry(key));
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The history the entries were folded from, which places them.
    pub fn history(&self) -> &History {
        &self.history
    }

    /// How the entries changed since the last call.
    pub fn take_changes(&mut self) -> Changes {
        std::mem::take(&mut self.changes)
    }

    /// Bring the entries up to date with `inputs`, of which `changed` did since the last
    /// call, noting what changed for the renderer.
    pub fn update(&mut self, inputs: Inputs<'_>, mut changed: HashSet<Dep>) {
        let entries = &mut self.entries;
        let EntryView {
            agent,
            tab,
            all_details,
            today,
            ..
        } = inputs.presentation;
        let identity = BuiltFor {
            window: inputs.window.id,
            agent: agent.clone(),
            tab,
            all_details,
            today,
        };
        changed.extend(self.invalid.drain());
        let rebuild = self.identity.as_ref() != Some(&identity);
        // A stream-only refresh does not edit any historical entries. Ledger
        // changes, retries, disclosures and authoritative reads take the full path.
        if !rebuild
            && tab == Tab::Conversation
            && changed.is_empty()
            && self.history.same_places(inputs)
            && grow_tail(
                inputs,
                &mut self.live,
                &self.dirty_responses,
                entries,
                self.history.len(),
                &mut self.changes,
            )
        {
            self.dirty_responses.clear();
            return;
        }
        changed.extend(self.dirty_responses.keys().copied().map(Dep::Request));
        let old = if rebuild {
            self.identity = Some(identity);
            let old = std::mem::take(entries);
            (self.history, *entries) = History::build(inputs);
            old
        } else {
            let tail = entries.split_off(self.history.len());
            (self.history).update(inputs, entries, changed, &mut self.changes);
            tail
        };
        if tab == Tab::Conversation {
            let requests: Vec<_> = if rebuild {
                live_tail_responses(inputs, agent)
            } else {
                let mut requests: Vec<_> = self
                    .live
                    .iter()
                    .map(|live| live.request)
                    .chain(self.dirty_responses.keys().copied())
                    .collect();
                requests.sort_unstable();
                requests.dedup();
                requests
            };
            self.live = live_tail(inputs, requests, entries);
        } else {
            self.live.clear();
        }
        self.dirty_responses.clear();
        // A rebuild keeps the layout of entries unchanged at their positions; a
        // reply committing to history takes the place of its live entries.
        let offset = if rebuild { 0 } else { self.history.len() };
        (self.changes).replace(&old, &entries[offset..], offset);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{job, loaded, replay};
    use super::super::{EntryKey, ResponseRef, Surface, Title};
    use super::*;
    use crate::tests::bounded;
    use crate::tui::app::tests::{observe_seen_find, observe_seen_next, observe_seen_until, seen};
    use crate::tui::app::{
        App,
        tests::{
            activity, ask, assistant, at, call, cancel_job, committed, completed, count,
            failing_call, job_events, job_of_call, latest_request, model_failed, observe_find,
            observe_next, observe_record, played_fixture, reached, recorded, results,
            sleeping_script, status, stopped, streamed, tool_error,
        },
        tests::{fixture, fresh, record_status, unsaved_at, viewing, whole_entries},
    };
    use crate::tui::format::{Clock, Timing};
    use serde_json::json;
    use skyhook_display::Update;
    use skyhook_display::job::JobTransition;
    use skyhook_display::provider::ProviderErrorKind;
    use skyhook_display::provider::protocol::{
        AssistantItem, BlockId, BlockRef, Completion, ItemId, ItemKind,
    };
    use skyhook_display::session::AgentActivity;
    use skyhook_display::session::{AttemptFailure, EventRecord, SessionEvent};
    use std::sync::Arc;

    /// An app viewing one tab, and what a renderer following its cache's changes
    /// laid out of it.
    struct Fold {
        app: App,
        laid: Vec<Option<Entry>>,
    }

    impl Fold {
        fn new(app: App) -> Self {
            let laid = app.entries().iter().cloned().map(Some).collect();
            Self { app, laid }
        }

        async fn tabs(source: &App) -> Vec<Self> {
            let mut tabs = Vec::new();
            for tab in [Tab::Conversation, Tab::Requests, Tab::Jobs] {
                tabs.push(Self::new(viewing(source, tab).await));
            }
            tabs
        }

        /// Bring the app's entries up to date and check them: equal to a fresh build
        /// from what it holds, and reproduced by moving what the changes move and
        /// laying out what they name over what was laid out before.
        fn refresh(&mut self) -> Changes {
            self.app.content_dirty = true;
            self.app.rebuild_content();
            assert!(
                self.app.entries() == fresh(&self.app),
                "the retained history differs from a fresh build"
            );
            let changes = self.app.content_cache.take_changes();
            for splice in &changes.splices {
                let range = splice.at..splice.at + splice.removed;
                (self.laid).splice(range, std::iter::repeat_n(None, splice.inserted));
            }
            for &index in &changes.dirty {
                self.laid[index] = Some(self.app.entries()[index].clone());
            }
            let laid = self.laid.iter().map(Option::as_ref);
            assert!(laid.eq(self.app.entries().iter().map(Some)), "{changes:?}");
            changes
        }

        /// Fold updates until the app has seen `revision`, checking after each.
        async fn catch_up(&mut self, revision: u64) {
            while self.app.snapshot.revision < revision {
                observe_next(&mut self.app).await;
                self.refresh();
            }
        }
    }

    /// The entries the model's responses produced: no user input or indicator.
    fn replies(app: &App) -> Vec<&Entry> {
        let entries = app.entries().iter();
        let reply = |entry: &&Entry| {
            !matches!(
                entry.key(),
                EntryKey::UserBlock { .. } | EntryKey::Working(_)
            )
        };
        entries.filter(reply).collect()
    }

    /// Observe updates through the next streamed response.
    async fn next_response(app: &mut App) {
        while !matches!(observe_next(app).await, Update::Response(_)) {}
    }

    /// Entries carry live timings for the renderer to paint and settle to what
    /// they took; a new local day dates earlier times.
    #[tokio::test]
    async fn entries_carry_timings_and_a_new_day_dates_them() {
        let (_root, mut app, mut model, _session) = played_fixture().await;
        let agent = app.root_agent().clone();
        let mut folds = Fold::tabs(&app).await;
        let asked = ask(app.viewer().unwrap(), "work");
        let turn = model.turn().await;
        let script = sleeping_script(app.viewer().unwrap());
        // The turn's attempt started before the model saw its request, so it is
        // journaled before the script's job runs.
        let script_job = |app: &App| {
            let mut jobs = app.snapshot.jobs.values();
            jobs.find(|job| job.spec.tool == "script").map(|job| job.id)
        };
        let job = observe_find(&mut app, script_job).await;
        reached(&mut app, job, JobTransition::Running).await;
        let since = app.snapshot.activity[&agent].since;
        for fold in &mut folds {
            fold.catch_up(app.snapshot.revision).await;
            let tab = fold.app.tab;
            let counting = fold
                .app
                .entries()
                .iter()
                .filter(|entry| entry.timing.live());
            let expected = if tab == Tab::Conversation { 2 } else { 1 };
            assert_eq!(counting.count(), expected, "{tab:?}");
            if tab == Tab::Conversation {
                let working = fold.app.entries().last().unwrap();
                assert_eq!(
                    (working.body(), working.timing),
                    ("Working", Timing::Since(since))
                );
            }
        }
        cancel_job(app.viewer().unwrap(), job).await.unwrap();
        let _ = bounded(script).await.unwrap();
        turn.answer("done");
        bounded(asked).await.unwrap().unwrap();
        observe_seen_until(&mut app, |app, seen| {
            activity(&app.snapshot, &agent) == Some(&AgentActivity::Idle)
                && recorded(seen, completed)
        })
        .await;
        // The day the session ran, which dates nothing it shows.
        let last = seen(&app).await.last().unwrap().timestamp_millis;
        for fold in &mut folds {
            fold.app.clock = Clock::at(last);
            fold.catch_up(app.snapshot.revision).await;
            let tab = fold.app.tab;
            fold.refresh();
            let timings: Vec<_> = (fold.app.entries().iter())
                .map(|entry| entry.timing)
                .filter(|timing| *timing != Timing::Untimed)
                .collect();
            let took = |timing: &Timing| matches!(timing, Timing::Took { .. });
            assert!(!timings.is_empty() && timings.iter().all(took), "{tab:?}");
            // Days later, request rows change: their send time gains its date.
            fold.app.clock = Clock::at(last + 2 * 86_400_000);
            let dated = fold.refresh();
            assert!(tab != Tab::Requests || !dated.is_empty());
        }
    }

    #[tokio::test]
    async fn synchronous_failure_refreshes_the_existing_call() {
        let (_root, app, mut model, _session) = played_fixture().await;
        let mut fold = Fold::new(app);
        let asked = ask(fold.app.viewer().unwrap(), "test it");
        // Reusing an admitted call's id on a later response does not reuse its job.
        let admitted = call("call", "read", json!({"path": "."}), 0);
        model.turn().await.end(vec![admitted]);
        model.turn().await.end(vec![failing_call("call")]);
        observe_seen_until(&mut fold.app, |_, seen| {
            count(seen, committed(assistant)) == 2
        })
        .await;
        fold.refresh();
        let tool = |entry: &Entry| entry.surface == Surface::Tool;
        let card = fold.app.entries().iter().rposition(tool).unwrap();
        let tools = |app: &App| app.entries().iter().filter(|entry| tool(entry)).count();
        let key = fold.app.entries()[card].key().clone();
        // The results commit refreshes the card in place, as does expanding it, which
        // shows the error the collapsed card leaves out.
        let (job, error) = observe_seen_find(&mut fold.app, |_, seen| {
            (count(seen, committed(results)) == 2).then(|| {
                (
                    job_of_call(seen, "call").unwrap(),
                    tool_error(seen).to_owned(),
                )
            })
        })
        .await;
        assert_eq!(fold.refresh().dirty, [card]);
        assert_eq!(tools(&fold.app), 2);
        let collapsed = &fold.app.entries()[card];
        assert_eq!((collapsed.key(), collapsed.job_id()), (&key, None));
        assert!(collapsed.text().contains("Failed") && collapsed.expandable());
        assert!(!collapsed.text().contains(&error));
        fold.app.view().set_expanded(key.clone(), true);
        fold.app.content_cache.invalidate_entry(key.clone());
        assert_eq!(fold.refresh().dirty, [card]);
        assert_eq!(tools(&fold.app), 2);
        let expanded = &fold.app.entries()[card];
        assert_eq!(expanded.key(), &key);
        for part in ["Arguments", "Output", error.as_str()] {
            assert!(expanded.text().contains(part));
        }
        assert!(expanded.document().is_some());
        model.turn().await.answer("done");
        bounded(asked).await.unwrap().unwrap();
        let replay = whole_entries(&mut fold.app, false).await;
        let mut cards = replay.iter().filter(|entry| tool(entry));
        let admitted = cards.next().unwrap();
        let failed = cards.next().unwrap();
        assert!(cards.next().is_none());
        assert_eq!(admitted.job_id(), Some(job));
        assert_ne!(admitted.key(), &key);
        assert_eq!((failed.key(), failed.job_id()), (&key, None));
        assert_eq!(failed.text(), "▸ × exec · Failed");
        assert!(failed.expandable());
    }

    #[tokio::test]
    async fn content_cache_refreshes_only_invalidated_tool_output() {
        use skyhook_display::job::{JobRole, JobState};
        use skyhook_display::session::Page;
        use skyhook_display::{Loaded, Read};

        let (_root, app) = fixture().await;
        let mut fold = Fold::new(viewing(&app, Tab::Jobs).await);
        let page = Loaded {
            read: Read::Roots(Page::First, None),
            jobs: (1..=3)
                .map(|id| job(id, JobRole::Tool, JobState::Completed))
                .collect(),
            children: Vec::new(),
        };
        let id = page.jobs[1].id;
        let jobs = fold.app.window.as_mut().unwrap().add(page);
        fold.app.projection.read(jobs);
        fold.app.details = true;
        fold.refresh();
        assert_eq!(fold.app.entries().len(), 3);
        let output = json!({"result": {"stdout": "new output"}});
        loaded(&mut fold.app.outputs, id, output);
        fold.app.content_cache.invalidate_job(id);
        assert_eq!(fold.refresh().dirty, [1]);
        assert!(fold.app.entries()[1].text().contains("new output"));
    }

    #[tokio::test]
    async fn content_cache_reasoning_matches_uncached_across_shape_changes() {
        let (_root, app, mut model, _session) = played_fixture().await;
        let mut fold = Fold::new(app);
        let agent = fold.app.root_agent().clone();
        let _asked = ask(fold.app.viewer().unwrap(), "think");
        let turn = model.turn().await;
        let request = observe_seen_find(&mut fold.app, |_, seen| latest_request(seen)).await;
        fold.refresh();
        for text in ["\n", "first", "\n", "second", "\r\n", "third", "\n\n"] {
            turn.delta("reasoning", ItemKind::Reasoning, text);
            next_response(&mut fold.app).await;
            fold.refresh();
        }
        let streaming = fold.app.snapshot.clone();
        // The call ends reasoning, restoring the working indicator. Its arguments
        // keep streaming into the observation without changing the transcript.
        turn.delta("call", ItemKind::ToolCall, "{");
        next_response(&mut fold.app).await;
        assert!(fold.app.content_dirty);
        fold.refresh();
        assert!(matches!(
            fold.app.entries().last().unwrap().key(),
            EntryKey::Working(_)
        ));
        fold.app.dirty = false;
        turn.delta("call", ItemKind::ToolCall, "}");
        next_response(&mut fold.app).await;
        assert!(!fold.app.dirty && !fold.app.content_dirty);
        assert!(streamed(&fold.app.snapshot, "{}"));
        turn.delta("text", ItemKind::Text, "ans");
        next_response(&mut fold.app).await;
        fold.refresh();
        // Two reads before the next frame; neither touches the reasoning.
        for suffix in ["w\r", "er"] {
            turn.delta("text", ItemKind::Text, suffix);
            next_response(&mut fold.app).await;
        }
        let changes = fold.refresh();
        let answer = fold
            .app
            .entries()
            .iter()
            .position(|entry| entry.body() == "answer")
            .unwrap();
        assert_eq!(changes.dirty, [answer]);
        // An equal-length authoritative replacement at the end must invalidate entries.
        let key = (agent, request);
        let provisional = fold.app.snapshot.views.responses[&key].blocks()[0]
            .text
            .clone();
        let replacement = provisional.replace("first", "FIRST");
        assert_eq!(replacement.len(), provisional.len());
        let (item, block) = (String::from("reasoning"), String::from("reasoning:0"));
        turn.complete(
            Completion::answer(vec![
                AssistantItem::reasoning("reasoning", 0, replacement.clone(), Some(replay())),
                AssistantItem::text("text", 1, "answer"),
            ])
            .unwrap(),
        );
        // The reply's end shows as it streamed, unless its commit got there first.
        observe_seen_until(&mut fold.app, |app, seen| {
            let live = app.snapshot.views.responses.get(&key);
            live.is_some_and(|response| response.blocks()[0].text == replacement)
                || recorded(seen, committed(assistant))
        })
        .await;
        fold.refresh();
        let reasoning =
            (fold.app.entries().iter()).find(|entry| entry.surface == Surface::Reasoning);
        let reasoning = reasoning.unwrap();
        assert!(!reasoning.timing.live());
        assert_eq!(
            reasoning.title(),
            Some(&Title::disclosed("Reasoning", false))
        );
        let block_ref = |item: &str, block: &str| BlockRef {
            item: ItemId::try_from(item.to_owned()).unwrap(),
            block: BlockId::try_from(block.to_owned()).unwrap(),
        };
        let response_ref = ResponseRef::Request(request);
        let keys = vec![
            EntryKey::Reasoning {
                response: response_ref,
                block: block_ref(&item, &block),
                section: 0,
            },
            EntryKey::Block {
                response: response_ref,
                block: block_ref("text", "text:0"),
            },
        ];
        let cached = |app: &App| {
            let replies = replies(app).into_iter();
            replies.map(|entry| entry.key().clone()).collect::<Vec<_>>()
        };
        assert_eq!(cached(&fold.app), keys);
        observe_record(&mut fold.app, committed(assistant)).await;
        fold.refresh();
        assert_eq!(cached(&fold.app), keys);

        // A viewer can observe the reasoning mid-stream but load its last page
        // after the answer commits. Only the committed blocks should appear.
        let mut overlap = viewing(&fold.app, Tab::Conversation).await;
        overlap.snapshot = streaming;
        overlap.refresh();
        overlap.rebuild_content();
        assert_eq!(cached(&overlap), keys);
    }

    #[tokio::test]
    async fn retry_error_lifecycle_matches_fresh_rendering_and_replay() {
        let (_root, app, mut model, _session) = played_fixture().await;
        let mut fold = Fold::new(app);
        // Details disclose the pending retry's whole card.
        fold.app.details = true;
        let asked = ask(fold.app.viewer().unwrap(), "question");
        let delay = std::time::Duration::from_millis(10);
        let request = observe_seen_find(&mut fold.app, |_, seen| latest_request(seen)).await;
        let started = |event: &SessionEvent| matches!(event, SessionEvent::ModelAttemptStarted(_));
        let scheduled = |event: &SessionEvent| {
            matches!(
                event,
                SessionEvent::ModelFailed {
                    failure: AttemptFailure::Retrying { .. },
                    ..
                }
            )
        };
        for attempt in 1..=2 {
            let turn = model.turn().await;
            observe_seen_until(&mut fold.app, |_, seen| count(seen, started) == attempt).await;
            fold.refresh();
            assert!(replies(&fold.app).is_empty());
            for (index, suffix) in [format!("partial {attempt}"), " updated".into()]
                .into_iter()
                .enumerate()
            {
                turn.delta("text", ItemKind::Text, &suffix);
                next_response(&mut fold.app).await;
                let dirty = fold.refresh().dirty;
                let replies = replies(&fold.app);
                assert_eq!(replies.len(), 1, "delta {index}");
                let reply = (fold.app.entries().iter()).position(|entry| entry == replies[0]);
                assert!(dirty.contains(&reply.unwrap()), "delta {index}");
                assert!(!replies[0].text().contains("attempt"));
            }
            if attempt == 2 {
                let answer = vec![AssistantItem::text("answer", 0, "final answer")];
                turn.complete(Completion::answer(answer).unwrap());
                break;
            }
            let error = ProviderErrorKind::Unavailable.error("HTTP 503 [code=overloaded]");
            turn.fail(error.with_retry_after(Some(delay)));
            let failed = observe_seen_find(&mut fold.app, |_, seen| at(seen, scheduled)).await;
            fold.refresh();
            let replies = replies(&fold.app);
            assert_eq!(replies.len(), 1);
            assert_eq!(replies[0].key(), &EntryKey::Retry(request));
            // The card counts down to the next attempt.
            let due = Timing::Until(failed + 10);
            assert_eq!(replies[0].timing, due);
            let text = replies[0].text();
            assert!(text.contains("HTTP 503"), "{text}");
            assert!(text.ends_with(&format!("partial {attempt} updated")));
        }
        // The attempt that succeeds commits its answer, which replaces the retry card,
        // including on replay.
        observe_record(&mut fold.app, committed(assistant)).await;
        fold.refresh();
        let replies_now = replies(&fold.app);
        assert_eq!(replies_now.len(), 1);
        let committed = replies_now[0].clone();
        let text = committed.text();
        assert!(
            text.ends_with("final answer")
                && !text.contains("attempt")
                && !text.contains("partial")
        );
        assert!(committed.footer.is_some());
        let _ = bounded(asked).await.unwrap();
        observe_seen_until(&mut fold.app, |_, seen| {
            recorded(seen, completed) && count(seen, model_failed) == 1
        })
        .await;
        fold.refresh();
        // Only its footer changes, now that the request has settled.
        let intact =
            |entry: &Entry| entry.key() == committed.key() && entry.text() == committed.text();
        assert!(fold.app.entries().iter().any(intact));
        assert_eq!(replies(&fold.app).len(), 1);
        // What the store reads of the journal shows the same.
        let read = whole_entries(&mut fold.app, true).await;
        fold.refresh();
        assert!(fold.app.entries() == read);
    }

    /// Every tab's retained history matches a fresh build after each update of a
    /// mixed session.
    #[tokio::test]
    async fn incremental_history_matches_a_fresh_build_update_by_update() {
        let (_root, mut app, mut model, session) = played_fixture().await;
        let agent = app.root_agent().clone();
        let mut tabs = Fold::tabs(&app).await;
        let asked = ask(app.viewer().unwrap(), "question");
        // Fold updates until `done`, checking every tab after each. The same
        // records identify the job to cancel and the expected card order.
        let mut records = Vec::new();
        let mut advance =
            async |records: &mut Vec<Arc<EventRecord>>,
                   done: &dyn Fn(&App, &[Arc<EventRecord>]) -> bool| {
                while !done(&app, records) {
                    observe_seen_next(&mut app, records).await;
                    for fold in &mut tabs {
                        fold.catch_up(app.snapshot.revision).await;
                    }
                }
            };
        let turn = model.turn().await;
        turn.delta("text", ItemKind::Text, "partial");
        let delay = Some(std::time::Duration::from_millis(10));
        turn.fail(
            ProviderErrorKind::Unavailable
                .error("HTTP 503")
                .with_retry_after(delay),
        );
        let turn = model.turn().await;
        let script = |children: usize| {
            let read = "await tool.read({path:'.'});";
            json!({"source": read.repeat(children)})
        };
        turn.end(vec![
            AssistantItem::text("text", 0, "working on it"),
            call("admitted", "read", json!({"path": "."}), 1),
            call("script", "script", script(2), 2),
            call("parallel", "script", script(1), 3),
            call(
                "plain",
                "script",
                json!({"source": "await sleep(60000);", "bg": true}),
                4,
            ),
        ]);
        // The background call ends only once the next request has gone out, so the
        // wait wakes on it and its event commits as a notification.
        model
            .turn()
            .await
            .end(vec![call("wait", "wait", json!({}), 0)]);
        advance(&mut records, &|_, seen| {
            job_of_call(seen, "plain").is_some()
        })
        .await;
        let plain = job_of_call(&records, "plain").unwrap();
        session.cancel_job(plain).await.unwrap();
        let turn = model.turn().await;
        let notified = |_: &App, seen: &[Arc<EventRecord>]| recorded(seen, committed(job_events));
        advance(&mut records, &notified).await;
        turn.delta("text", ItemKind::Text, "cut short");
        advance(&mut records, &|app, _| streamed(&app.snapshot, "cut short")).await;
        session.interrupt().await;
        let _ = bounded(asked).await.unwrap();
        advance(&mut records, &|app, _| stopped(&app.snapshot, &agent)).await;
        session
            .record_status(agent.clone(), "done".into())
            .await
            .unwrap();
        advance(&mut records, &|_, seen| recorded(seen, status)).await;

        // The scripts run in parallel, so their children may interleave in the
        // journal. Whatever order they landed in, each script's children sit
        // directly under it, indented, on both tabs, and the response's tool cards
        // stay one tight block.
        let mut tree = Vec::new();
        for id in ["admitted", "script", "parallel", "plain"] {
            let job = job_of_call(&records, id).unwrap();
            tree.push((job, 0));
            tree.extend(records.iter().filter_map(|record| match &record.event {
                SessionEvent::JobCreated {
                    job: child, spec, ..
                } if spec.parent == Some(job) => Some((*child, 2)),
                _ => None,
            }));
        }
        assert_eq!(tree.len(), 7);
        let cards = |entries: &[Entry]| -> Vec<_> {
            let cards = entries.iter().filter_map(|e| Some((e.job_id()?, e.indent)));
            cards.collect()
        };
        let entries = tabs[0].app.entries();
        let first = entries.iter().position(|entry| entry.job_id().is_some());
        let block = &entries[first.unwrap()..][..7];
        assert_eq!(cards(block), tree);
        assert!(block[..6].iter().all(|entry| entry.compact_after));
        assert_eq!(cards(tabs[2].app.entries())[..7], tree);
    }

    /// Unsaved statuses keep their place as history grows: before every entry,
    /// or after the one that was newest when they arrived.
    #[tokio::test]
    async fn unsaved_statuses_keep_their_place_as_history_grows() {
        let (_root, app) = fixture().await;
        let viewer = app.viewer().unwrap().clone();
        let mut fold = Fold::new(app);
        let agent = fold.app.root_agent().clone();
        record_status(&viewer, agent.clone(), "saved".into())
            .await
            .unwrap();
        observe_record(&mut fold.app, status).await;
        fold.refresh();
        let saved = fold.app.snapshot.views.entries[&agent] - 1;
        unsaved_at(&mut fold.app, Some(saved), "anchored");
        unsaved_at(&mut fold.app, None, "drafted");
        fold.refresh();
        record_status(&viewer, agent.clone(), "later".into())
            .await
            .unwrap();
        let later = |event: &SessionEvent| matches!(event, SessionEvent::Status { message } if message == "later");
        observe_record(&mut fold.app, later).await;
        fold.refresh();
        let texts: Vec<_> = fold.app.entries().iter().map(Entry::text).collect();
        let statuses = ["drafted", "saved", "anchored", "later"].map(|s| format!("Status · {s}"));
        assert_eq!(texts, statuses);
    }
}
