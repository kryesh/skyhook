//! The Sessions and Chats lists: each searched, filtered and sorted at its source,
//! a page at a time, with bulk deletion of the selected rows.

use std::collections::BTreeSet;

use leptos::prelude::*;
use skyhook_display::{
    Filter, Groups, ListQuery, Order, PageRows, Search, SortKey, StateGroup, identity::SessionId,
};

use crate::{
    api,
    components::{
        Action, Confirm, ListSearch, MainHeader, More, PageHeader, SessionFilters, SessionGroups,
        SessionTable, Sorted, Variant, narrow,
    },
    listing::{CHATS, Collection, SESSIONS},
    live,
    pages::shell::{Grouped, Held},
};

#[component]
pub fn Sessions() -> impl IntoView {
    view! { <SessionList collection=SESSIONS/> }
}

#[component]
pub fn Chats() -> impl IntoView {
    view! { <SessionList collection=CHATS/> }
}

/// How many sessions a page of the table holds.
const PAGE: u32 = 50;

#[component]
fn SessionList(collection: &'static Collection) -> impl IntoView {
    let held = expect_context::<Held>();
    let search = RwSignal::new(String::new());
    let state = RwSignal::new(None::<StateGroup>);
    let order = RwSignal::new(Order::NEWEST);
    let picked = RwSignal::new(BTreeSet::<SessionId>::new());
    // The picked sessions' deletion is being asked.
    let asking = RwSignal::new(false);
    let refused = RwSignal::new(None::<String>);
    let page = PageRows::try_from(PAGE).expect("a page holds rows");
    let found = Memo::new(move |_| search.with(|search| search.parse::<Search>().ok()));
    // A phone lists what needs a person apart, in the server's order, and filters by state
    // and orders by nothing else.
    let narrow = narrow();
    let query = Memo::new(move |_| ListQuery {
        filter: Filter {
            groups: state.get().map_or(Groups::ALL, Groups::only),
            ..collection.filter()
        },
        search: found.get(),
        ..ListQuery::first(order.get(), page)
    });
    let list = live::follow(held.link, move || (!narrow.get()).then(|| query.get()));
    let grouped = Grouped::of(held, collection.filter(), found, narrow.0);
    let lines = held.lines(list);
    // What is picked of the sessions the table shows.
    let shown_picked = Signal::derive(move || {
        let picked = picked.get();
        lines.with(|lines| {
            (lines.iter())
                .filter(|line| picked.contains(&line.detail.id))
                .map(|line| line.detail.id)
                .collect::<BTreeSet<_>>()
        })
    });
    let counts = Memo::new(move |_| {
        list.held
            .with(|list| list.as_ref().and_then(|list| list.counts().cloned()))
    });
    let more = Signal::derive(move || {
        let (shown, more) = list.held.with(|list| {
            list.as_ref()
                .map(|list| (list.rows().len() as u64, list.more()))
        })?;
        let mut counts = counts.get()?;
        let total = match state.get() {
            Some(group) => *counts.of(group),
            None => counts.all(),
        };
        more.then(|| More {
            shown,
            total: u64::from(total),
            on_more: Callback::new(move |()| list.ask(page)),
        })
    });
    let sort = Signal::derive(move || {
        let Order { key, direction } = order.get();
        let column = collection
            .columns()
            .find(|(_, held)| *held == key)
            .map(|(column, _)| column.to_owned())?;
        Some(Sorted { column, direction })
    });
    let on_sort = move |sorted: Sorted| {
        let key = collection
            .columns()
            .find(|(column, _)| *column == sorted.column)
            .map(|(_, key)| key);
        if let Some(key) = key {
            order.set(Order {
                key,
                direction: sorted.direction,
            });
        }
    };
    let on_pick = move |(session, on): (SessionId, bool)| {
        picked.update(|picked| {
            match on {
                true => picked.insert(session),
                false => picked.remove(&session),
            };
        });
    };
    let on_pick_all = move |on: bool| {
        let keys = lines.with(|lines| {
            lines
                .iter()
                .map(|line| line.detail.id)
                .collect::<BTreeSet<_>>()
        });
        picked.set(if on { keys } else { BTreeSet::new() });
    };
    // What the deletion takes, as the sessions now stand.
    let doomed = Signal::derive(move || {
        lines.with(|lines| {
            shown_picked.with(|picked| {
                (lines.iter())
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
    let searched = ListSearch {
        placeholder: collection.search,
        text: search.into(),
        on_text: Callback::new(move |text| search.set(text)),
    };
    let header = move || {
        view! {
            <PageHeader
                title=collection.title
                actions=vec![Action { href: Some(collection.create.href.to_owned()), ..Action::new(collection.create.label, Variant::Primary) }]
                search=searched
            />
        }
    };
    let phone = move || {
        view! {
            <MainHeader>{header()}</MainHeader>
            <SessionGroups needing=grouped.needing rest=grouped.rest now=held.now more=grouped.more/>
        }
    };
    let wide = move || {
        view! {
        <MainHeader>{header()}</MainHeader>
        <SessionFilters
            search=searched
            counts=counts
            state=state
            on_state=move |group| state.set(group)
            picked=Signal::derive(move || shown_picked.with(BTreeSet::len))
            on_delete=move |()| asking.set(true)
            on_clear=move |()| picked.set(BTreeSet::new())
            refused=refused
            order=collection.shows(SortKey::Place).then_some(order)
        />
        <SessionTable
            collection=collection
            lines=lines
            now=held.now
            picked=shown_picked
            on_pick=on_pick
            on_pick_all=on_pick_all
            sort=sort
            on_sort=on_sort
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
        }
    };
    move || match narrow.get() {
        true => phone().into_any(),
        false => wide().into_any(),
    }
}
