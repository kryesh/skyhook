//! The signed-in frame every screen but sign-in is shown in: the rail, with the session
//! lists, hosts and counts it shows and the screens beside it read, and the screen the
//! address names beside it.

use std::collections::BTreeMap;

use leptos::prelude::*;
use leptos_router::{
    NavigateOptions,
    components::Outlet,
    hooks::{use_location, use_navigate},
};
use skyhook_display::{
    Filter, FilterCounts, Groups, HostId, ListQuery, Offered, Order, PageRows, Search, SessionList,
    SessionRow, StateGroup, identity::SessionId, remote::Viewer,
};

use crate::{
    components::{
        Action, AppFrame, Density, IconName, Meta, More, NavLink, Notice, NoticeTone, Older, Rail,
        SessionSection, Shown, Tone, Variant,
    },
    listing::{Away, CHATS, Detail, Line, SESSIONS, host},
    live::{self, AllHosts, Followed, Link, Newest, Subject},
    notify, page,
};

/// Whom the page is signed in as.
#[derive(Clone)]
pub struct Signed {
    pub name: String,
    pub admin: ReadSignal<bool>,
}

/// What the frame holds for the screens beside its rail.
#[derive(Clone, Copy)]
pub struct Held {
    pub link: Link,
    /// The server cannot be rejoined without reloading this tab.
    pub outdated: ReadSignal<bool>,
    pub hosts: Followed<AllHosts>,
    /// The newest sessions that need nobody, whose counts are of every session but the
    /// chats, by state and by host.
    pub recent: Followed<Newest>,
    pub chats: Followed<Newest>,
    /// The newest sessions that need a person, chats among them.
    pub needs: Followed<Newest>,
    pub detail: Memo<Option<Detail>>,
    /// The row of the session the address names, while it names one.
    pub shown: Followed<Newest>,
    /// The time words of when are told at, read where they are drawn.
    pub now: Signal<i64>,
    /// The hosts listed that cannot run their sessions now, and why, which change only as
    /// one goes, comes back or is revoked.
    pub away: Memo<BTreeMap<HostId, Away>>,
    /// The products the server offers, as it welcomed the page.
    pub offered: RwSignal<Vec<Offered>>,
    /// A session just opened here, whose screen takes its viewer.
    pub opened: StoredValue<Option<(SessionId, Viewer)>, LocalStorage>,
}

/// The path the address names under the page's base, without its leading slash.
pub fn at() -> Memo<String> {
    let base = page::base().pathname();
    let location = use_location();
    Memo::new(move |_| {
        let path = location.pathname.get();
        path.strip_prefix(base.trim_end_matches('/'))
            .unwrap_or(&path)
            .trim_start_matches('/')
            .to_owned()
    })
}

const RECENT: u32 = 8;
const NEEDING: u32 = 20;
const CHAT_PAGE: u32 = 3;

pub fn rows(rows: u32) -> PageRows {
    PageRows::try_from(rows).expect("a page holds rows")
}

/// The newest of the sessions `filter` holds, as many as `count`.
pub fn newest(filter: Filter, count: u32) -> ListQuery {
    ListQuery {
        filter,
        ..ListQuery::first(Order::NEWEST, rows(count))
    }
}

impl Held {
    /// The lines of the rows `list` holds, each made again only as the list, the products
    /// offered or the hosts away change.
    pub fn lines<S: Subject<Held = SessionList>>(&self, list: Followed<S>) -> Memo<Vec<Line>> {
        let (offered, away) = (self.offered, self.away);
        Memo::new(move |_| {
            away.with(|away| {
                offered.with(|offered| {
                    list.held.with(|held| {
                        (held.iter().flat_map(|list| list.rows()))
                            .map(|row| Line::of(row, offered, away))
                            .collect()
                    })
                })
            })
        })
    }

    /// The row of the session the address names, as its source pushes it: none while what
    /// is held is the row of the session it named before.
    pub fn shown<T>(&self, read: impl FnOnce(&SessionRow) -> T) -> Option<T> {
        (self.shown).now(|held| held.rows().first().map(read))?
    }

    /// Whether the session the address names is listed, once its source has answered it.
    pub fn listed(&self) -> Option<bool> {
        (self.shown).now(|held| !held.rows().is_empty())
    }

    /// How many of the account's sessions there are but its chats, by state and by host.
    pub fn counts(&self) -> Memo<Option<FilterCounts>> {
        let recent = self.recent;
        Memo::new(move |_| recent.held.with(|held| held.as_ref()?.counts().cloned()))
    }
}

/// How many sessions a phone's list holds at first, and asks for each time it is asked for
/// more.
const PHONE_PAGE: u32 = 50;

/// A phone's list of the sessions `filter` holds that `search` finds, as the server answers
/// two keyed lists of them: those that need a person, and the rest, newest first, a page at
/// a time, each asked for its next page by the one ask for more while it has one. Each is
/// subscribed to while `shown` holds.
#[derive(Clone, Copy)]
pub struct Grouped {
    pub needing: Memo<Vec<Line>>,
    pub rest: Memo<Vec<Line>>,
    /// How many of both it holds of how many there are, and the ask for more of them.
    pub more: Signal<Option<More>>,
}

impl Grouped {
    pub fn of(
        held: Held,
        filter: Filter,
        search: Memo<Option<Search>>,
        shown: Signal<bool>,
    ) -> Self {
        let page = rows(PHONE_PAGE);
        let query = move |groups: Groups| {
            let filter = Filter {
                groups,
                ..filter.clone()
            };
            ListQuery {
                filter,
                search: search.get(),
                ..ListQuery::first(Order::NEWEST, page)
            }
        };
        let needs = live::follow(held.link, {
            let query = query.clone();
            move || {
                shown
                    .get()
                    .then(|| query(Groups::only(StateGroup::NeedsYou)).uncounted())
            }
        });
        let rest = live::follow(held.link, move || {
            shown
                .get()
                .then(|| query(Groups::except(StateGroup::NeedsYou)))
        });
        // The rest's counts are of both lists, whatever group each names.
        let total = Memo::new(move |_| {
            (rest.held).with(|held| Some(u64::from(held.as_ref()?.counts()?.all())))
        });
        let more = Signal::derive(move || {
            let paged = |list: Followed<ListQuery>| {
                (list.held).with(|held| {
                    let list = held.as_ref()?;
                    Some((list.rows().len() as u64, list.more()))
                })
            };
            let ((needing, needs_more), (resting, rest_more)) = (paged(needs)?, paged(rest)?);
            let total = total.get()?;
            (needs_more || rest_more).then(|| More {
                shown: needing + resting,
                total,
                on_more: Callback::new(move |()| {
                    for (list, more) in [(needs, needs_more), (rest, rest_more)] {
                        if more {
                            list.ask(page);
                        }
                    }
                }),
            })
        });
        Self {
            needing: held.lines(needs),
            rest: held.lines(rest),
            more,
        }
    }
}

#[component]
pub fn Shell(link: Link, signed: Signed, outdated: ReadSignal<bool>) -> impl IntoView {
    let hosts = live::follow(link, || Some(AllHosts));
    let open = Filter {
        groups: Groups::except(StateGroup::NeedsYou),
        ..SESSIONS.filter()
    };
    let recent = live::follow(link, move || Some(Newest(newest(open.clone(), RECENT))));
    let needing = Filter {
        groups: Groups::only(StateGroup::NeedsYou),
        ..Filter::default()
    };
    let needs = live::follow(link, move || {
        Some(Newest(newest(needing.clone(), NEEDING).uncounted()))
    });
    // As the last connection was welcomed, kept while the next is opened.
    let offered = RwSignal::new(Vec::new());
    Effect::new(move |_| {
        if let Some(welcomed) = link.0.with(|sessions| {
            sessions
                .as_ref()
                .map(|sessions| sessions.offered().to_vec())
        }) {
            offered.set(welcomed);
        }
    });
    let away = Memo::new(move |_| {
        hosts
            .held
            .with(|hosts| hosts.as_ref().map(host::away).unwrap_or_default())
    });
    let at = at();
    let under = move |place: &'static str| {
        Signal::derive(move || at.with(|at| at == place || at.starts_with(&format!("{place}/"))))
    };
    let chatting = under(CHATS.path);
    // Keep the amount requested across visits to the chat routes.
    let chats_shown = RwSignal::new(CHAT_PAGE);
    let chats = live::follow(link, move || {
        chatting
            .get()
            .then(|| Newest(newest(CHATS.filter(), chats_shown.get())))
    });
    // The session shown.
    let detail = Memo::new(move |_| at.with(|at| Detail::at(at)));
    let current = Memo::new(move |_| detail.get().map(|detail| detail.id));
    let shown = live::follow(link, move || {
        let filter = Filter {
            session: Some(current.get()?),
            ..Filter::default()
        };
        Some(Newest(newest(filter, 1).uncounted()))
    });
    let held = Held {
        link,
        outdated,
        hosts,
        recent,
        chats,
        needs,
        detail,
        shown,
        now: live::clock(),
        away,
        offered,
        opened: StoredValue::new_local(None),
    };
    provide_context(held);
    provide_context(super::session::Unfinished::new());
    provide_context(live::Running::default());
    provide_context(signed.clone());
    let navigate = use_navigate();
    let open = Callback::new(move |detail: Detail| {
        navigate(&format!("/{detail}"), NavigateOptions::default())
    });
    provide_context(notify::follow(held, open));
    let counts = held.counts();
    let needing =
        Signal::derive(move || counts.with(|counts| Some(u64::from(counts.as_ref()?.needs_you))));
    let link_to = |label, icon, href, current| NavLink {
        label,
        icon,
        href,
        create: None,
        alert: Signal::stored(None),
        current,
        shown: Shown::Always,
    };
    let nav = vec![
        NavLink {
            create: Some(CHATS.create),
            ..link_to(CHATS.title, IconName::Chat, CHATS.path, chatting)
        },
        NavLink {
            alert: needing,
            create: Some(SESSIONS.create),
            ..link_to(
                SESSIONS.title,
                IconName::Sessions,
                SESSIONS.path,
                under(SESSIONS.path),
            )
        },
        link_to(
            "Machines",
            IconName::Machines,
            "machines",
            under("machines"),
        ),
        NavLink {
            shown: Shown::Wide,
            ..link_to(
                "Settings",
                IconName::Settings,
                "settings",
                under("settings"),
            )
        },
        link_to("Docs", IconName::Docs, "docs", under("docs")),
        NavLink {
            shown: Shown::Narrow,
            ..link_to(
                "Account",
                IconName::Person,
                "settings/account",
                under("settings"),
            )
        },
    ];
    let needs_lines = held.lines(needs);
    let open_lines = held.lines(recent);
    let any_needs = Memo::new(move |_| needs_lines.with(|lines| !lines.is_empty()));
    let any_open = Memo::new(move |_| open_lines.with(|lines| !lines.is_empty()));
    let chat_lines = held.lines(chats);
    let older = Signal::derive(move || {
        let (shown, total) = chats.held.with(|held| {
            let list = held.as_ref()?;
            Some((list.rows().len() as u64, u64::from(list.counts()?.all())))
        })?;
        (total > shown).then(|| Older {
            shown,
            total,
            noun: "chat",
            on_more: Callback::new(move |()| {
                chats_shown.update(|shown| *shown = shown.saturating_add(CHAT_PAGE))
            }),
        })
    });
    let now = held.now;
    let list = move || {
        match chatting.get() {
        true => view! {
            <SessionSection label="Chats" lines=chat_lines now=now density=Density::Rail meta=Meta::When more=older current=current/>
        }
        .into_any(),
        false => view! {
            {move || any_needs.get().then(|| view! {
                <SessionSection label="Needs you" tone=Tone::Warn lines=needs_lines now=now current=current/>
            })}
            {move || any_open.get().then(|| view! {
                <SessionSection label="Sessions" lines=open_lines now=now current=current/>
            })}
        }
        .into_any(),
    }
    };
    let rail = ViewFn::from(move || {
        view! {
            <Rail
                nav=nav.clone()
                link=link
                account=signed.name.clone()
                role=Signal::derive(move || if signed.admin.get() { "Admin" } else { "User" })
                account_href="settings/account"
            >
                {list}
            </Rail>
        }
    });
    // A session's screen leads back to its list itself.
    let pushed = Signal::derive(move || current.get().is_some());
    view! {
        <AppFrame rail=rail pushed=pushed>
            {move || outdated.get().then(|| view! {
                <Notice tone=NoticeTone::Warn title="The server has a different build."
                    lines=vec!["This tab is disconnected. Copy any drafts and unsaved edits before reloading. Reloading discards them.".to_owned()]
                    actions=vec![Action {
                        on_press: Some(Callback::new(|()| page::load_again())),
                        ..Action::new("Reload", Variant::Primary)
                    }]/>
            })}
            <Outlet/>
        </AppFrame>
    }
}
