//! The agent's sorted prefix. Only changing the source or observing again
//! replaces it. Pages extend it and individual changes keep it live.

use std::collections::HashMap;

use leptos::{html, prelude::*};
use skyhook_display::identity::AgentId;
use skyhook_display::session::{
    Applied, EventRecord, ObservationSnapshot, SortedPage, SortedStart,
};
use skyhook_display::{Load, SortedRow};

use crate::components::{ScrollMore, Sorted};
use crate::page::Tasks;
use crate::workbench::{Listed, Reading};

use super::{AgentTab, Live, Shown, Side};

/// Rows a page reads.
pub const PAGE: usize = 128;

#[derive(Clone, PartialEq)]
struct List<C> {
    agent: AgentId,
    sort: Sorted<C>,
}

/// A list and its table can each scroll. Keep their offsets and how far the
/// source read, not drawings or output subscriptions for inactive agents.
#[derive(Clone, Copy, Default)]
struct Place {
    count: usize,
    top: i32,
    table_top: i32,
    left: i32,
}

#[derive(Clone, Copy)]
pub struct AgentList {
    pub node: NodeRef<html::Div>,
    pub agent: Memo<Option<AgentId>>,
    places: StoredValue<HashMap<AgentId, Place>>,
    restoring: StoredValue<bool>,
}

impl AgentList {
    pub fn scrolled(self) {
        if self.restoring.get_value() {
            return;
        }
        let Some(agent) = self.agent.get_untracked() else {
            return;
        };
        let Some(node) = self
            .node
            .get_untracked()
            .filter(|node| node.client_height() != 0)
        else {
            return;
        };
        self.places.update_value(|places| {
            let place = places.entry(agent).or_default();
            place.top = node.scroll_top();
            if let Ok(Some(table)) = node.query_selector(".data-table") {
                place.table_top = table.scroll_top();
                place.left = table.scroll_left();
            }
        });
    }

    fn restore(self, agent: AgentId) {
        request_animation_frame(move || {
            let Some(Some(node)) = self.node.try_get_untracked() else {
                return;
            };
            if self.agent.read_untracked().as_ref() != Some(&agent) {
                return;
            }
            let place = self
                .places
                .with_value(|places| places.get(&agent).copied().unwrap_or_default());
            node.set_scroll_top(place.top);
            if let Ok(Some(table)) = node.query_selector(".data-table") {
                table.set_scroll_top(place.table_top);
                table.set_scroll_left(place.left);
            }
            self.restoring.set_value(false);
        });
    }
}

#[derive(Clone, Copy)]
enum Page {
    First(usize),
    More,
}

pub struct Paged<S: SortedRow> {
    /// What it holds, none until its first page is read.
    pub held: RwSignal<Option<Listed<S>>, LocalStorage>,
    refused: RwSignal<Option<(Page, String)>>,
    visible: Memo<bool>,
    source: Memo<Option<List<S::Column>>>,
    reading: RwSignal<Option<Reading<S>>, LocalStorage>,
    tasks: Tasks,
    live: Live,
}

impl<S: SortedRow> Clone for Paged<S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: SortedRow> Copy for Paged<S> {}

impl<S: SortedRow> Paged<S> {
    pub fn agent(
        shown: Shown,
        tab: AgentTab,
        order: impl Fn() -> Option<Sorted<S::Column>> + Send + Sync + 'static,
    ) -> (Self, AgentList) {
        // A built tab stays live when hidden, but don't read a different agent's
        // pages or open outputs for it until this tab is actually shown.
        let visible = Memo::new(move |_| shown.bench.tab.get() == tab && shown.visible(Side::Left));
        let agent = Memo::new(move |before: Option<&Option<AgentId>>| {
            let watched = shown.watched.get();
            if visible.get() || before == Some(&watched) {
                watched
            } else {
                None
            }
        });
        let places = StoredValue::new(HashMap::<AgentId, Place>::new());
        let list = AgentList {
            node: NodeRef::new(),
            agent,
            places,
            restoring: StoredValue::new(true),
        };
        let paged = Self::start(
            shown.live,
            visible,
            move || {
                Some(List {
                    agent: agent.get()?,
                    sort: order()?,
                })
            },
            move || {
                places.with_value(|places| {
                    agent
                        .read_untracked()
                        .as_ref()
                        .and_then(|a| places.get(a))
                        .map_or(PAGE, |p| p.count.max(PAGE))
                })
            },
        );
        let ready = Memo::new(move |_| {
            visible.get()
                && (paged.source.with(Option::is_none) || paged.held.with(Option::is_some))
        });
        Effect::new(move |_| {
            list.restoring.set_value(true);
            if let Some(agent) = agent.get()
                && ready.get()
            {
                list.restore(agent);
            }
        });
        let count = Memo::new(move |_| paged.held.with(|held| Some(held.as_ref()?.rows().len())));
        Effect::new(move |_| {
            if let Some(count) = count.get()
                && let Some(agent) = agent.get_untracked()
            {
                places.update_value(|places| places.entry(agent).or_default().count = count);
            }
        });
        (paged, list)
    }

    fn start(
        live: Live,
        visible: Memo<bool>,
        source: impl Fn() -> Option<List<S::Column>> + Send + Sync + 'static,
        first: impl Fn() -> usize + 'static,
    ) -> Self {
        let paged = Self {
            held: RwSignal::new_local(None),
            refused: RwSignal::new(None),
            visible,
            source: Memo::new(move |_| source()),
            reading: RwSignal::new_local(None),
            tasks: Tasks::here(),
            live,
        };
        // Observing again follows every join and every lag, and the viewer it reads through
        // is the one joined then.
        Effect::new(move |before: Option<Option<List<S::Column>>>| {
            let source = paged.source.get();
            live.observed.track();
            if before.as_ref() != Some(&source) {
                paged.held.set(None);
                paged.refused.set(None);
            }
            paged.tasks.end();
            paged.reading.set(None);
            paged.read(Page::First(first()));
            source
        });
        paged
    }

    /// Take each record before the next one can supersede a request or let go of
    /// a job. Stopping the session can also interrupt both without a record.
    pub fn follow(
        self,
        take: impl Fn(&AgentId, &ObservationSnapshot, Option<(&EventRecord, &Applied)>) + Copy + 'static,
    ) {
        let fold = move |record: Option<(&EventRecord, &Applied)>| {
            let source = self.source.read_untracked();
            let snapshot = self.live.snapshot.read_untracked();
            if let (Some(source), Some(snapshot)) = (source.as_ref(), snapshot.as_ref())
                && (record.is_some() || !snapshot.phase.runs())
            {
                take(&source.agent, snapshot, record);
            }
        };
        self.live
            .on_record(move |record, applied| fold(Some((record, applied))));
        Effect::new(move |_| {
            self.live.events.track();
            fold(None);
        });
    }

    /// Observe a fresh marker after each read, not each live row change. The
    /// cursor, not a count that can lag the page, says whether more follow.
    pub fn footer(self) -> impl IntoView {
        let more = Memo::new(move |_| {
            self.held
                .with(|held| held.as_ref().is_some_and(|list| list.next.is_some()))
        });
        move || {
            if !self.visible.get() || !self.between_pages() {
                return None;
            }
            let (page, error) = match self.refused.get() {
                Some((page, error)) => (page, Some(error)),
                None if more.get() => (Page::More, None),
                None => return None,
            };
            let failed = error.is_some();
            Some(view! {
                <div class="session-list-end">
                    {error.map(|error| view! { <span class="session-list-refused" role="status">{error}</span> })}
                    <ScrollMore label="Retry loading" failed on_more=move |()| self.read(page)/>
                </div>
            })
        }
    }

    fn read(self, page: Page) {
        let (Some(List { agent, sort }), Some(viewer)) =
            (self.source.get_untracked(), self.live.viewer())
        else {
            return;
        };
        if self.reading.with_untracked(Option::is_some) {
            return;
        }
        let (reading, start, count) = match page {
            Page::First(first) => {
                let count = self.held.with_untracked(|held| {
                    held.as_ref()
                        .map_or(first, |held| held.rows().len().max(PAGE))
                });
                (
                    Reading::first(sort.column, sort.direction),
                    SortedStart::First(sort.column),
                    count,
                )
            }
            Page::More => {
                let Some(next) = self.held.with_untracked(|held| held.as_ref()?.next.clone())
                else {
                    return;
                };
                (Reading::more(), SortedStart::After(next), PAGE)
            }
        };
        self.reading.set(Some(reading));
        let read = Load {
            agent: agent.clone(),
            want: S::want(SortedPage {
                start,
                direction: sort.direction,
            }),
            page: 0,
            list: count,
        };
        self.tasks.spawn(async move {
            let read = viewer.call(read).await;
            let reading = self.reading.write().take().expect("one page in flight");
            match read {
                Ok(mut loaded) => {
                    self.refused.set(None);
                    if !loaded.children.is_empty() {
                        self.live.windows.update(|windows| {
                            if let Some(window) =
                                windows.current_mut().filter(|w| w.agent() == &agent)
                            {
                                window.read_calls(std::mem::take(&mut loaded.children));
                            }
                        });
                    }
                    let (rows, next) = S::rows(loaded);
                    self.held.update(|held| reading.answered(held, rows, next));
                }
                Err(refusal) => self.refused.set(Some((page, refusal.to_string()))),
            }
        });
    }

    /// Keep the current order through an outstanding read; its answer was
    /// measured against that boundary too.
    pub fn between_pages(self) -> bool {
        self.reading.with(Option::is_none)
    }

    pub fn moved(self, row: S) {
        self.held
            .maybe_update(|held| match self.reading.write_untracked().as_mut() {
                Some(reading) => reading.moved(held.as_mut(), row),
                None => held.as_mut().is_some_and(|held| held.moved(row)),
            });
    }
}
