//! Groups in the signed-in frame. The shell holds two newest-first lists; membership
//! is a position in one of them, never a label or a second copy of a session.

use std::{
    collections::{BTreeMap, HashMap},
    sync::LazyLock,
};

use skyhook_display::{
    ClientId, Direction, Filter, FilterCounts, Groups, HostId, Hosts, MachineId, Offered, Order,
    SessionRow, SortKey, StateGroup, WorkspaceScope,
    identity::{HostName, SessionId},
    product::Presentation,
};
use url::form_urlencoded;

use super::{CHATS, Collection, Detail, SESSIONS, Saved};
use crate::{draft::Starter, hosts::Pick};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Area {
    Chats,
    Sessions(WorkspaceScope),
}

impl Area {
    pub fn collection(&self) -> &'static Collection {
        match self {
            Self::Chats => CHATS,
            Self::Sessions(_) => SESSIONS,
        }
    }

    /// Searches must count exactly the rows grouped here, before the state filter.
    pub fn filter(&self, groups: Groups) -> Filter {
        Filter {
            groups,
            workspace: match self {
                Self::Chats => None,
                Self::Sessions(scope) => Some(scope.clone()),
            },
            ..self.collection().filter()
        }
    }

    fn workspace(&self, title: Option<String>) -> Option<Saved> {
        let Self::Sessions(WorkspaceScope::Host { host, path }) = self else {
            return None;
        };
        Some(Saved {
            host: *host,
            path: path.clone(),
            title,
        })
    }

    pub fn history(&self) -> String {
        match self {
            Self::Chats => CHATS.path.to_owned(),
            Self::Sessions(WorkspaceScope::Other) => format!("{}?other", SESSIONS.path),
            Self::Sessions(WorkspaceScope::Host { host, path }) => {
                directory(SESSIONS.path, *host, path, None)
            }
        }
    }
}

fn directory(page: &str, host: HostId, path: &str, product: Option<&HostName>) -> String {
    let (kind, id) = match host {
        HostId::Machine(id) => ("machine", id.0),
        HostId::Client(id) => ("client", id.0),
    };
    let mut query = form_urlencoded::Serializer::new(String::new());
    query
        .append_pair(kind, &id.to_string())
        .append_pair("workspace", path);
    if let Some(product) = product {
        query.append_pair("product", product.as_str());
    }
    format!("{page}?{}", query.finish())
}

pub fn starting(machine: MachineId, path: &str, product: Option<&HostName>) -> String {
    directory(
        SESSIONS.create.href,
        HostId::Machine(machine),
        path,
        product,
    )
}

/// Changing product keeps the exact directory named in the draft address.
pub fn with_product(href: &str, product: &HostName) -> String {
    let (page, query) = href.split_once('?').unwrap_or((href, ""));
    let retained = form_urlencoded::parse(query.as_bytes()).filter(|(key, _)| key != "product");
    let query = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(retained)
        .append_pair("product", product.as_str())
        .finish();
    format!("{page}?{query}")
}

pub fn editing(workspace: &Saved) -> String {
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("edit", &Pick::Host(workspace.host).path())
        .append_pair("workspace", &workspace.path)
        .finish();
    format!("workspaces?{query}")
}

/// The workspace editor and the draft must decode the directory exactly once.
pub fn edit_workspace(query: &str) -> Option<(HostId, String)> {
    let mut edit = None;
    let mut path = None;
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        match &*key {
            "edit" => edit = Pick::parse(&value),
            "workspace" => path = Some(value.into_owned()),
            _ => (),
        }
    }
    let Pick::Host(host) = edit? else { return None };
    Some((host, path?))
}

/// Only an unscoped address can fall back to another directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceLink {
    Bare,
    Named(WorkspaceScope),
    New(MachineId),
    Invalid,
}

impl WorkspaceLink {
    /// Read the raw query once. A literal escape such as `%2F` in a directory name
    /// must survive navigation, including switching products within a draft.
    pub fn parse(page: &str, query: &str) -> Self {
        let draft = page == SESSIONS.create.href;
        let mut host = None;
        let mut path = None;
        let mut other = false;
        for (key, value) in form_urlencoded::parse(query.as_bytes()) {
            match &*key {
                "machine" | "client" if host.is_none() => {
                    let Ok(id) = value.parse() else {
                        return Self::Invalid;
                    };
                    host = Some(if key == "machine" {
                        HostId::Machine(MachineId(id))
                    } else {
                        HostId::Client(ClientId(id))
                    });
                }
                "workspace" if path.is_none() => path = Some(value.into_owned()),
                "other" if !draft => other = true,
                "product" if draft => continue,
                _ => return Self::Invalid,
            }
        }
        match (host, path, other) {
            (None, None, false) => Self::Bare,
            (None, None, true) => Self::Named(WorkspaceScope::Other),
            (Some(HostId::Machine(id)), None, false) if draft => Self::New(id),
            (Some(host), Some(path), false) if !draft || matches!(host, HostId::Machine(_)) => {
                Self::Named(WorkspaceScope::Host { host, path })
            }
            _ => Self::Invalid,
        }
    }
}

impl From<&Saved> for Area {
    fn from(saved: &Saved) -> Self {
        Self::Sessions(WorkspaceScope::Host {
            host: saved.host,
            path: saved.path.clone(),
        })
    }
}

#[derive(Default, PartialEq, Eq)]
pub struct Group {
    rows: Vec<usize>,
    pub counts: FilterCounts,
    latest: Option<SessionId>,
}

impl Group {
    pub fn rows<'a>(
        &'a self,
        list: &'a [SessionRow],
    ) -> impl DoubleEndedIterator<Item = &'a SessionRow> {
        self.rows.iter().map(|&at| &list[at])
    }

    /// Take the prefix after filtering and ordering, not before. The common case
    /// can stop at the last visible row without sorting or copying the rest.
    pub fn page<'a>(
        &'a self,
        list: &'a [SessionRow],
        groups: Groups,
        order: Order,
        limit: usize,
    ) -> Vec<&'a SessionRow> {
        let rows = self
            .rows(list)
            .filter(|row| groups.holds(StateGroup::of(&row.summary)));
        if order.key == SortKey::LastActive {
            return match order.direction {
                Direction::Descending => rows.take(limit).collect(),
                Direction::Ascending => rows.rev().take(limit).collect(),
            };
        }
        let mut page: Vec<_> = rows.collect();
        order.sort(&mut page);
        page.truncate(limit);
        page
    }
}

#[derive(Default, PartialEq, Eq)]
pub struct Dock {
    groups: BTreeMap<Area, Group>,
    positions: HashMap<SessionId, (Area, usize)>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Place {
    pub label: String,
    pub host: Option<String>,
    pub waiting: u32,
    pub back: Option<Detail>,
    pub create: Option<String>,
}

impl Dock {
    pub fn of(sessions: &[SessionRow], chats: &[SessionRow]) -> Self {
        let mut dock = Self::default();
        dock.groups.insert(Area::Chats, Group::default());
        for (rows, chat) in [(sessions, false), (chats, true)] {
            for (position, row) in rows.iter().enumerate() {
                let area = if chat {
                    Area::Chats
                } else {
                    Area::Sessions(WorkspaceScope::of(&row.site))
                };
                let group = dock.groups.entry(area.clone()).or_default();
                group.latest.get_or_insert(row.id);
                group.rows.push(position);
                group.counts.count(row, true);
                dock.positions.insert(row.id, (area, position));
            }
        }
        dock
    }

    /// A saved directory with no sessions has no entry in the row index.
    pub fn group(&self, area: &Area) -> &Group {
        static EMPTY: LazyLock<Group> = LazyLock::new(Group::default);
        self.groups.get(area).unwrap_or_else(|| &EMPTY)
    }

    pub fn areas(&self, saved: &[Saved]) -> Areas {
        let mut groups: BTreeMap<_, _> = self
            .groups
            .keys()
            .cloned()
            .map(|area| (area, None))
            .collect();
        for item in saved {
            groups.insert(Area::from(item), item.title.clone());
        }
        Areas { groups }
    }

    pub fn find(&self, id: SessionId) -> Option<&(Area, usize)> {
        self.positions.get(&id)
    }

    /// A remembered row can have disappeared or lost its host since the last visit.
    pub fn back(&self, area: &Area, last: Option<SessionId>) -> Option<Detail> {
        let id = last
            .filter(|id| self.find(*id).is_some_and(|(here, _)| here == area))
            .or_else(|| self.groups.get(area)?.latest)?;
        let presentation = match area {
            Area::Chats => Presentation::Chat,
            Area::Sessions(_) => Presentation::Workbench,
        };
        Some(Detail { id, presentation })
    }
}

/// The frame's destinations, including saved directories without sessions.
#[derive(PartialEq, Eq)]
pub struct Areas {
    groups: BTreeMap<Area, Option<String>>,
}

impl Areas {
    pub fn workspaces(&self) -> Vec<Saved> {
        self.groups
            .iter()
            .filter_map(|(area, title)| area.workspace(title.clone()))
            .collect()
    }

    pub fn workspace(&self, area: &Area) -> Option<Saved> {
        area.workspace(self.groups.get(area)?.clone())
    }

    pub fn resolve(&self, request: &WorkspaceLink, last: Option<&WorkspaceScope>) -> Option<Area> {
        match request {
            WorkspaceLink::New(_) | WorkspaceLink::Invalid => None,
            WorkspaceLink::Named(scope) => {
                let area = Area::Sessions(scope.clone());
                self.groups.contains_key(&area).then_some(area)
            }
            WorkspaceLink::Bare => last
                .cloned()
                .map(Area::Sessions)
                .filter(|area| self.groups.contains_key(area))
                .or_else(|| {
                    self.groups
                        .keys()
                        .find(|area| matches!(area, Area::Sessions(_)))
                        .cloned()
                }),
        }
    }

    pub fn places(
        &self,
        dock: &Dock,
        visits: &BTreeMap<Area, SessionId>,
        launches: &Launches,
    ) -> BTreeMap<Area, Place> {
        self.groups
            .iter()
            .map(|(area, title)| {
                let (label, host) = match area.workspace(title.clone()) {
                    Some(item) => (item.label(), launches.name(item.host).map(str::to_owned)),
                    None if *area == Area::Chats => (CHATS.title.to_owned(), None),
                    None => ("Other sessions".to_owned(), None),
                };
                let place = Place {
                    label,
                    host,
                    waiting: dock.group(area).counts.needs_you,
                    back: dock.back(area, visits.get(area).copied()),
                    create: launches.create(area),
                };
                (area.clone(), place)
            })
            .collect::<BTreeMap<_, _>>()
    }

    /// Newest active directory first; saved but empty directories follow in catalog order.
    pub fn on<'a>(
        &'a self,
        dock: &'a Dock,
        host: HostId,
    ) -> impl Iterator<Item = (&'a Area, &'a str, &'a Group)> {
        let first = Area::Sessions(WorkspaceScope::Host {
            host,
            path: String::new(),
        });
        let mut groups: Vec<_> = self
            .groups
            .range(first..)
            .map_while(|(area, _)| {
                let Area::Sessions(WorkspaceScope::Host { host: here, path }) = area else {
                    return None;
                };
                (*here == host).then(|| (area, path.as_str(), dock.group(area)))
            })
            .collect();
        // Within one host the map and saved catalog both use path order. Keep
        // that order for the empty directories when moving active ones ahead.
        groups.sort_by_key(|(_, _, group)| group.rows.first().copied().unwrap_or(usize::MAX));
        groups.into_iter()
    }
}

/// A host can remain listed even when the account cannot start work there.
#[derive(Default, PartialEq, Eq)]
pub struct Launches {
    hosts: BTreeMap<HostId, (String, bool)>,
    session: Option<HostName>,
    chat: bool,
}

impl Launches {
    pub fn of(hosts: Option<&Hosts>, offered: &[Offered]) -> Self {
        let mut known = BTreeMap::new();
        let session = Starter::Session
            .product(offered, None)
            .map(|item| item.profile.host.clone());
        if let Some(hosts) = hosts {
            for m in &hosts.machines {
                known.insert(HostId::Machine(m.id), (m.name.clone(), m.roots()));
            }
            for c in &hosts.clients {
                known.insert(HostId::Client(c.id), (c.name.clone(), false));
            }
        }
        Self {
            hosts: known,
            session,
            chat: Starter::Chat.products(offered).next().is_some(),
        }
    }

    pub fn machine(&self, host: HostId) -> Option<MachineId> {
        let HostId::Machine(id) = host else {
            return None;
        };
        self.session.as_ref()?;
        self.hosts.get(&host)?.1.then_some(id)
    }

    pub fn name(&self, host: HostId) -> Option<&str> {
        self.hosts.get(&host).map(|(name, _)| name.as_str())
    }

    pub fn create(&self, area: &Area) -> Option<String> {
        match area {
            Area::Chats => self.chat.then(|| CHATS.create.href.to_owned()),
            Area::Sessions(WorkspaceScope::Host { host, path }) => {
                Some(starting(self.machine(*host)?, path, self.session.as_ref()))
            }
            Area::Sessions(WorkspaceScope::Other) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listing::{
        host::tests::machine,
        tests::{product, row},
    };
    use skyhook_display::{
        Chats, PeerStatus, PlaceKind, Site, Uprooted,
        session::{Asking, RootTurn},
    };

    #[test]
    fn visits_and_requests_belong_to_one_directory_on_one_host() {
        let session = |id, client, path: &str| {
            row(
                id,
                Site::Client {
                    client: ClientId(client),
                    name: "same".into(),
                    workspace: path.into(),
                },
                RootTurn::Idle,
                Asking::default(),
            )
        };
        let mut sessions = [
            session(5, 1, "a"),
            session(4, 1, "b"),
            session(3, 2, "a"),
            session(2, 1, "a"),
            session(1, 1, "a"),
        ];
        sessions[3].summary.asking.questions = 2;
        let chat = row(6, Site::Scratch, RootTurn::Idle, Asking::default());
        let dock = Dock::of(&sessions, &[chat]);
        let scope = WorkspaceScope::of(&sessions[0].site);
        let area = Area::Sessions(scope.clone());
        let group = dock.group(&area);
        assert_eq!(group.counts.all(), 3);
        assert_eq!(group.counts.needs_you, 1);
        assert_eq!(dock.group(&Area::Chats).counts.needs_you, 0);

        let needs = Groups::only(StateGroup::NeedsYou);
        let search = area.filter(needs);
        assert_eq!(search.workspace, Some(scope));
        assert_eq!(search.chats, Chats::Hidden);
        assert_eq!(search.groups, needs);
        assert_eq!(
            group.page(&sessions, needs, Order::NEWEST, 1),
            [&sessions[3]]
        );
        let oldest = Order {
            direction: Direction::Ascending,
            ..Order::NEWEST
        };
        assert_eq!(
            group.page(&sessions, Groups::ALL, oldest, 1),
            [&sessions[4]]
        );
        let by_state = Order {
            key: SortKey::State,
            direction: Direction::Ascending,
        };
        assert_eq!(
            group.page(&sessions, Groups::ALL, by_state, 1),
            [&sessions[3]]
        );

        let last = Some(sessions[3].id);
        assert_eq!(dock.back(&area, last).unwrap().id, sessions[3].id);
        sessions[3].site = Site::Deleted(Uprooted::Client);
        let dock = Dock::of(&sessions, &[]);
        assert_eq!(dock.back(&area, last).unwrap().id, sessions[0].id);
        let other = dock.group(&Area::Sessions(WorkspaceScope::Other));
        assert_eq!(other.counts.needs_you, 1);
    }

    #[test]
    fn only_bare_history_follows_the_last_or_first_workspace() {
        let saved = Saved {
            host: HostId::Machine(MachineId(1)),
            path: "/src/A + B?x=#∑&%2f".into(),
            title: Some("Main".into()),
        };
        let tethered = Saved {
            host: HostId::Client(ClientId(1)),
            ..saved.clone()
        };
        let sessions = [row(
            1,
            Site::Deleted(Uprooted::Client),
            RootTurn::Idle,
            Asking::default(),
        )];
        let areas = Dock::of(&sessions, &[]).areas(&[saved.clone(), tethered.clone()]);
        let last = WorkspaceScope::Other;
        let bare = WorkspaceLink::parse(SESSIONS.path, "");
        assert_eq!(areas.resolve(&bare, None), Some(Area::from(&saved)));
        assert_eq!(
            areas.resolve(&bare, Some(&last)),
            Some(Area::Sessions(last.clone()))
        );
        for area in [
            Area::from(&saved),
            Area::from(&tethered),
            Area::Sessions(last.clone()),
        ] {
            let url = area.history();
            let (page, query) = url.split_once('?').unwrap();
            assert_eq!(page, SESSIONS.path);
            let link = WorkspaceLink::parse(page, query);
            assert_eq!(areas.resolve(&link, Some(&last)), Some(area.clone()));
            assert_eq!(areas.resolve(&link, None), Some(area));
        }
        let link = WorkspaceLink::parse(
            SESSIONS.path,
            Area::from(&saved).history().split_once('?').unwrap().1,
        );
        let edit = editing(&saved);
        assert_eq!(
            edit_workspace(edit.split_once('?').unwrap().1),
            Some((saved.host, saved.path.clone()))
        );
        let draft = starting(MachineId(1), &saved.path, Some(&product().profile.host));
        let other = "skyhook-security".parse().unwrap();
        let draft = with_product(&draft, &other);
        assert_eq!(draft, starting(MachineId(1), &saved.path, Some(&other)));
        let (page, query) = draft.split_once('?').unwrap();
        assert_eq!(WorkspaceLink::parse(page, query), link);
        let new = WorkspaceLink::parse(page, "machine=1");
        assert_eq!(new, WorkspaceLink::New(MachineId(1)));
        assert_eq!(WorkspaceLink::parse(page, "machine=1&product=skyhook"), new);
        assert_eq!(areas.resolve(&new, Some(&last)), None);
        let areas = Dock::of(&[], &[]).areas(std::slice::from_ref(&tethered));
        assert_eq!(areas.resolve(&link, Some(&last)), None);
        assert_eq!(
            areas.resolve(&WorkspaceLink::parse(SESSIONS.path, "client=1"), None),
            None
        );
        assert_eq!(
            areas.resolve(&bare, Some(&last)),
            Some(Area::from(&tethered))
        );
        assert_eq!(Dock::of(&[], &[]).areas(&[]).resolve(&bare, None), None);
    }

    #[test]
    fn launching_needs_both_a_usable_machine_and_a_product_offered_there() {
        let mut hosts = Hosts {
            machines: vec![machine(true, PeerStatus::Enrolled, false)],
            ..Hosts::default()
        };
        let host = HostId::Machine(MachineId(1));
        let area = Area::Sessions(WorkspaceScope::Host {
            host,
            path: "/work".into(),
        });
        let mut offered = product();
        offered.place = PlaceKind::Scratch;
        let launches = Launches::of(Some(&hosts), &[offered]);
        assert_eq!(launches.machine(host), None);
        assert_eq!(launches.create(&area), None);
        let launches = Launches::of(Some(&hosts), &[product()]);
        assert_eq!(launches.machine(host), Some(MachineId(1)));
        let href = launches.create(&area).unwrap();
        assert_eq!(with_product(&href, &product().profile.host), href);
        assert_eq!(
            WorkspaceLink::parse(SESSIONS.create.href, href.split_once('?').unwrap().1),
            WorkspaceLink::Named(WorkspaceScope::Host {
                host,
                path: "/work".into()
            })
        );
        hosts.machines[0].uses = false;
        assert_eq!(Launches::of(Some(&hosts), &[product()]).create(&area), None);
    }
}
