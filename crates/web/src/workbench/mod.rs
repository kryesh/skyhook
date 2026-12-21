//! What the panes beside a session's conversation say of it: each agent's standing and
//! usage, a job's and a request's row, a workspace's files and how they differ, and how a
//! product's page is laid out. Times of day are told by the page that shows them, which
//! knows the reader's zone.
use indexmap::IndexMap;
use skyhook_display::{Direction, SortedRow};

pub mod agents;
pub mod changes;
pub mod files;
pub mod jobs;
pub mod product;
pub mod requests;

/// What the agent pane shows of the agent watched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentTab {
    Conversation,
    Requests,
    Jobs,
}

/// A view of the session beside the agent pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum View {
    Agents,
    Files,
    Changes,
    Product(usize),
}

impl View {
    pub fn all(products: usize) -> Vec<Self> {
        [Self::Agents, Self::Files, Self::Changes]
            .into_iter()
            .chain((0..products).map(Self::Product))
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pane {
    Agent(AgentTab),
    Session(View),
}

impl Pane {
    pub fn side(self) -> Side {
        match self {
            Self::Agent(_) => Side::Left,
            Self::Session(_) => Side::Right,
        }
    }

    /// The shortcuts follow the strips from left to right. In one strip, Agents
    /// comes immediately after Conversation.
    pub fn order(views: &[View], split: bool) -> Vec<Self> {
        let mut order = vec![Self::Agent(AgentTab::Conversation)];
        if !split {
            order.push(Self::Session(View::Agents));
        }
        order.extend([Self::Agent(AgentTab::Requests), Self::Agent(AgentTab::Jobs)]);
        order.extend(
            views
                .iter()
                .copied()
                .filter(|view| split || *view != View::Agents)
                .map(Self::Session),
        );
        order
    }
}

/// Cycle through the workbench's tabs or its agents in display order, wrapping at either end.
pub fn adjacent<T>(items: &[T], current: impl Fn(&T) -> bool, forward: bool) -> Option<&T> {
    let at = items.iter().position(current)?;
    let next = if forward {
        at + 1
    } else {
        at + items.len() - 1
    };
    items.get(next % items.len())
}

/// `n` of what `one` names, said with `many` past one: `1 child`, `2 children`.
pub fn counted(n: u64, one: &str, many: &str) -> String {
    match n {
        1 => format!("1 {one}"),
        n => format!("{n} {many}"),
    }
}

/// A sorted prefix through the source's last boundary, independent of the
/// current position (or continued presence) of the row it came from.
pub struct Listed<T: SortedRow> {
    rows: IndexMap<T::Key, T>,
    pub next: Option<T::Cursor>,
    column: T::Column,
    direction: Direction,
}

/// A page sees at least the records observed before it was asked for. Keep the
/// last change to each row during the read, even a change outside the old prefix.
pub struct Reading<T: SortedRow> {
    first: Option<Listed<T>>,
    changes: IndexMap<T::Key, T>,
}

impl<T: SortedRow> Reading<T> {
    pub fn first(column: T::Column, direction: Direction) -> Self {
        Self {
            first: Some(Listed {
                rows: IndexMap::new(),
                next: None,
                column,
                direction,
            }),
            ..Self::more()
        }
    }

    pub fn more() -> Self {
        Self {
            first: None,
            changes: IndexMap::new(),
        }
    }

    pub fn moved(&mut self, held: Option<&mut Listed<T>>, row: T) -> bool {
        let changed = held.is_some_and(|held| held.moved(row.clone()));
        self.changes.insert(row.key(), row);
        changed
    }

    pub fn answered(self, held: &mut Option<Listed<T>>, rows: Vec<T>, next: Option<T::Cursor>) {
        let list = match self.first {
            Some(first) => held.insert(first),
            None => held.as_mut().expect("a continuation extends a list"),
        };
        list.next = next;
        // Number never changes. Other columns may have moved between reading
        // the index and collecting the rows, even on the same page.
        if list.column == T::NUMBER {
            list.rows
                .extend(rows.into_iter().map(|row| (row.key(), row)));
        } else {
            for row in rows {
                list.moved(row);
            }
        }
        for row in self.changes.into_values() {
            list.moved(row);
        }
    }
}

impl<T: SortedRow> Listed<T> {
    pub fn rows(&self) -> impl ExactSizeIterator<Item = &T> {
        self.rows.values()
    }

    pub fn get(&self, key: T::Key) -> Option<&T> {
        self.rows.get(&key)
    }

    /// A change can cross the boundary either way, including a previously
    /// unseen row moving into the prefix. Never move the boundary with it.
    pub fn moved(&mut self, row: T) -> bool {
        let key = row.key();
        let position = row.position(self.column);
        if self
            .next
            .as_ref()
            .is_some_and(|end| T::compare(&position, end, self.direction).is_gt())
        {
            return self.rows.shift_remove(&key).is_some();
        }
        let compare = |held: &T| T::compare(&held.position(self.column), &position, self.direction);
        let mut from = None;
        if let Some((index, _, held)) = self.rows.get_full_mut(&key) {
            if *held == row {
                return false;
            }
            if self.column == T::NUMBER || compare(held).is_eq() {
                *held = row;
                return true;
            }
            from = Some(index);
        }
        let mut at = self.rows.partition_point(|_, held| compare(held).is_lt());
        // shift_insert removes the old row before inserting at the new index.
        if from.is_some_and(|old| old < at) {
            at -= 1;
        }
        self.rows.shift_insert(at, key, row);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycling_follows_the_strip_in_both_directions() {
        use AgentTab::{Conversation, Jobs, Requests};
        use Pane::{Agent, Session};
        use View::{Agents, Files, Product};
        let views = View::all(2);
        for split in [false, true] {
            let tabs = Pane::order(&views, split);
            let from = |key, forward| adjacent(&tabs, |tab| *tab == key, forward).copied();
            assert_eq!(from(Agent(Conversation), false), Some(Session(Product(1))));
            assert_eq!(from(Session(Product(1)), true), Some(Agent(Conversation)));
            assert_eq!(from(Session(Product(0)), true), Some(Session(Product(1))));
            let (before, after) = if split {
                (Agent(Jobs), Session(Files))
            } else {
                (Agent(Conversation), Agent(Requests))
            };
            assert_eq!(from(Session(Agents), false), Some(before));
            assert_eq!(from(Session(Agents), true), Some(after));
        }
    }

    /// A row crossing the end in either direction during a continuation must
    /// appear exactly once when the next boundary catches up. A page may still
    /// contain its old position or omit the row altogether.
    #[test]
    fn live_rows_cross_both_the_old_and_incoming_page_boundaries() {
        use crate::conversation::tests::request;
        use skyhook_display::{
            RequestColumn,
            session::{RecordSeq, RequestPhase, RequestRow},
        };
        let column = RequestColumn::Output;
        let row = |id, tokens| {
            let mut record = request(RequestPhase::Requested);
            record.usage.output_tokens = Some(tokens);
            (RecordSeq::new(id).request(), record)
        };
        let shown = |held: &Option<Listed<RequestRow>>| {
            held.as_ref()
                .unwrap()
                .rows()
                .map(|r| r.0.get())
                .collect::<Vec<_>>()
        };
        for direction in [Direction::Ascending, Direction::Descending] {
            let at = |id, n| {
                row(
                    id,
                    if direction == Direction::Ascending {
                        n
                    } else {
                        100 - n
                    },
                )
            };
            let first = || Reading::first(column, direction);
            let mut held = None;
            // An entire page can move out of range while loading. Scrolling
            // must still be able to continue from its original boundary.
            let mut page = first();
            page.moved(None, at(1, 35));
            let end = at(1, 10).position(column);
            page.answered(&mut held, vec![at(1, 10)], Some(end.clone()));
            assert!(shown(&held).is_empty());
            assert_eq!(held.as_ref().unwrap().next, Some(end));
            for _ in 0..2 {
                let mut page = first();
                page.moved(held.as_mut(), at(5, 5));
                page.moved(held.as_mut(), at(6, 70));
                page.moved(held.as_mut(), at(5, 15));
                let end = at(2, 20).position(column);
                page.answered(&mut held, vec![at(1, 10), at(2, 20)], Some(end));
                assert_eq!(shown(&held), [1, 5, 2]);
            }
            let mut next = Reading::more();
            next.moved(held.as_mut(), at(2, 60));
            next.moved(held.as_mut(), at(3, 5));
            next.moved(held.as_mut(), at(1, 35));
            next.moved(held.as_mut(), at(7, 25));
            assert_eq!(shown(&held), [3, 5]);
            let end = at(4, 40).position(column);
            next.answered(&mut held, vec![at(3, 30), at(4, 40)], Some(end.clone()));
            assert_eq!(shown(&held), [3, 5, 7, 1, 4]);
            let list = held.as_mut().unwrap();
            list.moved(at(4, 6));
            list.moved(at(3, 36));
            assert_eq!(list.next, Some(end));
            assert_eq!(shown(&held), [4, 5, 7, 1, 3]);
            Reading::more().answered(&mut held, vec![at(2, 60), at(6, 70)], None);
            assert_eq!(shown(&held), [4, 5, 7, 1, 3, 2, 6]);
        }
    }

    #[test]
    fn newest_first_keeps_live_rows_through_overlapping_pages() {
        use crate::conversation::tests::job;
        use skyhook_display::JobColumn;
        let column = JobColumn::Number;
        let mut held = None;
        let mut first = Reading::first(column, Direction::Descending);
        let row = |id| job(id, 1, "call");
        first.moved(None, row(5));
        first.moved(None, row(6));
        let changed = job(5, 1, "changed");
        first.moved(None, changed.clone());
        first.answered(
            &mut held,
            vec![row(5), row(4)],
            Some(row(4).position(column)),
        );
        let mut next = Reading::more();
        next.moved(held.as_mut(), row(7));
        next.moved(held.as_mut(), row(2));
        next.answered(
            &mut held,
            vec![row(3), row(2)],
            Some(row(2).position(column)),
        );
        let list = held.unwrap();
        assert_eq!(
            list.rows().map(|row| row.id.get()).collect::<Vec<_>>(),
            [7, 6, 5, 4, 3, 2]
        );
        assert_eq!(list.get(changed.id), Some(&changed));
    }
}
