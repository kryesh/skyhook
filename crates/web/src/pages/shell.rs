//! The signed-in frame every screen but sign-in is shown in: the rail, with the session
//! lists, hosts and counts it shows and the screens beside it read, and the screen the
//! address names beside it.

use std::collections::{BTreeMap, BTreeSet};

use leptos::prelude::*;
use leptos_router::{components::Outlet, hooks::use_location};
use skyhook_display::{
    FilterCounts, HostId, ListQuery, Offered, Order, PageRows, SessionList, SessionRow,
    WorkspaceScope,
    identity::{HostName, SessionId},
    product::Presentation,
    remote::Viewer,
};

use crate::{
    components::{Action, AppFrame, Notice, NoticeTone, Variant, install_shortcuts},
    draft,
    listing::{
        Away, CHATS, Collection, Detail, Line, SESSIONS, Standing,
        dock::{Area, Areas, Dock, Launches, WorkspaceLink, with_product},
        host,
    },
    live::{self, AllHosts, Followed, Link, Newest},
    notify, page,
    pages::workspaces::{Catalog, Saved},
};

pub use crate::listing::Compose;

/// Whom the page is signed in as.
#[derive(Clone)]
pub struct Signed {
    pub name: String,
    pub created: i64,
    pub nickname: ReadSignal<Option<String>>,
    pub admin: ReadSignal<bool>,
}

/// What the frame holds for the screens beside its rail.
#[derive(Clone, Copy)]
pub struct Held {
    pub link: Link,
    pub about: live::About,
    /// The server cannot be rejoined without reloading this tab.
    pub outdated: ReadSignal<bool>,
    pub hosts: Followed<AllHosts>,
    /// Newest first, the non-chat list carrying the counts by host.
    pub recent: Followed<Newest>,
    chats: Followed<Newest>,
    pub dock: Memo<Dock>,
    pub detail: Memo<Option<Detail>>,
    shown: Memo<Option<SessionRow>>,
    /// The time words of when are told at, read where they are drawn.
    pub now: Signal<i64>,
    /// The hosts listed that cannot run their sessions now, and why, which change only as
    /// one goes, comes back or is revoked.
    pub away: Memo<BTreeMap<HostId, Away>>,
    /// The products the server offers, as it welcomed the page.
    pub offered: RwSignal<Vec<Offered>>,
    /// Shared across visits and products; only the draft itself holds workspace defaults.
    recent_models: Followed<live::Recent>,
    picking: Signal<bool>,
    pub submissions: page::Tasks,
    /// A session just opened here, whose screen takes its viewer.
    pub opened: StoredValue<Option<(SessionId, Viewer)>, LocalStorage>,
}

/// The path the address names under the page's base, without its leading slash.
pub fn at() -> Memo<String> {
    let base = page::base().pathname();
    let location = use_location();
    Memo::new(move |_| {
        let path = location.pathname.get();
        path.trim_prefix(base.trim_end_matches('/'))
            .trim_start_matches('/')
            .to_owned()
    })
}

impl Held {
    pub fn choices(self, catalog: &skyhook_display::Catalog) -> Vec<draft::Choice> {
        let choices = || {
            self.recent_models
                .held
                .with(|recent| draft::choices(catalog, recent.as_deref().unwrap_or_default()))
        };
        if self.picking.get() {
            untrack(choices)
        } else {
            choices()
        }
    }

    pub fn list(self, area: &Area) -> Followed<Newest> {
        match area {
            Area::Chats => self.chats,
            Area::Sessions(_) => self.recent,
        }
    }

    pub fn shown<T>(&self, read: impl FnOnce(&SessionRow) -> T) -> Option<T> {
        self.shown.with(|row| row.as_ref().map(read))
    }

    /// Whether the session the address names is listed, once its list has answered.
    pub fn listed(&self) -> Option<bool> {
        let detail = self.detail.get()?;
        let list = if detail.presentation == Presentation::Chat {
            self.chats
        } else {
            self.recent
        };
        list.now(|_| self.shown.with(Option::is_some))
    }

    /// How many of the account's sessions there are but its chats, by state and by host.
    pub fn counts(&self) -> Memo<Option<FilterCounts>> {
        let recent = self.recent;
        Memo::new(move |_| recent.held.with(|held| held.as_ref()?.counts().cloned()))
    }
}

#[component]
pub fn Shell(link: Link, signed: Signed, outdated: ReadSignal<bool>) -> impl IntoView {
    install_shortcuts();
    let catalog = Catalog::new(link);
    provide_context(catalog);
    let hosts = live::follow(link, || Some(AllHosts));
    let every = |filter| ListQuery {
        filter,
        ..ListQuery::first(Order::NEWEST, PageRows::EVERY)
    };
    let recent = live::follow(link, move || Some(Newest(every(SESSIONS.filter()))));
    let chats = live::follow(link, move || {
        Some(Newest(every(CHATS.filter()).uncounted()))
    });
    let dock = Memo::new(move |_| {
        recent.held.with(|sessions| {
            chats.held.with(|chats| {
                Dock::of(
                    sessions.as_ref().map_or(&[], SessionList::rows),
                    chats.as_ref().map_or(&[], SessionList::rows),
                )
            })
        })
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
    let destination = Memo::new(move |_| at.with(|path| Compose::at(path)));
    let detail = Memo::new(move |_| destination.get().and_then(Compose::detail));
    let shown = Memo::new(move |_| {
        let id = detail.get()?.id;
        dock.with(|dock| {
            let (area, position) = dock.find(id)?;
            let list = if *area == Area::Chats { chats } else { recent };
            list.held
                .with(|held| held.as_ref()?.rows().get(*position).cloned())
        })
    });
    let recent_models = live::follow(link, || Some(live::Recent));
    let held = Held {
        link,
        about: live::About::new(link),
        recent_models,
        submissions: page::Tasks::here(),
        picking: crate::components::SwitcherHandle::picking(),
        outdated,
        hosts,
        recent,
        chats,
        dock,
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
    let history = expect_context::<page::History>();
    let open = Callback::new(move |detail: Detail| history.visit(&detail.to_string()));
    provide_context(notify::follow(held, open));
    provide_context(Navigation::new(held, at, destination, catalog, &signed));
    view! {
        <AppFrame>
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

/// Workspace selection belongs to the signed-in frame, independent of which pane
/// is visible. The history page and the prompt sheet read the same scope as the dock.
#[derive(Clone, Copy)]
pub struct Navigation {
    pub areas: Memo<Areas>,
    pub all: Memo<Vec<Saved>>,
    pub current: Memo<Option<Saved>>,
    pub back: Memo<Option<Detail>>,
    pub create: Memo<Option<String>>,
    pub product: Memo<Option<HostName>>,
    pub active: Memo<Option<Area>>,
    pub places: Memo<BTreeMap<Area, Place>>,
    pub local: Memo<Vec<Line>>,
    pub needs: Memo<Vec<Line>>,
    pub pinned: RwSignal<BTreeSet<SessionId>>,
    pub reveal: Trigger,
    destination: Memo<Option<Compose>>,
    /// An explicit selection, including a return to the current address.
    pub(super) compose: RwSignal<Option<Compose>>,
    pub at: Memo<String>,
    pub launches: Memo<Launches>,
    pub requested: Memo<WorkspaceLink>,
    pins_key: StoredValue<String>,
}

pub use crate::listing::dock::Place;

impl Navigation {
    fn new(
        held: Held,
        at: Memo<String>,
        destination: Memo<Option<Compose>>,
        catalog: Catalog,
        signed: &Signed,
    ) -> Self {
        let pins_key = format!(
            "skyhook.pins:{}:{}:{}",
            page::base().pathname(),
            signed.created,
            signed.name
        );
        let pinned = RwSignal::new(
            page::kept(&pins_key)
                .and_then(|pins| serde_json::from_str(&pins).ok())
                .unwrap_or_default(),
        );
        let last = RwSignal::new(None::<WorkspaceScope>);
        let visited = RwSignal::new(BTreeMap::<Area, SessionId>::new());
        let location = use_location();
        let search = location.search;
        let requested = Memo::new(move |_| WorkspaceLink::parse(&at.read(), &search.read()));
        let areas = Memo::new(move |_| {
            held.dock
                .read()
                .areas(catalog.saved.held.read().as_deref().unwrap_or_default())
        });
        let all = Memo::new(move |_| areas.read().workspaces());
        let active = Memo::new(move |_| {
            let path = at.get();
            if let Some(detail) = held.detail.get() {
                return held
                    .dock
                    .with(|dock| dock.find(detail.id).map(|(area, _)| area.clone()));
            }
            if path == CHATS.path || path == CHATS.create.href {
                return Some(Area::Chats);
            }
            if path != SESSIONS.create.href && path != SESSIONS.path {
                return None;
            }
            let request = requested.read();
            // A partial inventory must never decide the permanent address of a bare link.
            if *request == WorkspaceLink::Bare
                && (!catalog.ready() || held.recent.held.with(Option::is_none))
            {
                return None;
            }
            areas.read().resolve(&request, last.read().as_ref())
        });
        let current = Memo::new(move |_| areas.read().workspace(&active.get()?));
        Effect::new(move |_| {
            let Some(area) = active.get() else { return };
            if let Area::Sessions(scope) = &area
                && last.get_untracked().as_ref() != Some(scope)
            {
                last.set(Some(scope.clone()));
            }
            if let Some(detail) = held.detail.get() {
                visited.update(|visits| {
                    visits.insert(area, detail.id);
                });
            }
        });
        let launches =
            Memo::new(move |_| Launches::of(held.hosts.held.read().as_ref(), &held.offered.read()));
        let places = Memo::new(move |_| {
            areas
                .read()
                .places(&held.dock.read(), &visited.read(), &launches.read())
        });
        // A change to the waiting count must not remount an open product picker.
        let create = Memo::new(move |_| places.read().get(&active.get()?)?.create.clone());
        let requested_product = Memo::new(move |_| {
            location
                .query
                .with(|query| query.get_str("product")?.parse().ok())
        });
        let product = Memo::new(move |_| {
            draft::Starter::Session
                .product(&held.offered.read(), requested_product.read().as_ref())
                .map(|item| item.profile.host.clone())
        });
        // Pin a bare address to the workspace it opened before a later visit
        // changes `last`. Use the same explicit product as a new-session link.
        let history = expect_context::<page::History>();
        Effect::new(move |_| {
            let path = at.read();
            if *path == SESSIONS.path
                && requested.get() == WorkspaceLink::Bare
                && let Some(area) = active.get()
            {
                history.replace(&area.history());
            } else if *path == SESSIONS.create.href
                && let Some(href) = create.get()
                && (requested.get() == WorkspaceLink::Bare
                    || requested_product.with(Option::is_none))
            {
                let href = match requested_product.get() {
                    Some(product) => with_product(&href, &product),
                    None => href,
                };
                history.replace(&href);
            }
        });
        let back = Memo::new(move |_| places.with(|places| places.get(&active.get()?)?.back));
        let local = Memo::new(move |_| {
            let Some(area) = active.get() else {
                return Vec::new();
            };
            let list = held.list(&area);
            held.dock.with(|dock| {
                let group = dock.group(&area);
                list.held.with(|list| {
                    let Some(list) = list else { return Vec::new() };
                    held.offered.with(|offered| {
                        held.away.with(|away| {
                            group
                                .rows(list.rows())
                                .map(|row| Line::of(row, offered, away))
                                .collect()
                        })
                    })
                })
            })
        });
        let needs = Memo::new(move |_| {
            local.with(|lines| {
                lines
                    .iter()
                    .filter(|line| line.shown.standing == Standing::NeedsYou)
                    .cloned()
                    .collect()
            })
        });
        Self {
            areas,
            all,
            current,
            back,
            create,
            product,
            active,
            places,
            local,
            needs,
            pinned,
            reveal: Trigger::new(),
            destination,
            compose: RwSignal::new(None),
            at,
            launches,
            requested,
            pins_key: StoredValue::new(pins_key),
        }
    }

    pub fn select(self) {
        self.compose.set(self.destination.get_untracked());
    }

    pub(super) fn take_selection(self, target: Compose) -> bool {
        if self.compose.get() != Some(target) {
            return false;
        }
        self.compose.set(None);
        true
    }

    pub fn history_link(self, collection: &'static Collection) -> Signal<String> {
        Signal::derive(move || {
            self.active.with(|area| {
                area.as_ref()
                    .map_or_else(|| collection.path.to_owned(), Area::history)
            })
        })
    }

    pub fn home(self, area: &Area) -> String {
        self.places
            .with_untracked(|places| {
                let place = places.get(area)?;
                place
                    .back
                    .map(|detail| detail.to_string())
                    .or_else(|| place.create.clone())
            })
            .unwrap_or_else(|| area.history())
    }

    pub fn pin(self, id: SessionId) {
        self.pinned.update(|pins| {
            if !pins.remove(&id) {
                pins.insert(id);
            }
            if let Ok(value) = serde_json::to_string(pins) {
                self.pins_key.with_value(|key| page::keep(key, &value));
            }
        });
    }
}
