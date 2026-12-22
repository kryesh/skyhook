//! A list kept current: what a subscription to one is sent after its first page, the rule
//! the host serving it keeps it by, and what its subscriber holds of it.
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::{
    Cursor, FilterCounts, ListPage, ListQuery, Order, PageRows, Position, Start, StateGroup,
};
use crate::identity::SessionId;
use crate::product::Presentation;
use crate::session::{Asking, FirstPrompt, TurnKind};
use crate::{SessionRow, Site};
use serde::{Deserialize, Serialize};

/// A session's row as its host tells a change of it, with the opening of its first
/// prompt, which a search finds it by and no row shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Told {
    pub row: SessionRow,
    pub prompt: Option<Arc<FirstPrompt>>,
}

/// A change of one session's row as the host that keeps the rows tells it: listed now and
/// not before, listed before and now otherwise, or no longer listed.
#[derive(Clone, Debug)]
pub enum RowChange {
    Entered(Told),
    Changed { was: Box<Told>, now: Told },
    Left(Told),
}

impl RowChange {
    /// What changed from `was` to `now`, each where the session was or is listed at all:
    /// nothing where they are alike.
    pub fn between(was: Option<Told>, now: Option<Told>) -> Option<Self> {
        Some(match (was, now) {
            (None, None) => return None,
            (Some(was), Some(now)) if was == now => return None,
            (None, Some(now)) => Self::Entered(now),
            (Some(was), None) => Self::Left(was),
            (Some(was), Some(now)) => Self::Changed {
                was: Box::new(was),
                now,
            },
        })
    }

    /// A change of turn state or outstanding requests within a connection's listing,
    /// independent of any page it holds. A row entering the listing has no prior state.
    pub fn activity(
        &self,
        presents: impl Fn(&SessionRow) -> Option<Presentation>,
    ) -> Option<SessionActivity> {
        let Self::Changed { was, now } = self else {
            return None;
        };
        let before = &was.row.summary;
        let after = &now.row.summary;
        if before.turn.kind() == after.turn.kind() && before.asking == after.asking {
            return None;
        }
        presents(&was.row)?;
        presents(&now.row)?;
        Some(SessionActivity {
            row: now.row.clone(),
            previous_turn: before.turn.kind(),
            previous_asking: before.asking,
        })
    }

    fn sides(&self) -> (Option<&Told>, Option<&Told>) {
        match self {
            Self::Entered(now) => (None, Some(now)),
            Self::Changed { was, now } => (Some(&**was), Some(now)),
            Self::Left(was) => (Some(was), None),
        }
    }
}

/// A live transition, including just enough of the previous row to recognize the
/// change without fetching or keeping a session list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionActivity {
    pub row: SessionRow,
    pub previous_turn: TurnKind,
    pub previous_asking: Asking,
}

/// What a subscription to a list is sent after its first page, in order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ListPush {
    Changed(ListDelta),
    /// The rows after the last it held, which it holds too from now on. The page is read
    /// as the list stands when it is, which may be ahead of the changes still to be pushed
    /// before it: it may hold a row the subscriber holds, which takes that row's place,
    /// and the changes pushed after it bring every row to where it stands.
    Extended(ListPage),
    /// It fell behind what changed: what it holds is this first page again, as the list
    /// is now, which answers every extension asked before it.
    Lagged(ListPage),
}

/// What changed of the rows a subscriber holds, and of its counts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListDelta {
    /// Each row that came among those it holds or changed there, as it is now, and each
    /// session that left them, in the order they did.
    pub rows: Vec<RowDelta>,
    /// Its counts, where they changed: only a subscription whose first page counted.
    pub counts: Option<FilterCounts>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RowDelta {
    /// In its place by the list's order, the session's row before it, if any, gone.
    Upsert(Box<SessionRow>),
    Removed(SessionId),
}

/// What the host serving a subscription to a list keeps of it, never a row: its query,
/// where the rows its subscriber holds end, and its counts as last sent. The subscriber
/// holds every row the query shows from where it starts up to that end, wherever the
/// rows go: a row that moves past it leaves what it holds, and one that moves before it
/// comes among them, as an extension then moves the end on.
pub struct Window {
    /// The first page with every extension requested, even those still waiting to be read.
    query: ListQuery,
    /// Where its last row stands in its order; none once it holds every row after its
    /// start.
    end: Option<Cursor>,
    counts: Option<FilterCounts>,
}

impl Window {
    /// The window of a subscription to `query`, whose first page is `page`.
    pub fn of(query: ListQuery, page: &ListPage) -> Self {
        Self {
            end: page.next.clone(),
            counts: page.counts.clone(),
            query,
        }
    }

    /// What it is read afresh by, once it fell behind: its first page, as many rows as
    /// its subscriber asked for.
    pub fn resumed(&self) -> ListQuery {
        self.query.clone()
    }

    /// A replacement answers even the extensions it overtakes.
    pub fn request(&mut self, rows: PageRows) {
        self.query.extend(rows);
    }

    /// The next page, if any, read from the end reached by the previous answer.
    pub fn extension(&self, rows: PageRows) -> Option<ListQuery> {
        Some(ListQuery {
            start: Start::After(self.end.clone()?),
            rows,
            ..self.query.clone()
        })
    }

    /// Only an answered extension advances the cursor.
    pub fn extended(&mut self, page: &ListPage) {
        self.end = page.next.clone();
    }

    /// What `changes`, in order, change of what its subscriber holds and counts, where a
    /// row is of a session its host lists in the way `presents` says it presents it: none
    /// where they change nothing of it.
    pub fn changed(
        &mut self,
        changes: &[RowChange],
        presents: impl Fn(&SessionRow) -> Option<Presentation>,
    ) -> Option<ListDelta> {
        // Most updates leave the row in the same state group and place. Only copy
        // the account's host counts once something could have changed them.
        fn tally(told: &Told) -> (StateGroup, &Site) {
            (StateGroup::of(&told.row.summary), &told.row.site)
        }
        let mut counted = None;
        let mut rows = Vec::new();
        for change in changes {
            let query = &self.query;
            let included = |told: &&Told| {
                presents(&told.row)
                    .is_some_and(|presentation| query.includes(&told.row, presentation))
            };
            let (was, now) = change.sides();
            let (mut was, mut now) = (was.filter(included), now.filter(included));
            if let Some(search) = &query.search {
                let found = |told: &&Told| search.finds(&told.row, told.prompt.as_deref());
                // A change of activity or requests leaves the searchable text alone.
                if let (Some(before), Some(after)) = (was, now)
                    && before.prompt == after.prompt
                    && before.row.summary.title == after.row.summary.title
                {
                    if !found(&before) {
                        continue;
                    }
                } else {
                    was = was.filter(found);
                    now = now.filter(found);
                }
            }
            if let Some(counts) = &mut self.counts
                && was.map(tally) != now.map(tally)
            {
                counted.get_or_insert_with(|| counts.clone());
                if let Some(was) = was {
                    counts.count(&was.row, false);
                }
                if let Some(now) = now {
                    counts.count(&now.row, true);
                }
            }
            let held = |told: &&Told| self.holds(&told.row);
            match (was.filter(held), now.filter(held)) {
                (_, Some(now)) => rows.push(RowDelta::Upsert(Box::new(now.row.clone()))),
                (Some(was), None) => rows.push(RowDelta::Removed(was.row.id)),
                (None, None) => {}
            }
        }
        let counts = if counted.is_some() && self.counts != counted {
            self.counts.clone()
        } else {
            None
        };
        (!rows.is_empty() || counts.is_some()).then_some(ListDelta { rows, counts })
    }

    /// Whether its subscriber holds `row`, which its query finds: as its filter admits it
    /// and its order places it.
    fn holds(&self, row: &SessionRow) -> bool {
        let order = self.query.start.order();
        let position = Position::of(order.key, row);
        let before_end = self.end.as_ref().is_none_or(|end| !end.precedes(&position));
        self.query.filter.admits(row) && self.query.start.precedes(&position) && before_end
    }
}

/// How a push changed a list's rows, for indexes over their positions. Counts can
/// change independently. A replacement shifts just the intervening rows by one.
pub enum ListEdit {
    Unchanged,
    Replaced {
        from: usize,
        to: usize,
        was: Box<SessionRow>,
    },
    Reset,
}

/// What a subscriber holds of a list: its rows in their order, its counts, and whether
/// any row is left after them, kept as its subscription's pushes say.
#[derive(Clone, Debug)]
pub struct SessionList {
    order: Order,
    rows: Vec<SessionRow>,
    counts: Option<FilterCounts>,
    more: bool,
}

impl SessionList {
    /// The list a subscription to `query` holds, whose first page is `page`.
    pub fn of(query: &ListQuery, page: ListPage) -> Self {
        Self {
            order: query.start.order(),
            more: page.next.is_some(),
            rows: page.rows,
            counts: page.counts,
        }
    }

    pub fn rows(&self) -> &[SessionRow] {
        &self.rows
    }

    pub fn counts(&self) -> Option<&FilterCounts> {
        self.counts.as_ref()
    }

    /// Whether an extension may hold more rows.
    pub fn more(&self) -> bool {
        self.more
    }

    pub fn apply(&mut self, push: ListPush) -> ListEdit {
        match push {
            ListPush::Changed(ListDelta { rows, counts }) => {
                if counts.is_some() {
                    self.counts = counts;
                }
                self.change(rows)
            }
            ListPush::Extended(page) => {
                // Every new position follows the window's end, but a session may have
                // moved across it since the host last told us of that row.
                let ids: HashSet<_> = page.rows.iter().map(|row| row.id).collect();
                self.rows.retain(|row| !ids.contains(&row.id));
                self.rows.extend(page.rows);
                self.more = page.next.is_some();
                ListEdit::Reset
            }
            ListPush::Lagged(page) => {
                self.more = page.next.is_some();
                self.rows = page.rows;
                self.counts = page.counts;
                ListEdit::Reset
            }
        }
    }

    /// Take only the first `limit` rows. If a held row leaves that prefix, one we
    /// discarded may take its place: return none and keep the last complete page.
    pub(crate) fn apply_newest(&mut self, limit: PageRows, push: ListPush) -> Option<ListEdit> {
        if self.more
            && let ListPush::Changed(delta) = &push
            && delta.rows.iter().any(|row| self.leaves(row))
        {
            return None;
        }
        let edit = self.apply(push);
        if self.rows.len() > limit.get() {
            self.rows.truncate(limit.get());
            self.more = true;
            return Some(ListEdit::Reset);
        }
        Some(edit)
    }

    fn leaves(&self, change: &RowDelta) -> bool {
        let id = match change {
            RowDelta::Removed(id) => *id,
            // A row can move past our last but still be inside the host's wider window.
            RowDelta::Upsert(row) if self.rows.last().is_some_and(self.before(row)) => row.id,
            RowDelta::Upsert(_) => return false,
        };
        self.rows.iter().any(|row| row.id == id)
    }

    fn change(&mut self, rows: Vec<RowDelta>) -> ListEdit {
        let mut changes = rows.into_iter().map(|delta| match delta {
            RowDelta::Upsert(row) => (row.id, Some(row)),
            RowDelta::Removed(id) => (id, None),
        });
        if changes.len() <= 1 {
            let Some((id, row)) = changes.next() else {
                return ListEdit::Unchanged;
            };
            let at = self.rows.iter().position(|held| held.id == id);
            match (at, row) {
                (Some(from), Some(mut row)) => {
                    std::mem::swap(&mut self.rows[from], &mut row);
                    let to = self.reposition(from);
                    return ListEdit::Replaced { from, to, was: row };
                }
                (Some(at), None) => {
                    self.rows.remove(at);
                }
                (None, Some(row)) => {
                    let at = self.rows.partition_point(self.before(&row));
                    self.rows.insert(at, *row);
                }
                (None, None) => return ListEdit::Unchanged,
            }
            return ListEdit::Reset;
        }

        // A change to a host can touch every session on it. Take the last change to
        // each row, walking the held rows once rather than shifting them per change.
        let mut changes: HashMap<_, _> = changes.collect();
        let key = |row: &SessionRow| Position::of(self.order.key, row);
        let mut moved = false;
        self.rows.retain_mut(|held| match changes.remove(&held.id) {
            None => true,
            Some(None) => false,
            Some(Some(row)) => {
                moved = moved || key(held) != key(&row);
                *held = *row;
                true
            }
        });
        let kept = self.rows.len();
        self.rows
            .extend(changes.into_values().flatten().map(|row| *row));
        if moved || self.rows.len() > kept {
            self.order.sort(&mut self.rows);
        }
        ListEdit::Reset
    }

    /// Only the row at `at` can be out of order. Usually the active session is
    /// already first, and even when it moves only the rows it crosses need to shift.
    fn reposition(&mut self, at: usize) -> usize {
        let before = self.before(&self.rows[at]);
        if at > 0 && !before(&self.rows[at - 1]) {
            let to = self.rows[..at].partition_point(before);
            self.rows[to..=at].rotate_right(1);
            to
        } else if self.rows.get(at + 1).is_some_and(&before) {
            let to = at + self.rows[at + 1..].partition_point(before);
            self.rows[at..=to].rotate_left(1);
            to
        } else {
            at
        }
    }

    /// Which held rows precede `row` in the list's order.
    fn before(&self, row: &SessionRow) -> impl Fn(&SessionRow) -> bool {
        let Order { key, direction } = self.order;
        let position = Position::of(key, row);
        move |held| direction.applied(Position::of(key, held).cmp(&position)) == Ordering::Less
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::rows;
    use super::super::{Chats, Direction, Filter, Found, Groups, OnHost, SortKey};
    use super::*;
    use crate::{HostId, MachineId, WorkspaceScope};

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Mode {
        Newest,
        Range,
        /// Both edits arrive in one push, possibly to the same session.
        Batch,
        /// Each extension reads ahead of a change not yet delivered.
        Ahead,
    }

    fn presents(row: &SessionRow) -> Option<Presentation> {
        match row.id.to_bytes()[0] {
            9 => None,
            4 | 5 => Some(Presentation::Chat),
            _ => Some(Presentation::Workbench),
        }
    }

    #[test]
    fn activity_only_compares_rows_in_the_connections_listing() {
        let mut row = rows().remove(0).row;
        let was = Told {
            row: row.clone(),
            prompt: None,
        };
        row.summary.asking.questions += 1;
        let now = Told { row, prompt: None };
        let change = RowChange::between(Some(was), Some(now)).unwrap();
        for visible_questions in [0, 1] {
            let visible = |row: &SessionRow| {
                (row.summary.asking.questions == visible_questions)
                    .then_some(Presentation::Workbench)
            };
            assert!(change.activity(visible).is_none());
        }
    }

    /// Compare each push to a fresh read. Only the test's own reads advance its
    /// cursor, and only its requests grow the extent to read on lag.
    fn compare(
        query: &ListQuery,
        mut truth: Vec<Found>,
        page: ListPage,
        mode: Mode,
        edits: [&(u8, Option<Found>); 2],
    ) {
        let mut end = page.next.clone();
        let mut asked = u32::from(query.rows);
        let mut window = Window::of(query.clone(), &page);
        let mut list = SessionList::of(query, page);
        let one = PageRows::try_from(1).unwrap();
        let mut changes = Vec::new();
        for (i, (id, now)) in edits.into_iter().enumerate() {
            let was = truth
                .iter()
                .position(|found| found.row.id.to_bytes()[0] == *id);
            let was = was.map(|i| truth.remove(i));
            let told = |found: &Found| Told {
                row: found.row.clone(),
                prompt: found.prompt.clone().map(Arc::new),
            };
            changes.extend(RowChange::between(
                was.as_ref().map(told),
                now.as_ref().map(told),
            ));
            if *id != 9 {
                truth.extend(now.clone());
            }

            if mode == Mode::Batch && i == 0 {
                continue;
            }
            if mode == Mode::Ahead {
                window.request(one);
                asked += 1;
                let next = end.clone().map(|cursor| ListQuery {
                    start: Start::After(cursor),
                    rows: one,
                    ..query.clone()
                });
                assert_eq!(window.extension(one), next);
                if let Some(next) = next {
                    let page = next.page(truth.clone());
                    end = page.next.clone();
                    window.extended(&page);
                    list.apply(ListPush::Extended(page));
                }
            }
            if let Some(delta) = window.changed(&changes, presents) {
                let push = ListPush::Changed(delta);
                if mode != Mode::Newest {
                    list.apply(push);
                } else if list.apply_newest(query.rows, push).is_none() {
                    let page = query.page(truth.clone());
                    window = Window::of(query.clone(), &page);
                    assert!(
                        list.apply_newest(query.rows, ListPush::Lagged(page))
                            .is_some()
                    );
                }
            }

            changes.clear();
            let mut fresh = query.clone();
            if mode != Mode::Newest {
                fresh.rows = PageRows::EVERY;
                assert_eq!(list.more(), end.is_some());
            }
            let mut expected = fresh.page(truth.clone());
            if mode == Mode::Newest {
                assert!(expected.next.is_none() || list.more());
            } else if let Some(cursor) = &end {
                let order = query.start.order();
                expected.rows.retain(|row| {
                    let at = Position::of(order.key, row);
                    match order.direction {
                        Direction::Ascending => at <= cursor.at,
                        Direction::Descending => at >= cursor.at,
                    }
                });
            }
            assert_eq!(list.rows(), expected.rows, "{mode:?} {query:?} {edits:?}");
            assert_eq!(list.counts(), expected.counts.as_ref());
        }
        if mode != Mode::Newest {
            // A single replacement also answers two requests still in flight.
            window.request(one);
            window.request(query.rows);
            asked += 1 + u32::from(query.rows);
        }
        let resumed = ListQuery {
            rows: asked.try_into().unwrap(),
            ..query.clone()
        };
        assert_eq!(window.resumed(), resumed);
    }

    #[test]
    fn pushed_lists_match_fresh_reads_across_pairs_of_edits() {
        let two = PageRows::try_from(2).unwrap();
        let newest = ListQuery::first(Order::NEWEST, two);
        let samples = rows();
        let mut queries = vec![
            newest.clone().uncounted(),
            ListQuery {
                filter: Filter {
                    workspace: Some(WorkspaceScope::of(&samples[1].row.site)),
                    ..Filter::default()
                },
                ..newest.clone()
            },
            ListQuery {
                search: Some("alp".parse().unwrap()),
                ..newest.clone()
            },
            ListQuery {
                start: Start::After(newest.page(samples.clone()).next.unwrap()),
                ..newest.clone()
            },
            ListQuery {
                filter: Filter {
                    groups: Groups::only(StateGroup::Working),
                    chats: Chats::Hidden,
                    host: Some(OnHost::Host(HostId::Machine(MachineId(1)))),
                    ..Filter::default()
                },
                search: Some("a".parse().unwrap()),
                ..newest
            },
        ];
        for key in [
            SortKey::Title,
            SortKey::Product,
            SortKey::Place,
            SortKey::State,
            SortKey::LastActive,
        ] {
            for direction in [Direction::Ascending, Direction::Descending] {
                queries.push(ListQuery::first(Order { key, direction }, two));
            }
        }
        let set = |id, sample: usize, last| {
            let mut found = samples[sample].clone();
            found.row.id = SessionId::from_bytes([id; 16]);
            found.row.summary.last_millis = last;
            (id, Some(found))
        };
        // Session 6 can displace the second row, then leave or move behind it.
        // Session 9 is outside the host's scope, even for counts.
        let edits = [
            set(6, 1, 40),
            (6, None),
            set(6, 1, 1),
            set(3, 0, 1),
            (3, None),
            set(2, 2, 30),
            set(1, 1, 50),
            set(4, 4, 35),
            (4, None),
            set(9, 1, 60),
        ];
        for query in &queries {
            let page = query.page(samples.clone());
            for mode in [Mode::Newest, Mode::Range, Mode::Ahead, Mode::Batch] {
                for first in &edits {
                    for second in &edits {
                        compare(query, samples.clone(), page.clone(), mode, [first, second]);
                    }
                }
            }
        }
    }
}
