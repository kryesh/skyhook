//! The controls a setting's row draws beyond a field: a name that is not given while
//! another holds it, a list of items, a secret read from one of its sources, and values or
//! entries by name, each row the entry at its place, which a rename keeps. Like the row,
//! each reads what it shows from the row as it now stands.

use crate::settings::{self, Choice, Control as Kind, Edit, Path, Read, Secret, Unnamed};
use leptos::prelude::*;
use serde_json::Value;
use skyhook_base::{decode::SecretSource, enums::NamedEnum as _};

use super::{
    Button, Cell, Column, Content, Control, DataTable, Disclosure, Field, FieldNote, Frame,
    IconName, ItemList, Opt, Row, Select, SettingFolds, SettingRows, Size, Source, Span, Variant,
    Width, by_place,
    setting_rows::{Held, Look},
};

/// A choice's options, after the one that leaves it out, in `left`'s words.
pub(super) fn with_left(left: &str, options: &[Choice]) -> Vec<Opt> {
    std::iter::once(Opt::new("", left))
        .chain(options.iter().map(|option| Opt {
            group: option.group.clone(),
            ..Opt::new(option.name.clone(), option.label.clone())
        }))
        .collect()
}

/// A name field, as tall as `size` says: what is typed is given as the name, unless it is
/// held by another or is none, which the field then says under what was typed.
pub(super) fn rename(
    id: String,
    size: Size,
    value: Signal<String>,
    needed: Signal<bool>,
    note: Signal<Option<String>>,
    edit: Callback<Edit, Result<(), Unnamed>>,
) -> impl IntoView {
    let refused = RwSignal::new(None::<(String, Unnamed)>);
    let shown = Signal::derive(move || match refused.get() {
        Some((typed, _)) => typed,
        None => value.get(),
    });
    let error = Signal::derive(move || match refused.get() {
        Some((_, unnamed)) => Some(unnamed.to_string()),
        None => note.get(),
    });
    view! {
        <Field
            id=id
            value=shown
            placeholder="Required"
            mono=true
            size=size
            needed=needed
            error=error
            on_change=move |next: String| match edit.run(Edit::Rename(next.clone())) {
                Ok(()) => refused.set(None),
                Err(unnamed) => refused.set(Some((next, unnamed))),
            }
        />
    }
}

/// The name of an entry of a mapping whose names each name another entry: a choice of
/// those `keys` offers, the one it has among them; choosing one renames the entry.
pub(super) fn pick_name(
    id: String,
    size: Size,
    value: Signal<String>,
    keys: Signal<Vec<Choice>>,
    note: Signal<Option<String>>,
    edit: Callback<Edit, Result<(), Unnamed>>,
) -> impl IntoView {
    let options = Signal::derive(move || {
        let held = value.get();
        let mut options = keys.with(|keys| {
            Vec::from_iter(
                keys.iter()
                    .map(|key| Opt::new(key.name.clone(), key.label.clone())),
            )
        });
        if !options.iter().any(|option| option.value == held) {
            options.insert(0, Opt::new(held.clone(), held));
        }
        options
    });
    let refused = RwSignal::new(None::<Unnamed>);
    let error = Signal::derive(move || {
        refused
            .get()
            .map(|unnamed| unnamed.to_string())
            .or_else(|| note.get())
    });
    view! {
        <Field
            id=id
            control=Control::Select
            options=options
            value=value
            mono=true
            size=size
            error=error
            on_change=move |next: String| refused.set(edit.run(Edit::Rename(next)).err())
        />
    }
}

/// A list's items, the kinds they may be, and what its field says while empty.
type Listing = (
    Signal<Vec<settings::Item>>,
    Signal<Vec<Choice>>,
    Signal<Option<String>>,
);

pub(super) fn list(
    id: String,
    (items, kinds, placeholder): Listing,
    mono: bool,
    disabled: Signal<bool>,
    put: impl Fn(Edit) + Clone + Send + Sync + 'static,
) -> impl IntoView {
    let add = {
        let put = put.clone();
        move |item: settings::Item| {
            let mut next: Vec<Value> =
                items.with_untracked(|items| items.iter().map(settings::Item::value).collect());
            next.push(item.value());
            put(Edit::Put(Value::from(next)));
        }
    };
    let remove = move |at: usize| {
        let next: Vec<Value> = items.with_untracked(|items| {
            (items.iter().enumerate())
                .filter(|(i, _)| *i != at)
                .map(|(_, item)| item.value())
                .collect()
        });
        put(if next.is_empty() {
            Edit::Clear
        } else {
            Edit::Put(Value::from(next))
        });
    };
    view! {
        <ItemList
            id=id
            items=items
            kinds=kinds
            placeholder=placeholder
            mono=mono
            disabled=disabled
            on_add=add
            on_remove=remove
        />
    }
}

/// A secret's field: typed here, or read from one of the sources its entry offers, as a
/// text or as words given one by one.
pub(super) fn secret_field(
    id: String,
    secret: Signal<Secret>,
    note: Signal<Option<String>>,
    put: impl Fn(Edit) + Clone + Send + Sync + 'static,
) -> impl IntoView {
    let sources = Signal::derive(move || {
        secret.with(|secret| {
            (secret.sources.iter())
                .map(|source| Source {
                    name: source.kind.as_str().to_owned(),
                    label: source.label.clone(),
                    asks: Secret::asks(Some(source.kind)).to_owned(),
                })
                .collect::<Vec<_>>()
        })
    });
    let source = Signal::derive(move || {
        secret.with(|secret| secret.source.map(|kind| kind.as_str().to_owned()))
    });
    let words = Memo::new(move |_| secret.with(|secret| matches!(secret.read, Read::Words(_))));
    let text = Signal::derive(move || {
        secret.with(|secret| match &secret.read {
            Read::Text(text) => text.clone(),
            Read::Words(words) => words.join(" "),
        })
    });
    let placeholder = Signal::derive(move || {
        secret.with(|secret| (secret.kept && secret.source.is_none()).then(|| "Set".to_owned()))
    });
    let typed = {
        let put = put.clone();
        move |next: String| {
            let secret = secret.get_untracked();
            put(secret.written(secret.source, Read::Text(next)));
        }
    };
    let picked = {
        let put = put.clone();
        move |next: Option<String>| {
            let secret = secret.get_untracked();
            let kind = next.as_deref().and_then(SecretSource::parse);
            put(secret.written(kind, secret.blank(kind)));
        }
    };
    let listed = Signal::derive(move || {
        secret.with(|secret| match &secret.read {
            Read::Words(words) => (words.iter())
                .map(|word| settings::Item {
                    kind: None,
                    text: word.clone(),
                })
                .collect(),
            Read::Text(_) => Vec::new(),
        })
    });
    let write_words = move |next: Vec<String>| {
        let secret = secret.get_untracked();
        put(secret.written(secret.source, Read::Words(next)));
    };
    view! {
        <span class="setting-rows-secret">
            {move || match words.get() {
                false => view! {
                    <Field
                        id=id.clone()
                        control=Control::Secret
                        sources=sources
                        asks=Secret::asks(None).to_owned()
                        value=text
                        source=source
                        placeholder=placeholder
                        size=Size::Toolbar
                        error=note
                        on_change=typed.clone()
                        on_source=picked.clone()
                    />
                }
                .into_any(),
                true => {
                    let write_words = write_words.clone();
                    let add = {
                        let write_words = write_words.clone();
                        move |item: settings::Item| {
                            let mut next: Vec<String> = listed.with_untracked(|items| items.iter().map(|item| item.text.clone()).collect());
                            next.push(item.text);
                            write_words(next);
                        }
                    };
                    let remove = move |at: usize| {
                        let next: Vec<String> = listed.with_untracked(|items| {
                            (items.iter().enumerate()).filter(|(i, _)| *i != at).map(|(_, item)| item.text.clone()).collect()
                        });
                        write_words(next);
                    };
                    let picked = picked.clone();
                    view! {
                        <span class="setting-rows-source">
                            <Select
                                options=Signal::derive(move || sources.with(|sources| super::field::sourced(sources)))
                                value=Signal::derive(move || source.get().unwrap_or_default())
                                size=Size::Toolbar
                                on_change=move |next: String| picked((!next.is_empty()).then_some(next))
                            />
                        </span>
                        <ItemList id=id.clone() items=listed mono=true on_add=add on_remove=remove/>
                        {move || note.get().map(|text| view! { <FieldNote text error=true/> })}
                    }
                    .into_any()
                }
            }}
        </span>
    }
}

/// The names of the entries of a row of values or entries by name.
fn named(kind: &Kind) -> Option<Vec<String>> {
    let names = |entries: &mut dyn Iterator<Item = &String>| entries.cloned().collect();
    match kind {
        Kind::Texts { entries, .. } => Some(names(&mut entries.iter().map(|(name, _)| name))),
        Kind::Secrets { entries, .. } => Some(names(&mut entries.iter().map(|(name, _)| name))),
        Kind::Entries { entries, .. } => Some(names(&mut entries.iter().map(|(name, _)| name))),
        _ => None,
    }
}

/// What the names of a row of values or entries by name are called.
fn key_of(kind: &Kind) -> Option<String> {
    match kind {
        Kind::Texts { key, .. } | Kind::Secrets { key, .. } => Some(key.clone()),
        Kind::Entries { key, called, .. } => Some(called.clone().unwrap_or_else(|| key.clone())),
        _ => None,
    }
}

/// What one of a row of values by name is called as a person adds one: as its mapping
/// calls it, else as its names are called.
fn called_of(kind: &Kind) -> Option<String> {
    match kind {
        Kind::Texts {
            called: Some(called),
            ..
        } => Some(called.clone()),
        kind => key_of(kind),
    }
}

/// Values by name as a table: each name a field that renames it, its value's control, and
/// its remove button; then the button that adds one more. A row is the entry at its place,
/// which a rename keeps.
pub(super) fn pairs(held: &Held, path: Path, look: &Look) -> AnyView {
    let on_edit = look.on_edit;
    let attention = look.placed.attention;
    let id = held.id.clone();
    let called = held.reading(called_of);
    let count = held.reading(|kind| named(kind).map(|names| names.len()));
    let keys = held.reading(|kind| match kind {
        Kind::Texts { keys, .. } => Some(keys.clone()),
        _ => None,
    });
    let ordered = held
        .now(|kind| match kind {
            Kind::Texts { ordered, .. } => Some(*ordered),
            _ => None,
        })
        .unwrap_or_default();
    let rows = {
        let (held, whole) = (held.clone(), path.clone());
        by_place(
            move || count.get(),
            move |at| {
                let name =
                    held.reading(move |kind| named(kind).and_then(|names| names.get(at).cloned()));
                // Where the entry at this place is when an edit is made of it.
                let place = {
                    let (held, whole) = (held.clone(), whole.clone());
                    move || {
                        let mut path = whole.clone();
                        path.extend(held.now(named).and_then(|names| names.get(at).cloned()));
                        path
                    }
                };
                let edit = {
                    let place = place.clone();
                    Callback::new(move |edit: Edit| on_edit.run((place(), edit)))
                };
                let put = {
                    let place = place.clone();
                    move |edit: Edit| {
                        let _ = on_edit.run((place(), edit));
                    }
                };
                let id = format!("{id}-{at}");
                let rename_view = {
                    let id = id.clone();
                    ViewFn::from(move || match keys.with_untracked(Option::is_some) {
                        true => {
                            let keys = Signal::derive(move || keys.get().unwrap_or_default());
                            pick_name(
                                id.clone(),
                                Size::Row,
                                name,
                                keys,
                                Signal::stored(None),
                                edit,
                            )
                            .into_any()
                        }
                        false => rename(
                            id.clone(),
                            Size::Row,
                            name,
                            Signal::stored(false),
                            Signal::stored(None),
                            edit,
                        )
                        .into_any(),
                    })
                };
                let value_view = {
                    let (held, put) = (held.clone(), put.clone());
                    ViewFn::from(move || value(&held, at, format!("{id}-value"), put.clone()))
                };
                // An ordered row's entry moves by one place: the whole mapping is written again
                // in its new order.
                let moved = {
                    let (held, whole) = (held.clone(), whole.clone());
                    move |by: isize| {
                        let Some(mut entries) = held.now(|kind| match kind {
                            Kind::Texts { entries, .. } => Some(entries.clone()),
                            _ => None,
                        }) else {
                            return;
                        };
                        let Some(to) = at.checked_add_signed(by).filter(|to| *to < entries.len())
                        else {
                            return;
                        };
                        entries.swap(at, to);
                        let map = (entries.into_iter())
                            .map(|(name, text)| (name, Value::String(text)))
                            .collect();
                        let _ = on_edit.run((whole.clone(), Edit::Put(Value::Object(map))));
                    }
                };
                let remove = {
                    let whole = whole.clone();
                    let place = place.clone();
                    ViewFn::from(move || {
                        let (put, whole) = (put.clone(), whole.clone());
                        let place = place.clone();
                        let attention = move || super::setting_rows::attending(attention, &place());
                        let moves = ordered.then(|| {
                            let (up, down) = (moved.clone(), moved.clone());
                            view! {
                                <Button
                                    label="Move up"
                                    variant=Variant::Ghost
                                    size=Size::Row
                                    icon=IconName::ArrowUp
                                    icon_only=true
                                    disabled=Signal::derive(move || at == 0)
                                    on_press=move |()| up(-1)
                                />
                                <Button
                                    label="Move down"
                                    variant=Variant::Ghost
                                    size=Size::Row
                                    icon=IconName::ArrowDown
                                    icon_only=true
                                    disabled=Signal::derive(move || at + 1 >= count.get())
                                    on_press=move |()| down(1)
                                />
                            }
                        });
                        view! {
                            <span class="setting-rows-remove">
                                {attention}
                                {moves}
                                <Button
                                    label="Remove"
                                    variant=Variant::Ghost
                                    size=Size::Row
                                    icon=IconName::Close
                                    icon_only=true
                                    on_press=move |()| match count.get_untracked() {
                                        // The last one removed leaves the setting as it was before any.
                                        1 => {
                                            let _ = on_edit.run((whole.clone(), Edit::Clear));
                                        }
                                        _ => put(Edit::Clear),
                                    }
                                />
                            </span>
                        }
                        .into_any()
                    })
                };
                Row::new(
                    at.to_string(),
                    vec![
                        Cell::of(Content::view(rename_view)),
                        Cell::of(Content::view(value_view)),
                        Cell::of(Content::view(remove)),
                    ],
                )
            },
        )
    };
    // The name the next entry added takes: none once each name offered is held.
    let free = held.reading(|kind| {
        let keys = match kind {
            Kind::Texts { keys, .. } => keys.as_deref(),
            _ => None,
        };
        named(kind).map(|names| settings::unused(keys, &names, "NAME_"))
    });
    let add = Callback::new(move |()| {
        let Some(name) = free.get_untracked() else {
            return;
        };
        let mut at = path.clone();
        at.push(name);
        let _ = on_edit.run((at, Edit::Put(Value::String(String::new()))));
    });
    view! {
        <div class="setting-rows-table" class:setting-rows-table-empty=move || count.get() == 0>
            <DataTable
                key=held.id.clone()
                head=false
                dense=true
                frame=Frame::List
                // An ordered row's entries keep their own widths, its marks and moves taking the rest.
                columns=match ordered {
                    true => vec![
                        Column::new("name", "", Width::Px(200)),
                        Column::new("value", "", Width::Px(320)),
                        Column { right: true, ..Column::new("remove", "", Width::Fr(1.0)) },
                    ],
                    false => vec![
                        Column::new("name", "", Width::Fr(1.0)),
                        Column::new("value", "", Width::Fr(2.0)),
                        Column { right: true, ..Column::new("remove", "", Width::Px(32)) },
                    ],
                }
                rows=rows
            />
            {move || free.with(Option::is_some).then(|| view! {
                <span class="setting-rows-add">
                    <Button label=Signal::derive(move || adding(&called.get())) variant=Variant::Text size=Size::Row icon=IconName::Plus on_press=add/>
                </span>
            })}
        </div>
    }
    .into_any()
}

/// Words by name, read and not written: each name beside its words, a row each.
pub(super) fn listed_pairs(held: &Held) -> AnyView {
    let listed = held.reading(|kind| match kind {
        Kind::Texts {
            entries, writing, ..
        } => Some((entries.clone(), writing.is_machine())),
        Kind::Secrets { entries, .. } => Some((
            (entries.iter())
                .map(|(name, secret)| (name.clone(), secret.words()))
                .collect(),
            false,
        )),
        _ => None,
    });
    let rows = Signal::derive(move || {
        let (entries, machine) = listed.get();
        let words = |text: String| match machine {
            true => Span::new(text).mono(),
            false => Span::new(text),
        };
        // Rows read and not written are known by their place.
        (entries.into_iter().enumerate())
            .map(|(at, (name, text))| {
                let cells = vec![
                    Cell::text([Span::new(name).mono()]),
                    Cell::text([words(text)]),
                ];
                Row::new(at.to_string(), cells)
            })
            .collect::<Vec<_>>()
    });
    view! {
        <div class="setting-rows-table">
            <DataTable
                key=held.id.clone()
                head=false
                dense=true
                frame=Frame::List
                columns=vec![Column::new("name", "", Width::Px(200)), Column::new("value", "", Width::Fr(1.0))]
                rows=rows
            />
        </div>
    }
    .into_any()
}

/// The control of the value at place `at` of a row of values by name: a text, or a secret.
fn value(
    held: &Held,
    at: usize,
    id: String,
    put: impl Fn(Edit) + Clone + Send + Sync + 'static,
) -> AnyView {
    let secret = held.reading(move |kind| match kind {
        Kind::Secrets { entries, .. } => entries.get(at).map(|(_, secret)| secret.clone()),
        _ => None,
    });
    match held
        .now(|kind| Some(matches!(kind, Kind::Secrets { .. })))
        .unwrap_or_default()
    {
        true => secret_field(id, secret, Signal::stored(None), put).into_any(),
        false => {
            let text = held.reading(move |kind| match kind {
                Kind::Texts { entries, .. } => entries.get(at).map(|(_, text)| text.clone()),
                _ => None,
            });
            let mono = held
                .now(|kind| match kind {
                    Kind::Texts { writing, .. } => Some(writing.is_machine()),
                    _ => None,
                })
                .unwrap_or(true);
            view! {
                <Field
                    id=id
                    value=text
                    mono=mono
                    size=Size::Row
                    on_change=move |next: String| put(Edit::Put(Value::String(next)))
                />
            }
            .into_any()
        }
    }
}

/// Entries by name, each a form of its own that opens under its name.
pub(super) fn entries(held: &Held, path: Path, look: &Look) -> impl IntoView + use<> {
    let open = RwSignal::new(Vec::<usize>::new());
    let count = held.reading(|kind| named(kind).map(|names| names.len()));
    let key = held.reading(key_of);
    let shown = {
        let (held, path, look) = (held.clone(), path.clone(), look.clone());
        move || {
            (0..count.get())
                .map(|at| {
                    let entry = held.reading(move |kind| match kind {
                        Kind::Entries { entries, .. } => entries.get(at).cloned(),
                        _ => None,
                    });
                    let name = Signal::derive(move || entry.with(|(name, _)| name.clone()));
                    let is_open = Signal::derive(move || open.with(|open| open.contains(&at)));
                    let remove_path = path.clone();
                    let on_edit = look.on_edit;
                    let rows = Signal::derive(move || entry.with(|(_, form)| form.rows.clone()));
                    let folds = Signal::derive(move || entry.with(|(_, form)| form.folds.clone()));
                    let notes = look.notes;
                    let placed = look.placed.clone();
                    view! {
                        <div class="setting-rows-entry">
                            <div class="setting-rows-entry-head">
                                <Disclosure
                                    summary=Signal::derive(move || vec![Span::new(name.get()).mono().strong()])
                                    open=is_open
                                    size=Size::Toolbar
                                    on_toggle=move |next: bool| open.update(|open| match next {
                                        true => open.push(at),
                                        false => open.retain(|held| *held != at),
                                    })
                                />
                                <Button
                                    label="Remove"
                                    variant=Variant::Ghost
                                    size=Size::Row
                                    icon=IconName::Close
                                    icon_only=true
                                    on_press=move |()| {
                                        let mut at_path = remove_path.clone();
                                        at_path.push(name.get_untracked());
                                        let _ = on_edit.run((at_path, Edit::Clear));
                                    }
                                />
                            </div>
                            {move || is_open.get().then(|| view! {
                                <div class="setting-rows-entry-body">
                                    <SettingRows rows=rows key=name notes=notes placed=placed.clone() on_edit=on_edit/>
                                    <SettingFolds folds=folds notes=notes placed=placed.clone() on_edit=on_edit/>
                                </div>
                            })}
                        </div>
                    }
                })
                .collect_view()
        }
    };
    let on_edit = look.on_edit;
    let add = {
        let held = held.clone();
        move |item: settings::Item| {
            if !held.now(named).unwrap_or_default().contains(&item.text) {
                let mut at = path.clone();
                at.push(item.text);
                let _ = on_edit.run((at, Edit::Put(Value::Object(serde_json::Map::new()))));
            }
        }
    };
    view! {
        <div class="setting-rows-entries">
            {shown}
            <span class="setting-rows-add">
                <ItemList
                    items=Vec::new()
                    placeholder=Signal::derive(move || Some(adding(&key.get())))
                    mono=true
                    on_add=add
                    on_remove=|_| {}
                />
            </span>
        </div>
    }
}

/// The words of the button or field that adds one more of what `key` names.
pub(super) fn adding(key: &str) -> String {
    let named = key.to_lowercase();
    let article = match named.starts_with(['a', 'e', 'i', 'o', 'u']) {
        true => "an",
        false => "a",
    };
    format!("Add {article} {named}")
}
