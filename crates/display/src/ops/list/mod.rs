//! A page of the saved sessions: what a list finds, filters, sorts by and starts from, and
//! the rules that decide each, which a host without an index applies to every row and
//! the server's index follows in SQL.
mod pushed;

pub use pushed::{
    ListDelta, ListEdit, ListPush, RowChange, RowDelta, SessionActivity, SessionList, Told, Window,
};

use std::borrow::Borrow;
use std::cmp::{Ordering, Reverse};
use std::collections::BTreeMap;
use std::num::NonZeroU32;

use super::sessions::{SessionRow, Shelter, Site};
use crate::identity::{HostName, SessionId};
use crate::product::Presentation;
use crate::session::{FirstPrompt, RootTurn, SessionSummary};
use crate::{HostId, MachineId, PlaceKind};
use serde::{Deserialize, Serialize};
use skyhook_base::enums::NamedEnum;
use skyhook_base::path::TargetPath;

/// A page of the saved sessions, read without opening any: each as its journal leaves
/// it, but one open where they are kept as its session holds it now.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct List {
    pub query: ListQuery,
}

impl List {
    /// Every session, newest first.
    pub fn newest() -> Self {
        Self {
            query: ListQuery::first(Order::NEWEST, PageRows::EVERY),
        }
    }
}

/// Which saved sessions a list shows, in what order, from where, and how many at most.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListQuery {
    pub filter: Filter,
    pub search: Option<Search>,
    pub start: Start,
    pub rows: PageRows,
    pub counting: Counting,
}

/// Whether a list's first page, and what is pushed of it after, count what its search
/// finds: only a list whose screen shows the counts is counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Counting {
    #[default]
    Counted,
    Uncounted,
}

/// Which of the sessions found a page shows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    /// Only those in these groups.
    pub groups: Groups,
    pub chats: Chats,
    /// Narrow both the rows and their counts to this workspace.
    pub workspace: Option<WorkspaceScope>,
    /// Only those rooted where this says; those of every host and place where none is
    /// named.
    pub host: Option<OnHost>,
    /// Only this session; every one where none is named.
    pub session: Option<SessionId>,
}

/// A workspace is a directory on one host, independent of the host's name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum WorkspaceScope {
    Host {
        host: HostId,
        path: String,
    },
    /// Sessions without a host, including those whose host was deleted.
    Other,
}

impl WorkspaceScope {
    pub fn of(site: &Site) -> Self {
        match site.workspace() {
            Some((host, path)) => Self::Host {
                host,
                path: path.to_owned(),
            },
            None => Self::Other,
        }
    }

    fn admits(&self, site: &Site) -> bool {
        let root = match self {
            Self::Host { host, path } => Some((*host, path.as_str())),
            Self::Other => None,
        };
        site.workspace() == root
    }
}

/// Where the sessions a list holds are rooted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OnHost {
    /// Anywhere on this host.
    Host(HostId),
    /// In this workspace of this machine.
    Workspace {
        machine: MachineId,
        workspace: TargetPath,
    },
}

impl OnHost {
    /// The host they are rooted on.
    pub fn host(&self) -> HostId {
        match self {
            Self::Host(host) => *host,
            Self::Workspace { machine, .. } => HostId::Machine(*machine),
        }
    }

    /// The directory on that host, where the filter names one.
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::Host(_) => None,
            Self::Workspace { workspace, .. } => Some(workspace.as_str()),
        }
    }

    /// Whether a session rooted in `path` on `host` passes this row filter.
    pub fn admits(&self, host: HostId, path: &str) -> bool {
        self.host() == host && self.path().is_none_or(|root| root == path)
    }
}

/// Some of the groups a session's row is in: at least one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Groups(u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a set of groups holds at least one of the groups and nothing else")]
pub struct NotGroups;

impl Groups {
    pub const ALL: Self = Self((1 << StateGroup::ALL.len()) - 1);

    /// `group` alone.
    pub const fn only(group: StateGroup) -> Self {
        Self(1 << group as u8)
    }

    /// Every group but `group`.
    pub const fn except(group: StateGroup) -> Self {
        Self(Self::ALL.0 & !Self::only(group).0)
    }

    pub const fn holds(self, group: StateGroup) -> bool {
        self.0 & Self::only(group).0 != 0
    }

    /// The groups it holds, in their order.
    pub fn iter(self) -> impl Iterator<Item = StateGroup> {
        StateGroup::ALL
            .into_iter()
            .filter(move |group| self.holds(*group))
    }

    /// The one group it holds, where it holds one.
    pub fn single(self) -> Option<StateGroup> {
        let mut held = self.iter();
        held.next().filter(|_| held.next().is_none())
    }
}

impl Default for Groups {
    fn default() -> Self {
        Self::ALL
    }
}

impl TryFrom<u8> for Groups {
    type Error = NotGroups;

    fn try_from(bits: u8) -> Result<Self, NotGroups> {
        let within = bits != 0 && bits & !Self::ALL.0 == 0;
        within.then_some(Self(bits)).ok_or(NotGroups)
    }
}

impl From<Groups> for u8 {
    fn from(groups: Groups) -> Self {
        groups.0
    }
}

/// Which sessions of a product presented as a chat a list holds, beside the others.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Chats {
    /// As any other.
    #[default]
    Shown,
    Hidden,
    /// Those that ask what nobody has answered, beside every other session.
    OnlyAsking,
    /// Chats alone.
    Only,
}

/// A row as a host without an index pages it: with how its product presents it, and the
/// first prompt where a search needs it.
#[derive(Clone, Debug)]
pub struct Found {
    pub row: SessionRow,
    pub presentation: Presentation,
    pub prompt: Option<FirstPrompt>,
}

/// What a session's row is grouped under: waiting on a person before anything else,
/// then where its root's turn stands. Ordered as a list sorted by state shows them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum StateGroup {
    NeedsYou,
    Working,
    Stopped,
    Idle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a search holds text and no control character")]
pub struct NotASearch;

skyhook_base::string_newtype! {
    /// Text a list finds sessions by, in any ASCII case, in their titles and their first
    /// prompts: some that is not space, and no control character, which SQLite's text
    /// functions would not match as text.
    pub struct Search(NotASearch) = |text| {
        let plain = !text.trim().is_empty() && !text.chars().any(char::is_control);
        plain.then_some(()).ok_or(NotASearch)
    };
}

/// Where a page starts: at the first row in an order, or after the row the page before
/// it ended with, in that page's order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Start {
    First(Order),
    After(Cursor),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    pub key: SortKey,
    pub direction: Direction,
}

/// What a list sorts by first. Rows alike in it sort by when they were last active, then
/// by id, in the same direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SortKey {
    /// Its title's text, in any ASCII case, a session with none as one titled nothing.
    Title,
    Product,
    /// Where its root works, as the list names it: [`PlaceOrder`].
    Place,
    State,
    LastActive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Direction {
    Ascending,
    Descending,
}

/// The row a page ended with, where its order places it: the next page starts after it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub direction: Direction,
    pub at: Position,
}

/// Where a row stands in an order by its `key`'s key: by that, then by when it was last
/// active, then by its id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Position {
    pub key: Sorted,
    pub last: i64,
    pub id: SessionId,
}

/// A row's value of what an order sorts by first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sorted {
    /// Its title's text with each ASCII letter in lower case.
    Title(String),
    Product(HostName),
    Place(PlaceOrder),
    State(StateGroup),
    LastActive,
}

/// What a row sorts by in an order by place: what the list names where its root works
/// ([`Shelter`]), its host's name then its directory there, none as empty, each with every
/// letter in lower case by Unicode's mapping, an accent kept.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PlaceOrder {
    pub name: String,
    pub path: String,
}

impl PlaceOrder {
    pub fn of(site: &Site) -> Self {
        let Shelter { name, path } = Shelter::of(site);
        Self {
            name: name.to_lowercase(),
            path: path.unwrap_or_default().to_lowercase(),
        }
    }
}

/// The most rows a page holds: at least one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct PageRows(NonZeroU32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a page holds at least one row")]
pub struct NotAPage;

/// A page of the saved sessions: its rows, with a first page how many of the sessions
/// found are in each group, and where the next page starts, while any row is left.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListPage {
    pub rows: Vec<SessionRow>,
    /// Counted with the first page alone: a page after a cursor carries none.
    pub counts: Option<FilterCounts>,
    pub next: Option<Cursor>,
}

/// How many sessions the search, chat policy and workspace scope find in each group,
/// on each host and in the server's own places, before any row filters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterCounts {
    pub needs_you: u32,
    pub working: u32,
    pub stopped: u32,
    pub idle: u32,
    /// Each host any of them is rooted on, and how many are.
    pub hosts: BTreeMap<HostId, u32>,
    /// Those in the server's own places, rooted on no host.
    pub server: u32,
}

impl ListQuery {
    /// The first page of every session in `order`, of at most `rows` rows.
    pub fn first(order: Order, rows: PageRows) -> Self {
        Self {
            filter: Filter::default(),
            search: None,
            start: Start::First(order),
            rows,
            counting: Counting::Counted,
        }
    }

    /// It, its pages told no counts.
    pub fn uncounted(self) -> Self {
        Self {
            counting: Counting::Uncounted,
            ..self
        }
    }

    /// Whether the page it reads counts what its search finds: a counted first page.
    pub fn counts(&self) -> bool {
        matches!(self.start, Start::First(_)) && self.counting == Counting::Counted
    }

    /// Grow the first page an interrupted subscription asks for, up to every row.
    pub(crate) fn extend(&mut self, rows: PageRows) {
        self.rows = PageRows(self.rows.0.saturating_add(rows.0.get()));
    }

    /// It again, for a subscriber that held `held` of its rows to hold as many as before:
    /// a page at least.
    pub fn resumed(&self, held: usize) -> Self {
        let rows = u32::try_from(held)
            .unwrap_or(u32::MAX)
            .max(self.rows.into());
        Self {
            rows: PageRows::try_from(rows).expect("a page at least"),
            ..self.clone()
        }
    }

    /// The page it asks for of `rows`, every row the list holds, each with the opening of
    /// its first prompt where the search needs it; a first page with the counts of the
    /// rows its search finds.
    pub fn page(&self, rows: impl IntoIterator<Item = Found>) -> ListPage {
        let mut counts = self.counts().then(FilterCounts::default);
        let order = self.start.order();
        let found = rows.into_iter().filter_map(|found| {
            let Found {
                row,
                presentation,
                prompt,
            } = found;
            (self.includes(&row, presentation)
                && self
                    .search
                    .as_ref()
                    .is_none_or(|search| search.finds(&row, prompt.as_ref())))
            .then_some(row)
        });
        let mut shown: Vec<_> = found
            .inspect(|row| {
                if let Some(counts) = &mut counts {
                    counts.count(row, true);
                }
            })
            .filter(|row| self.filter.admits(row))
            .map(|row| (Position::of(order.key, &row), row))
            .filter(|(position, _)| self.start.precedes(position))
            .collect();
        shown.sort_unstable_by(|(one, _), (other, _)| order.direction.applied(one.cmp(other)));
        let rows = self.rows.get();
        let next = shown.get(rows).map(|_| Cursor {
            direction: order.direction,
            at: shown[rows - 1].0.clone(),
        });
        shown.truncate(rows);
        ListPage {
            rows: shown.into_iter().map(|(_, row)| row).collect(),
            counts,
            next,
        }
    }
}

impl ListQuery {
    /// Chat policy and workspace scope apply to both rows and counts, before
    /// searching the title and prompt or applying row-only filters.
    fn includes(&self, row: &SessionRow, presentation: Presentation) -> bool {
        let held = self
            .filter
            .chats
            .admits(presentation, StateGroup::of(&row.summary));
        held && self
            .filter
            .workspace
            .as_ref()
            .is_none_or(|scope| scope.admits(&row.site))
    }
}

impl Filter {
    fn admits(&self, row: &SessionRow) -> bool {
        let state = self.groups.holds(StateGroup::of(&row.summary));
        let session = self.session.is_none_or(|session| row.id == session);
        let rooted = |on: &OnHost| {
            row.site
                .workspace()
                .is_some_and(|(host, path)| on.admits(host, path))
        };
        state && session && self.host.as_ref().is_none_or(rooted)
    }
}

impl Chats {
    /// Whether it holds a session of a product presented as `presentation`, in `group`.
    pub fn admits(self, presentation: Presentation, group: StateGroup) -> bool {
        match (self, presentation) {
            (Self::Shown, _) | (Self::Hidden | Self::OnlyAsking, Presentation::Workbench) => true,
            (Self::Hidden, Presentation::Chat) | (Self::Only, Presentation::Workbench) => false,
            (Self::OnlyAsking, Presentation::Chat) => group == StateGroup::NeedsYou,
            (Self::Only, Presentation::Chat) => true,
        }
    }
}

impl StateGroup {
    pub fn of(summary: &SessionSummary) -> Self {
        let asking = summary.asking;
        match summary.turn {
            _ if asking.approvals > 0 || asking.questions > 0 => Self::NeedsYou,
            RootTurn::Working { .. } => Self::Working,
            RootTurn::Stopped(_) => Self::Stopped,
            RootTurn::Idle => Self::Idle,
        }
    }
}

impl Search {
    /// Whether `row`'s title or its first prompt holds it, the case of ASCII letters alone
    /// ignored, as SQLite's `lower` folds it.
    fn finds(&self, row: &SessionRow, prompt: Option<&FirstPrompt>) -> bool {
        let sought = self.as_str().to_ascii_lowercase();
        let holds = |text: &str| text.to_ascii_lowercase().contains(&sought);
        let title = row.summary.title.as_ref().map(|title| title.text.as_ref());
        let prompt = prompt.map(FirstPrompt::as_str);
        title.is_some_and(holds) || (prompt != title && prompt.is_some_and(holds))
    }
}

impl Start {
    /// The order its page is in.
    pub fn order(&self) -> Order {
        match self {
            Self::First(order) => *order,
            Self::After(Cursor { direction, at }) => Order {
                key: at.key.key(),
                direction: *direction,
            },
        }
    }

    /// Whether a row at `position` in its order is on its page or one after it.
    fn precedes(&self, position: &Position) -> bool {
        match self {
            Self::First(_) => true,
            Self::After(cursor) => cursor.precedes(position),
        }
    }
}

impl Cursor {
    fn precedes(&self, position: &Position) -> bool {
        self.direction.applied(position.cmp(&self.at)) == Ordering::Greater
    }
}

impl Order {
    /// The session last active first.
    pub const NEWEST: Self = Self {
        key: SortKey::LastActive,
        direction: Direction::Descending,
    };

    /// Sort held rows or a selection of references by the same keys as a page cursor.
    pub fn sort<T: Borrow<SessionRow>>(self, rows: &mut [T]) {
        let key = |row: &T| Position::of(self.key, row.borrow());
        match self.direction {
            Direction::Ascending => rows.sort_by_cached_key(key),
            Direction::Descending => rows.sort_by_cached_key(|row| Reverse(key(row))),
        }
    }
}

impl Direction {
    /// `ascending`, how two rows compare ascending, in this direction.
    pub fn applied(self, ascending: Ordering) -> Ordering {
        match self {
            Self::Ascending => ascending,
            Self::Descending => ascending.reverse(),
        }
    }
}

impl Position {
    /// Where `row` stands in an order by `key`.
    pub fn of(key: SortKey, row: &SessionRow) -> Self {
        let summary = &row.summary;
        let key = match key {
            SortKey::Title => {
                let title = summary.title.as_ref();
                Sorted::Title(
                    title.map_or_else(String::new, |title| title.text.to_ascii_lowercase()),
                )
            }
            SortKey::Product => Sorted::Product(row.product.clone()),
            SortKey::Place => Sorted::Place(PlaceOrder::of(&row.site)),
            SortKey::State => Sorted::State(StateGroup::of(summary)),
            SortKey::LastActive => Sorted::LastActive,
        };
        Self {
            key,
            last: summary.last_millis,
            id: row.id,
        }
    }
}

impl Sorted {
    fn key(&self) -> SortKey {
        match self {
            Self::Title(_) => SortKey::Title,
            Self::Product(_) => SortKey::Product,
            Self::Place(_) => SortKey::Place,
            Self::State(_) => SortKey::State,
            Self::LastActive => SortKey::LastActive,
        }
    }
}

/// Text sorts by its bytes, a place by its name's then its directory's, and a state in its
/// group's order, as SQL sorts the columns that hold them; values of two keys, which no
/// order compares, by their keys.
impl Ord for Sorted {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Title(one), Self::Title(other)) => one.cmp(other),
            (Self::Product(one), Self::Product(other)) => one.cmp(other),
            (Self::Place(one), Self::Place(other)) => one.cmp(other),
            (Self::State(one), Self::State(other)) => one.cmp(other),
            _ => self.key().cmp(&other.key()),
        }
    }
}

impl PartialOrd for Sorted {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PageRows {
    /// As many rows as there are.
    pub const EVERY: Self = Self(NonZeroU32::MAX);

    pub fn get(self) -> usize {
        self.0.get() as usize
    }
}

impl TryFrom<u32> for PageRows {
    type Error = NotAPage;

    fn try_from(rows: u32) -> Result<Self, NotAPage> {
        NonZeroU32::new(rows).map(Self).ok_or(NotAPage)
    }
}

impl From<PageRows> for u32 {
    fn from(rows: PageRows) -> Self {
        rows.0.get()
    }
}

impl FilterCounts {
    /// Count `row` in, or out where it no longer is.
    pub fn count(&mut self, row: &SessionRow, counted: bool) {
        let step = |count: &mut u32| match counted {
            true => *count += 1,
            false => *count = count.saturating_sub(1),
        };
        step(self.of(StateGroup::of(&row.summary)));
        match (row.site.host(), row.site.kind()) {
            (Some(host), _) => {
                let count = self.hosts.entry(host).or_default();
                step(count);
                if *count == 0 {
                    self.hosts.remove(&host);
                }
            }
            (None, PlaceKind::Scratch | PlaceKind::Own) if !row.site.uprooted() => {
                step(&mut self.server);
            }
            (None, _) => {}
        }
    }

    /// Every session counted.
    pub fn all(&self) -> u32 {
        self.needs_you + self.working + self.stopped + self.idle
    }

    /// Those on `host`.
    pub fn on(&self, host: HostId) -> u32 {
        self.hosts.get(&host).copied().unwrap_or(0)
    }

    pub fn of(&mut self, group: StateGroup) -> &mut u32 {
        match group {
            StateGroup::NeedsYou => &mut self.needs_you,
            StateGroup::Working => &mut self.working,
            StateGroup::Stopped => &mut self.stopped,
            StateGroup::Idle => &mut self.idle,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Asking, SessionTitle, TitleSource, TurnFailure};
    use crate::{ClientId, Held, MachineId, Site, Uprooted};
    use skyhook_base::path::TargetPath;

    /// A tie in every order. On build, /école and /École sort together (by id),
    /// after /zebra: neither ASCII folding nor dropping accents would do.
    pub(super) fn rows() -> Vec<Found> {
        let on = |machine, name: &str, workspace: &str| Site::Machine {
            machine: MachineId(machine),
            name: Some(name.to_owned()),
            workspace: TargetPath::new(workspace.to_owned()),
        };
        let terminal = Site::Client {
            client: ClientId(2),
            name: "kestrel".to_owned(),
            workspace: "/w".to_owned(),
        };
        let row = |id, title: Option<&str>, product: &str, site, last| Found {
            row: SessionRow {
                id: SessionId::from_bytes([id; 16]),
                product: product.parse().unwrap(),
                site,
                summary: SessionSummary {
                    title: title.map(|text| SessionTitle {
                        text: text.into(),
                        source: TitleSource::User,
                    }),
                    last_millis: last,
                    entries: 1,
                    mode: None,
                    turn: RootTurn::Idle,
                    asking: Asking::default(),
                    reply: None,
                },
                held: Held::Free,
            },
            presentation: Presentation::Workbench,
            prompt: None,
        };
        let mut rows = vec![
            row(1, Some("beta"), "skyhook", on(1, "build", "/école"), 10),
            row(2, Some("Alpha"), "tools", on(1, "Build", "/zebra"), 20),
            row(3, None, "skyhook", terminal, 20),
            row(4, Some("alpha"), "skyhook", Site::Scratch, 5),
            row(5, Some("gamma"), "tools", Site::Scratch, 10),
            row(7, Some("delta"), "skyhook", on(1, "build", "/École"), 10),
            row(8, Some("Epsilon"), "tools", on(3, "Arm", "/w"), 15),
        ];
        rows[0].prompt = Some(FirstPrompt::of("Fix the parser"));
        rows[1].row.summary.turn = RootTurn::Working { since: 1 };
        rows[2].row.summary.turn = RootTurn::Stopped(TurnFailure::Interrupted);
        rows[3].row.summary.turn = RootTurn::Working { since: 1 };
        rows[3].row.summary.asking.questions = 1;
        rows[3].presentation = Presentation::Chat;
        rows[4].presentation = Presentation::Chat;
        rows
    }

    fn ids(page: &ListPage) -> Vec<u8> {
        page.rows.iter().map(|row| row.id.to_bytes()[0]).collect()
    }

    #[test]
    fn every_page_size_walks_each_order_once() {
        let orders = [
            (SortKey::Title, [3, 4, 2, 1, 7, 8, 5]),
            (SortKey::Product, [4, 1, 7, 3, 5, 8, 2]),
            (SortKey::Place, [8, 2, 1, 7, 3, 4, 5]),
            (SortKey::State, [4, 2, 3, 1, 5, 7, 8]),
            (SortKey::LastActive, [4, 1, 5, 7, 8, 2, 3]),
        ];
        for (key, mut expected) in orders {
            for direction in [Direction::Ascending, Direction::Descending] {
                if direction == Direction::Descending {
                    expected.reverse();
                }
                for size in 1..=expected.len() as u32 {
                    let mut query =
                        ListQuery::first(Order { key, direction }, size.try_into().unwrap());
                    for chunk in expected.chunks(size as usize) {
                        let page = query.page(rows());
                        assert_eq!(ids(&page), chunk, "{query:?}");
                        assert_eq!(page.counts.is_some(), chunk[0] == expected[0]);
                        if chunk.last() == expected.last() {
                            assert_eq!(page.next, None);
                        } else {
                            query.start = Start::After(page.next.unwrap());
                        }
                    }
                }
            }
        }
    }

    /// Group, host (even a directory on it) and session narrow the rows alone.
    #[test]
    fn counts_follow_the_search_and_chats_across_row_filters() {
        let machine = HostId::Machine(MachineId(1));
        let mut query = ListQuery::first(Order::NEWEST, PageRows::EVERY);
        assert_eq!(query.clone().uncounted().page(rows()).counts, None);
        let mut changed = rows();
        changed[0].row.site = Site::Deleted(Uprooted::Machine);
        changed[4].row.summary.asking.approvals = 1;
        let counts = FilterCounts {
            needs_you: 2,
            working: 1,
            stopped: 1,
            idle: 3,
            hosts: [
                (machine, 2),
                (HostId::Machine(MachineId(3)), 1),
                (HostId::Client(ClientId(2)), 1),
            ]
            .into(),
            server: 2,
        };
        assert_eq!(query.page(changed).counts, Some(counts));
        for (chats, shown) in [
            (Chats::Shown, vec![3, 2, 8, 7, 5, 1, 4]),
            (Chats::Hidden, vec![3, 2, 8, 7, 1]),
            (Chats::OnlyAsking, vec![3, 2, 8, 7, 1, 4]),
            (Chats::Only, vec![5, 4]),
        ] {
            query.filter.chats = chats;
            let mut found = rows();
            found[4].row.summary.turn = RootTurn::Working { since: 1 };
            let page = query.page(found);
            assert_eq!(ids(&page), shown);
            assert_eq!(page.counts.unwrap().all() as usize, shown.len());
        }
        query.filter = Filter::default();
        query.search = Some("THE PARSER".parse().unwrap());
        assert_eq!(ids(&query.page(rows())), [1]);
        query.search = Some("ALP".parse().unwrap());
        let counts = FilterCounts {
            needs_you: 1,
            working: 1,
            hosts: [(machine, 1)].into(),
            server: 1,
            ..FilterCounts::default()
        };
        let workspace = |path: &str| OnHost::Workspace {
            machine: MachineId(1),
            workspace: TargetPath::new(path.to_owned()),
        };
        let check = |query: &ListQuery, expected: &[u8]| {
            let page = query.page(rows());
            assert_eq!(ids(&page), expected, "{query:?}");
            assert_eq!(page.counts.as_ref(), Some(&counts));
        };
        check(&query, &[2, 4]);
        query.filter.groups = Groups::only(StateGroup::Working);
        check(&query, &[2]);
        query.filter.groups = Groups::except(StateGroup::Working);
        check(&query, &[4]);
        query.filter.groups = Groups::ALL;
        query.filter.host = Some(OnHost::Host(machine));
        check(&query, &[2]);
        query.filter.host = Some(workspace("/zebra"));
        check(&query, &[2]);
        query.filter.host = Some(workspace("/elsewhere"));
        check(&query, &[]);
        query.filter.host = None;
        query.filter.session = Some(SessionId::from_bytes([4; 16]));
        check(&query, &[4]);
    }

    #[test]
    fn a_workspace_narrows_counts_and_rows() {
        let mut query = ListQuery::first(Order::NEWEST, PageRows::EVERY);
        let mut found = rows();
        // Neither case folding nor another host's directory of the same name counts.
        for (index, id) in [(0, 1), (2, 3)] {
            query.filter.workspace = Some(WorkspaceScope::of(&found[index].row.site));
            let page = query.page(found.clone());
            assert_eq!(ids(&page), [id]);
            assert_eq!(page.counts.unwrap().all(), 1);
        }
        found[0].row.site = Site::Deleted(Uprooted::Machine);
        found[1].row.site = Site::Own;
        query.filter.workspace = Some(WorkspaceScope::Other);
        query.filter.chats = Chats::Hidden;
        query.filter.groups = Groups::only(StateGroup::Idle);
        let page = query.page(found);
        assert_eq!(ids(&page), [1]);
        assert_eq!(
            page.counts.unwrap(),
            FilterCounts {
                idle: 1,
                working: 1,
                server: 1,
                ..FilterCounts::default()
            }
        );
    }

    /// A list asked for again holds as many rows as it held, a page at least, and is
    /// otherwise the same query.
    #[test]
    fn a_resumed_list_asks_for_the_rows_it_held() {
        let query = ListQuery {
            search: Some("alp".parse().unwrap()),
            ..ListQuery::first(Order::NEWEST, PageRows::try_from(50).unwrap())
        };
        let rows = |held| query.resumed(held).rows.get();
        assert_eq!([rows(3), rows(120)], [50, 120]);
        assert_eq!(query.resumed(120).search, query.search);
    }

    /// A search holds text and no control character, a page at least one row, and a set
    /// of groups at least one group and no other.
    #[test]
    fn a_search_and_a_page_are_refused_beyond_their_bounds() {
        for refused in ["", "  \t", "a\0b", "a\nb"] {
            assert!(refused.parse::<Search>().is_err(), "{refused:?}");
        }
        assert_eq!(PageRows::try_from(0), Err(NotAPage));
        let decoded = serde_json::from_value::<PageRows>(serde_json::json!(0));
        assert!(decoded.is_err());
        for refused in [0, 1 << StateGroup::ALL.len()] {
            assert_eq!(Groups::try_from(refused), Err(NotGroups));
        }
    }
}
