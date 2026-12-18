//! A setting whose entries are a table: a row per entry, its columns edited in place and a
//! note of what else it sets; the button that adds one more; and, under the table, the
//! entry picked: what it sets beyond its columns, by group, the select that offers the
//! rest, and its remove button. A row is the entry at its place, which a rename keeps.

use crate::settings::{self, Control as Kind, Edit, Fit, Head, Path, Setting, State, TableEntry};
use leptos::prelude::*;
use serde_json::Value;

use super::{
    Button, Cell, Choose, Column, Content, DataTable, Glyph, IconName, Notes, OnEdit, Opt, Placed,
    Row, SectionLabel, Select, SettingRows, Size, Sorted, Tag, Tone, Variant, Width, by_place,
    setting_controls::adding,
    setting_rows::{Drawn, Held, field},
};
use crate::table::SortKey;

/// How wide a column is drawn: a number as wide as its heading, a choice of short words
/// narrow, free text taking what is left.
fn width(head: &Head) -> Width {
    match head.fit {
        Fit::Name => Width::Px(100),
        Fit::Number => Width::Px((7 * head.label.chars().count() as u32 + 15).max(72)),
        Fit::Choice { short: true } => Width::Px(84),
        Fit::Choice { short: false } => Width::Px(188),
        Fit::Check => Width::Px(60),
        Fit::Text => Width::Fr(1.0),
    }
}

/// What a cell of `entry` sorts by: a number by its value, a check by whether it is on, the
/// rest by its words; the column after the schema's by how many settings it overrides.
fn sort_key(entry: &TableEntry, column: usize) -> Option<SortKey> {
    let Some(cell) = entry.cells.get(column) else {
        return Some(SortKey::Number(changed(entry).len() as f64));
    };
    let setting = cell.as_ref()?;
    Some(match &setting.control {
        Kind::Text {
            text, number: true, ..
        } => SortKey::Number(text.parse().ok()?),
        Kind::Toggle { on } => SortKey::Number(f64::from(u8::from(*on))),
        _ => SortKey::Text(setting.words()),
    })
}

/// The select's own option, which names no override's place.
const OFFER: &str = "offer";

/// What an entry sets beyond its columns.
fn changed(entry: &TableEntry) -> Vec<&Setting> {
    (entry.overrides.iter())
        .map(|(_, row)| row)
        .filter(|row| row.state != State::Left)
        .collect()
}

#[component]
pub fn SettingTable(
    #[prop(into)] label: Signal<String>,
    /// The path of the setting whose entries these are.
    path: Path,
    /// What one entry is called.
    #[prop(into)]
    called: Signal<Option<String>>,
    /// The names offered, where each names another entry.
    #[prop(into)]
    keys: Signal<Option<Vec<settings::Choice>>>,
    #[prop(into)] columns: Signal<Vec<Head>>,
    #[prop(into)] entries: Signal<Vec<TableEntry>>,
    #[prop(optional, into)] notes: Signal<Notes>,
    #[prop(optional)] placed: Placed,
    #[prop(into)] on_edit: OnEdit,
) -> impl IntoView {
    let called: Signal<String> =
        Memo::new(move |_| called.get().unwrap_or_else(|| label.get().to_lowercase())).into();
    // The first entry is picked as the table opens; the person picks after that.
    let picked =
        RwSignal::new(entries.with_untracked(|entries| (!entries.is_empty()).then_some(0)));
    let opened = RwSignal::new(Vec::<Path>::new());
    let count = Memo::new(move |_| entries.with(Vec::len));
    let at =
        move |index: usize| Memo::new(move |_| entries.with(|entries| entries.get(index).cloned()));
    // Its radios are one group, fixed for its life.
    let group = format!(
        "{}-{}",
        label.with_untracked(|label| super::slug(label)),
        path.join("-")
    );
    // Each place's row is made once, for as many columns as the schema gives; which one is
    // picked is laid over them.
    let rows = move |group: String, columns: usize| {
        let made = by_place(
            move || count.get(),
            move |index| {
                let entry = at(index);
                let needed = Memo::new(move |_| {
                    entry.with(|entry| {
                        entry.as_ref().is_some_and(|entry| {
                            (entry
                                .cells
                                .iter()
                                .flatten()
                                .chain(entry.overrides.iter().map(|(_, row)| row)))
                            .any(|row| row.state == State::Needed)
                        })
                    })
                });
                let mut cells: Vec<Cell> = (0..columns)
                    .map(|column| {
                        let cell = Memo::new(move |_| {
                            entry.with(|entry| {
                                entry
                                    .as_ref()
                                    .and_then(|entry| entry.cells.get(column).cloned().flatten())
                            })
                        });
                        let id = format!("{group}-{index}-{column}");
                        // The cell is drawn again only were the kind of its control to change.
                        let kind = Memo::new(move |_| {
                            cell.with(|cell| {
                                cell.as_ref().map(|cell| Drawn::of(&cell.control, false))
                            })
                        });
                        Cell::of(Content::view(move || {
                            let id = id.clone();
                            (move || {
                                kind.get().map(|drawn| {
                                    draw_cell(cell, (drawn, keys), id.clone(), notes, on_edit)
                                })
                            })
                            .into_any()
                        }))
                    })
                    .collect();
                let note = Signal::derive(move || {
                    entry.with(|entry| {
                        let set = entry.as_ref().map(changed).unwrap_or_default();
                        set.iter()
                            .map(|row| row.label.clone())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                });
                cells.push(Cell::of(Content::view(move || {
                        view! {
                            <span class="setting-table-note">
                                {move || needed.get().then(|| view! { <super::StateGlyph glyph=Glyph::Needs size=10/> })}
                                {note}
                            </span>
                        }
                        .into_any()
                    })));
                Row {
                    tone: Some(Signal::derive(move || needed.get().then_some(Tone::Warn))),
                    on_pick: Some(Callback::new(move |()| {
                        opened.set(Vec::new());
                        picked.set(Some(index));
                    })),
                    ..Row::new(index.to_string(), cells)
                }
            },
        );
        Memo::new_with_compare(
            move |_| {
                let chosen = picked.get();
                entries.with(|entries| {
                    (made.get().into_iter().enumerate())
                        .map(|(index, row)| Row {
                            selected: chosen == Some(index),
                            cells: (row.cells.into_iter().enumerate())
                                .map(|(column, cell)| Cell {
                                    sort: entries
                                        .get(index)
                                        .and_then(|entry| sort_key(entry, column)),
                                    ..cell
                                })
                                .collect(),
                            ..row
                        })
                        .collect::<Vec<_>>()
                })
            },
            |_, _| true,
        )
    };
    // The name the next entry added takes: none once each name offered is held.
    let free = Memo::new(move |_| {
        let names: Vec<String> =
            entries.with(|entries| entries.iter().map(|entry| entry.name.clone()).collect());
        let fallback = format!("{}-", called.get());
        keys.with(|keys| settings::unused(keys.as_deref(), &names, &fallback))
    });
    let add = {
        let path = path.clone();
        Callback::new(move |()| {
            let Some(name) = free.get_untracked() else {
                return;
            };
            let added = count.get_untracked();
            let mut at = path.clone();
            at.push(name);
            if on_edit
                .run((at, Edit::Put(Value::Object(serde_json::Map::new()))))
                .is_ok()
            {
                opened.set(Vec::new());
                picked.set(Some(added));
            }
        })
    };
    let panel = {
        let path = path.clone();
        move || {
            let index = picked.get().filter(|index| *index < count.get())?;
            let entry = at(index);
            Some(
                view! { <EntryPanel entry=entry path=path.clone() called=called opened=opened notes=notes placed=placed.clone() on_edit=on_edit on_removed=move |()| picked.set(None)/> },
            )
        }
    };
    // The table's columns are the schema's, drawn again only were it to change them; each
    // sorts, by the column the person last asked for.
    let sorted = RwSignal::new(None::<Sorted>);
    let table = move || {
        // A name chosen among those offered takes the width of its choice.
        let chosen = keys.with(Option::is_some);
        let mut heads: Vec<Column> = (columns.get().iter())
            .map(|head| {
                let width = match (head.fit, chosen) {
                    (Fit::Name, true) => Width::Px(188),
                    _ => width(head),
                };
                Column::new(head.key.clone(), head.label.clone(), width).sorts()
            })
            .collect();
        heads.push(Column::new("overrides", "Overrides", Width::Px(100)).sorts());
        let rows = rows(group.clone(), heads.len() - 1);
        view! { <DataTable key=group.clone() columns=heads rows=rows choose=Choose::Radio group=group.clone() sort=sorted on_sort=move |next| sorted.set(Some(next))/> }
    };
    view! {
        <div class="setting-table">
            {table}
            {move || free.with(Option::is_some).then(|| view! {
                <span class="setting-table-add">
                    <Button label=Signal::derive(move || adding(&called.get())) variant=Variant::Text size=Size::Row icon=IconName::Plus on_press=add/>
                </span>
            })}
            {panel}
        </div>
    }
}

/// A cell is keyed by place, not by the current name of its entry.
fn draw_cell(
    cell: Memo<Option<Setting>>,
    (drawn, keys): (Drawn, Signal<Option<Vec<settings::Choice>>>),
    id: String,
    notes: Signal<Notes>,
    on_edit: OnEdit,
) -> AnyView {
    let held = Held::new(cell, id, notes, on_edit);
    if drawn == Drawn::Checks {
        return checked_cell(&held).into_any();
    }
    let names = (drawn == Drawn::Name && keys.with_untracked(Option::is_some))
        .then(|| Signal::derive(move || keys.get().unwrap_or_default()));
    field(drawn, &held, Size::Row, Signal::stored(false), names)
}

/// A cell of any of a choice of names: each name checked as a tag with its remove button,
/// then the select that checks one more.
fn checked_cell(held: &Held) -> impl IntoView + use<> {
    let id = held.id.clone();
    let put = held.put();
    let options = held.reading(|kind| match kind {
        Kind::Checks { options } => Some(options.clone()),
        _ => None,
    });
    // What the cell writes with `name` checked or not, in the order offered.
    let written = move |name: &str, on: bool| {
        let names = options.with_untracked(|options| {
            (options.iter())
                .filter(|(option, checked)| if option.name == name { on } else { *checked })
                .map(|(option, _)| Value::String(option.name.clone()))
                .collect::<Vec<_>>()
        });
        Edit::Put(Value::Array(names))
    };
    let tags = {
        let put = put.clone();
        move || {
            let checked = options.with(|options| {
                Vec::from_iter(
                    options
                        .iter()
                        .filter(|(_, on)| *on)
                        .map(|(option, _)| option.clone()),
                )
            });
            (checked.into_iter())
                .map(|option| {
                    let put = put.clone();
                    let name = option.name.clone();
                    view! {
                        <span class="setting-table-tag">
                            <Tag text=name.clone() mono=true/>
                            <Button label="Remove" variant=Variant::Ghost size=Size::Row icon=IconName::Close icon_only=true on_press=move |()| put(written(&name, false))/>
                        </span>
                    }
                })
                .collect_view()
        }
    };
    let unchecked = Signal::derive(move || {
        let mut offered = vec![Opt::new("", "Add")];
        options.with(|options| {
            let left = options.iter().filter(|(_, on)| !*on);
            offered.extend(
                left.map(|(option, _)| Opt::new(option.name.clone(), option.label.clone())),
            );
        });
        offered
    });
    view! {
        <span id=id class="setting-table-checked">
            {tags}
            {move || (unchecked.with(Vec::len) > 1).then(|| {
                let put = put.clone();
                view! {
                    <Select
                        options=unchecked
                        value=Signal::stored(String::new())
                        size=Size::Row
                        on_change=move |name: String| if !name.is_empty() { put(written(&name, true)) }
                    />
                }
            })}
        </span>
    }
}

/// The entry picked: what it sets beyond its columns, by group, then the select that
/// offers what else it may set, and its remove button.
#[component]
fn EntryPanel(
    entry: Memo<Option<TableEntry>>,
    path: Path,
    called: Signal<String>,
    opened: RwSignal<Vec<Path>>,
    notes: Signal<Notes>,
    placed: Placed,
    on_edit: OnEdit,
    #[prop(into)] on_removed: Callback<()>,
) -> impl IntoView {
    let name = Signal::derive(move || {
        entry.with(|entry| {
            entry
                .as_ref()
                .map(|entry| entry.name.clone())
                .unwrap_or_default()
        })
    });
    // An override asked for is kept by its path within the entry, which a rename of the
    // entry leaves as it is.
    let within = path.len() + 1;
    let tail = move |row: &Setting| {
        row.path
            .get(within..)
            .map(<[String]>::to_vec)
            .unwrap_or_default()
    };
    let shown = move |row: &Setting| {
        row.state != State::Left || opened.with(|opened| opened.contains(&tail(row)))
    };
    let groups = Memo::new(move |_| {
        let mut groups: Vec<Option<String>> = Vec::new();
        entry.with(|entry| {
            for (group, _) in entry.iter().flat_map(|entry| &entry.overrides) {
                if !groups.contains(group) {
                    groups.push(group.clone());
                }
            }
        });
        groups
    });
    // An option is the override at its place among the entry's.
    let offered = Signal::derive(move || {
        // What the select offers to do, not a choice left out: it reads as its words.
        let mut options = vec![Opt::new(OFFER, "Override a setting")];
        entry.with(|entry| {
            for (index, (group, row)) in entry.iter().flat_map(|entry| &entry.overrides).enumerate()
            {
                if !shown(row) {
                    options.push(Opt {
                        group: group.clone(),
                        ..Opt::new(index.to_string(), row.label.clone())
                    });
                }
            }
        });
        options
    });
    let sections = move || {
        (groups.get().into_iter())
            .map(|group| {
                let label = group.clone().unwrap_or_default();
                let rows = {
                    let group = group.clone();
                    Signal::derive(move || {
                        entry.with(|entry| {
                            (entry.iter().flat_map(|entry| &entry.overrides))
                                .filter(|(held, row)| *held == group && shown(row))
                                .map(|(_, row)| row.clone())
                                .collect::<Vec<_>>()
                        })
                    })
                };
                view! {
                    <div class="setting-table-section" class:setting-table-section-empty=move || rows.with(Vec::is_empty)>
                        {group.map(|group| view! { <SectionLabel text=group level=None/> })}
                        <SettingRows key=label rows=rows notes=notes placed=placed.clone() on_edit=on_edit/>
                    </div>
                }
            })
            .collect_view()
    };
    let remove = move |()| {
        let mut at = path.clone();
        at.push(name.get_untracked());
        if on_edit.run((at, Edit::Clear)).is_ok() {
            on_removed.run(());
        }
    };
    view! {
        <section class="setting-table-panel">
            <div class="setting-table-panel-head">
                <h3 class="setting-table-panel-name">{name}</h3>
                <span class="setting-table-panel-gap"></span>
                <span class="setting-table-panel-offer">
                    <Select
                        options=offered
                        value=Signal::stored(OFFER.to_owned())
                        size=Size::Toolbar
                        on_change=move |picked: String| {
                            let row = picked.parse::<usize>().ok().and_then(|index| {
                                entry.with_untracked(|entry| entry.as_ref()?.overrides.get(index).map(|(_, row)| tail(row)))
                            });
                            if let Some(path) = row {
                                opened.update(|opened| opened.push(path));
                            }
                        }
                    />
                </span>
                <Button label=Signal::derive(move || format!("Remove {}", called.get())) variant=Variant::Neutral size=Size::Toolbar on_press=remove/>
            </div>
            {sections}
        </section>
    }
}
