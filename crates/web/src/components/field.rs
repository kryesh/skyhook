//! A labelled control: text, a choice of several, a check, a switch, or a secret, which its form may let come from somewhere other than what is typed here; and
//! the line under it. Its caller owns its value, and everything it shows may change.

use leptos::prelude::*;
use skyhook_base::decode::SecretSource;

use super::{
    Check, CheckKind, Completes, Edge, FieldNote, Input, Opt, Segment, Segmented, Select, Size,
    Switch, slug,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Control {
    #[default]
    Text,
    Checkbox,
    Switch,
    /// A secret, typed here or read from one of its sources.
    Secret,
}

#[component]
pub fn Field(
    /// Its words, shown above it or, for a check or a switch, beside it.
    #[prop(optional, into)]
    label: MaybeProp<String>,
    #[prop(optional)] control: Control,
    #[prop(optional, into)] value: Signal<String>,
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
    /// The source selector, including the option to type the value here.
    #[prop(optional, into)]
    sources: Signal<Vec<Opt<Option<SecretSource>>>>,
    /// For a secret, the source it is read from; none is its value.
    #[prop(optional, into)]
    source: Signal<Option<SecretSource>>,
    #[prop(optional, into)] on_change: Option<Callback<String>>,
    #[prop(optional, into)] on_toggle: Option<Callback<bool>>,
    #[prop(optional, into)] on_source: Option<Callback<Option<SecretSource>>>,
    /// For text, the list it completes from.
    #[prop(optional)]
    completes: Option<Completes>,
) -> impl IntoView {
    let frame = Frame::new(id, label, error, help, needed);
    let changed = super::forward(on_change);
    let toggled = super::forward(on_toggle);
    let placement = match control {
        Control::Checkbox | Control::Switch => Label::Inline,
        Control::Text | Control::Secret => Label::Above,
    };
    let drawn = match control {
        Control::Text => view! {
            <Input
                id=frame.id.clone()
                value=value
                kind=input_type
                placeholder=placeholder
                size=size
                mono=mono
                numeric=numeric
                edge=frame.edge
                described=frame.described
                disabled=disabled
                autocomplete=autocomplete
                on_input=changed
                completes=completes
            />
        }
        .into_any(),
        Control::Checkbox => view! {
            <span class="field-check">
                <Check
                    id=frame.id.clone()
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
                <Switch id=frame.id.clone() on=checked label=label disabled=disabled on_toggle=toggled/>
            </span>
        }
        .into_any(),
        Control::Secret => {
            let typed = move || source.get().is_some();
            let offered = Memo::new(move |_| sources.with(|sources| !sources.is_empty()));
            view! {
                <span class="field-secret">
                    {move || offered.get().then(|| view! {
                        <span class="field-source">
                            <Select
                                options=sources
                                value=source
                                size=size
                                disabled=disabled
                                on_change=super::forward(on_source)
                            />
                        </span>
                    })}
                    <span class="field-secret-value">
                    <Input
                        id=frame.id.clone()
                        value=value
                        kind=Signal::derive(move || if typed() { "text" } else { "password" })
                        placeholder=placeholder
                        size=size
                        mono=Signal::derive(typed)
                        edge=frame.edge
                        described=frame.described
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
    frame.draw(size, disabled, placement, drawn)
}

#[component]
pub fn ChoiceField<K: Clone + Eq + std::hash::Hash + Send + Sync + 'static>(
    #[prop(optional, into)] id: Option<String>,
    #[prop(optional, into)] label: MaybeProp<String>,
    #[prop(into)] options: Signal<Vec<Opt<K>>>,
    #[prop(into)] value: MaybeProp<K>,
    #[prop(optional)] segmented: bool,
    #[prop(optional, into)] placeholder: MaybeProp<String>,
    #[prop(optional, into)] mono: Signal<bool>,
    #[prop(optional, into)] error: MaybeProp<String>,
    #[prop(optional, into)] needed: Signal<bool>,
    #[prop(optional)] size: Size,
    #[prop(optional, into)] disabled: Signal<bool>,
    #[prop(into)] on_change: Callback<K>,
) -> impl IntoView {
    let frame = Frame::new(id, label, error, MaybeProp::default(), needed);
    let drawn = if segmented {
        let segments = Signal::derive(move || {
            options
                .get()
                .into_iter()
                .map(|option| Segment::new(option.value, option.label))
                .collect::<Vec<_>>()
        });
        view! {
            <Segmented
                attr:id=frame.id.clone()
                attr:aria-labelledby=frame.label_id.clone()
                attr:aria-describedby=frame.described
                options=segments value size fill=true on_change
            />
        }
        .into_any()
    } else {
        view! {
            <Select
                id=frame.id.clone()
                label options value placeholder size mono
                edge=frame.edge
                described=frame.described
                disabled on_change
            />
        }
        .into_any()
    };
    let placement = if segmented {
        Label::Group
    } else {
        Label::Above
    };
    frame.draw(size, disabled, placement, drawn)
}

enum Label {
    Inline,
    Above,
    Group,
}

struct Frame {
    id: Option<String>,
    label: MaybeProp<String>,
    label_id: Option<String>,
    note_id: Option<String>,
    error: Signal<Option<String>>,
    help: Signal<Option<String>>,
    described: Signal<Option<String>>,
    edge: Signal<Edge>,
}

impl Frame {
    fn new(
        id: Option<String>,
        label: MaybeProp<String>,
        error: MaybeProp<String>,
        help: MaybeProp<String>,
        needed: Signal<bool>,
    ) -> Self {
        // Its id is fixed for its life, so a label that changes stays bound to its input.
        let labelled = label.get_untracked();
        let id = id.or_else(|| {
            labelled
                .as_deref()
                .map(|label| format!("f-{}", slug(label)))
        });
        let label_id = labelled.and(id.as_ref()).map(|id| format!("{id}-label"));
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
        Self {
            id,
            label,
            label_id,
            note_id,
            error,
            help,
            described,
            edge,
        }
    }

    fn draw(
        self,
        size: Size,
        disabled: Signal<bool>,
        placement: Label,
        drawn: AnyView,
    ) -> impl IntoView {
        let Self {
            id,
            label,
            label_id,
            note_id,
            error,
            help,
            ..
        } = self;
        let shown = match placement {
            Label::Inline => None,
            Label::Above => label_id.map(|label_id| {
                view! { <label id=label_id for=id class="field-label">{move || label.get()}</label> }.into_any()
            }),
            Label::Group => label_id.map(|label_id| {
                view! { <span id=label_id class="field-label">{move || label.get()}</span> }.into_any()
            }),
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
}
