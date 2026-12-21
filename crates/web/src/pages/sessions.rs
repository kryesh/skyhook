//! History pages the current group in the shell. Only a text search needs another
//! subscription: the inventory does not include first prompts.

use std::collections::BTreeSet;

use leptos::prelude::*;
use skyhook_display::{
    Groups, ListQuery, Order, PageRows, Search, StateGroup, identity::SessionId,
};

use crate::{
    api,
    components::{
        Action, Confirm, IconName, MainHeader, More, Notice, NoticeTone, PageHeader,
        SessionFilters, SessionTable, Variant,
    },
    listing::{
        History, Line,
        dock::{Area, WorkspaceLink},
    },
    live,
    pages::{
        shell::{Held, Navigation},
        workspaces::Catalog,
    },
};

#[component]
pub fn Sessions() -> impl IntoView {
    let navigation = expect_context::<Navigation>();
    let held = expect_context::<Held>();
    let catalog = expect_context::<Catalog>();
    // Never keep picks or a deletion confirmation across changes of scope.
    move || {
        if let Some(area @ Area::Sessions(_)) = navigation.active.get() {
            return view! { <SessionList area/> }.into_any();
        }
        let workspaces = Action {
            href: Some("workspaces".to_owned()),
            ..Action::new("Workspaces", Variant::Neutral)
        };
        let (tone, text, actions) = if let Some(why) = held.recent.refused.get() {
            (NoticeTone::Bad, why.to_string(), vec![])
        } else if let Some(why) = catalog.error() {
            let retry = Action {
                on_press: Some(Callback::new(move |()| catalog.retry())),
                ..Action::new("Retry", Variant::Neutral)
            };
            (NoticeTone::Bad, why, vec![retry])
        } else if !catalog.ready() || held.recent.held.with(Option::is_none) {
            (NoticeTone::Muted, "Loading workspaces…".to_owned(), vec![])
        } else if navigation.requested.get() == WorkspaceLink::Bare {
            (
                NoticeTone::Muted,
                "Choose or create a workspace to see its history.".to_owned(),
                vec![workspaces],
            )
        } else {
            (
                NoticeTone::Warn,
                "This workspace is unavailable.".to_owned(),
                vec![workspaces],
            )
        };
        view! {
            <MainHeader ruled=true><PageHeader title="History"/></MainHeader>
            <div class="history-notice">
                <Notice boxed=false tone actions lines=vec![text]/>
            </div>
        }
        .into_any()
    }
}

#[component]
pub fn Chats() -> impl IntoView {
    view! { <SessionList area=Area::Chats/> }
}

/// How many sessions a page of the table holds.
const PAGE: u32 = 50;

#[component]
fn SessionList(area: Area) -> impl IntoView {
    let collection = area.collection();
    let held = expect_context::<Held>();
    let inventory = held.list(&area);
    let area = StoredValue::new(area);
    let navigation = expect_context::<Navigation>();
    let search = RwSignal::new(String::new());
    let state = RwSignal::new(None::<StateGroup>);
    let order = RwSignal::new(Order::NEWEST);
    let picked = RwSignal::new(BTreeSet::<SessionId>::new());
    // The picked sessions' deletion is being asked.
    let asking = RwSignal::new(false);
    let refused = RwSignal::new(None::<String>);
    let page = PageRows::try_from(PAGE).expect("a page holds rows");
    let found = Memo::new(move |_| search.with(|search| search.parse::<Search>().ok()));
    let groups = move || state.get().map_or(Groups::ALL, Groups::only);
    let remote = live::follow(held.link, move || {
        let search = found.get()?;
        Some(ListQuery {
            filter: area.with_value(|area| area.filter(groups())),
            search: Some(search),
            ..ListQuery::first(order.get(), page)
        })
    });
    let limit = RwSignal::new(page.get());
    Effect::watch(
        move || (found.get(), state.get(), order.get()),
        move |_, _, _| limit.set(page.get()),
        false,
    );
    let searched = move || found.with(Option::is_some);
    let history = Memo::new_owning(move |previous| {
        let offered = held.offered.read();
        let away = held.away.read();
        let line = |row: &skyhook_display::SessionRow| Line::history(row, &offered, &away);
        let answer = if searched() {
            remote
                .now(|list| {
                    Some((
                        list.rows().iter().map(line).collect(),
                        list.counts()?.clone(),
                    ))
                })
                .flatten()
        } else {
            let dock = held.dock.read();
            let area = area.read_value();
            let group = dock.group(&area);
            inventory.now(|list| {
                let lines = group
                    .page(list.rows(), groups(), order.get(), limit.get())
                    .into_iter()
                    .map(line)
                    .collect();
                (lines, group.counts.clone())
            })
        };
        History::show(previous, answer)
    });
    let pending = Memo::new(move |_| history.read().pending);
    let counts = Memo::new(move |_| history.read().counts.clone());
    let shown_picked = Memo::new(move |_| {
        picked.with(|picked| {
            history
                .read()
                .selectable()
                .iter()
                .map(|line| line.detail.id)
                .filter(|id| picked.contains(id))
                .collect::<BTreeSet<_>>()
        })
    });
    let more = Signal::derive(move || {
        if pending.get() {
            return None;
        }
        let mut counts = counts.get()?;
        let total = u64::from(match state.get() {
            Some(group) => *counts.of(group),
            None => counts.all(),
        });
        let shown = history.read().lines.len() as u64;
        let search = searched();
        let more = if search {
            remote.now(|list| list.more())?
        } else {
            shown < total
        };
        more.then(|| More {
            shown,
            total,
            on_more: Callback::new(move |()| {
                if search {
                    remote.ask(page);
                } else {
                    limit.update(|limit| *limit = limit.saturating_add(page.get()));
                }
            }),
        })
    });
    let on_pick = move |(session, on): (SessionId, bool)| {
        picked.update(|picked| {
            match on {
                true => picked.insert(session),
                false => picked.remove(&session),
            };
        });
    };
    let on_pick_all = move |on: bool| {
        let keys = history.with(|history| {
            history
                .selectable()
                .iter()
                .map(|line| line.detail.id)
                .collect::<BTreeSet<_>>()
        });
        picked.set(if on { keys } else { BTreeSet::new() });
    };
    // What the deletion takes, as the sessions now stand.
    let doomed = Signal::derive(move || {
        history.with(|history| {
            shown_picked.with(|picked| {
                (history.selectable().iter())
                    .filter(|line| picked.contains(&line.detail.id))
                    .map(|line| line.title.clone())
                    .collect::<Vec<_>>()
            })
        })
    });
    // The question closes once every session it asks of has gone.
    Effect::new(move |_| {
        if shown_picked.with(BTreeSet::is_empty) && asking.get_untracked() {
            asking.set(false);
        }
    });
    // Each picked session is deleted; its row leaves as the list is told it did.
    let tasks = crate::page::Tasks::here();
    let on_confirm = move |()| {
        asking.set(false);
        refused.set(None);
        let doomed = shown_picked.get_untracked();
        picked.set(BTreeSet::new());
        for session in doomed {
            tasks.spawn(async move {
                if let Err(api::Failure::Refused(refusal)) = api::delete_session(session).await {
                    refused.set(Some(refusal.message));
                }
            });
        }
    };
    let title = Signal::derive(move || {
        let label = navigation.places.with(|places| {
            area.with_value(|area| places.get(area).map(|place| place.label.clone()))
        });
        format!("History · {}", label.as_deref().unwrap_or(collection.title))
    });
    let links = Memo::new(move |_| (navigation.back.get(), navigation.create.get()));
    let header = move || {
        let (back, create) = links.get();
        let mut actions = Vec::new();
        if let Some(detail) = back {
            actions.push(Action {
                icon: Some(IconName::ChevronLeft),
                href: Some(detail.to_string()),
                ..Action::new(
                    format!("Back to current {}", collection.item.to_ascii_lowercase()),
                    Variant::Text,
                )
            });
        }
        if let Some(href) = create {
            actions.push(Action {
                icon: Some(IconName::Plus),
                href: Some(href),
                ..Action::new(collection.create.label, Variant::Primary)
            });
        }
        view! { <PageHeader title actions/> }
    };
    let notice = move || {
        let failure = if searched() {
            remote.refused.get()
        } else {
            inventory.refused.get()
        };
        let noun = collection.title.to_ascii_lowercase();
        let (tone, text, actions) = if let Some(why) = failure {
            (NoticeTone::Bad, why.to_string(), vec![])
        } else if pending.get() || !history.read().lines.is_empty() {
            return None;
        } else if searched() || state.get().is_some() {
            let clear = Action {
                on_press: Some(Callback::new(move |()| {
                    search.set(String::new());
                    state.set(None);
                })),
                ..Action::new("Clear filters", Variant::Neutral)
            };
            (
                NoticeTone::Muted,
                format!("No {noun} match these filters."),
                vec![clear],
            )
        } else {
            (NoticeTone::Muted, format!("No {noun} yet."), vec![])
        };
        let boxed = tone == NoticeTone::Bad;
        Some(view! {
            <div class="history-notice">
                <Notice boxed tone lines=vec![text] actions/>
            </div>
        })
    };
    view! {
        <div class="history-header"><MainHeader ruled=true>{header}</MainHeader></div>
        <SessionFilters
            collection=collection
            search=search
            counts=counts
            state=state
            on_state=move |group| state.set(group)
            picked=Signal::derive(move || shown_picked.with(BTreeSet::len))
            on_delete=move |()| asking.set(true)
            on_clear=move |()| picked.set(BTreeSet::new())
            refused=refused
            order=order
        />
        <SessionTable
            collection=collection
            lines=Signal::derive(move || history.read().lines.clone())
            pending=pending
            now=held.now
            picked=shown_picked
            on_pick=on_pick
            on_pick_all=on_pick_all
            order=order
            more=more
        />
        {move || asking.get().then(|| {
            let title = Signal::derive(move || collection.delete_question(doomed.with(Vec::len)));
            view! {
                <Confirm
                    id="sessions-delete"
                    title=title
                    text="This cannot be undone."
                    items=doomed
                    confirm="Delete"
                    on_confirm=on_confirm
                    on_cancel=move |()| asking.set(false)
                />
            }
        })}
        {notice}
    }
}
