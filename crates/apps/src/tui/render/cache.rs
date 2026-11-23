//! Retained entry state and incremental reflow.

use super::columns::RequestColumns;
use super::document::update_entry_rows;
use super::rows::{Laid, RowBlocks};
use crate::tui::app::App;
use crate::tui::model;
use crate::tui::model::Tab;
use crate::tui::tool_view::Document;
use ratatui::layout::Rect;

/// Screens above and below the view within which what is not loaded is loaded.
pub(super) const PREFETCH_SCREENS: usize = 3;

/// Retained renderer state. Content changes arrive from the content cache,
/// independently of width reflow; row storage owns its own height index.
pub struct RenderState {
    /// Lay out every entry on the next frame.
    pub reset: bool,
    pub rows: RowBlocks,
    pub width: u16,
    pub agent: skyhook_display::identity::AgentId,
    /// The window the rows were laid out from.
    pub window: Option<u64>,
    /// Where the view's top resolved to in these rows.
    pub top: Top,
    /// Where the selected entry was last found.
    pub selected: usize,
    pub highlights: super::super::tool_view::HighlightCache,
    pub(super) request_columns: RequestColumns,
    prepared: Prepared,
    /// What the last frame drew where, for hit testing and page geometry.
    pub hits: Vec<(Rect, super::super::app::Hit)>,
    pub content_rect: Rect,
    pub tree_rect: Rect,
    pub composer_rect: Rect,
    pub prompt_body_rect: Rect,
    pub prompt_options_rect: Rect,
    pub prompt_body_rows: usize,
    pub prompt_option_rows: usize,
    /// The last frame showed motion that wants another frame.
    pub animating: bool,
}

impl RenderState {
    pub fn new(
        agent: skyhook_display::identity::AgentId,
        notify: tokio::sync::mpsc::UnboundedSender<super::super::app::Work>,
    ) -> Self {
        Self {
            reset: true,
            rows: RowBlocks::default(),
            width: 0,
            agent,
            window: None,
            top: Top::Latest,
            selected: 0,
            highlights: super::super::tool_view::HighlightCache::with_notify(notify),
            request_columns: RequestColumns::default(),
            prepared: Prepared::default(),
            hits: Vec::new(),
            content_rect: Rect::default(),
            tree_rect: Rect::default(),
            composer_rect: Rect::default(),
            prompt_body_rect: Rect::default(),
            prompt_options_rect: Rect::default(),
            prompt_body_rows: 0,
            prompt_option_rows: 0,
            animating: false,
        }
    }

    pub fn reset_session(&mut self) {
        self.reset = true;
        self.highlights.clear();
    }

    /// Let go of every laid-out row, as a session out of view keeps none.
    pub fn release(&mut self) {
        self.rows = RowBlocks::default();
        self.reset = true;
        self.window = None;
        self.highlights.clear();
    }

    /// The row the view's top sits at; none while it follows the newest entries.
    pub fn scroll(&self) -> Option<usize> {
        match self.top {
            Top::Latest => None,
            Top::Row(row) | Top::Near(row, _) => Some(row),
            Top::Pending => Some(0),
        }
    }
}

/// What highlighting was last prepared for.
#[derive(Default, PartialEq)]
struct Prepared {
    /// The entries on screen.
    visible: std::ops::Range<usize>,
    /// The prompt's fences.
    prompt: Vec<super::super::tool_view::CodeKey>,
}

/// Where the view's top resolved to in the rows laid out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Top {
    /// Following the newest entries.
    Latest,
    /// At what holds its anchor.
    Row(usize),
    /// In the entries its anchor's place shows, which still load what holds it.
    Near(usize, std::ops::Range<usize>),
    /// Nothing laid out holds its anchor yet: the view waits at the top, and scrolling
    /// moves the anchor.
    Pending,
}

/// The reading position at `row` of the rows laid out now. A row showing what is not
/// loaded past an end is held by the entry it borders, so what loads there lands
/// beyond the view.
pub(crate) fn anchor(app: &App, row: usize) -> Option<model::Anchor> {
    let rows = &app.render.rows;
    let (entry, offset) = rows.locate(row)?;
    // The key as laid out: the entries may have moved on since.
    let key = (*rows.get(row)?.entry_key).clone();
    match key {
        model::EntryKey::Gap(model::Gap::Earlier) if row + 1 < rows.len() => {
            return anchor(app, row + 1);
        }
        model::EntryKey::Gap(model::Gap::Later) if row > 0 => return anchor(app, row - 1),
        _ => {}
    }
    let history = app.content_cache.history();
    let placed = history.place_of(entry).and_then(|focus| {
        let shown = history.place(focus)?;
        let start = rows.entry_start(shown.start)?;
        Some((focus, rows.entry_start(entry)? - start + offset))
    });
    let place = match placed {
        Some(placed) => model::Edge::At(placed),
        None if (0..entry).any(|entry| history.place_of(entry).is_some()) => model::Edge::End,
        None => model::Edge::Start,
    };
    Some(model::Anchor {
        key: Some(key),
        offset,
        place,
    })
}

/// Find `anchor` in the rows laid out now: its place, then its key among what that
/// shows; one with no place by its key, or at the first row when it is at the start. It
/// is pending until a window opened around it, and lost (none) once an open window,
/// which reaches its place, does not hold it; a place it read that shows nothing is
/// found where it would show.
fn resolve(app: &App, anchor: &model::Anchor) -> Option<Top> {
    let Some(window) = app.window.as_ref().filter(|window| !window.opening()) else {
        return Some(Top::Pending);
    };
    let rows = &app.render.rows;
    let entries = app.content_cache.entries();
    let at = |entry: usize| {
        let start = rows.entry_start(entry)?;
        let end = rows.entry_start(entry + 1).unwrap_or(rows.len());
        Some(start + anchor.offset.min((end - start).saturating_sub(1)))
    };
    let keyed = |entry: &usize| {
        let key = entries.get(*entry).map(model::Entry::key);
        key.is_some_and(|key| Some(key) == anchor.key.as_ref())
    };
    let model::Edge::At((focus, into)) = anchor.place else {
        let found = (0..entries.len()).find(keyed).and_then(at);
        let start = (anchor.place == model::Edge::Start).then_some(0);
        return found.or(start).map(Top::Row);
    };
    let history = app.content_cache.history();
    let shown = match history.place(focus) {
        Some(shown) => shown,
        None if window.holds(focus) => history.at(focus)..history.at(focus),
        None => return None,
    };
    if let Some(row) = shown.clone().find(keyed).and_then(at) {
        return Some(Top::Row(row));
    }
    let start = rows.entry_start(shown.start).unwrap_or(rows.len());
    let end = rows.entry_start(shown.end).unwrap_or(rows.len());
    let row = start + into.min(end.saturating_sub(start + 1));
    let loading = |entry: usize| matches!(entries[entry].key(), model::EntryKey::Gap(_));
    Some(match anchor.key {
        Some(_) if shown.clone().any(loading) => Top::Near(row, shown),
        _ => Top::Row(row),
    })
}

/// Reflow changed entries, preserve scroll anchors, and reflow the text selection.
pub(super) fn prepare_rows(app: &mut App, width: u16, prompt: Option<&Document>) {
    let tab = app.tab;
    app.ensure_window();
    let window = app.window.as_ref().map(|window| window.id);
    let same = app.render.agent == app.selected
        && app.render.window == window
        && app.render.width == width;
    app.rebuild_content();
    let reset = app.render.reset || !same;
    let changes = app.content_cache.take_changes();
    let changed = !changes.is_empty();
    let model::Changes { splices, dirty } = changes;
    let entries = app.content_cache.entries();
    let render = &mut app.render;
    let mut dirty = if reset {
        render.rows.reset(entries.len());
        (0..entries.len()).collect()
    } else {
        for &splice in &splices {
            render.rows.splice(splice);
        }
        debug_assert_eq!(render.rows.entry_count(), entries.len());
        dirty
    };
    if tab == Tab::Requests && (reset || changed) {
        render.request_columns.update(entries, &mut dirty);
    }
    let highlighted_sources = render.highlights.take_changed_sources();
    render
        .rows
        .highlight_entries(&highlighted_sources, &mut dirty);
    dirty.sort_unstable();
    dirty.dedup();
    let (highlights, columns) = (&render.highlights, render.request_columns);
    render.rows.layout(&dirty, |index| {
        let entry = &entries[index];
        let sources = entry.document().into_iter();
        let sources = sources.flat_map(|doc| doc.highlight_sources()).collect();
        let mut rows = Vec::new();
        let fences = update_entry_rows(&mut rows, entry, width, highlights, columns);
        Laid {
            rows,
            sources,
            fences,
        }
    });
    // Rows before the first changed entry keep their place and text, so a
    // selection ending before it needs no reflow.
    let first_changed = match reset {
        true => Some(0),
        false => (splices.first().map(|splice| splice.at))
            .into_iter()
            .chain(dirty.first().copied())
            .min()
            .map(|entry| render.rows.entry_start(entry).unwrap_or(render.rows.len())),
    };
    app.render.reset = false;
    app.render.agent = app.selected.clone();
    app.render.window = window;
    app.render.width = width;
    follow(app);
    if let Some(selected) = app.selected_entry() {
        app.render.selected = selected;
    }
    let reflow_selection =
        app.selection
            .as_ref()
            .zip(first_changed)
            .is_some_and(|(selection, first)| {
                let (anchor, head) = selection.rows();
                first <= anchor.row.max(head.row)
            });
    if reflow_selection {
        app.selection =
            (app.selection.take()).and_then(|selection| selection.reflow(&app.render.rows));
    }
    // Highlight what is on screen first, the prompt then the entries, then the
    // selected and changed entries, newest first. The budget cannot hold every
    // section of a long transcript.
    let visible = visible_entries(app);
    let shown = Prepared {
        visible: visible.clone(),
        prompt: prompt.into_iter().flat_map(Document::keys).collect(),
    };
    if reset || first_changed.is_some() || app.render.prepared != shown {
        app.render.prepared = shown;
        let selected = app.selected_entry();
        let order = visible.chain(selected).chain(dirty.iter().rev().copied());
        let (entries, rows) = (app.content_cache.entries(), &app.render.rows);
        let documents = order.filter_map(|index| Some((entries.get(index)?, index)));
        let documents = documents
            .flat_map(|(entry, index)| entry.document().into_iter().chain(rows.fences(index)));
        app.render
            .highlights
            .prepare(prompt.into_iter().chain(documents));
    }
}

/// Put the view's top at its anchor in the rows laid out now, and keep the anchor at
/// what it found there. One not found yet is kept and the view waits near it, or at
/// the top; one the view no longer lists gives way to the newest entries.
fn follow(app: &mut App) {
    let Some(top) = app.viewed().and_then(|view| view.top.clone()) else {
        app.render.top = Top::Latest;
        return;
    };
    match resolve(app, &top) {
        Some(Top::Row(row)) => {
            app.render.top = Top::Row(row);
            if let Some(found) = anchor(app, row) {
                app.view().top = Some(found);
            }
        }
        Some(top) => app.render.top = top,
        None => {
            app.render.top = Top::Latest;
            app.view().top = None;
        }
    }
}

/// The rows in view, from its top down.
pub(super) fn view_rows(app: &App) -> std::ops::Range<usize> {
    let top = app.scroll_offset();
    top..(top + app.render.content_rect.height as usize).min(app.render.rows.len())
}

/// Entries with a row inside the viewport.
pub(crate) fn visible_entries(app: &App) -> std::ops::Range<usize> {
    let rows = &app.render.rows;
    let shown = view_rows(app);
    if shown.is_empty() {
        return 0..0;
    }
    match (rows.locate(shown.start), rows.locate(shown.end - 1)) {
        (Some((first, _)), Some((last, _))) => first..last + 1,
        _ => 0..0,
    }
}

/// What is not loaded within the prefetch distance of the view, or in the place its
/// anchor is sought in, for the window to load.
pub(super) fn near_view(app: &App) -> Vec<model::Near> {
    let rows = &app.render.rows;
    let shown = view_rows(app);
    let top = shown.start;
    let reach = PREFETCH_SCREENS * (app.render.content_rect.height as usize).max(1);
    let (from, to) = (
        top.saturating_sub(reach),
        (shown.end + reach).min(rows.len()),
    );
    let entries = app.content_cache.entries();
    let first = rows.locate(from).map_or(entries.len(), |(entry, _)| entry);
    let mut near = first..first;
    while rows.entry_start(near.end).is_some_and(|start| start < to) {
        near.end += 1;
    }
    if let Top::Near(_, place) = &app.render.top {
        near = near.start.min(place.start)..near.end.max(place.end);
    }
    let near = near.filter_map(|entry| {
        let model::EntryKey::Gap(gap) = entries.get(entry)?.key() else {
            return None;
        };
        let above = rows.entry_start(entry)? < top;
        Some(model::Near { gap: *gap, above })
    });
    near.collect()
}

/// What the view needs loaded, by the tab's own entries: from the one before what it
/// shows to the one after, the records between them included, as scrolling reaches the
/// next row only once they are loaded; the start or end when none lies that way, where
/// what is not loaded begins. Its anchor while the rows do not hold it.
pub(super) fn shown_edges(app: &App) -> std::ops::RangeInclusive<model::Edge> {
    let shown = view_rows(app);
    if !matches!(app.render.top, Top::Row(_) | Top::Latest) || shown.is_empty() {
        let focus = app.focus_of_view();
        return focus..=focus;
    }
    edge(app, shown.start, true)..=edge(app, shown.end - 1, false)
}

/// The tab's own entry next before (`up`) or after the one at `row`.
fn edge(app: &App, row: usize, up: bool) -> model::Edge {
    let rows = &app.render.rows;
    let history = app.content_cache.history();
    let entries = rows.entry_count();
    let entry = rows.locate(row).map_or(entries, |(entry, _)| entry);
    let own = history
        .place_of(entry)
        .and_then(|focus| history.place(focus));
    let own = own.unwrap_or(entry..entry + 1);
    let found = match up {
        true => (0..own.start)
            .rev()
            .find_map(|entry| history.place_of(entry)),
        false => (own.end..entries).find_map(|entry| history.place_of(entry)),
    };
    match (found, up) {
        (Some(focus), _) => model::Edge::At(focus),
        (None, true) => model::Edge::Start,
        (None, false) => model::Edge::End,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::super::app::{
        Work,
        played::{
            answered, ask, call, count, exchange, observe_record, observe_until, played_fixture,
        },
        tests::{
            capture_work, draw, draw_sized, fixture, record_status, recv, viewing, viewing_within,
        },
    };
    use super::*;
    use crate::tests::bounded;
    use crate::tui::render::row::Row;
    use serde_json::json;
    use skyhook::display::Viewer;
    use skyhook_display::Rename;
    use skyhook_display::provider::protocol::AssistantItem;
    use skyhook_display::session::SessionEvent;

    /// A session whose root journaled `count` statuses, one line each.
    pub(crate) async fn statuses(count: usize) -> (tempfile::TempDir, App, Viewer) {
        let (root, app) = fixture().await;
        let viewer = app.viewer().unwrap().clone();
        let agent = viewer.facts().root.clone();
        for status in 0..count {
            let message = format!("status {status}");
            record_status(&viewer, agent.clone(), message)
                .await
                .unwrap();
        }
        (root, app, viewer)
    }

    /// A session whose root journaled statuses of mixed heights, more than a window of
    /// `budget` keeps, with a run of records that show nothing, longer than it keeps
    /// beside the view, after the first of them.
    pub(in crate::tui::render) async fn mixed_history(
        budget: model::Budget,
    ) -> (tempfile::TempDir, App, Viewer) {
        let (root, app) = fixture().await;
        let viewer = app.viewer().unwrap().clone();
        let agent = viewer.facts().root.clone();
        let long = "word ".repeat(60);
        for status in 0..budget.kept + 2 * budget.page {
            // Runs of alternating heights, a hundred statuses long at the terminal's
            // budget, scaled with it.
            let tail = if status * model::Budget::DEFAULT.page / (100 * budget.page) % 2 == 1 {
                long.as_str()
            } else {
                ""
            };
            let message = format!("status {status} {tail}");
            record_status(&viewer, agent.clone(), message)
                .await
                .unwrap();
            if status == budget.kept / 2 {
                for title in 0..budget.kept / 2 + budget.page {
                    let title = Some(format!("title {title}"));
                    viewer.call(Rename { title }).await.unwrap();
                }
            }
        }
        (root, app, viewer)
    }

    /// Draw until the window has nothing in flight, landing what it reads.
    pub(in crate::tui::render) async fn settle(
        app: &mut App,
        work: &mut tokio::sync::mpsc::UnboundedReceiver<Work>,
    ) {
        draw(app);
        while app.window.as_ref().is_some_and(model::Window::loading) {
            let landed = recv(work).await;
            app.work(landed);
            draw(app);
        }
    }

    /// The first row in view, as text.
    pub(in crate::tui::render) fn top(app: &App) -> String {
        let scroll = app.render.scroll().unwrap_or_default();
        app.render
            .rows
            .get(scroll)
            .map_or_else(String::new, Row::text)
    }

    /// A fling stops at what is not loaded, which is read off the event loop; the
    /// drawing never waits on it. Each page lands above the view, which keeps its
    /// entry, and the fling goes on through it to the start.
    #[tokio::test]
    async fn a_fling_stops_at_what_is_not_loaded() {
        const PAGE: usize = model::Budget::DEFAULT.page;
        const STATUSES: usize = 5 * PAGE / 2;
        let (_root, _app, viewer) = statuses(STATUSES).await;
        let (_viewer, mut app) = viewing(&viewer, Tab::Conversation).await;
        let mut work = capture_work(&mut app);
        let anchored = |app: &App| match app.focus_of_view() {
            model::Edge::At(model::Focus::Ordinal(ordinal)) => ordinal,
            focus => panic!("{focus:?}"),
        };
        let pages = bounded(async {
            let mut pages = 0;
            loop {
                // Three rows a frame toward the top, nothing landing meanwhile, until
                // the view stops.
                loop {
                    let before = app.scroll_offset();
                    app.scroll_to(Some(before.saturating_sub(3)));
                    draw(&mut app);
                    if app.scroll_offset() >= before {
                        break;
                    }
                }
                if top(&app).contains("status 0") {
                    break pages;
                }
                let ordinal = anchored(&app);
                let landed = recv(&mut work).await;
                assert!(matches!(landed, Work::Page { .. }));
                app.work(landed);
                draw(&mut app);
                assert_eq!(anchored(&app), ordinal);
                pages += 1;
            }
        })
        .await;
        assert_eq!(pages, (STATUSES - PAGE).div_ceil(PAGE));
    }

    /// A run of records that show nothing, longer than a window keeps, is read across
    /// a page at a time and never held: the view pages across it to the far side and
    /// back to the newest entries, the window keeping no more than its budget.
    #[tokio::test]
    async fn the_view_crosses_records_that_show_nothing_holding_none() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let (_root, app) = fixture().await;
        let viewer = app.viewer().unwrap().clone();
        let agent = viewer.facts().root.clone();
        let budget = model::Budget::SMALL;
        for side in 0..2 {
            for status in 0..20 {
                let message = format!("side {side} status {status}");
                record_status(&viewer, agent.clone(), message)
                    .await
                    .unwrap();
            }
            for title in (side == 0)
                .then_some(0..budget.kept + budget.page)
                .into_iter()
                .flatten()
            {
                let title = Some(format!("title {title}"));
                viewer.call(Rename { title }).await.unwrap();
            }
        }
        let (_viewer, mut app) = viewing_within(&viewer, Tab::Conversation, budget).await;
        let mut work = capture_work(&mut app);
        let kept = |app: &App| {
            let transcript = app.window.as_ref().and_then(model::Window::transcript);
            transcript.map_or(0, |transcript| transcript.run.kept().len())
        };
        for (code, end) in [
            (KeyCode::PageUp, "side 0 status 0"),
            (KeyCode::PageDown, "side 1 status 19"),
        ] {
            bounded(async {
                loop {
                    app.event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
                    settle(&mut app, &mut work).await;
                    assert!(kept(&app) <= budget.kept, "{}", kept(&app));
                    if draw(&mut app).contains(end) {
                        break;
                    }
                }
            })
            .await;
        }
        assert_eq!(app.render.top, Top::Latest);
    }

    /// A frame with no rows for the conversation, a tall draft and a notice taking
    /// them, draws a view scrolled to its top.
    #[tokio::test]
    async fn a_frame_with_no_conversation_rows_draws_a_scrolled_view() {
        use crate::tui::app::tests::{asking_fixture, option, question};
        let (_root, mut app, asks) = asking_fixture().await;
        let viewer = app.viewer().unwrap().clone();
        for status in 0..8 {
            let (agent, message) = (viewer.facts().root.clone(), format!("status {status}"));
            record_status(&viewer, agent, message).await.unwrap();
        }
        // A question's prompt takes the composer's place and every row above it.
        let option = option("Yes", "Go ahead");
        let _asked = question(&mut app, &asks, "A question".into(), vec![option]).await;
        app.toast("notice");
        app.scroll_to(Some(0));
        draw_sized(&mut app, 80, 9);
        assert_eq!(app.render.content_rect.height, 0);
    }

    /// A view scrolled into the transcript keeps its entry whatever replaces the rows
    /// it was found in: a new width, and its session leaving view while it recovers
    /// lost updates, which installs nothing out of view, then showing again.
    #[tokio::test]
    async fn a_scrolled_view_keeps_its_entry_across_layouts() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (_root, _app, viewer) = statuses(400).await;
        let (_viewer, mut app) = viewing(&viewer, Tab::Conversation).await;
        let mut work = capture_work(&mut app);
        let fill =
            async |app: &mut App, work: &mut tokio::sync::mpsc::UnboundedReceiver<Work>, width| {
                bounded(async {
                    loop {
                        draw_sized(app, width, 24);
                        if !app.window.as_ref().is_some_and(model::Window::loading) {
                            break;
                        }
                        let landed = recv(work).await;
                        app.work(landed);
                    }
                })
                .await;
            };
        let anchored = |app: &App| {
            let (entry, offset) = app.render.rows.locate(app.render.scroll()?)?;
            Some((app.entries()[entry].text().to_owned(), offset))
        };
        app.scroll_to(Some(app.render.rows.len() / 2));
        fill(&mut app, &mut work, 80).await;
        let shown = anchored(&app).unwrap();
        assert!(shown.0.starts_with("Status · status"), "{shown:?}");
        fill(&mut app, &mut work, 50).await;
        assert_eq!(anchored(&app).as_ref(), Some(&shown));
        app.resubscribe();
        app.release();
        let observed = recv(&mut work).await;
        assert!(matches!(observed, Work::Observed { result: Ok(_), .. }));
        app.work(observed);
        assert!(app.window.is_none());
        fill(&mut app, &mut work, 50).await;
        assert_eq!(anchored(&app), Some(shown));
        // A view on entries a page read before the updates reported them keeps them,
        // and pages on past what the updates reported while it reads them.
        let ahead = app.entry_count() + 10;
        for status in 0..60 {
            let agent = viewer.facts().root.clone();
            bounded(record_status(
                &viewer,
                agent,
                format!("unobserved {status}"),
            ))
            .await
            .unwrap();
        }
        app.view().top = Some(model::Anchor::ordinal(ahead));
        app.release();
        draw_sized(&mut app, 50, 24);
        let page = u64::from(app.render.content_rect.height);
        let key = KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE);
        app.event(crossterm::event::Event::Key(key));
        fill(&mut app, &mut work, 50).await;
        let paged = ahead + page;
        assert_eq!(
            app.focus_of_view(),
            model::Edge::At(model::Focus::Ordinal(paged))
        );
        let status = format!("unobserved {}", 10 + page);
        assert!(top(&app).ends_with(&status), "{}", top(&app));
    }

    /// A child job arriving under an old parent's card moves the rows after it into
    /// the places a fresh layout gives them, and a view after it keeps what it shows.
    #[tokio::test]
    async fn a_child_under_an_old_parent_moves_the_rows_after_it() {
        let (_root, mut app, mut model, session) = played_fixture().await;
        let asked = ask(app.viewer().unwrap(), "start");
        let source = "await receive(); return await tool.exec({command: ['true']});";
        let script = call("script", "script", json!({"source": source, "bg": true}), 1);
        model.turn().await.end(vec![script]);
        model.turn().await.answer("first answer");
        bounded(asked).await.unwrap().unwrap();
        observe_until(&mut app, |app| count(&app.journal, answered) == 1).await;
        let later = vec![AssistantItem::text("text", 0, "later answer")];
        exchange(&mut app, &mut model, "more", later).await;
        let parent = app
            .snapshot
            .jobs
            .values()
            .find(|job| job.spec.tool == "script");
        let parent = parent.unwrap().id;
        draw(&mut app);
        let position = |app: &App, text: &str| {
            let mut entries = app.entries().iter();
            entries
                .position(|entry| entry.text().contains(text))
                .unwrap()
        };
        // A view on the first answer, which follows the parent's card.
        draw_sized(&mut app, 60, 14);
        let first = app.render.rows.entry_start(position(&app, "first answer"));
        app.scroll_to(first);
        let at_first = |app: &mut App| {
            draw_sized(app, 60, 14);
            let scroll = app.render.scroll().unwrap();
            let (entry, offset) = app.render.rows.locate(scroll).unwrap();
            (
                offset == 0 && app.entries()[entry].text().contains("first answer"),
                scroll,
            )
        };
        let (shown, scrolled) = at_first(&mut app);
        assert!(shown);
        let send = format!("await tool.control({{job:{parent}, send:'go'}});");
        let sent = tokio::spawn({
            let session = session.clone();
            async move { session.run_script(send).await }
        });
        let child = |event: &SessionEvent| matches!(event, SessionEvent::JobCreated { spec, .. } if spec.parent == Some(parent));
        observe_record(&mut app, child).await;
        // The child's card arrives above the view, which keeps its place.
        let (shown, moved) = at_first(&mut app);
        assert!(shown && moved > scrolled);
        app.scroll_to(None);
        draw(&mut app);
        let card = app.entries().iter().position(|entry| {
            entry
                .job_id()
                .is_some_and(|job| app.snapshot.jobs[&job].spec.parent == Some(parent))
        });
        assert!(card.unwrap() < position(&app, "later answer"));
        let texts = |app: &App| app.render.rows.iter().map(Row::text).collect::<Vec<_>>();
        let retained = texts(&app);
        app.render.reset = true;
        draw(&mut app);
        assert_eq!(retained, texts(&app));
        bounded(sent).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }
}
