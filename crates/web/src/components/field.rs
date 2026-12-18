//! A labelled control: text, a choice of several, a check, a switch, or a secret, which its form may let come from somewhere other than what is typed here; and
//! the line under it. Its caller owns its value, and everything it shows may change.

use leptos::prelude::*;

use super::{
    Check, CheckKind, Completes, Edge, FieldNote, Input, Opt, Segment, Segmented, Select, Size,
    Switch, slug,
};

/// Where a secret may be read from besides its value: its name, its words, and what the
/// field asks for when it is read from there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub name: String,
    pub label: String,
    pub asks: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Control {
    #[default]
    Text,
    /// One of its options.
    Select,
    /// One of its options, side by side.
    Segmented,
    Checkbox,
    Switch,
    /// A secret, typed here or read from one of its sources.
    Secret,
}

/// Where a secret may come from: typed here, or one of its `sources`.
pub(super) fn sourced(sources: &[Source]) -> Vec<Opt> {
    std::iter::once(Opt::new("", "Entered here"))
        .chain(
            sources
                .iter()
                .map(|source| Opt::new(source.name.clone(), source.label.clone())),
        )
        .collect()
}

#[component]
pub fn Field(
    /// Its words, shown above it or, for a check or a switch, beside it.
    #[prop(optional, into)]
    label: MaybeProp<String>,
    #[prop(optional)] control: Control,
    #[prop(optional, into)] value: Signal<String>,
    /// A choice's options.
    #[prop(optional, into)]
    options: Signal<Vec<Opt>>,
    #[prop(optional, into)] placeholder: MaybeProp<String>,
    #[prop(optional, into)] mono: Signal<bool>,
    /// The kind of text: `text`, `email`, `url`, `search`, `number` or `password`.
    #[prop(default = "text")]
    input_type: &'static str,
    /// Text that is a number, which a phone offers digits for.
    #[prop(optional)]
    numeric: bool,
    #[prop(optional, into)] checked: Signal<bool>,
    /// Its id, fixed for its life; else one made from its label as it is first drawn, if it
    /// has one. A shown label's id is this one's with `-label` after it.
    #[prop(optional, into)]
    id: Option<String>,
    #[prop(optional, into)] help: MaybeProp<String>,
    #[prop(optional, into)] error: MaybeProp<String>,
    /// A setting that must be written and is not.
    #[prop(optional, into)]
    needed: Signal<bool>,
    #[prop(optional)] size: Size,
    #[prop(optional, into)] disabled: Signal<bool>,
    #[prop(optional)] autocomplete: Option<&'static str>,
    /// For a secret, the sources besides its value it may be read from.
    #[prop(optional, into)]
    sources: Signal<Vec<Source>>,
    /// For a secret, what the field asks for where it is typed here.
    #[prop(optional, into)]
    asks: Signal<String>,
    /// For a secret, the source it is read from; none is its value.
    #[prop(optional, into)]
    source: Signal<Option<String>>,
    #[prop(optional, into)] on_change: Option<Callback<String>>,
    #[prop(optional, into)] on_toggle: Option<Callback<bool>>,
    #[prop(optional, into)] on_source: Option<Callback<Option<String>>>,
    /// For text, the list it completes from.
    #[prop(optional)]
    completes: Option<Completes>,
) -> impl IntoView {
    // Its id is fixed for its life, so a label that changes stays bound to its input.
    let labelled = label.get_untracked();
    let id = id.or_else(|| {
        labelled
            .as_deref()
            .map(|label| format!("f-{}", slug(label)))
    });
    let note_id = id.as_ref().map(|id| format!("{id}-note"));
    let error = Signal::derive(move || error.get().filter(|error| !error.is_empty()));
    let help = Signal::derive(move || {
        help.get()
            .filter(|help| !help.is_empty() && error.get().is_none())
    });
    let described = {
        let note_id = note_id.clone();
        Signal::derive(move || {
            (error.get().is_some() || help.get().is_some())
                .then(|| note_id.clone())
                .flatten()
        })
    };
    let edge = Signal::derive(move || match (error.get().is_some(), needed.get()) {
        (true, _) => Edge::Refused,
        (false, true) => Edge::Needed,
        (false, false) => Edge::Plain,
    });
    let changed = super::forward(on_change);
    let toggled = super::forward(on_toggle);
    let binary = matches!(control, Control::Checkbox | Control::Switch);
    // Segments are buttons of a group the id is not given to, so the label is for nothing.
    let labels = control != Control::Segmented;
    let shown = (id.as_ref())
        .filter(|_| labelled.is_some() && !binary)
        .map(|id| view! { <label id=format!("{id}-label") for=labels.then(|| id.clone()) class="field-label">{move || label.get()}</label> });
    let drawn = match control {
        Control::Text => view! {
            <Input
                id=id.clone()
                value=value
                kind=input_type
                placeholder=placeholder
                size=size
                mono=mono
                numeric=numeric
                edge=edge
                described=described
                disabled=disabled
                autocomplete=autocomplete
                on_input=changed
                completes=completes
            />
        }
        .into_any(),
        Control::Select => view! {
            <Select
                id=id.clone()
                options=options
                value=value
                size=size
                mono=mono
                edge=edge
                described=described
                disabled=disabled
                on_change=changed
            />
        }
        .into_any(),
        Control::Segmented => {
            let segments = Signal::derive(move || {
                options.with(|options| {
                    (options.iter())
                        .map(|option| Segment::new(option.value.clone(), option.label.clone()))
                        .collect()
                })
            });
            view! {
                <Segmented options=segments value=value size=size fill=true on_change=move |next| changed.run(next)/>
            }
            .into_any()
        }
        Control::Checkbox => view! {
            <span class="field-check">
                <Check
                    id=id.clone()
                    kind=CheckKind::Box
                    checked=checked
                    label=label
                    disabled=disabled
                    on_toggle=toggled
                />
            </span>
        }
        .into_any(),
        Control::Switch => view! {
            <span class="field-check">
                <Switch id=id.clone() on=checked label=label disabled=disabled on_toggle=toggled/>
            </span>
        }
        .into_any(),
        Control::Secret => {
            let typed = move || source.get().is_some();
            let offered = Memo::new(move |_| sources.with(|sources| !sources.is_empty()));
            // What the field asks for: the source's, or its own where it is typed here.
            let asking = move || match source.get() {
                Some(name) => sources.with(|sources| {
                    (sources.iter())
                        .find(|held| held.name == name)
                        .map_or(name, |held| held.asks.clone())
                }),
                None => asks.get(),
            };
            view! {
                <span class="field-secret">
                    {move || offered.get().then(|| view! {
                        <span class="field-source">
                            <Select
                                options=Signal::derive(move || sources.with(|sources| sourced(sources)))
                                value=Signal::derive(move || source.get().unwrap_or_default())
                                size=size
                                disabled=disabled
                                on_change=move |picked: String| {
                                    if let Some(pick) = on_source {
                                        pick.run((!picked.is_empty()).then_some(picked));
                                    }
                                }
                            />
                        </span>
                    })}
                    <span class="field-secret-value">
                    <Input
                        id=id.clone()
                        value=value
                        kind=Signal::derive(move || if typed() { "text" } else { "password" })
                        placeholder=Signal::derive(move || placeholder.get().or_else(|| Some(asking())))
                        size=size
                        mono=Signal::derive(typed)
                        edge=edge
                        described=described
                        disabled=disabled
                        autocomplete=Some("off")
                        on_input=changed
                    />
                    </span>
                </span>
            }
            .into_any()
        }
    };
    let error_id = note_id.clone();
    view! {
        <div class="field" class:field-disabled=disabled class:field-touch=size == Size::Touch>
            {shown}
            {drawn}
            {move || error.get().map(|text| view! { <FieldNote id=error_id.clone() text error=true/> })}
            {move || help.get().map(|text| view! { <FieldNote id=note_id.clone() text/> })}
        </div>
    }
}
