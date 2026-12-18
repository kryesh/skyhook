//! A list of the session's that its source pages and sorts: read from its start as what it
//! lists or its order changes; read again as far as it was read as the session is observed
//! again, so its reader keeps their place, and as a row arrives whose place only the source
//! knows; and read a page further as its reader asks. Its rows are never ordered here.

use std::collections::HashMap;

use leptos::{html, prelude::*};
use skyhook_display::Refusal;
use skyhook_display::identity::AgentId;
use skyhook_display::remote::Viewer;
use skyhook_display::session::{EventRecord, ObservationSnapshot};

use crate::components::{LoadMore, MoreKind};
use crate::page::Tasks;
use crate::workbench::{Keyed, Listed, Moved, Reading};

use super::{AgentTab, Live, Shown, Side};

/// Rows a page reads.
pub const PAGE: usize = 128;

/// The rows read and the source's continuation when another page follows.
pub type Batch<T> = (Vec<T>, Option<<T as Keyed>::Cursor>);

/// What a list lists and in which order, which reads its rows.
pub trait Source: Clone + PartialEq + Send + Sync + 'static {
    type Row: Keyed + Clone + PartialEq + 'static;

    /// Whether its order reads newest first from its start, where a row new to the session
    /// goes first.
    fn newest_first(&self) -> bool;

    /// The newest row the session holds now, which a list read now has or knows is past
    /// what it read.
    fn frontier(&self, live: &Live) -> Option<<Self::Row as Keyed>::Key>;

    /// The `count` rows after `after`, from its start where none is given.
    fn read(
        &self,
        viewer: Viewer,
        after: Option<<Self::Row as Keyed>::Cursor>,
        count: usize,
    ) -> impl Future<Output = Result<Batch<Self::Row>, Refusal>> + 'static;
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

pub struct Paged<S: Source> {
    /// What it holds, none until its first page is read.
    pub held: RwSignal<Option<Listed<S::Row>>, LocalStorage>,
    pub refused: RwSignal<Option<String>>,
    source: Memo<Option<S>>,
    reading: StoredValue<Option<Reading<S::Row>>, LocalStorage>,
    tasks: Tasks,
    live: Live,
}

impl<S: Source> Clone for Paged<S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: Source> Copy for Paged<S> {}

impl<S: Source> Paged<S> {
    pub fn new(live: Live, source: impl Fn() -> Option<S> + Send + Sync + 'static) -> Self {
        Self::start(live, source, || PAGE)
    }

    pub fn agent(
        shown: Shown,
        tab: AgentTab,
        source: impl Fn(AgentId) -> Option<S> + Send + Sync + 'static,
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
            move || source(agent.get()?),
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
        source: impl Fn() -> Option<S> + Send + Sync + 'static,
        first: impl Fn() -> usize + 'static,
    ) -> Self {
        let paged = Self {
            held: RwSignal::new_local(None),
            refused: RwSignal::new(None),
            source: Memo::new(move |_| source()),
            reading: StoredValue::new_local(None),
            tasks: Tasks::here(),
            live,
        };
        // Observing again follows every join and every lag, and the viewer it reads through
        // is the one joined then.
        Effect::new(move |before: Option<Option<S>>| {
            let source = paged.source.get();
            live.observed.track();
            if before.as_ref() != Some(&source) {
                paged.held.set(None);
                paged.refused.set(None);
            }
            paged.tasks.end();
            paged.reading.set_value(None);
            paged.read(None, first());
            source
        });
        paged
    }

    /// Take each record before the next one can supersede a request or let go of
    /// a job. Stopping the session can also interrupt both without a record.
    pub fn follow(
        self,
        take: impl Fn(&S, &ObservationSnapshot, Option<&EventRecord>) + Copy + 'static,
    ) {
        let fold = move |record: Option<&EventRecord>| {
            let source = self.source.read_untracked();
            let snapshot = self.live.snapshot.read_untracked();
            if let (Some(source), Some(snapshot)) = (source.as_ref(), snapshot.as_ref())
                && (record.is_some() || !snapshot.phase.runs())
            {
                take(source, snapshot, record);
            }
        };
        self.live.on_record(move |record| fold(Some(record)));
        Effect::new(move |_| {
            self.live.events.track();
            fold(None);
        });
    }

    /// The cursor, not a count that can lag the page, says whether more follow.
    pub fn footer(
        self,
        class: &'static str,
        total: impl Fn(&S) -> u64 + Send + Sync + 'static,
    ) -> impl IntoView {
        let more = Memo::new(move |_| {
            let source = self.source.read();
            let held = self.held.read();
            let list = held.as_ref().filter(|list| list.next.is_some())?;
            let shown = list.rows().len() as u64;
            let total = total(source.as_ref()?).max(shown + 1);
            let kind = if list.newest_first() {
                MoreKind::Earlier
            } else {
                MoreKind::More
            };
            Some((shown, total, kind))
        });
        view! {
            {move || self.refused.get().map(|refused| view! { <span class="session-list-refused">{refused}</span> })}
            {move || more.get().map(|(shown, total, kind)| view! {
                <div class=class>
                    <LoadMore shown=shown total=total kind=kind on_more=move |()| self.more()/>
                </div>
            })}
        }
    }

    /// Continue where the source stopped, unless a read is under way or none is left.
    pub fn more(self) {
        if self.reading.with_value(Option::is_none)
            && let Some(next) = self.held.with_untracked(|held| held.as_ref()?.next.clone())
        {
            self.read(Some(next), PAGE);
        }
    }

    /// A read from the start replaces the list as far as it has been read.
    fn read(self, after: Option<<S::Row as Keyed>::Cursor>, first: usize) {
        let (Some(source), Some(viewer)) = (self.source.get_untracked(), self.live.viewer()) else {
            return;
        };
        let (reading, count) = if after.is_some() {
            (Reading::more(), PAGE)
        } else {
            let count = self.held.with_untracked(|held| {
                held.as_ref()
                    .map_or(first, |held| held.rows().len().max(PAGE))
            });
            (
                Reading::first(source.newest_first(), source.frontier(&self.live)),
                count,
            )
        };
        self.reading.set_value(Some(reading));
        self.tasks.spawn(async move {
            let read = source.read(viewer, after, count).await;
            let reading = self
                .reading
                .write_value()
                .take()
                .expect("one page in flight");
            match read {
                Ok((rows, next)) => {
                    self.refused.set(None);
                    let again = self
                        .held
                        .try_update(|held| reading.answered(held, rows, next));
                    if again == Some(true) {
                        self.read(None, PAGE);
                    }
                }
                Err(refusal) => self.refused.set(Some(refusal.to_string())),
            }
        });
    }

    pub fn moved(self, row: S::Row) {
        let moved = self.held.try_maybe_update(|held| {
            let moved = match self.reading.write_value().as_mut() {
                Some(reading) => reading.moved(held.as_mut(), row),
                None => held
                    .as_mut()
                    .map_or(Moved::Unchanged, |held| held.moved(row)),
            };
            (moved == Moved::Taken, moved)
        });
        if moved == Some(Moved::Unplaced) {
            self.read(None, PAGE);
        }
    }
}
