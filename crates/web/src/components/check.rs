//! The one drawing of a check: a box of several, or one of a group, with its words beside
//! it or alone.

use leptos::{either::Either, prelude::*};

/// A check of several, or one of the group this names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckKind {
    Box,
    Radio(String),
}

#[component]
pub fn Check(
    #[prop(optional, into)] id: MaybeProp<String>,
    kind: CheckKind,
    #[prop(into)] checked: Signal<bool>,
    /// Its words, shown beside it.
    #[prop(optional, into)]
    label: MaybeProp<String>,
    #[prop(optional, into)] value: Option<String>,
    #[prop(optional, into)] disabled: Signal<bool>,
    #[prop(into)] on_toggle: Callback<bool>,
) -> impl IntoView {
    let (kind, name) = match kind {
        CheckKind::Box => ("checkbox", None),
        CheckKind::Radio(group) => ("radio", Some(group)),
    };
    let input = view! {
        <input
            id=id
            type=kind
            name=name
            value=value
            prop:checked=checked
            disabled=disabled
            class="check"
            on:change=move |_| on_toggle.run(!checked.get_untracked())
        />
    };
    // Whether it has words is fixed at its creation; the words may change.
    match label.get_untracked() {
        None => Either::Left(input),
        Some(_) => Either::Right(
            view! { <label class="check-labelled">{input}<span>{move || label.get()}</span></label> },
        ),
    }
}
