//! A structured page an extension view supplies. The host lays it out with its own theme,
//! width, reflow, disclosure and scrolling; a product only describes what it shows.
use crate::Direction;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub blocks: Vec<Block>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Block {
    /// `label value` pairs on one line, wrapping between pairs.
    Facts(Vec<Fact>),
    /// Stages in order, joined left to right, wrapping between stages.
    Pipeline(Vec<Stage>),
    /// Boxed panels side by side as the width allows, stacking when it does not.
    Panels(Vec<Panel>),
    /// A collapsible table of records, each of which opens to its detail.
    Section(Section),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fact {
    pub label: String,
    pub value: FactValue,
}

/// What a fact says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FactValue {
    Cell(Cell),
    /// A moment, which the host shows on its own clock with how long ago it was, painting
    /// that part as its clock moves: the page stays the same as time passes.
    Since(Moment),
}

impl From<Cell> for FactValue {
    fn from(cell: Cell) -> Self {
        Self::Cell(cell)
    }
}

/// A moment, in epoch milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Moment(pub i64);

impl Moment {
    /// As a page tells it at `now` on `zone`'s wall clock: its time of day, then how long
    /// ago, `14:02 (5m ago)`.
    pub fn told<Tz: chrono::TimeZone>(self, now: i64, zone: &Tz) -> String
    where
        Tz::Offset: std::fmt::Display,
    {
        format!("{} {}", self.clock(zone), self.ago(now))
    }

    /// Its time of day on `zone`'s wall clock, as [`Moment::told`] starts: `14:02`.
    pub fn clock<Tz: chrono::TimeZone>(self, zone: &Tz) -> String
    where
        Tz::Offset: std::fmt::Display,
    {
        let at = chrono::DateTime::from_timestamp_millis(self.0).unwrap_or_default();
        at.with_timezone(zone).format("%H:%M").to_string()
    }

    /// How long before `now` it was, as [`Moment::told`] ends: `(5m ago)`.
    pub fn ago(self, now: i64) -> String {
        format!("({})", crate::words::ago(now, self.0))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage {
    pub label: String,
    pub value: String,
    pub state: StageState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StageState {
    Done,
    /// Work of it is running.
    Active,
    /// Work of it is queued and none is running.
    Waiting,
    /// Not reached yet.
    Pending,
    /// Work remains, but none is running or queued.
    Incomplete,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Panel {
    pub title: String,
    /// The whole its rows are shares of, shown beside its title; none where they are not.
    pub total: Option<u64>,
    /// Headers of the value columns, right-aligned over them; empty for none.
    pub columns: Vec<String>,
    pub rows: Vec<PanelRow>,
}

impl Panel {
    /// Whether the panel has a column for bars.
    pub fn metered(&self) -> bool {
        self.rows.iter().any(|row| row.meter.is_some())
    }

    /// Enough value columns for both the headers and the widest row.
    pub fn value_columns(&self) -> usize {
        self.rows
            .iter()
            .map(|row| row.values.len())
            .fold(self.columns.len(), usize::max)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelRow {
    pub label: String,
    /// How many levels it sits below the panel's top: a row one level deeper than the
    /// nearest shallower row above it is a part of that row.
    pub depth: u8,
    pub values: Vec<Cell>,
    pub meter: Option<Meter>,
}

/// A bar filled to `value` of `total`: the share a row is of the whole it is part of.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meter {
    pub value: u64,
    pub total: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Section {
    pub key: SectionKey,
    pub title: String,
    pub summary: Option<Cell>,
    /// Records the section holds; `records` are the first of them while it is open.
    pub total: u64,
    pub columns: Vec<Column>,
    pub records: Vec<Record>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    pub title: String,
    /// Columns that do not fit are dropped, the highest priority number first; the last
    /// column takes what width remains.
    pub priority: u8,
    pub align: Align,
    /// How the product orders its records by this column, which [`Toggle::Sort`] asks
    /// for; none where it does not.
    pub sort: Option<SortKind>,
}

/// What a sortable column's values are, which says what each [`Direction`] of it means:
/// ascending is A to Z, smallest first, or oldest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortKind {
    Text,
    Number,
    Time,
}

/// Which side of its column a cell keeps to; numbers keep to the right.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Align {
    #[default]
    Left,
    Right,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub key: RecordKey,
    pub cells: Vec<Cell>,
    /// Supplied only while the record is open.
    pub detail: Option<RecordDetail>,
}

/// An open record's detail, as far as the viewer has extended its continued entries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordDetail {
    pub lines: Vec<Detail>,
    /// Its continued entries go on past those shown; each "more" shows
    /// [`Disclosed::PAGE`] more.
    pub more: bool,
}

impl From<Vec<Detail>> for RecordDetail {
    fn from(lines: Vec<Detail>) -> Self {
        Self { lines, more: false }
    }
}

/// One labelled line of a record's detail; a line without a label continues the one above.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Detail {
    pub label: Option<String>,
    pub cells: Vec<Cell>,
}

impl Detail {
    /// The rows the line is drawn as, each of pieces of text in the tone and weight of the
    /// cell they are from: its cells a space apart, each line break in a cell starting a row.
    pub fn rows(&self) -> Vec<Vec<(&Cell, &str)>> {
        let mut rows = vec![Vec::new()];
        for (at, cell) in self.cells.iter().enumerate() {
            if at > 0 {
                rows.last_mut().expect("a row").push((cell, " "));
            }
            for (part, text) in cell.text.split('\n').enumerate() {
                if part > 0 {
                    rows.push(Vec::new());
                }
                rows.last_mut().expect("a row").push((cell, text));
            }
        }
        rows
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cell {
    pub text: String,
    pub tone: Tone,
    pub weight: Weight,
}

impl Cell {
    pub fn new(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone,
            weight: Weight::Regular,
        }
    }

    /// The same cell, drawn strong.
    #[must_use]
    pub fn strong(self) -> Self {
        Self {
            weight: Weight::Strong,
            ..self
        }
    }
}

impl<T: Into<String>> From<T> for Cell {
    fn from(text: T) -> Self {
        Self::new(text, Tone::Normal)
    }
}

/// What a cell means; the host picks its colour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tone {
    #[default]
    Normal,
    Muted,
    Accent,
    Success,
    Warning,
    /// Between a warning and an error.
    Caution,
    Error,
}

/// How heavily a cell is drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Weight {
    #[default]
    Regular,
    Strong,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SectionKey(pub Cow<'static, str>);

impl SectionKey {
    pub const fn new(key: &'static str) -> Self {
        Self(Cow::Borrowed(key))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RecordKey(pub String);

/// What the viewer has opened, which the host keeps and passes to every refresh so the
/// product reads only what is shown. A record is opened within its open section, so closing
/// the section closes it and a closed section holds none.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Disclosed(Disclosure);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
enum Disclosure {
    Shown(BTreeMap<SectionKey, Opened>),
    /// Every section open with every record it holds, for a page shown once and whole.
    Whole,
    /// The page's first section open, once the page says which that is: until then,
    /// nothing open.
    First,
}

impl Default for Disclosure {
    fn default() -> Self {
        Self::Shown(BTreeMap::new())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct Opened {
    limit: usize,
    /// Each open record with how many continued entries its detail shows.
    records: BTreeMap<RecordKey, usize>,
    /// The column its records are ordered by, and which way; none for the product's own
    /// order.
    sort: Option<(usize, Direction)>,
}

impl Disclosed {
    /// Records an opened section shows at first, and each "more" adds.
    pub const PAGE: usize = 50;

    /// Every section open with every record it holds, for a page shown once and whole.
    pub fn whole() -> Self {
        Self(Disclosure::Whole)
    }

    /// The page's first section open, as a page is first shown: what it opens is settled
    /// by the page read with it ([`settled`](Self::settled)).
    pub fn first() -> Self {
        Self(Disclosure::First)
    }

    /// What this opens of `page`, read with it: the first section `page` holds, for one that
    /// opens the first, and else what it opened.
    #[must_use]
    pub fn settled(self, page: &Page) -> Self {
        if self.0 != Disclosure::First {
            return self;
        }
        let first = page.blocks.iter().find_map(|block| match block {
            Block::Section(section) => Some(section.key.clone()),
            _ => None,
        });
        let mut settled = Self::default();
        if let Some(first) = first {
            settled.apply(&Toggle::Section(first));
        }
        settled
    }

    /// Whether both show the same records, order and detail for this section.
    pub fn same_section(&self, other: &Self, section: &SectionKey) -> bool {
        match (&self.0, &other.0) {
            (Disclosure::Shown(a), Disclosure::Shown(b)) => a.get(section) == b.get(section),
            (Disclosure::First, Disclosure::Shown(shown))
            | (Disclosure::Shown(shown), Disclosure::First) => !shown.contains_key(section),
            _ => self == other,
        }
    }

    /// How many records to supply for an open section.
    pub fn limit(&self, section: &SectionKey) -> Option<usize> {
        match &self.0 {
            Disclosure::Shown(sections) => sections.get(section).map(|opened| opened.limit),
            Disclosure::Whole => Some(usize::MAX),
            Disclosure::First => None,
        }
    }

    /// The column of an open section its records are ordered by, and which way; none for
    /// the product's own order.
    pub fn sort(&self, section: &SectionKey) -> Option<(usize, Direction)> {
        match &self.0 {
            Disclosure::Shown(sections) => sections.get(section)?.sort,
            Disclosure::Whole | Disclosure::First => None,
        }
    }

    /// How many continued entries an open record's detail shows; none while it is closed.
    pub fn detail(&self, section: &SectionKey, record: &RecordKey) -> Option<usize> {
        match &self.0 {
            Disclosure::Shown(sections) => sections.get(section)?.records.get(record).copied(),
            Disclosure::Whole | Disclosure::First => None,
        }
    }

    /// Open or close what `toggle` names; a record, "more" or sort of a closed section is
    /// nothing, and a whole page opens nothing more. A section sorted by a column is sorted
    /// by it ascending, then the other way at each toggle of it.
    pub fn apply(&mut self, toggle: &Toggle) {
        if self.0 == Disclosure::First {
            self.0 = Disclosure::default();
        }
        let Disclosure::Shown(sections) = &mut self.0 else {
            return;
        };
        match toggle {
            Toggle::Section(section) => {
                if sections.remove(section).is_none() {
                    let opened = Opened {
                        limit: Self::PAGE,
                        records: BTreeMap::new(),
                        sort: None,
                    };
                    sections.insert(section.clone(), opened);
                }
            }
            Toggle::Record(section, record) => {
                if let Some(opened) = sections.get_mut(section)
                    && opened.records.remove(record).is_none()
                {
                    opened.records.insert(record.clone(), Self::PAGE);
                }
            }
            Toggle::More(section) => {
                if let Some(opened) = sections.get_mut(section) {
                    opened.limit = opened.limit.saturating_add(Self::PAGE);
                }
            }
            Toggle::MoreDetail(section, record) => {
                if let Some(shown) =
                    (sections.get_mut(section)).and_then(|opened| opened.records.get_mut(record))
                {
                    *shown = shown.saturating_add(Self::PAGE);
                }
            }
            Toggle::Sort(section, column) => {
                if let Some(opened) = sections.get_mut(section) {
                    opened.sort = Some(match opened.sort {
                        Some((sorted, Direction::Ascending)) if sorted == *column => {
                            (*column, Direction::Descending)
                        }
                        _ => (*column, Direction::Ascending),
                    });
                }
            }
        }
    }
}

/// Something on a page the viewer can open, close or extend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Toggle {
    Section(SectionKey),
    Record(SectionKey, RecordKey),
    More(SectionKey),
    /// More of an open record's continued detail entries.
    MoreDetail(SectionKey, RecordKey),
    /// Order an open section's records by its column of this index.
    Sort(SectionKey, usize),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A moment tells its time of day on the zone's clock, then how long ago it was.
    #[test]
    fn a_moment_tells_its_time_of_day_then_how_long_ago() {
        let zone = chrono::FixedOffset::east_opt(10 * 3600).unwrap();
        let at = chrono::DateTime::parse_from_rfc3339("2026-09-29T14:02:31+10:00").unwrap();
        let at = at.timestamp_millis();
        let now = at + 5 * 60_000;
        assert_eq!(Moment(at).told(now, &zone), "14:02 (5m ago)");
    }

    /// A detail line's cells are a space apart, and a line break in a cell starts a row.
    #[test]
    fn a_detail_line_spaces_its_cells_and_breaks_at_newlines() {
        let line = Detail {
            label: None,
            cells: vec![
                Cell::from("active"),
                Cell::new("in scope\nsince", Tone::Muted),
            ],
        };
        let rows: Vec<Vec<_>> = (line.rows().into_iter())
            .map(|row| {
                row.into_iter()
                    .map(|(cell, text)| (cell.tone, text))
                    .collect()
            })
            .collect();
        assert_eq!(
            rows,
            [
                vec![
                    (Tone::Normal, "active"),
                    (Tone::Muted, " "),
                    (Tone::Muted, "in scope")
                ],
                vec![(Tone::Muted, "since")],
            ]
        );
    }

    /// A record opens only within its open section, and closing the section closes it; its
    /// detail's continued entries extend apart from the section's records.
    #[test]
    fn records_open_only_within_an_open_section() {
        const ITEMS: SectionKey = SectionKey::new("items");
        let key = RecordKey("1".to_owned());
        let record = Toggle::Record(ITEMS, key.clone());
        let mut open = Disclosed::default();
        open.apply(&record);
        assert_eq!(open, Disclosed::default());
        open.apply(&Toggle::Section(ITEMS));
        open.apply(&record);
        assert_eq!(open.detail(&ITEMS, &key), Some(Disclosed::PAGE));
        open.apply(&Toggle::MoreDetail(ITEMS, key.clone()));
        assert_eq!(open.detail(&ITEMS, &key), Some(2 * Disclosed::PAGE));
        assert_eq!(open.limit(&ITEMS), Some(Disclosed::PAGE));
        open.apply(&Toggle::Section(ITEMS));
        open.apply(&Toggle::Section(ITEMS));
        assert_eq!(open.detail(&ITEMS, &key), None);
    }

    /// A disclosure of the first section opens the first section a page read with it holds,
    /// and nothing of a page that holds none; any other disclosure is as it was.
    #[test]
    fn a_first_disclosure_settles_on_the_pages_first_section() {
        let section = |key: &'static str| {
            Block::Section(Section {
                key: SectionKey::new(key),
                title: key.to_owned(),
                summary: None,
                total: 0,
                columns: Vec::new(),
                records: Vec::new(),
            })
        };
        let page = Page {
            blocks: vec![Block::Facts(Vec::new()), section("items"), section("more")],
        };
        let first = Disclosed::first();
        assert_eq!(first.limit(&SectionKey::new("items")), None);
        let settled = first.clone().settled(&page);
        assert_eq!(
            settled.limit(&SectionKey::new("items")),
            Some(Disclosed::PAGE)
        );
        assert_eq!(settled.limit(&SectionKey::new("more")), None);
        assert_eq!(first.settled(&Page::default()), Disclosed::default());
        assert_eq!(settled.clone().settled(&page), settled);
    }

    /// A sort of a closed section is nothing; an open one sorts by the column ascending,
    /// the other way at the next toggle of it, and ascending again by another column.
    #[test]
    fn a_sort_reverses_on_a_second_toggle_of_its_column() {
        const ITEMS: SectionKey = SectionKey::new("items");
        let mut open = Disclosed::default();
        open.apply(&Toggle::Sort(ITEMS, 1));
        assert_eq!(open, Disclosed::default());
        open.apply(&Toggle::Section(ITEMS));
        assert_eq!(open.sort(&ITEMS), None);
        open.apply(&Toggle::Sort(ITEMS, 1));
        assert_eq!(open.sort(&ITEMS), Some((1, Direction::Ascending)));
        open.apply(&Toggle::Sort(ITEMS, 1));
        assert_eq!(open.sort(&ITEMS), Some((1, Direction::Descending)));
        open.apply(&Toggle::Sort(ITEMS, 2));
        assert_eq!(open.sort(&ITEMS), Some((2, Direction::Ascending)));
    }
}
