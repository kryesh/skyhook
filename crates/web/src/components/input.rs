//! The one drawing of a text box, at a control step, in the body or the mono face, its edge
//! marking a refusal or a setting that must be written.

use leptos::prelude::*;

use super::Size;

/// What a control's edge says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Edge {
    #[default]
    Plain,
    /// A setting that must be written and is not.
    Needed,
    /// What is written is refused.
    Refused,
}

impl Edge {
    pub(super) fn class(self) -> &'static str {
        match self {
            Self::Plain => "",
            Self::Needed => "control-needed",
            Self::Refused => "control-refused",
        }
    }
}

/// The list a text box completes from, which makes the box a combobox: the list's id,
/// whether it shows, the id of its option highlighted, what each key pressed in the box
/// does, saying whether it took the key, and whether the box has the focus.
#[derive(Clone)]
pub struct Completes {
    pub list: String,
    pub open: Signal<bool>,
    pub active: Signal<Option<String>>,
    pub on_key: Callback<String, bool>,
    pub on_focus: Callback<bool>,
}

#[component]
pub fn Input(
    #[prop(optional, into)] id: MaybeProp<String>,
    #[prop(into)] value: Signal<String>,
    /// The kind of text: `text`, `email`, `url`, `search`, `number` or `password`.
    #[prop(into, default = Signal::stored("text"))]
    kind: Signal<&'static str>,
    #[prop(optional, into)] placeholder: MaybeProp<String>,
    #[prop(optional)] size: Size,
    #[prop(optional, into)] mono: Signal<bool>,
    /// Text that is a number, which a phone offers digits for.
    #[prop(optional)]
    numeric: bool,
    #[prop(optional, into)] edge: Signal<Edge>,
    #[prop(optional, into)] described: MaybeProp<String>,
    #[prop(optional, into)] disabled: Signal<bool>,
    #[prop(optional)] autofocus: bool,
    #[prop(optional_no_strip)] autocomplete: Option<&'static str>,
    /// Told each change as it is typed.
    #[prop(into)]
    on_input: Callback<String>,
    /// Told the text on Enter.
    #[prop(optional_no_strip)]
    on_enter: Option<Callback<String>>,
    /// Told of Escape.
    #[prop(optional_no_strip)]
    on_escape: Option<Callback<()>>,
    /// Told the text as the box loses focus.
    #[prop(optional_no_strip)]
    on_blur: Option<Callback<String>>,
    #[prop(optional_no_strip)] completes: Option<Completes>,
) -> impl IntoView {
    let combobox = completes.as_ref().map(|completes| {
        let (open, active) = (completes.open, completes.active);
        (
            completes.list.clone(),
            move || open.get().to_string(),
            move || active.get(),
        )
    });
    let (list, expanded, active) = match combobox {
        Some((list, expanded, active)) => (Some(list), Some(expanded), Some(active)),
        None => (None, None, None),
    };
    let (keyed, focused) = match &completes {
        Some(completes) => (Some(completes.on_key), Some(completes.on_focus)),
        None => (None, None),
    };
    // A newly opened inline field takes focus from the button that opened it. The
    // browser's autofocus attribute only applies once when the document loads.
    let field = NodeRef::<leptos::html::Input>::new();
    if autofocus {
        field.on_load(|input| {
            let _ = input.focus();
        });
    }
    view! {
        <input
            node_ref=field
            id=id
            type=kind
            inputmode=numeric.then_some("numeric")
            prop:value=value
            placeholder=placeholder
            aria-invalid=move || (edge.get() != Edge::Plain).then_some("true")
            aria-describedby=described
            disabled=disabled
            autocomplete=autocomplete
            spellcheck="false"
            data-sk-field="true"
            role=list.is_some().then_some("combobox")
            aria-autocomplete=list.is_some().then_some("list")
            aria-controls=list
            aria-expanded=expanded
            aria-activedescendant=active
            class=move || format!("input control-{} {}", size.name(), edge.get().class())
            class:input-mono=mono
            on:input=move |event| on_input.run(event_target_value(&event))
            on:keydown=move |event| {
                if keyed.is_some_and(|keyed| keyed.run(event.key())) {
                    return event.prevent_default();
                }
                match (event.key().as_str(), on_enter, on_escape) {
                    ("Enter", Some(enter), _) => {
                        event.prevent_default();
                        enter.run(event_target_value(&event));
                    }
                    ("Escape", _, Some(escape)) => {
                        event.prevent_default();
                        escape.run(());
                    }
                    _ => {}
                }
            }
            on:focus=move |_| {
                if let Some(focused) = focused {
                    focused.run(true);
                }
            }
            // A box taken from the page with the focus in it loses it once its holder is gone.
            on:blur=move |event| {
                if let Some(focused) = focused {
                    focused.try_run(false);
                }
                if let Some(blur) = on_blur {
                    blur.try_run(event_target_value(&event));
                }
            }
        />
    }
}
