//! A data table: a sticky header whose sortable columns are buttons, one sorted column at
//! a time; dense or regular rows, each one control (a link, a pick, an expander or its
//! chooser) laid over its cells; rows that open to their detail in place; columns dropped
//! by priority as the table narrows. Its caller owns the sort, which rows are open, picked
//! and checked. A table holding every row sorts them itself by their typed keys; a paged
//! one, which offers more, hands the sort to its source.

use std::{
    collections::HashMap,
    hash::Hash,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use indexmap::IndexMap;

use crate::table::{Direction, SortKey, fit_columns, order};
use leptos::{
    either::{Either, EitherOf3},
    html,
    prelude::*,
};

use super::{
    Action, Badge, Check, CheckKind, CodeBlock, CodeLine, Glyph, Icon, IconName, KeyValue, Meter,
    MeterSize, Pair, ProductBadge, Readout, ScrollMore, SectionLabel, Size, Span, Spans,
    StateGlyph, Tag, TagTone, Tone, observe_width,
};

/// A column's width in pixels, or a share of the remaining space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Width {
    Px(u32),
    /// A pixel width shared by the header and all rows as their content changes.
    Live(Memo<u32>),
    Fr(f32),
}

#[derive(Clone)]
pub struct Column<C> {
    pub title: String,
    /// Inline content in place of the plain title, which still names the sort button.
    pub heading: Option<ViewFn>,
    pub width: Width,
    /// The sort this column offers, if any.
    pub sort: Option<C>,
    pub right: bool,
    /// Columns that do not fit are dropped, the highest priority first; 0 always stays.
    pub priority: u32,
}

impl Column<()> {
    pub fn headless(width: Width) -> Self {
        Self::new("", width)
    }
}

impl Column<usize> {
    /// All columns sort by their place in the row, including those hidden for width.
    pub fn indexed(columns: impl IntoIterator<Item = Self>) -> Vec<Self> {
        columns
            .into_iter()
            .enumerate()
            .map(|(index, column)| column.sorts(index))
            .collect()
    }
}

impl<C> Column<C> {
    pub fn new(title: impl Into<String>, width: Width) -> Self {
        Self {
            title: title.into(),
            heading: None,
            width,
            sort: None,
            right: false,
            priority: 0,
        }
    }

    pub fn sorts(self, column: C) -> Self {
        Self {
            sort: Some(column),
            ..self
        }
    }

    fn px(&self) -> u32 {
        match self.width {
            Width::Px(px) => px,
            Width::Live(px) => px.get(),
            Width::Fr(_) => 120,
        }
    }

    fn track(&self) -> String {
        match self.width {
            Width::Px(_) | Width::Live(_) => format!("{}px", self.px()),
            Width::Fr(fr) => format!("minmax(0, {fr}fr)"),
        }
    }
}

/// What a cell holds.
#[derive(Clone)]
pub enum Content {
    Text {
        spans: Vec<Span>,
        /// A second line under the first, in the caption.
        sub: Option<String>,
        glyph: Option<Glyph>,
        badge: Option<Badge>,
        tags: Vec<(String, TagTone)>,
    },
    /// A state and its words, or the state's own word where none are given.
    State(Glyph, Option<String>),
    /// Words that change of themselves, such as a time told as it passes: drawn as they
    /// change, the row's other cells left as they are.
    Live(Signal<Vec<Span>>),
    /// A share of a total, read out at its end.
    Meter { value: f64, total: f64 },
    /// A control of the caller's, such as a field: one drawing, however often its row is
    /// given again.
    View(Arc<ViewFn>),
}

impl Content {
    pub fn view(view: impl Into<ViewFn>) -> Self {
        Self::View(Arc::new(view.into()))
    }
}

/// What a cell shows compares by its words, state or share, and live words and a caller's
/// view as the drawing they are.
impl PartialEq for Content {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Text {
                    spans,
                    sub,
                    glyph,
                    badge,
                    tags,
                },
                Self::Text {
                    spans: other_spans,
                    sub: other_sub,
                    glyph: other_glyph,
                    badge: other_badge,
                    tags: other_tags,
                },
            ) => {
                (spans, sub, glyph, badge, tags)
                    == (other_spans, other_sub, other_glyph, other_badge, other_tags)
            }
            (Self::State(glyph, text), Self::State(other_glyph, other_text)) => {
                (glyph, text) == (other_glyph, other_text)
            }
            (
                Self::Meter { value, total },
                Self::Meter {
                    value: other_value,
                    total: other_total,
                },
            ) => (value, total) == (other_value, other_total),
            (Self::Live(words), Self::Live(other)) => words == other,
            (Self::View(view), Self::View(other)) => Arc::ptr_eq(view, other),
            _ => false,
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct Cell {
    pub content: Content,
    /// Left inset within the cell, in pixels.
    pub indent: u32,
    /// How many columns it spans.
    pub span: u32,
    pub sort: Option<SortKey>,
}

impl Cell {
    pub fn text(spans: impl IntoIterator<Item = Span>) -> Self {
        Self::of(Content::Text {
            spans: spans.into_iter().collect(),
            sub: None,
            glyph: None,
            badge: None,
            tags: Vec::new(),
        })
    }

    pub fn of(content: Content) -> Self {
        Self {
            content,
            indent: 0,
            span: 1,
            sort: None,
        }
    }

    pub fn sorted(self, key: SortKey) -> Self {
        Self {
            sort: Some(key),
            ..self
        }
    }

    pub fn tag(mut self, text: impl Into<String>, tone: TagTone) -> Self {
        if let Content::Text { tags, .. } = &mut self.content {
            tags.push((text.into(), tone));
        }
        self
    }
}

/// A block of a row's detail, drawn when it is open.
#[derive(Clone)]
pub enum Detail {
    Facts {
        rows: Vec<Pair>,
        inline: bool,
        label_width: u32,
    },
    /// Code, on the page's own ground where `plain`.
    Code {
        lines: Vec<CodeLine>,
        plain: bool,
    },
    Actions(Vec<Action>),
    /// A view of the caller's, such as output it follows while the row is open: one
    /// drawing for as long as the row stays open.
    View(Arc<ViewFn>),
    /// Bound to the row key. The marker can outlive the owner that made this row when
    /// its cells change but its detail stays the same.
    More(Arc<dyn Fn() + Send + Sync>),
}

/// Facts and code compare by what they show, a caller's view as the drawing it is;
/// actions, which hold handlers, never compare equal, so an open row holding them draws its
/// detail again each time its rows are given. Any two asks for more compare equal: the
/// detail is drawn again, with a fresh marker, only once what it shows changes, so a
/// marker still in view asks again for each page it is given and never twice for one.
impl PartialEq for Detail {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Facts {
                    rows,
                    inline,
                    label_width,
                },
                Self::Facts {
                    rows: other_rows,
                    inline: other_inline,
                    label_width: other_width,
                },
            ) => (rows, inline, label_width) == (other_rows, other_inline, other_width),
            (
                Self::Code { lines, plain },
                Self::Code {
                    lines: other_lines,
                    plain: other_plain,
                },
            ) => (lines, plain) == (other_lines, other_plain),
            (Self::View(view), Self::View(other)) => Arc::ptr_eq(view, other),
            (Self::More(_), Self::More(_)) => true,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Choose {
    #[default]
    None,
    Radio,
    Check {
        disabled: Signal<bool>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Frame {
    #[default]
    Box,
    Flush,
    List,
}

#[derive(Clone, Default)]
pub struct Row {
    pub key: String,
    pub cells: Vec<Cell>,
    pub detail: Vec<Detail>,
    /// It opens though it holds no detail yet: its source supplies the detail of an open
    /// row alone.
    pub opens: bool,
    /// Its detail is shown; told to open or close by `on_toggle`.
    pub open: bool,
    pub selected: bool,
    /// Its ground's tone, which may change as it is shown; none is the plain ground.
    pub tone: Option<Signal<Option<Tone>>>,
    pub href: Option<String>,
    pub checked: Option<Signal<bool>>,
    /// Its chooser can be neither picked nor checked.
    pub disabled: bool,
    pub on_pick: Option<Callback<()>>,
    pub on_toggle: Option<Callback<bool>>,
    pub on_check: Option<Callback<bool>>,
}

impl Row {
    pub fn new(key: impl Into<String>, cells: Vec<Cell>) -> Self {
        Self {
            key: key.into(),
            cells,
            ..Self::default()
        }
    }

    /// The sort key of the cell starting at `index`, if one does.
    pub(super) fn sort_key(&self, index: usize) -> Option<SortKey> {
        let mut at = 0;
        for cell in &self.cells {
            if at == index {
                return cell.sort.clone();
            }
            at += cell.span.max(1) as usize;
            if at > index {
                break;
            }
        }
        None
    }

    fn checked(&self) -> bool {
        self.checked.is_some_and(|checked| checked.get())
    }

    fn expands(&self) -> bool {
        self.opens || !self.detail.is_empty()
    }

    fn shown_detail(&self) -> Option<&[Detail]> {
        (self.expands() && self.open).then_some(&self.detail)
    }

    /// A row's controls use the latest handlers, but drawing them depends only
    /// on which controls there are, not on the identity of the handlers.
    fn draws(&self, row: &Row) -> bool {
        self.cells == row.cells
            && self.shown_detail() == row.shown_detail()
            && self.expands() == row.expands()
            && self.selected == row.selected
            && self.checked == row.checked
            && self.disabled == row.disabled
            && self.href == row.href
            && self.tone == row.tone
            && self.on_pick.is_some() == row.on_pick.is_some()
            && self.on_toggle.is_some() == row.on_toggle.is_some()
    }
}

/// The column a table is sorted by, and which way.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sorted<C> {
    pub column: C,
    pub direction: Direction,
}

/// What asks the source for more of a paged table, as its end scrolls near. Asking has no
/// failure of its own: a source that fails shows that in place of its rows.
#[derive(Clone)]
pub struct More {
    pub shown: u64,
    pub total: u64,
    pub on_more: Callback<()>,
}

/// The control laid over a row's cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Overlay {
    None,
    /// The chooser's radio, which the whole row picks.
    Radio,
    Link,
    /// A pick, or an expander.
    Pick,
}

#[component]
pub fn DataTable<C>(
    columns: Vec<Column<C>>,
    #[prop(into)] rows: Signal<Vec<Row>>,
    /// The table's name and the default name of its radio group.
    #[prop(into)]
    key: String,
    #[prop(optional)] head: Option<bool>,
    #[prop(optional)] frame: Frame,
    #[prop(optional)] dense: bool,
    #[prop(default = 12)] gap: u32,
    #[prop(optional)] choose: Choose,
    /// The name of the radio group its chooser is.
    #[prop(optional, into)]
    group: Option<String>,
    #[prop(optional, into)] sort: MaybeProp<Sorted<C>>,
    /// Told the sort asked for; a table whose columns sort has one.
    #[prop(optional, into)]
    on_sort: Option<Callback<Sorted<C>>>,
    #[prop(optional, into)] more: MaybeProp<More>,
    /// Below the rows, inside the same scroll container even when the table overflows.
    #[prop(optional, into)]
    footer: Option<ViewFn>,
    /// Its rows come in the order its source sorted them by its sort: it orders nothing
    /// itself, as a table offering more does not.
    #[prop(optional)]
    sourced: bool,
    #[prop(optional, into)] on_check_all: Option<Callback<bool>>,
) -> impl IntoView
where
    C: Clone + Eq + Send + Sync + 'static,
{
    let inset: u32 = match frame {
        Frame::Flush => 16,
        Frame::List => 8,
        Frame::Box => 10,
    };
    let head = head.unwrap_or(frame != Frame::List);
    let group = group.unwrap_or_else(|| key.clone());
    // What the table as a whole draws is held once, read by each row: told again only as
    // it changes, never once for each row as the rows change.
    let expandable = Memo::new(move |_| rows.with(|rows| rows.iter().any(Row::expands)));

    // Measures the table's box, so columns can be dropped by priority as it narrows.
    let width = RwSignal::new(None::<u32>);
    let boxed = NodeRef::<html::Div>::new();
    if columns.iter().any(|column| column.priority > 0) {
        boxed.on_load(move |element| observe_width(&element, width, |px| Some(px.round() as u32)));
    }
    let chooser = choose != Choose::None;
    let columns = StoredValue::new(columns);
    let extra = move || {
        2 * inset + if chooser { 20 + gap } else { 0 } + if expandable.get() { 16 + gap } else { 0 }
    };
    let layout = Memo::new(move |_| {
        let room = width.get().map(|px| px.saturating_sub(extra()));
        columns.with_value(|columns| {
            fit_columns(columns.iter().map(|c| (c.px(), c.priority)), gap, room)
        })
    });
    let shown = Memo::new(move |_| layout.with(|(shown, _)| shown.clone()));
    let grid = Memo::new(move |_| {
        let mut tracks: Vec<String> = Vec::new();
        if chooser {
            tracks.push("20px".to_owned());
        }
        columns
            .with_value(|columns| tracks.extend(shown.get().iter().map(|&i| columns[i].track())));
        if expandable.get() {
            tracks.push("16px".to_owned());
        }
        tracks.join(" ")
    });
    let sorted = Memo::new(move |_| {
        let sort = sort.read();
        let sort = sort.as_ref()?;
        let index = columns.with_value(|columns| {
            columns
                .iter()
                .position(|c| c.sort.as_ref() == Some(&sort.column))
        })?;
        Some((index, sort.direction))
    });

    let heads = move || {
        columns.with_value(|columns| {
            shown
                .get()
                .into_iter()
                .map(|i| {
                    let column = &columns[i];
                    let button = column.sort.as_ref().zip(on_sort);
                    let label = column.heading.is_none().then(|| {
                        let tone = if button.is_some() { Tone::Current } else { Tone::Muted };
                        view! { <SectionLabel text=column.title.clone() level=None tone/> }
                    });
                    let direction = Signal::derive(move || {
                        let (index, direction) = sorted.get()?;
                        (index == i).then_some(direction)
                    });
                    let aria_sort = button.is_some().then_some(move || match direction.get() {
                        Some(Direction::Descending) => "descending",
                        Some(Direction::Ascending) => "ascending",
                        None => "none",
                    });
                    // Inline headings can contain links and controls. Keep them beside the
                    // sort button rather than nesting one control inside another.
                    let cell = if let Some((key, sort)) = button {
                        let key = key.clone();
                        Either::Left(view! {
                            <button
                                type="button"
                                data-sk-hover="true"
                                class="data-table-sort"
                                class:data-table-sort-on=move || direction.get().is_some()
                                class:data-table-sort-end=column.right
                                aria-label=column.heading.as_ref().map(|_| column.title.clone())
                                on:click=move |_| {
                                    let direction = match direction.get_untracked() {
                                        Some(Direction::Ascending) => Direction::Descending,
                                        _ => Direction::Ascending,
                                    };
                                    sort.run(Sorted { column: key.clone(), direction });
                                }
                            >
                                {label}
                                {move || {
                                    let (icon, tone) = match direction.get() {
                                        Some(Direction::Descending) => (IconName::SortDown, Tone::Accent),
                                        Some(Direction::Ascending) => (IconName::SortUp, Tone::Accent),
                                        None => (IconName::SortBoth, Tone::Muted),
                                    };
                                    view! { <Icon icon=icon size=10 tone=tone/> }
                                }}
                            </button>
                        })
                    } else {
                        Either::Right(label)
                    };
                    view! {
                        <div role="columnheader" aria-sort=aria_sort class="data-table-head-cell" class:data-table-end=column.right class:data-table-inline=column.heading.is_some()>
                            {column.heading.as_ref().map(ViewFn::run)}
                            {cell}
                        </div>
                    }
                })
                .collect_view()
        })
    };

    let all_checked =
        Memo::new(move |_| rows.with(|rows| !rows.is_empty() && rows.iter().all(Row::checked)));
    // Each row is drawn once for as long as its key is shown, its element kept as the rows
    // change: what it shows is read from the row of its key as it now stands.
    let drawn = drawings(rows, |row| row.key.clone(), Row::draws);
    let ordered = Memo::new(move |_| {
        let rows = drawn.read();
        let by = if sourced || more.with(Option::is_some) {
            None
        } else {
            sorted.get()
        };
        let Some((index, direction)) = by else {
            return rows.keys().cloned().collect::<Vec<_>>();
        };
        let keys: Vec<_> = rows
            .values()
            .map(|row| row.with_untracked(|row| row.sort_key(index)))
            .collect();
        order(&keys, direction)
            .into_iter()
            .map(|at| {
                rows.get_index(at)
                    .expect("order lists row indices")
                    .0
                    .clone()
            })
            .collect()
    });
    let look = RowLook {
        choose,
        inset,
        expandable,
        group,
        shown,
        columns,
        rows,
        drawn,
    };
    let body = view! {
        <For each=move || ordered.get() key=Clone::clone let:key>
            {draw_row(key, look.clone())}
        </For>
    };

    // A fresh marker for each page shown, so a table that still fits asks for the next.
    let asked = Memo::new(move |_| {
        more.with(|more| {
            (more.as_ref())
                .filter(|more| more.shown < more.total)
                .map(|more| more.shown)
        })
    });
    let ask = Callback::new(move |()| {
        if let Some(more) = more.get_untracked() {
            more.on_more.run(());
        }
    });

    let class = match frame {
        Frame::Box => "data-table data-table-box",
        Frame::Flush => "data-table data-table-flush",
        Frame::List => "data-table data-table-list",
    };
    view! {
        <div node_ref=boxed class=class class:data-table-dense=dense class:data-table-headless=!head
            style:--table-inset=format!("{inset}px") style:--table-gap=format!("{gap}px")>
            <div role="table" data-table=key class="data-table-table"
                style:--table-grid=grid style:--table-min=move || format!("{}px", layout.read().1 + extra())>
                {head.then(|| view! {
                    <div role="row" class="data-table-head">
                        {chooser.then(|| view! {
                            <div role="columnheader" class="data-table-chooser">
                                {match choose {
                                    Choose::Check { disabled } => Some(view! {
                                        <Check
                                            kind=CheckKind::Box
                                            checked=all_checked
                                            disabled=disabled
                                            attr:aria-label="Select all"
                                            on_toggle=move |next: bool| {
                                                if let Some(check) = on_check_all {
                                                    check.run(next);
                                                }
                                            }
                                        />
                                    }),
                                    _ => None,
                                }}
                            </div>
                        })}
                        {heads}
                        {move || expandable.get().then(|| view! { <div role="columnheader"></div> })}
                    </div>
                })}
                <div role="rowgroup" class="data-table-rows">{body}</div>
                {move || asked.get().map(|_| view! {
                    <ScrollMore label="Show more" failed=false on_more=ask/>
                })}
            </div>
            {footer.as_ref().map(ViewFn::run)}
        </div>
    }
}

/// How the table draws each row.
#[derive(Clone)]
struct RowLook<C: 'static> {
    choose: Choose,
    inset: u32,
    expandable: Memo<bool>,
    group: String,
    shown: Memo<Vec<usize>>,
    columns: StoredValue<Vec<Column<C>>>,
    rows: Signal<Vec<Row>>,
    drawn: Memo<Drawings<String, Row>>,
}

type Drawings<K, T> = IndexMap<K, ArcRwSignal<T>>;

/// One pass over a table or session list keeps the same signal for each key
/// still present. Only a change to what that row draws wakes its drawing.
pub(super) fn drawings<K, T>(
    rows: Signal<Vec<T>>,
    key: fn(&T) -> K,
    same: fn(&T, &T) -> bool,
) -> Memo<Drawings<K, T>>
where
    K: Eq + Hash + Send + Sync + 'static,
    T: Clone + Send + Sync + 'static,
{
    Memo::new_owning(move |before: Option<Drawings<K, T>>| {
        let mut held = before.unwrap_or_default();
        let next = rows.with(|rows| {
            rows.iter()
                .map(|row| {
                    let key = key(row);
                    let drawing = match held.swap_remove(&key) {
                        Some(signal) => {
                            if !signal.with_untracked(|old| same(old, row)) {
                                signal.set(row.clone());
                            }
                            signal
                        }
                        None => ArcRwSignal::new(row.clone()),
                    };
                    (key, drawing)
                })
                .collect()
        });
        (next, true)
    })
}

/// Rows made from `items`, each once per change of its own item and from it alone, under
/// an owner of its own; a row is found by its key, which its item names. The owner of a
/// row whose item changed or left is let go as the rows are next made, once the table has
/// drawn what replaced it, and every one as the rows' maker goes.
pub fn by_key<T: PartialEq + 'static>(
    items: impl Fn() -> Vec<T> + Send + Sync + 'static,
    key: impl Fn(&T) -> String + Send + Sync + 'static,
    make: impl Fn(&T) -> Row + Send + Sync + 'static,
) -> Memo<Vec<Row>> {
    // The previous drawing belongs to the memo. Keep only its position, not
    // another copy of every cell and detail.
    let made = StoredValue::new_local(HashMap::<String, (T, Owner, usize)>::new());
    let retired = StoredValue::new_local(Vec::<Owner>::new());
    on_cleanup(move || {
        retired.try_update_value(|retired| retired.drain(..).for_each(|owner| owner.cleanup()));
        made.try_update_value(|made| made.drain().for_each(|(_, (_, owner, _))| owner.cleanup()));
    });
    Memo::new_owning(move |previous: Option<Vec<Row>>| {
        let items = items();
        let mut previous = previous.unwrap_or_default();
        let mut retired = retired.write_value();
        retired.drain(..).for_each(|owner| owner.cleanup());
        let mut made = made.write_value();
        let mut kept = HashMap::with_capacity(items.len());
        let mut rows = Vec::with_capacity(items.len());
        for item in items {
            let key = key(&item);
            if let Some((old, owner, at)) = made.remove(&key) {
                if old == item {
                    kept.insert(key, (old, owner, rows.len()));
                    rows.push(std::mem::take(&mut previous[at]));
                    continue;
                }
                retired.push(owner);
            }
            let owner = crate::page::unparented();
            let row = owner.with(|| untrack(|| make(&item)));
            kept.insert(key, (item, owner, rows.len()));
            rows.push(row);
        }
        retired.extend(made.drain().map(|(_, (_, owner, _))| owner));
        *made = kept;
        (rows, true)
    })
}

/// Rows made once for each place `count` reaches, under the calling owner: each reads its
/// own entry by its place, so its cells stay one drawing for as long as the place is held,
/// however often the rows are given again.
pub fn by_place(
    count: impl Fn() -> usize + Send + Sync + 'static,
    make: impl Fn(usize) -> Row + 'static,
) -> Memo<Vec<Row>> {
    let owner = Owner::current().expect("rows are made by a component");
    let made = StoredValue::new_local(Vec::<Row>::new());
    let make = StoredValue::new_local(make);
    Memo::new_with_compare(
        move |_| {
            let count = count();
            made.update_value(|made| {
                while made.len() < count {
                    let at = made.len();
                    let row = owner.with(|| untrack(|| make.with_value(|make| make(at))));
                    made.push(row);
                }
            });
            made.with_value(|made| made[..count].to_vec())
        },
        |_, _| true,
    )
}

/// The row of `key`: its element, the control laid over it and its chooser stay for its
/// life, and each of its cells is drawn again only as that cell changes, so a pointer on
/// it, a focus in its chooser and a selection in its text are kept. What its controls do is
/// read from the row as it stands when they are used.
fn draw_row<C: Send + Sync + 'static>(key: String, look: RowLook<C>) -> impl IntoView {
    let RowLook {
        rows,
        drawn: drawings,
        choose,
        ..
    } = look;
    let drawn = RwSignal::from(drawings.with_untracked(|rows| rows[&key].clone()));
    let current = move || {
        let at = drawings.with_untracked(|rows| rows.get_index_of(&key))?;
        rows.with_untracked(|rows| rows.get(at).cloned())
    };
    let read = move |pick: fn(&Row) -> bool| Signal::derive(move || drawn.with(pick));
    let has_detail = read(Row::expands);
    let open = read(|row| row.shown_detail().is_some());
    let selected = read(|row| row.selected);
    let checked = read(Row::checked);
    let disabled = read(|row| row.disabled);
    let tone = Signal::derive(move || drawn.with(|row| row.tone).and_then(|tone| tone.get()));
    let toned = move || matches!(tone.get(), Some(Tone::Warn | Tone::Bad));
    let lit = move || selected.get() || open.get();
    // The whole row is one control: a link, a pick or an expander over its cells, which
    // pass clicks to it; with a chooser the row's control is its input.
    let overlay = Memo::new(move |_| {
        drawn.with(|row| {
            let acts = (row.expands() && row.on_toggle.is_some()) || row.on_pick.is_some();
            match (choose, !row.expands() && row.href.is_some(), acts) {
                (Choose::Radio, ..) if row.disabled => Overlay::None,
                (Choose::Radio, ..) => Overlay::Radio,
                (_, true, _) => Overlay::Link,
                (_, false, true) => Overlay::Pick,
                _ => Overlay::None,
            }
        })
    });
    let pressed = move || {
        drawn
            .with(|row| (!row.expands() && row.on_pick.is_some()).then(|| row.selected.to_string()))
    };
    let expanded = move || has_detail.get().then(|| open.get().to_string());
    let href = move || drawn.with(|row| row.href.clone().unwrap_or_else(|| "#".to_owned()));
    // Link the controls to the first visible cell, not to a possibly non-unique
    // name or a key that may contain spaces or be used by a second table.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let row_id = NEXT.fetch_add(1, Ordering::Relaxed);
    let label = move || format!("table-row-label-{row_id}");
    let overlay_view = {
        let current = current.clone();
        move || match overlay.get() {
            Overlay::Link => Some(Either::Left(view! {
                <a href=href aria-labelledby=label() class="data-table-overlay"></a>
            })),
            Overlay::Pick => {
                let current = current.clone();
                Some(Either::Right(view! {
                    <button
                        type="button"
                        aria-labelledby=label()
                        aria-pressed=pressed
                        aria-expanded=expanded
                        class="data-table-overlay"
                        on:click=move |_| {
                            let Some(row) = current() else { return };
                            match (row.expands(), row.on_toggle, row.on_pick) {
                                (true, Some(toggle), _) => toggle.run(!row.open),
                                (_, _, Some(pick)) => pick.run(()),
                                _ => {}
                            }
                        }
                    ></button>
                }))
            }
            Overlay::None | Overlay::Radio => None,
        }
    };

    let RowLook { columns, shown, .. } = look;
    // Where each cell lies among the columns shown: its place in the row, how many shown
    // columns it covers, its alignment and its inset.
    let placed = Memo::new(move |_| {
        let visible = shown.get();
        let mut placed = Vec::new();
        columns.with_value(|columns| {
            drawn.with(|row| {
                let mut at = 0;
                for (index, cell) in row.cells.iter().enumerate() {
                    let end = at + cell.span.max(1) as usize;
                    let cover = (at..end.min(columns.len()))
                        .filter(|k| visible.contains(k))
                        .count();
                    if cover > 0 {
                        placed.push((
                            index,
                            cover,
                            columns[at].right,
                            cell.indent,
                            placed.is_empty(),
                        ));
                    }
                    at = end;
                }
            })
        });
        placed
    });
    let cells = view! {
        <For each=move || placed.get() key=|placed| *placed let:placed>
            {
                let (index, cover, right, indent, first) = placed;
                let content = Memo::new(move |_| {
                    drawn.with(|row| row.cells.get(index).map(|cell| cell.content.clone()))
                });
                view! {
                    <div role="cell" id=first.then(label) class="data-table-cell" class:data-table-end=right
                        style:grid-column=format!("span {cover}")
                        style:padding-left=(indent > 0).then(|| format!("{indent}px"))
                    >
                        {move || content.get().map(draw_content)}
                    </div>
                }
            }
        </For>
    };

    let control = match choose {
        Choose::None => EitherOf3::A(overlay_view),
        Choose::Check { disabled: blocked } => EitherOf3::B(view! {
            <div role="cell" class="data-table-chooser">
                {overlay_view}
                <span class="data-table-raised">
                    <Check kind=CheckKind::Box checked=checked attr:aria-labelledby=label()
                        disabled=Signal::derive(move || blocked.get() || disabled.get())
                        on_toggle=move |next| {
                            if let Some(check) = current().and_then(|row| row.on_check) {
                                check.run(next);
                            }
                        }
                    />
                </span>
            </div>
        }),
        // The label belongs to the input in this keyed row, regardless of the spelling of its key.
        Choose::Radio => EitherOf3::C(view! {
            <div role="cell">
                <label class="data-table-chooser">
                    {move || (overlay.get() == Overlay::Radio).then(|| view! {
                        <span aria-hidden="true" class="data-table-overlay"></span>
                    })}
                    <span class="data-table-raised">
                        <Check kind=CheckKind::Radio(look.group) checked=selected attr:aria-labelledby=label() disabled=disabled on_toggle=move |_| {
                            if let Some(pick) = current().and_then(|row| row.on_pick) {
                                pick.run(());
                            }
                        }/>
                    </span>
                </label>
            </div>
        }),
    };

    let detail_inset = look.inset + if choose != Choose::None { 32 } else { 0 };
    let bg = move || match (tone.get(), lit()) {
        (Some(Tone::Warn), _) => "var(--sk-warn-dim)",
        (Some(Tone::Bad), _) => "var(--sk-bad-dim)",
        (_, true) => "var(--sk-current)",
        _ => "transparent",
    };
    let expandable = look.expandable;
    // Drawn again only as the detail itself changes, never as another of the row's cells
    // does, so what a caller's view holds stays while its row stays open.
    let detail = Memo::new(move |_| drawn.with(|row| row.shown_detail().map(<[_]>::to_vec)));
    view! {
        <div class="data-table-group">
            <div
                role="row"
                aria-selected=move || selected.get().then_some("true")
                data-sk-hover=move || (overlay.get() != Overlay::None && !lit() && !toned()).to_string()
                class="data-table-row"
                class:data-table-lit=move || lit() || toned()
                style:background=bg
            >
                {control}
                {cells}
                {move || expandable.get().then(|| view! {
                    <div role="cell" class="data-table-chevron">
                        {move || has_detail.get().then(|| {
                            let icon = if open.get() { IconName::ChevronDown } else { IconName::ChevronRight };
                            view! { <Icon icon=icon size=10 tone=Tone::Muted/> }
                        })}
                    </div>
                })}
            </div>
            {move || detail.get().map(|detail| view! {
                <div role="row">
                    <div
                        role="cell"
                        class="data-table-detail"
                        style:padding-left=format!("{detail_inset}px")
                    >
                        {detail.into_iter().map(draw_detail).collect_view()}
                    </div>
                </div>
            })}
        </div>
    }
}

fn draw_content(content: Content) -> AnyView {
    match content {
        Content::Text {
            spans,
            sub,
            glyph,
            badge,
            tags,
        } => view! {
            <span class="data-table-text">
                {glyph.map(|glyph| view! { <StateGlyph glyph=glyph size=10/> })}
                {badge.map(|badge| view! { <ProductBadge badge/> })}
                <span class="data-table-words">
                    <span class="data-table-line"><Spans spans=spans/></span>
                    {sub.map(|sub| view! { <span class="data-table-line data-table-sub">{sub}</span> })}
                </span>
                {tags.into_iter().map(|(text, tone)| view! { <Tag text=text tone=tone/> }).collect_view()}
            </span>
        }
        .into_any(),
        Content::Live(spans) => view! {
            <span class="data-table-text">
                <span class="data-table-words"><span class="data-table-line"><Spans spans=spans/></span></span>
            </span>
        }
        .into_any(),
        Content::State(glyph, text) => {
            // A host's mark keeps the size it has wherever a host is named.
            let size = if glyph.host() { 12 } else { 10 };
            view! {
                <span class="data-table-state">
                    <StateGlyph glyph=glyph text=text word=true size=size/>
                </span>
            }
            .into_any()
        }
        Content::Meter { value, total } => view! {
            <span class="data-table-view">
                <Meter value=value total=total size=MeterSize::Regular readout=Readout::End/>
            </span>
        }
        .into_any(),
        Content::View(view) => view! { <span class="data-table-view">{view.run()}</span> }.into_any(),
    }
}

fn draw_detail(detail: Detail) -> AnyView {
    match detail {
        Detail::Facts {
            rows,
            inline,
            label_width,
        } => view! { <KeyValue rows=rows inline=inline label_width=label_width/> }.into_any(),
        Detail::Code { lines, plain } => view! { <CodeBlock code=lines plain=plain/> }.into_any(),
        Detail::Actions(actions) => view! {
            <span class="data-table-detail-actions">
                {actions.into_iter().map(|action| action.button(Size::Row)).collect_view()}
            </span>
        }
        .into_any(),
        Detail::View(view) => view.run(),
        Detail::More(on_more) => {
            view! { <ScrollMore label="Show more" failed=false on_more=move |()| on_more()/> }
                .into_any()
        }
    }
}
