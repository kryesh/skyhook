//! A row's cells read by the types they hold, one after another in the statement's order.
//! Text and bytes are read where the row holds them, so a spelling is parsed without a copy.

use libsql::{Value, ValueRef};
use skyhook_base::enums::NamedEnum;
pub use skyhook_macros::Selected;

use super::{DbResult, Row, corrupt, parse_enum};

/// The cells of a row from one of them on.
pub struct Cells<'a> {
    row: &'a Row,
    at: i32,
}

/// A stored value of another type than the one read.
fn unfit<T>() -> super::DbError {
    let name = std::any::type_name::<T>();
    let name = name.rsplit("::").next().unwrap_or(name);
    corrupt(format!("a stored value is no {name}"))
}

impl<'a> Cells<'a> {
    pub fn of(row: &'a Row) -> Self {
        Self::from(row, 0)
    }

    /// The cells of `row` from column `at` on.
    pub fn from(row: &'a Row, at: i32) -> Self {
        Self { row, at }
    }

    /// Pass over the next `cells`.
    pub fn skip(&mut self, cells: i32) {
        self.at += cells;
    }

    /// Whether the next cell is NULL. It stays to be read.
    pub fn null(&self) -> bool {
        self.row.null(self.at)
    }

    /// The next cell, as what its column stores.
    fn next(&mut self) -> (i32, ValueRef<'a>) {
        self.at += 1;
        (self.at - 1, self.row.cell(self.at - 1))
    }

    pub fn integer(&mut self) -> DbResult<i64> {
        match self.next() {
            (_, ValueRef::Integer(value)) => Ok(value),
            (at, _) => Err(corrupt(format!("column {at} holds no integer"))),
        }
    }

    /// The next cell's text, up to its first NUL.
    pub fn text(&mut self) -> DbResult<&'a str> {
        match self.next() {
            (_, ValueRef::Text(text)) => {
                std::str::from_utf8(text).map_err(|_| corrupt("a stored text is not UTF-8"))
            }
            (at, _) => Err(corrupt(format!("column {at} holds no text"))),
        }
    }

    pub fn bytes(&mut self) -> DbResult<&'a [u8]> {
        match self.next() {
            (_, ValueRef::Blob(bytes)) => Ok(bytes),
            (at, _) => Err(corrupt(format!("column {at} holds no blob"))),
        }
    }

    pub fn value(&mut self) -> DbResult<Value> {
        self.at += 1;
        Ok(self.row.get_value(self.at - 1)?)
    }

    pub fn read<S: Selected>(&mut self) -> DbResult<S> {
        S::select(self)
    }
}

/// What a row holds from some cell on: one cell's value, several as a tuple, or a struct
/// of such by [`derive@Selected`].
pub trait Selected: Sized {
    fn select(cells: &mut Cells<'_>) -> DbResult<Self>;
}

/// A type one cell is read as. A NULL cell is read only as an `Option` of one.
pub trait Cell: Sized {
    fn take(cells: &mut Cells<'_>) -> DbResult<Self>;
}

impl<C: Cell> Selected for C {
    fn select(cells: &mut Cells<'_>) -> DbResult<Self> {
        C::take(cells)
    }
}

impl<C: Cell> Selected for Option<C> {
    fn select(cells: &mut Cells<'_>) -> DbResult<Self> {
        match cells.null() {
            true => {
                cells.skip(1);
                Ok(None)
            }
            false => C::take(cells).map(Some),
        }
    }
}

impl Selected for () {
    fn select(_: &mut Cells<'_>) -> DbResult<Self> {
        Ok(())
    }
}

macro_rules! tuples {
    ($($($part:ident)+;)+) => {$(
        impl<$($part: Selected),+> Selected for ($($part,)+) {
            fn select(cells: &mut Cells<'_>) -> DbResult<Self> {
                Ok(($($part::select(cells)?,)+))
            }
        }
    )+};
}

tuples! { A B; A B C; A B C D; A B C D E; A B C D E F; A B C D E F G; A B C D E F G H; }

impl Cell for i64 {
    fn take(cells: &mut Cells<'_>) -> DbResult<Self> {
        cells.integer()
    }
}

// As for Row::get, these integer reads keep the low bits. A column with a
// range check of its own reads i64 and checks before narrowing.
macro_rules! integers {
    ($($type:ty),+) => {$(
        impl Cell for $type {
            fn take(cells: &mut Cells<'_>) -> DbResult<Self> {
                Ok(cells.integer()? as $type)
            }
        }
    )+};
}

integers!(i32, u64, u32);

impl Cell for u16 {
    fn take(cells: &mut Cells<'_>) -> DbResult<Self> {
        Self::try_from(cells.integer()?).map_err(|_| unfit::<Self>())
    }
}

impl Cell for usize {
    fn take(cells: &mut Cells<'_>) -> DbResult<Self> {
        Self::try_from(cells.integer()?).map_err(|_| unfit::<Self>())
    }
}

impl Cell for bool {
    fn take(cells: &mut Cells<'_>) -> DbResult<Self> {
        match cells.integer()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(unfit::<Self>()),
        }
    }
}

impl Cell for String {
    fn take(cells: &mut Cells<'_>) -> DbResult<Self> {
        cells.text().map(str::to_owned)
    }
}

impl Cell for Vec<u8> {
    fn take(cells: &mut Cells<'_>) -> DbResult<Self> {
        cells.bytes().map(<[u8]>::to_vec)
    }
}

impl<const N: usize> Cell for [u8; N] {
    fn take(cells: &mut Cells<'_>) -> DbResult<Self> {
        cells.bytes()?.try_into().map_err(|_| unfit::<Self>())
    }
}

/// The next cell as one of `T`'s spellings, for [`spelled!`](super::spelled).
pub fn spelling<T: NamedEnum>(cells: &mut Cells<'_>) -> DbResult<T> {
    parse_enum(cells.text()?)
}

/// Named enums read by their spelling: `spelled!(EntryKind, TitleSource);`.
#[macro_export]
macro_rules! spelled {
    ($($type:ty),+ $(,)?) => {$(
        impl $crate::db::Cell for $type {
            fn take(cells: &mut $crate::db::Cells<'_>) -> $crate::db::DbResult<Self> {
                $crate::db::spelling(cells)
            }
        }
    )+};
}
pub use spelled;

#[cfg(test)]
mod tests {
    use crate::db::{Cells, Db, DbResult, OpenMode, Selected};

    #[test]
    fn stored_integer_bits_survive_narrowing_and_sign_changes() -> DbResult<()> {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::connect(&dir.path().join("test.db"), OpenMode::Create)?;
        let row = db.select_one::<(u32, i32, u64)>("SELECT 4294967296, 4294967295, -1", vec![])?;
        assert_eq!(row, Some((0, -1, u64::MAX)));
        Ok(())
    }

    #[test]
    fn a_selection_consumes_its_fields_in_order() -> DbResult<()> {
        #[derive(Selected)]
        struct Item {
            name: String,
            #[select(default)]
            children: Vec<String>,
            #[select(with = span)]
            length: i64,
        }
        fn span(cells: &mut Cells<'_>) -> DbResult<i64> {
            let (start, end): (i64, i64) = cells.read()?;
            Ok(end - start)
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Db::connect(&dir.path().join("test.db"), OpenMode::Create)?;
        let (item, parent) = db
            .select_one::<(Item, Option<i64>)>("SELECT 'one', 2, 5, NULL", vec![])?
            .unwrap();
        assert_eq!(item.name, "one");
        assert!(item.children.is_empty());
        assert_eq!(item.length, 3);
        assert_eq!(parent, None);
        Ok(())
    }
}
