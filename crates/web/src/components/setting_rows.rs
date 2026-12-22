//! One setting per row, as its entry's schema draws it: its label, its control, None and
//! Clear only where the setting has them, and what the server refused of it under it. A
//! wide control takes the rest of the row; a narrow pane puts the control under its label.
//! What a person does to a row is told as an edit at its path; a name that is not given
//! stays where it was typed, saying why.
//!
//! A row is drawn once for as long as its path and the kind of its control stand: that is
//! all its drawing is given. Everything it shows, its words, choices and placeholders as
//! much as its value, is read from the row as it now stands through [`Held::reading`], so
//! nothing it draws goes stale, and a field being typed in is never drawn again under the
//! person typing.

use std::sync::Arc;

use crate::settings::{self, Control as Kind, Edit, Path, Setting, State, Unnamed};
use leptos::prelude::*;
use serde_json::Value;
use skyhook_base::decode::Writing;
use skyhook_display::code::Language;

use super::{
    Button, ChoiceField, CodeEditor, Control, Field, FieldNote, Glyph, Icon, IconName, Opt,
    SectionLabel, SettingTable, Size, StateGlyph, Tone, Variant,
    setting_controls::{
        entries, list, listed_pairs, pairs, pick_name, rename, secret_field, with_left,
    },
};

/// Where rows are drawn: whether their pane's tabs count how many settings are set, where a
/// setting set reads as set and is cleared by its own mark; and where their entry is, in
/// words, which the line above a text of many lines names it by.
#[derive(Clone, Debug, Default)]
pub struct Placed {
    pub counted: bool,
    pub located: Option<String>,
    /// What needs attention, at the setting it is of, which says so at its end.
    pub attention: Signal<Notes>,
}

/// What a row tells of an edit, and hears back: a name that is not given, and why.
pub type OnEdit = Callback<(Path, Edit), Result<(), Unnamed>>;

/// What the server refused of an entry: what it said of each setting, at its path.
pub type Notes = Vec<(Path, String)>;

#[component]
pub fn SettingRows(
    #[prop(into)] rows: Signal<Vec<Setting>>,
    /// What its rows' ids are made from.
    #[prop(into)]
    key: Signal<String>,
    #[prop(optional, into)] notes: Signal<Notes>,
    /// The entry is read and not written here: each row is its words.
    #[prop(optional)]
    read_only: bool,
    #[prop(optional)] placed: Placed,
    #[prop(into)] on_edit: OnEdit,
) -> impl IntoView {
    // The rows' ids are fixed for their life.
    let prefix = key.with_untracked(|key| super::slug(key));
    let drawn = Memo::new(move |_| {
        rows.with(|rows| {
            (rows.iter())
                .map(|row| (row.path.clone(), Drawn::of(&row.control, read_only)))
                .collect::<Vec<_>>()
        })
    });
    let look = Look {
        prefix,
        notes,
        on_edit,
        placed,
    };
    view! {
        <div role="group" class="setting-rows" class:setting-rows-empty=move || rows.with(Vec::is_empty)>
            <For each=move || drawn.get() key=Clone::clone let:held>
                {
                    let (path, drawn) = held;
                    let current = {
                        let path = path.clone();
                        Memo::new(move |_| {
                            rows.with(|rows| {
                                (rows.iter())
                                    .find(|row| row.path == path && Drawn::of(&row.control, read_only) == drawn)
                                    .cloned()
                            })
                        })
                    };
                    draw(current, drawn, path, look.clone())
                }
            </For>
        </div>
    }
}

/// How the rows of one group are drawn.
#[derive(Clone)]
pub(super) struct Look {
    pub(super) prefix: String,
    pub(super) notes: Signal<Notes>,
    pub(super) on_edit: OnEdit,
    pub(super) placed: Placed,
}

/// The kind of control a row draws: with its path, what the row's drawing stands on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Drawn {
    /// Its words, read and not written.
    Fixed,
    /// Words by name, read and not written: a row each.
    Listed,
    Name,
    Number,
    Document,
    Words,
    Text,
    Select,
    Toggle,
    Checks,
    List,
    Secret,
    Choose,
    Either,
    Whole,
    Texts,
    Secrets,
    Entries,
    Table,
}

/// How a row lays out its control.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// Beside its label, no wider than a field.
    Field,
    /// Beside its label, to the row's end.
    Wide,
    /// Under its label, the row's whole width.
    Under,
    /// The whole row, its label unseen: a table names itself.
    Full,
}

impl Drawn {
    pub(super) fn of(control: &Kind, read_only: bool) -> Self {
        match (control, read_only) {
            (Kind::Texts { .. } | Kind::Secrets { .. }, true) => Self::Listed,
            (_, true) | (Kind::Fixed { .. } | Kind::Link { .. }, _) => Self::Fixed,
            (Kind::Name(_), _) => Self::Name,
            (Kind::Text { number: true, .. }, _) => Self::Number,
            (Kind::Text { writing, .. }, _) => match writing {
                Writing::Document => Self::Document,
                Writing::Words => Self::Words,
                Writing::Machine => Self::Text,
            },
            (Kind::Select { .. }, _) => Self::Select,
            (Kind::Toggle { .. }, _) => Self::Toggle,
            (Kind::Checks { .. }, _) => Self::Checks,
            (Kind::List { .. }, _) => Self::List,
            (Kind::Secret(_), _) => Self::Secret,
            (Kind::Choose { .. }, _) => Self::Choose,
            (Kind::Either { .. }, _) => Self::Either,
            (Kind::Whole { .. }, _) => Self::Whole,
            (Kind::Texts { .. }, _) => Self::Texts,
            (Kind::Secrets { .. }, _) => Self::Secrets,
            (Kind::Entries { .. }, _) => Self::Entries,
            (Kind::Table { .. }, _) => Self::Table,
        }
    }

    /// How the row lays out its control, and whether its label sits at the control's top.
    fn reach(self) -> (Reach, bool) {
        match self {
            Self::Checks
            | Self::List
            | Self::Texts
            | Self::Listed
            | Self::Secrets
            | Self::Entries => (Reach::Wide, true),
            Self::Document => (Reach::Under, true),
            Self::Table => (Reach::Full, true),
            _ => (Reach::Field, false),
        }
    }

    /// The control draws the server's note itself, as a field does.
    fn notes_itself(self) -> bool {
        matches!(
            self,
            Self::Name
                | Self::Number
                | Self::Words
                | Self::Text
                | Self::Select
                | Self::Choose
                | Self::Secret
                | Self::Whole
        )
    }
}

/// What a row's controls hold of it: the row as it now stands, which they read only
/// through [`Held::reading`] and [`Held::now`], and what is fixed for its life.
#[derive(Clone)]
pub(super) struct Held {
    current: Memo<Option<Setting>>,
    pub(super) id: String,
    needed: Signal<bool>,
    pub(super) note: Signal<Option<String>>,
    edit: Callback<Edit, Result<(), Unnamed>>,
}

impl Held {
    /// A table cell keeps its place through renames, so both notes and edits
    /// use the current path rather than the path it started with.
    pub(super) fn new(
        current: Memo<Option<Setting>>,
        id: String,
        notes: Signal<Notes>,
        on_edit: OnEdit,
    ) -> Self {
        let needed = Signal::derive(move || {
            current.with(|row| row.as_ref().is_some_and(|row| row.state == State::Needed))
        });
        let note = Signal::derive(move || {
            current.with(|row| {
                let path = &row.as_ref()?.path;
                let said = notes.with(|notes| {
                    notes
                        .iter()
                        .filter(|(at, _)| at == path)
                        .map(|(_, said)| said.clone())
                        .collect::<Vec<_>>()
                });
                (!said.is_empty()).then(|| said.join(" "))
            })
        });
        let edit = Callback::new(move |edit| {
            let path = current.with_untracked(|row| row.as_ref().map(|row| row.path.clone()));
            path.map_or(Ok(()), |path| on_edit.run((path, edit)))
        });
        Self {
            current,
            id,
            needed,
            note,
            edit,
        }
    }

    /// What `pick` reads of the row's control as it now stands, for drawing. A memo, so
    /// what draws itself again on a change of it is not drawn again for a change of
    /// anything else.
    pub(super) fn reading<T: Default + PartialEq + Send + Sync + 'static>(
        &self,
        pick: impl Fn(&Kind) -> Option<T> + Send + Sync + 'static,
    ) -> Signal<T> {
        let current = self.current;
        Memo::new(move |_| {
            current
                .with(|row| row.as_ref().and_then(|row| pick(&row.control)))
                .unwrap_or_default()
        })
        .into()
    }

    /// What `pick` reads of the row's control as it stands at this moment, for a
    /// handler as it runs.
    pub(super) fn now<T>(&self, pick: impl Fn(&Kind) -> Option<T>) -> Option<T> {
        (self.current).with_untracked(|row| row.as_ref().and_then(|row| pick(&row.control)))
    }

    pub(super) fn put(&self) -> impl Fn(Edit) + Clone + Send + Sync + 'static + use<> {
        let edit = self.edit;
        move |next| {
            let _ = edit.run(next);
        }
    }
}

fn draw(current: Memo<Option<Setting>>, drawn: Drawn, path: Path, look: Look) -> AnyView {
    let row = move |pick: fn(&Setting) -> bool| {
        Signal::derive(move || current.with(|row| row.as_ref().is_some_and(pick)))
    };
    let label: Signal<String> = Memo::new(move |_| {
        current.with(|row| {
            row.as_ref()
                .map(|row| row.label.clone())
                .unwrap_or_default()
        })
    })
    .into();
    let state = Signal::derive(move || {
        current.with(|row| row.as_ref().map_or(State::Left, |row| row.state))
    });
    // A record sent or not as a whole offers its none among its choices.
    let nullable = row(|row| row.nullable && !matches!(row.control, Kind::Whole { .. }));
    let required = row(|row| row.required);
    let key = path.last().cloned().unwrap_or_else(|| "name".to_owned());
    let id = match path.is_empty() {
        true => format!("{}-name", look.prefix),
        false => format!("{}-{}", look.prefix, path.join("-")),
    };
    let held = Held::new(current, id.clone(), look.notes, look.on_edit);
    let (needed, note, edit) = (held.needed, held.note, held.edit);
    let set = Signal::derive(move || matches!(state.get(), State::Set | State::Null));
    // A setting a tab counts as set reads as set, and is cleared back to what leaving it
    // out gives by its own mark; elsewhere a setting is emptied, chosen or removed in its
    // control, and no label stands out for it.
    let counted = look.placed.counted;
    let emphasised = Signal::derive(move || counted && set.get() && !required.get());
    let none_on = Signal::derive(move || state.get() == State::Null);
    let usable = RwSignal::new(drawn != Drawn::Document);
    let clearable = Signal::derive(move || usable.get() && emphasised.get());
    let (look_attention, attention_path) = (look.placed.attention, path.clone());
    if drawn == Drawn::Fixed {
        let words = held.words();
        let href = held.reading(|kind| match kind {
            Kind::Link { href, .. } => Some(href.clone()),
            _ => None,
        });
        let beneath = held.reading(|kind| match kind {
            Kind::Fixed { beneath, .. } => Some(beneath.clone()),
            _ => None,
        });
        // A name or words a machine reads, read and not written, keep their face; nothing
        // in their place is said in words.
        let mono = held.reading(|kind| {
            Some(match kind {
                Kind::Name(_) => true,
                Kind::Text {
                    writing: Writing::Machine,
                    number: false,
                    text,
                    placeholder,
                } => !text.is_empty() || placeholder.is_some(),
                Kind::List { mono, items, .. } => *mono && !items.is_empty(),
                _ => false,
            })
        });
        let body = match href.with_untracked(String::is_empty) {
            true => view! {
                <span id=id.clone() class="setting-rows-fixed" class:setting-rows-fixed-mono=mono>
                    <span>{words}</span>
                    {move || beneath.get().map(|beneath| view! { <span class="setting-rows-beneath">{beneath}</span> })}
                </span>
            }
            .into_any(),
            false => view! { <a id=id.clone() class="setting-rows-fixed setting-rows-link" href=href>{words}</a> }.into_any(),
        };
        return line(
            &key,
            &id,
            label,
            Reach::Field,
            false,
            needed,
            emphasised,
            body,
            None,
        );
    }
    let (reach, top) = drawn.reach();
    let attention = {
        let (attention, path) = (look_attention, attention_path);
        move || attending(attention, &path)
    };
    let end = move || {
        let attention = attention.clone();
        let none = (usable.get() && nullable.get()).then(|| {
            let on = none_on.get();
            view! {
                <Button
                    label="None"
                    variant=Variant::Ghost
                    size=Size::Row
                    pressed=on
                    on_press=move |()| {
                        let _ = edit.run(if on { Edit::Clear } else { Edit::Put(Value::Null) });
                    }
                />
            }
        });
        let clear = clearable.get().then(|| {
            view! {
                <Button
                    label="Clear"
                    variant=Variant::Ghost
                    size=Size::Row
                    icon=IconName::Close
                    icon_only=true
                    on_press=move |()| {
                        let _ = edit.run(Edit::Clear);
                    }
                />
            }
        });
        view! { <div class="setting-rows-end">{attention}{none}{clear}</div> }.into_any()
    };
    if drawn == Drawn::Checks {
        return checks(&held, label, &key, emphasised, end);
    }
    let body = control_view(drawn, &held, label, none_on, usable, path, &look);
    let notes = (!drawn.notes_itself()).then_some(note);
    let body = view! {
        {body}
        {move || notes.and_then(|note| note.get()).map(|text| view! { <FieldNote text error=true/> })}
    }
    .into_any();
    // A table takes the whole row, and its entries are each removed on their own.
    let end = (reach != Reach::Full).then(|| end.into_any());
    line(&key, &id, label, reach, top, needed, emphasised, body, end)
}

/// A row: its label, then its control, then its None and Clear.
#[allow(clippy::too_many_arguments)]
fn line(
    key: &str,
    id: &str,
    label: Signal<String>,
    reach: Reach,
    top: bool,
    needed: Signal<bool>,
    set: Signal<bool>,
    body: AnyView,
    end: Option<AnyView>,
) -> AnyView {
    view! {
        <div
            data-setting=key.to_owned()
            class="setting-rows-row"
            class:setting-rows-top=top
            class:setting-rows-wide=reach == Reach::Wide
            class:setting-rows-full=reach == Reach::Full
            class:setting-rows-under=reach == Reach::Under
        >
            <label for=id.to_owned() class="setting-rows-label" class:setting-rows-set=set class:setting-rows-needed=needed>
                {move || needed.get().then(|| view! { <Icon icon=IconName::Diamond size=8 tone=Tone::Warn/> })}
                {match reach {
                    // A text of many lines closes its entry as a section of its own.
                    Reach::Under => view! { <SectionLabel text=label level=None/> }.into_any(),
                    _ => view! { <span class="setting-rows-words">{label}</span> }.into_any(),
                }}
            </label>
            <div class="setting-rows-control">{body}</div>
            {end}
        </div>
    }
    .into_any()
}

/// Options checked or not: those the core offers on the setting's row, then those each
/// product offers on a row under its name.
fn checks(
    held: &Held,
    label: Signal<String>,
    key: &str,
    set: Signal<bool>,
    end: impl Fn() -> AnyView + Clone + Send + Sync + 'static,
) -> AnyView {
    let options = held.reading(|kind| match kind {
        Kind::Checks { options } => Some(options.clone()),
        _ => None,
    });
    let groups = Memo::new(move |_| {
        options.with(|options| {
            let mut groups: Vec<Option<String>> = Vec::new();
            for (choice, _) in options {
                if !groups.contains(&choice.group) {
                    groups.push(choice.group.clone());
                }
            }
            groups
        })
    });
    let (held, key) = (held.clone(), key.to_owned());
    let lines = move || {
        (groups.get().into_iter().enumerate())
            .map(|(at, group)| {
                let label = match group.clone() {
                    Some(group) => Signal::stored(group),
                    None => label,
                };
                let id = match &group {
                    None => held.id.clone(),
                    Some(group) => format!("{}-{}", held.id, super::slug(group)),
                };
                let key = group.as_deref().map_or_else(|| key.clone(), super::slug);
                let put = held.put();
                let shown = {
                    let id = id.clone();
                    move || {
                        let options = options.get();
                        let on: Vec<String> = (options.iter())
                            .filter(|(_, on)| *on)
                            .map(|(choice, _)| choice.name.clone())
                            .collect();
                        let boxes = (options.into_iter())
                            .filter(|(choice, _)| choice.group == group)
                            .map(|(choice, checked)| {
                                let (put, on, name) = (put.clone(), on.clone(), choice.name.clone());
                                view! {
                                    <super::Check
                                        kind=super::CheckKind::Box
                                        checked=checked
                                        label=choice.label
                                        on_toggle=move |next: bool| {
                                            let mut held = on.clone();
                                            match next {
                                                true => held.push(name.clone()),
                                                false => held.retain(|held| *held != name),
                                            }
                                            put(Edit::Put(Value::from(held)));
                                        }
                                    />
                                }
                            })
                            .collect_view();
                        view! { <span id=id.clone() role="group" class="setting-rows-checks">{boxes}</span> }
                    }
                };
                let lit = if at == 0 { set } else { Signal::stored(false) };
                let end = (at == 0).then(&end);
                line(&key, &id, label, Reach::Wide, true, Signal::stored(false), lit, shown.into_any(), end)
            })
            .collect_view()
    };
    lines.into_any()
}

impl Held {
    fn text(&self) -> Signal<String> {
        self.reading(|kind| match kind {
            Kind::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
    }

    fn words(&self) -> Signal<String> {
        let current = self.current;
        Signal::derive(move || {
            current.with(|row| row.as_ref().map(Setting::words).unwrap_or_default())
        })
    }
}

/// Where the inline field is drawn determines its label, size and available choices.
pub(super) enum Place {
    Cell(Option<Signal<Vec<settings::Choice>>>),
    Row(Signal<bool>),
    Form { label: String, segmented: bool },
}

/// A labelled field in a responsive form, using the same choices, placeholders
/// and edits as a setting row. A change of value never replaces the input.
#[component]
pub fn SettingField(
    id: String,
    current: Memo<Option<Setting>>,
    #[prop(into)] notes: Signal<Notes>,
    #[prop(optional)] segmented: bool,
    #[prop(into)] on_edit: OnEdit,
) -> impl IntoView {
    let held = Held::new(current, id, notes, on_edit);
    let layout = Memo::new(move |_| {
        current.with(|row| {
            let row = row.as_ref()?;
            Some((Drawn::of(&row.control, false), row.label.clone()))
        })
    });
    move || {
        let (drawn, label) = layout.get()?;
        Some(field(drawn, &held, Place::Form { label, segmented }))
    }
}

/// The same inline controls in a full row and in a table cell. A table shows
/// anything that needs more than a field as words.
pub(super) fn field(drawn: Drawn, held: &Held, place: Place) -> AnyView {
    let (size, none_on, label, segmented, keys) = match place {
        Place::Cell(keys) => (Size::Row, Signal::stored(false), None, false, keys),
        Place::Row(none_on) => (Size::Toolbar, none_on, None, false, None),
        Place::Form { label, segmented } => (
            Size::Form,
            Signal::stored(false),
            Some(label),
            segmented,
            None,
        ),
    };
    let (id, needed, note) = (held.id.clone(), held.needed, held.note);
    let put = held.put();
    match drawn {
        Drawn::Name => {
            let value = held.reading(|kind| match kind {
                Kind::Name(name) => Some(name.clone()),
                _ => None,
            });
            match keys {
                Some(keys) => pick_name(id, size, value, keys, note, held.edit).into_any(),
                None => rename(id, size, value, needed, note, held.edit).into_any(),
            }
        }
        Drawn::Number | Drawn::Words | Drawn::Document | Drawn::Text => {
            let number = drawn == Drawn::Number;
            let placeholder = held.reading(|kind| match kind {
                Kind::Text { placeholder, .. } => Some(placeholder.clone()),
                _ => None,
            });
            view! {
                <Field
                    id=id
                    label=label
                    value=held.text()
                    placeholder=placeholder
                    mono=drawn == Drawn::Text
                    numeric=number
                    size=size
                    needed=needed
                    error=note
                    disabled=none_on
                    on_change=move |next: String| put(settings::typed(number, &next))
                />
            }
            .into_any()
        }
        Drawn::Select => view! {
            <ChoiceField
                id=id
                label=label
                segmented=segmented
                options=held.reading(|kind| match kind {
                    Kind::Select { options, left, .. } => Some(with_left(left, options)),
                    _ => None,
                })
                value=held.reading(|kind| match kind {
                    Kind::Select { value, .. } => value.clone(),
                    _ => None,
                })
                size=size
                needed=needed
                error=note
                disabled=none_on
                on_change=move |next: String| {
                    put(if next.is_empty() { Edit::Clear } else { Edit::Put(Value::String(next)) })
                }
            />
        }
        .into_any(),
        Drawn::Toggle => view! {
            <Field
                id=id
                control={if size == Size::Row { Control::Checkbox } else { Control::Switch }}
                size=size
                checked=held.reading(|kind| match kind {
                    Kind::Toggle { on } => Some(*on),
                    _ => None,
                })
                on_toggle=move |next: bool| put(Edit::Put(Value::Bool(next)))
            />
        }
        .into_any(),
        _ => view! { <span id=id>{held.words()}</span> }.into_any(),
    }
}

/// Row controls that take more space than a cell.
fn control_view(
    drawn: Drawn,
    held: &Held,
    label: Signal<String>,
    none_on: Signal<bool>,
    usable: RwSignal<bool>,
    path: Path,
    look: &Look,
) -> AnyView {
    let (id, needed, note) = (held.id.clone(), held.needed, held.note);
    let put = held.put();
    match drawn {
        Drawn::Document => {
            let path = (look.placed.located.as_ref())
                .map(|at| format!("{at} / {}", label.get_untracked()));
            let text = held.text();
            view! {
            <span class="setting-rows-document">
                <CodeEditor
                    path=path
                    language=Some(Language::Named("markdown".to_owned()))
                    text=Signal::derive(move || Arc::new(text.get()))
                    on_change={move |next: Arc<String>| put(settings::typed(false, &next))}
                    on_load=move |loaded| usable.set(loaded)
                />
            </span>
            }
            .into_any()
        }
        Drawn::Choose => view! {
            <ChoiceField
                id=id
                options=held.reading(|kind| match kind {
                    Kind::Choose { options, .. } => Some(with_left("Required", options)),
                    _ => None,
                })
                value=held.reading(|kind| match kind {
                    Kind::Choose { value, .. } => value.clone(),
                    _ => None,
                })
                size=Size::Toolbar
                needed=needed
                error=note
                on_change=move |next: String| put(if next.is_empty() { Edit::Clear } else { settings::choose(&next) })
            />
        }
        .into_any(),
        Drawn::Either => {
            let value = held.reading(|kind| match kind {
                Kind::Either { value, .. } => value.clone(),
                _ => None,
            });
            let text = held.reading(|kind| match kind {
                Kind::Either { text, .. } => text.clone(),
                _ => None,
            });
            let texts = held.reading(|kind| match kind {
                Kind::Either { texts, .. } => Some(texts.clone()),
                _ => None,
            });
            let taking = Memo::new(move |_| texts.with(|texts| value.with(|value| texts.contains(value))));
            let (pick, typed) = (put.clone(), put);
            view! {
                <span class="setting-rows-either">
                    <ChoiceField
                        id=id.clone()
                        options=held.reading(|kind| match kind {
                            Kind::Either { options, left, .. } => Some(with_left(left, options)),
                            _ => None,
                        })
                        value=value
                        size=Size::Toolbar
                        needed=needed
                        disabled=none_on
                        on_change=move |next: String| pick(texts.with_untracked(|texts| settings::either(texts, &next, "")))
                    />
                    {move || taking.get().then(|| {
                        let typed = typed.clone();
                        view! {
                            <Field
                                id=format!("{id}-value")
                                value=text
                                mono=true
                                size=Size::Toolbar
                                on_change=move |next: String| {
                                    let name = value.get_untracked();
                                    typed(texts.with_untracked(|texts| settings::either(texts, &name, &next)));
                                }
                            />
                        }
                    })}
                </span>
            }
            .into_any()
        }
        Drawn::Whole => view! {
            <ChoiceField
                id=id
                options=held.reading(|kind| match kind {
                    Kind::Whole { left } => Some(vec![Opt::left(false, left.clone()), Opt::new(true, "None")]),
                    _ => None,
                })
                value=none_on
                size=Size::Toolbar
                error=note
                on_change=move |none| put(if none { Edit::Put(Value::Null) } else { Edit::Clear })
            />
        }
        .into_any(),
        Drawn::List => {
            let items = held.reading(|kind| match kind {
                Kind::List { items, .. } => Some(items.clone()),
                _ => None,
            });
            let kinds = held.reading(|kind| match kind {
                Kind::List { kinds, .. } => Some(kinds.clone()),
                _ => None,
            });
            let placeholder = held.reading(|kind| match kind {
                Kind::List { placeholder, .. } => Some(placeholder.clone()),
                _ => None,
            });
            let mono = held
                .now(|kind| match kind {
                    Kind::List { mono, .. } => Some(*mono),
                    _ => None,
                })
                .unwrap_or(true);
            list(id, (items, kinds, placeholder), mono, none_on, put).into_any()
        }
        Drawn::Secret => {
            let secret = held.reading(|kind| match kind {
                Kind::Secret(secret) => Some(secret.clone()),
                _ => None,
            });
            secret_field(id, secret, note, put).into_any()
        }
        Drawn::Texts | Drawn::Secrets => pairs(held, path, look),
        Drawn::Listed => listed_pairs(held),
        Drawn::Entries => entries(held, path, look).into_any(),
        Drawn::Table => view! {
            <SettingTable
                label=label
                path=path
                placed=look.placed.clone()
                called=held.reading(|kind| match kind {
                    Kind::Table { called, .. } => Some(called.clone()),
                    _ => None,
                })
                keys=held.reading(|kind| match kind {
                    Kind::Table { keys, .. } => Some(keys.clone()),
                    _ => None,
                })
                columns=held.reading(|kind| match kind {
                    Kind::Table { columns, .. } => Some(columns.clone()),
                    _ => None,
                })
                entries=held.reading(|kind| match kind {
                    Kind::Table { entries, .. } => Some(entries.clone()),
                    _ => None,
                })
                notes=look.notes
                on_edit=look.on_edit
            />
        }
        .into_any(),
        _ => field(drawn, held, Place::Row(none_on)),
    }
}

/// What needs attention at `path`, said at its end.
pub(super) fn attending(attention: Signal<Notes>, path: &[String]) -> impl IntoView + use<> {
    let said = attention.with(|attention| {
        (attention.iter())
            .find(|(at, _)| at.as_slice() == path)
            .map(|(_, said)| said.clone())
    });
    said.map(|said| view! { <StateGlyph glyph=Glyph::Needs text=said size=11/> })
}
