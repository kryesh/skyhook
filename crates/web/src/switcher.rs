//! A switcher's highlight follows the choice, not its position or searchable text.

pub struct Entry<K> {
    key: K,
    search: String,
    pub current: bool,
}

impl<K> Entry<K> {
    pub fn new(key: K, search: &str, current: bool) -> Self {
        Self {
            key,
            search: search.to_lowercase(),
            current,
        }
    }
}

pub struct Cursor<K> {
    rows: Vec<Entry<K>>,
    key: Option<K>,
    query: String,
}

impl<K> Default for Cursor<K> {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            key: None,
            query: String::new(),
        }
    }
}

impl<K: Clone + Eq> Cursor<K> {
    pub fn key(&self, index: usize) -> K {
        self.rows[index].key.clone()
    }

    pub fn highlight(&mut self, index: usize) {
        self.key = Some(self.key(index));
    }

    /// Live changes keep the highlighted key while it still matches.
    pub fn replace(&mut self, rows: Vec<Entry<K>>) -> (Vec<usize>, Option<usize>) {
        self.rows = rows;
        self.resolve()
    }

    /// A new search starts at its first match; clearing returns to the current choice.
    pub fn search(&mut self, query: &str) -> (Vec<usize>, Option<usize>) {
        let query = query.trim().to_lowercase();
        if self.query != query {
            self.key = None;
            self.query = query;
        }
        self.resolve()
    }

    fn resolve(&mut self) -> (Vec<usize>, Option<usize>) {
        let mut matches = Vec::with_capacity(self.rows.len());
        let mut current = None;
        let mut active = None;
        for (index, row) in self.rows.iter().enumerate() {
            if row.search.contains(&self.query) {
                matches.push(index);
                if row.current && self.query.is_empty() {
                    current = Some(index);
                }
                if Some(&row.key) == self.key.as_ref() {
                    active = Some(index);
                }
            }
        }
        let selected = active.or(current).or_else(|| matches.first().copied());
        if active.is_none() {
            self.key = selected.map(|index| self.key(index));
        }
        (matches, selected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlight_survives_live_changes_but_not_removal_or_a_new_search() {
        let row = |key, search: &str| Entry::new(key, search, key == 2);
        let mut cursor = Cursor::default();
        let initial = vec![row(1, "first"), row(2, "second")];
        assert_eq!(cursor.replace(initial).1, Some(1));
        cursor.highlight(0);
        let inserted = vec![row(3, "first"), row(2, "second"), row(1, "First renamed")];
        let (_, selected) = cursor.replace(inserted);
        assert_eq!(selected.map(|index| cursor.key(index)), Some(1));
        assert_eq!(cursor.search(" First "), (vec![0, 2], Some(0)));
        cursor.highlight(2);
        let moved = vec![row(3, "first"), row(1, "First renamed"), row(2, "second")];
        assert_eq!(cursor.replace(moved), (vec![0, 1], Some(1)));
        let removed = vec![row(2, "second"), row(3, "first")];
        assert_eq!(cursor.replace(removed), (vec![1], Some(1)));
        let restored = vec![row(1, "first"), row(2, "second"), row(3, "first")];
        assert_eq!(cursor.replace(restored).1, Some(2));
        assert_eq!(cursor.search("absent"), (vec![], None));
        assert_eq!(cursor.search(" ").1, Some(1));
        cursor.highlight(2);
        let removed = vec![row(4, "fourth"), row(2, "second")];
        assert_eq!(cursor.replace(removed).1, Some(1));
    }
}
