//! What the panes beside a session's conversation say of it: each agent's standing and
//! usage, a job's and a request's row, a workspace's files and how they differ, and how a
//! product's page is laid out. Times of day are told by the page that shows them, which
//! knows the reader's zone.
use indexmap::IndexMap;
use indexmap::map::Entry;

pub mod agents;
pub mod changes;
pub mod files;
pub mod jobs;
pub mod product;
pub mod requests;

/// `n` of what `one` names, said with `many` past one: `1 child`, `2 children`.
pub fn counted(n: u64, one: &str, many: &str) -> String {
    match n {
        1 => format!("1 {one}"),
        n => format!("{n} {many}"),
    }
}

/// A list its source pages in the order it was asked for, as far as it has been read: its
/// rows are never ordered here. A row the session moves is taken where it stands, and stays
/// there until the list is read again. A row new to the session, newer than every row it had
/// as the list was read, leads where the list reads newest first from its start, the one
/// order its place is known in; in any other order its place is the source's to say, so the
/// list is read again as far as it was read.
pub struct Listed<T: Keyed> {
    rows: IndexMap<T::Key, T>,
    /// Where the source stopped, independent of rows moved or already held.
    pub next: Option<T::Cursor>,
    newest_first: bool,
    /// The newest row the session had as the list was read, or has placed since: a row no
    /// newer is one of the source's, held or past what was read.
    frontier: Option<T::Key>,
}

/// What a listed row is known by, a newer row's key above an older's.
pub trait Keyed {
    type Key: Ord + Copy + std::hash::Hash;
    type Cursor: Clone + 'static;
    fn key(&self) -> Self::Key;
}

/// What a row the session moved does to a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moved {
    /// It changes nothing held.
    Unchanged,
    /// It took its place among the rows held.
    Taken,
    /// Its place is the source's to say: the list is to be read again.
    Unplaced,
}

/// One page in flight. A fresh read will replace even the rows already shown; a
/// continuation will keep them, so it need only remember changes to unseen rows.
pub struct Reading<T: Keyed> {
    first: Option<Listed<T>>,
    changes: IndexMap<T::Key, T>,
}

impl<T: Keyed + PartialEq + Clone> Reading<T> {
    pub fn first(newest_first: bool, frontier: Option<T::Key>) -> Self {
        Self {
            first: Some(Listed {
                rows: IndexMap::new(),
                next: None,
                newest_first,
                frontier,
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

    /// Keep what is shown live too. Replacing a key in the queue keeps its original
    /// arrival order: a later change to a new row must not move it past a newer one.
    pub fn moved(&mut self, held: Option<&mut Listed<T>>, row: T) -> Moved {
        let key = row.key();
        let Some(held) = held.filter(|list| list.rows.contains_key(&key) || list.leads(key)) else {
            self.changes.insert(key, row);
            return Moved::Unchanged;
        };
        if self.first.is_some() {
            self.changes.insert(key, row.clone());
        }
        held.moved(row)
    }

    /// Install the source order and cursor before taking the most recent change per
    /// key. Only a new row still unplaced calls for another read, once for the batch.
    pub fn answered(
        self,
        held: &mut Option<Listed<T>>,
        rows: Vec<T>,
        next: Option<T::Cursor>,
    ) -> bool {
        let list = if let Some(mut first) = self.first {
            first.rows = rows.into_iter().map(|row| (row.key(), row)).collect();
            first.frontier = first.rows.keys().copied().chain(first.frontier).max();
            held.insert(first)
        } else {
            // A continuation says nothing about new rows ahead of its cursor.
            // It must neither advance the frontier nor overwrite live rows.
            let list = held.as_mut().expect("a continuation extends a list");
            for row in rows {
                list.rows.entry(row.key()).or_insert(row);
            }
            list
        };
        list.next = next;
        let mut again = false;
        for row in self.changes.into_values() {
            again |= list.moved(row) == Moved::Unplaced;
        }
        again
    }
}

impl<T: Keyed> Listed<T> {
    pub fn rows(&self) -> impl ExactSizeIterator<Item = &T> {
        self.rows.values()
    }

    pub fn get(&self, key: T::Key) -> Option<&T> {
        self.rows.get(&key)
    }

    /// Whether its order reads newest first from its start.
    pub fn newest_first(&self) -> bool {
        self.newest_first
    }

    fn leads(&self, key: T::Key) -> bool {
        self.newest_first && self.frontier < Some(key)
    }

    /// Take a live row in place, advancing the frontier even when only the source
    /// knows where to put it.
    pub fn moved(&mut self, row: T) -> Moved
    where
        T: PartialEq,
    {
        let key = row.key();
        match self.rows.entry(key) {
            Entry::Occupied(held) if held.get() == &row => Moved::Unchanged,
            Entry::Occupied(mut held) => {
                held.insert(row);
                Moved::Taken
            }
            Entry::Vacant(_) if self.frontier >= Some(key) => Moved::Unchanged,
            Entry::Vacant(place) => {
                self.frontier = Some(key);
                if self.newest_first {
                    place.shift_insert(0, row);
                    Moved::Taken
                } else {
                    Moved::Unplaced
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Keyed for (u32, &'static str) {
        type Key = u32;
        type Cursor = &'static str;

        fn key(&self) -> u32 {
            self.0
        }
    }

    /// For every prefix of both the page and the changes, compare first reads,
    /// replacements and overlapping continuations with the last value for each key
    /// in source order. The continuation may return only a row we already have.
    #[test]
    fn pages_with_live_changes_show_the_latest_rows_in_source_order() {
        let updates = [
            (1, "a"),
            (5, "new"),
            (2, "b"),
            (6, "later"),
            (5, "done"),
            (3, "c"),
            (2, "ended"),
        ];
        for (newest, keys) in [
            (true, [4_u32, 3, 2, 1]),
            (false, [2, 4, 1, 3]),
            (false, [2, 4, 5, 1]), // the read itself may have seen a new key
        ] {
            let source = keys.map(|key| (key, "read"));
            for (prior, start) in [(0, 0), (2, 0), (2, 1)] {
                for end in prior..=keys.len() {
                    for n in 0..=updates.len() {
                        let first = || Reading::first(newest, Some(4));
                        let mut held = None;
                        if prior != 0 {
                            first().answered(&mut held, source[..prior].to_vec(), Some("old"));
                        }
                        let mut page = if start == 0 { first() } else { Reading::more() };
                        let changes = &updates[..n];
                        for &row in changes {
                            assert_ne!(page.moved(held.as_mut(), row), Moved::Unplaced);
                        }
                        let next = (end < keys.len()).then_some("next");
                        let again = page.answered(&mut held, source[start..end].to_vec(), next);
                        let mut list = held.unwrap();
                        let latest = |key| changes.iter().rev().find(|row| row.0 == key).copied();
                        let mut expected: Vec<_> = [6, 5]
                            .into_iter()
                            .filter(|_| newest)
                            .filter_map(latest)
                            .collect();
                        for &row in &source[..end] {
                            expected.push(latest(row.0).unwrap_or(row));
                        }
                        assert_eq!(list.rows().copied().collect::<Vec<_>>(), expected);
                        assert_eq!(list.next, next);
                        let missing = changes
                            .iter()
                            .any(|row| row.0 > 4 && !keys[..end].contains(&row.0));
                        assert_eq!(again, !newest && missing);
                        if let Some(&row) = changes.last() {
                            assert_eq!(list.moved(row), Moved::Unchanged);
                        }
                    }
                }
            }
        }
    }
}
