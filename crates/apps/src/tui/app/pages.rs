//! The viewed agent's history read a page at a time, off the event loop, as `Work`:
//! drawing asks for what the view nears, and the window folds what lands.
use super::App;
use super::events::Work;
use crate::tui::model;
use model::{Budget, Direction, Edge, Near};
use skyhook::display::Viewer;
use skyhook_base::job::JobId;
use skyhook_display::identity::AgentId;
use skyhook_display::job::{JobEnvelope, JobRole};
use skyhook_display::session::Page;
use skyhook_display::{ChildPage, Load, Loaded, Read, Refusal, Want};
use std::collections::HashSet;
use std::ops::RangeInclusive;

pub(super) fn load(agent: &AgentId, want: Want, budget: Budget) -> Load {
    Load {
        agent: agent.clone(),
        want,
        page: budget.page,
        list: budget.list_page,
    }
}

/// `agent`'s whole transcript, every page and every child page, for an export, with
/// the jobs they read.
pub(super) async fn whole(
    viewer: &Viewer,
    agent: &AgentId,
) -> Result<(model::Window, Vec<JobEnvelope>), Refusal> {
    let budget = Budget::DEFAULT;
    let mut window =
        model::Window::empty(agent.clone(), model::Tab::Conversation, window_id(), budget);
    let mut jobs = Vec::new();
    let mut following = Some(Page::First);
    while let Some(page) = following {
        let mut shown = viewer
            .call(load(agent, Want::Transcript(page), budget))
            .await?;
        // A page short of full reads the end.
        let last = match &shown.read {
            Read::Transcript(_, read) if read.records.len() == budget.page => {
                Some(read.first + budget.page as u64 - 1)
            }
            _ => None,
        };
        following = last.map(Page::After);
        // An export shows every child, where a load reads only the nearest: the rest
        // of each child page, and the children of each script no page was read for.
        let mut paged: HashSet<JobId> = HashSet::new();
        let mut wanted = unread(&shown.jobs, &shown.children, &mut paged);
        while !wanted.is_empty() {
            let children = Want::Children(wanted.clone());
            let read = viewer.call(load(agent, children, budget)).await?.children;
            wanted.retain(|(parent, after)| {
                !(read.iter()).any(|page| (page.parent, page.after) == (*parent, *after))
            });
            wanted.extend(unread(&[], &read, &mut paged));
            shown.children.extend(read);
        }
        jobs.extend(window.add(shown));
    }
    Ok((window, jobs))
}

/// What `pages`, just read beside `jobs`, leave to read: the rest of each page that has
/// more, and the first children of each script shown of which no page is `paged`.
fn unread(
    jobs: &[JobEnvelope],
    pages: &[ChildPage],
    paged: &mut HashSet<JobId>,
) -> Vec<(JobId, Option<JobId>)> {
    paged.extend(pages.iter().map(|page| page.parent));
    let more = pages.iter().filter(|page| page.more);
    let more = more.filter_map(|page| Some((page.parent, Some(page.jobs.last()?.id))));
    let shown = jobs.iter().chain(pages.iter().flat_map(|page| &page.jobs));
    let scripts = shown.filter(|job| job.spec.role == JobRole::Script);
    let unpaged = scripts.filter(|job| paged.insert(job.id));
    more.chain(unpaged.map(|job| (job.id, None))).collect()
}

/// Window ids, unique across sessions, so a load lands only in the window it was read for.
pub(super) fn window_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl App {
    /// The viewed agent's tab as loaded; one is made, its first load read around the
    /// view's top, when the view moved to another, or beyond what is loaded.
    pub(crate) fn ensure_window(&mut self) {
        let (agent, tab, focus) = (self.selected.clone(), self.tab, self.focus_of_view());
        let shown = |window: &model::Window| {
            (&window.agent, window.tab) == (&agent, tab) && !window.beyond(focus)
        };
        if self.window.as_ref().is_some_and(shown) {
            return;
        }
        self.window = Some(match self.viewer() {
            Some(_) => model::Window::new(agent, tab, window_id(), focus, self.budget),
            // A draft has no history to read.
            None => model::Window::empty(agent, tab, window_id(), self.budget),
        });
        // What the new view reads, it reads as the session left it.
        self.projection.retain_seen(&Default::default());
        self.content_dirty = true;
    }

    /// Where the viewed tab's top sits, for a window made for it.
    pub(crate) fn focus_of_view(&self) -> Edge {
        let top = self.viewed().and_then(|view| view.top.as_ref());
        top.map_or(Edge::End, model::Anchor::focus)
    }

    /// How many entries the viewed agent's transcript holds.
    pub(crate) fn entry_count(&self) -> u64 {
        let entries = &self.snapshot.views.entries;
        entries.get(&self.selected).copied().unwrap_or_default()
    }

    /// Ask for the loads what is not loaded `near` the view needs, keeping what is
    /// loaded around the entries `shown`, from the view's top to its bottom.
    pub(crate) fn load_near(&mut self, near: &[Near], shown: RangeInclusive<Edge>) {
        if self.viewer().is_none() {
            return;
        }
        let Some(window) = self.window.as_mut() else {
            return;
        };
        let id = window.id;
        let loads: Vec<_> = (window.plan(near, shown).into_iter())
            .map(|(direction, want)| (direction, load(&window.agent, want, window.budget)))
            .collect();
        for (direction, load) in loads {
            self.call(load, move |result| {
                let result = result.map(Box::new);
                Some(Work::Page {
                    window: id,
                    direction,
                    result,
                })
            });
        }
    }

    /// Fold a load into the window it was read for, if it is still shown.
    pub(super) fn page_loaded(
        &mut self,
        window: u64,
        direction: Direction,
        result: Result<Box<Loaded>, Refusal>,
    ) {
        let Some(shown) = self.window.as_mut().filter(|shown| shown.id == window) else {
            return;
        };
        match result {
            Ok(loaded) => self.projection.read(shown.loaded(direction, *loaded)),
            Err(error) => {
                shown.fail(direction);
                self.local_notice(format!("Could not read the session's history: {error}"));
            }
        }
        self.prune(false);
        self.content_dirty = true;
    }

    /// Let go of the view: its window, entries, rows and outputs, as a session out of
    /// view keeps only its summary.
    pub fn release(&mut self) {
        self.window = None;
        self.prune(true);
        self.content_cache = model::ContentCache::default();
        self.render.release();
        self.extensions.release();
        self.outputs.retain(|_| false);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;
    use crate::tests::bounded;
    use crate::tui::model::OutputStore;
    use crate::tui::model::Tab;
    use crate::tui::model::View;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers as M;
    use serde_json::json;
    use skyhook_display::provider::ProviderErrorKind;

    /// A view following a transcript as it grows keeps only its newest entries
    /// loaded: what lies far above is let go, to be read again when the view nears it.
    #[tokio::test]
    async fn a_followed_transcript_keeps_only_its_newest_entries_loaded() {
        let budget = Budget::SMALL;
        let (_root, mut app) = fixture_within(budget).await;
        let viewer = app.viewer().unwrap().clone();
        let root = viewer.facts().root.clone();
        let total = budget.kept + 2 * budget.page;
        let shown = |event: &skyhook_display::session::SessionEvent| {
            matches!(event, skyhook_display::session::SessionEvent::Status { .. })
        };
        // A batch at a time, so the app keeps up with the updates.
        for batch in (0..total).collect::<Vec<_>>().chunks(budget.page) {
            let statuses = batch.iter().map(|status| {
                let message = format!("status {status}");
                record_status(&viewer, root.clone(), message)
            });
            bounded(futures_util::future::try_join_all(statuses))
                .await
                .unwrap();
            let sent = batch.last().unwrap() + 1;
            observe_seen_until(&mut app, |_, seen| count(seen, shown) == sent).await;
            app.rebuild_content();
        }
        app.rebuild_content();
        let statuses = app
            .entries()
            .iter()
            .filter(|entry| entry.text().starts_with("Status"));
        let loaded = statuses.count();
        assert!(
            (budget.kept / 2..=budget.kept / 2 + budget.page).contains(&loaded),
            "{loaded}"
        );
        let journal = seen(&app).await;
        let last = journal.last().unwrap();
        let newest = format!(
            "Status · {}",
            match &last.event {
                skyhook_display::session::SessionEvent::Status { message } => message,
                event => panic!("{event:?}"),
            }
        );
        assert!(app.entries().iter().any(|entry| entry.text() == newest));
        let earlier = model::EntryKey::Gap(model::Gap::Earlier);
        assert_eq!(app.entries()[0].key(), &earlier);
    }

    /// A list shows its latest page, and `Home` reads the page before each time until
    /// its start shows, keeping no more than is kept however long the list is; shown
    /// again, it reads there.
    #[tokio::test(flavor = "multi_thread")]
    async fn home_reads_a_long_list_back_to_its_start() {
        use futures_util::StreamExt;
        // Four list pages kept, as the terminal keeps.
        let budget = Budget {
            list_page: 32,
            kept: 4 * 32,
            ..Budget::SMALL
        };
        let (_root, app) = fixture_within(budget).await;
        let viewer = app.viewer().unwrap().clone();
        let total = budget.kept + budget.list_page + 2;
        // Run together: nothing below depends on the order the scripts ran in.
        let scripts = futures_util::stream::repeat_with(|| execute(&viewer, "return 1;"));
        let scripts = scripts.take(total).buffer_unordered(64);
        let ran = bounded(scripts.collect::<Vec<_>>()).await;
        assert!(ran.into_iter().all(|ran| ran.is_ok()));
        let mut app = viewing(&app, Tab::Jobs).await;
        let jobs = |app: &App| {
            app.entries()
                .iter()
                .filter_map(model::Entry::job_id)
                .count()
        };
        // Its latest pages, as far as the rows above the view reach.
        assert!((budget.list_page..=budget.kept).contains(&jobs(&app)));
        let earlier = model::EntryKey::Gap(model::Gap::Earlier);
        assert_eq!(app.entries()[0].key(), &earlier);
        app.focus = super::super::Pane::Content;
        for _ in 0..total.div_ceil(budget.list_page) {
            key(&mut app, KeyCode::Home, M::NONE);
            settled(&mut app).await;
            assert!(jobs(&app) <= budget.kept);
        }
        let roots = Load {
            agent: app.selected.clone(),
            want: Want::Roots(Page::First.into()),
            page: 1,
            list: 1,
        };
        let first = bounded(viewer.call(roots)).await.unwrap().jobs[0].id;
        assert_eq!(app.entries()[0].job_id(), Some(first));
        // Let go of and shown again, the list reads where its view was.
        app.release();
        settled(&mut app).await;
        assert_eq!(app.focus_of_view(), Edge::At(model::Focus::Job(first)));
    }

    /// A job made and let go while a window's first load is in flight, after the load
    /// read the jobs, keeps the view the session let go of it with: its card shows
    /// once the load lands.
    #[tokio::test]
    async fn a_job_let_go_while_a_window_opens_keeps_its_card() {
        let (_root, mut app) = fixture().await;
        let viewer = app.viewer().unwrap().clone();
        let mut work = capture_work(&mut app);
        app.tab = Tab::Jobs;
        draw(&mut app);
        let page = recv(&mut work).await;
        assert!(matches!(page, Work::Page { .. }));
        bounded(execute(&viewer, "return 1;")).await.unwrap();
        let created = |_: &App, seen: &[std::sync::Arc<skyhook_display::session::EventRecord>]| {
            seen.iter().find_map(|record| match record.event {
                skyhook_display::session::SessionEvent::JobCreated { job, .. } => Some(job),
                _ => None,
            })
        };
        let job = observe_seen_find(&mut app, created).await;
        observe_until(&mut app, |app| !app.snapshot.jobs.contains_key(&job)).await;
        app.work(page);
        app.rebuild_content();
        assert!(
            app.entries()
                .iter()
                .any(|entry| entry.job_id() == Some(job))
        );
    }

    /// Each entry read alone, with the facts its page carries, shows what the whole
    /// transcript shows: the requests it belongs to and how they settled, the calls and
    /// results it pairs with, the job a call started, how its turn began, and the
    /// failure a failed turn ended on.
    #[tokio::test]
    async fn an_entry_read_alone_shows_what_the_whole_transcript_shows() {
        let (_root, mut app, mut model, _session) = played_fixture().await;
        let root = app.root_agent().clone();
        let asked = ask(app.viewer().unwrap(), "work");
        let read_file = call("read", "read", json!({"path": "."}), 1);
        model
            .turn()
            .await
            .end(vec![failing_call("failing"), read_file]);
        let delay = Some(std::time::Duration::from_millis(10));
        let unavailable = ProviderErrorKind::Unavailable.error("HTTP 503");
        model.turn().await.fail(unavailable.with_retry_after(delay));
        model.turn().await.answer("done");
        bounded(asked).await.unwrap().unwrap();
        let failed = ask(app.viewer().unwrap(), "again");
        let rejected = ProviderErrorKind::Authentication.error("rejected");
        model.turn().await.fail(rejected);
        let _ = bounded(failed).await.unwrap();
        let ended = |event: &skyhook_display::session::SessionEvent| {
            matches!(
                event,
                skyhook_display::session::SessionEvent::AgentFailed { .. }
            )
        };
        observe_record(&mut app, ended).await;
        let whole = read(&app, &root).await;
        let outputs = OutputStore::default();
        // History alone, its spacing between siblings aside: entries read alone have
        // no neighbours to sit tight against.
        let history = |read: &Whole, details| {
            let view = View::default();
            let presentation = model::EntryView {
                agent: &root,
                tab: Tab::Conversation,
                view: &view,
                all_details: details,
                today: Default::default(),
                scope: None,
            };
            let entries = model::entries(read.inputs(presentation, &outputs), false);
            let entries = entries
                .into_iter()
                .filter(|entry| !matches!(entry.key(), model::EntryKey::Gap(_)));
            let unspaced = entries.map(|mut entry| {
                entry.compact_after = false;
                entry
            });
            unspaced.collect::<Vec<_>>()
        };
        let mut reads = Vec::new();
        for ordinal in 0..whole.live.views.entries[&root] {
            let page = ordinal.checked_sub(1).map_or(Page::First, Page::After);
            let alone = Load {
                agent: root.clone(),
                want: Want::Transcript(page),
                page: 1,
                list: Budget::DEFAULT.list_page,
            };
            let viewer = app.viewer().unwrap();
            let loaded = bounded(viewer.call(alone)).await.unwrap();
            let focus = Edge::At(model::Focus::Ordinal(ordinal));
            let id = window_id();
            let budget = Budget::DEFAULT;
            let mut window = model::Window::new(root.clone(), Tab::Conversation, id, focus, budget);
            window.plan(&[], focus..=focus);
            let mut projection = whole.projection.clone();
            projection.read(window.loaded(Direction::Down, loaded));
            reads.push(Whole {
                live: whole.live.clone(),
                window,
                projection,
                catalog: whole.catalog.clone(),
            });
        }
        for details in [false, true] {
            let alone = reads.iter().flat_map(|read| history(read, details));
            assert!(
                alone.collect::<Vec<_>>() == history(&whole, details),
                "details {details}"
            );
        }
    }
}
