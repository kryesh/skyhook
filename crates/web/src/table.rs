//! Which columns fit a table and how to order its rows by typed keys.

pub use skyhook_display::Direction;
use std::cmp::Ordering;

/// Visible column indices and their minimum width, including gaps. A column of
/// priority zero stays even if the table must scroll. Higher priorities give
/// way first, rightmost first among equals.
pub fn fit_columns(
    columns: impl ExactSizeIterator<Item = (u32, u32)>,
    gap: u32,
    room: Option<u32>,
) -> (Vec<usize>, u32) {
    let mut shown: Vec<_> = (0..columns.len()).collect();
    let mut width = gap * (columns.len() as u32).saturating_sub(1);
    let mut optional = Vec::new();
    for (index, (px, priority)) in columns.enumerate() {
        width += px;
        if priority > 0 {
            optional.push((priority, index, px));
        }
    }
    if let Some(room) = room.filter(|room| *room < width) {
        optional.sort_unstable();
        for (_, index, px) in optional.into_iter().rev() {
            shown.retain(|&i| i != index);
            width -= px;
            if !shown.is_empty() {
                width -= gap;
            }
            if width <= room {
                break;
            }
        }
    }
    (shown, width)
}

/// What a row sorts by in one column.
#[derive(Clone, Debug, PartialEq)]
pub enum SortKey {
    /// Words, compared as a person reads them: case aside, numbers within by their value.
    Text(String),
    Number(f64),
    /// A place in the column's own order of its values.
    Rank(u32),
}

/// The rows' places in order of `keys`, one per row, `direction` the way the column runs.
/// Rows without a key go last whichever way it runs; rows that compare equal keep their
/// order.
#[must_use]
pub fn order(keys: &[Option<SortKey>], direction: Direction) -> Vec<usize> {
    let mut places: Vec<usize> = (0..keys.len()).collect();
    places.sort_by(|&a, &b| match (&keys[a], &keys[b]) {
        (Some(x), Some(y)) => {
            let ordering = compare(x, y);
            match direction {
                Direction::Ascending => ordering,
                Direction::Descending => ordering.reverse(),
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    });
    places
}

fn compare(x: &SortKey, y: &SortKey) -> Ordering {
    match (x, y) {
        (SortKey::Text(x), SortKey::Text(y)) => natural(x, y),
        (SortKey::Number(x), SortKey::Number(y)) => x.total_cmp(y),
        (SortKey::Rank(x), SortKey::Rank(y)) => x.cmp(y),
        // One column's keys are of one kind; any other pair keeps its order.
        _ => Ordering::Equal,
    }
}

/// Words as a person orders them: case aside, and each run of digits by its value.
fn natural(x: &str, y: &str) -> Ordering {
    let (mut x, mut y) = (x.chars().peekable(), y.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(a), Some(b)) if a.is_ascii_digit() && b.is_ascii_digit() => {
                let run = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| {
                    let mut digits = String::new();
                    while let Some(c) = chars.peek().copied().filter(char::is_ascii_digit) {
                        digits.push(c);
                        chars.next();
                    }
                    digits
                };
                let (a, b) = (run(&mut x), run(&mut y));
                let (a, b) = (a.trim_start_matches('0'), b.trim_start_matches('0'));
                let ordering = a.len().cmp(&b.len()).then_with(|| a.cmp(b));
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
            (Some(a), Some(b)) => {
                let ordering = a.to_lowercase().cmp(b.to_lowercase());
                if ordering != Ordering::Equal {
                    return ordering;
                }
                x.next();
                y.next();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_give_way_by_priority_and_keep_their_order() {
        let columns = [(40, 1), (20, 2), (60, 0), (10, 1)];
        let fit = |room| fit_columns(columns.into_iter(), 5, Some(room));
        assert_eq!(fit(145), (vec![0, 1, 2, 3], 145));
        assert_eq!(fit(144), (vec![0, 2, 3], 120));
        assert_eq!(fit(105), (vec![0, 2], 105));
        assert_eq!(fit(40), (vec![2], 60));
    }

    #[test]
    fn rows_order_by_their_keys_with_keyless_rows_last_either_way() {
        let text = |t: &str| Some(SortKey::Text(t.to_owned()));
        let keys = [
            text("build-10"),
            None,
            text("Build-2"),
            text("alpha"),
            text("build-2"),
        ];
        assert_eq!(order(&keys, Direction::Ascending), [3, 2, 4, 0, 1]);
        assert_eq!(order(&keys, Direction::Descending), [0, 2, 4, 3, 1]);
        let numbers = [
            Some(SortKey::Number(0.5)),
            Some(SortKey::Number(-1.0)),
            None,
        ];
        assert_eq!(order(&numbers, Direction::Descending), [0, 1, 2]);
    }
}
