//! The line under a control: what is wrong with it, or help with it.

use leptos::{either::Either, prelude::*};

use super::{Icon, IconName, Tone};

#[component]
pub fn FieldNote(
    #[prop(optional, into)] id: MaybeProp<String>,
    #[prop(into)] text: String,
    /// It says what is wrong, rather than helping.
    #[prop(optional)]
    error: bool,
) -> impl IntoView {
    match error {
        true => Either::Left(view! {
            <span id=id class="field-note field-note-error">
                <Icon icon=IconName::Square size=10 tone=Tone::Bad/>
                {text}
            </span>
        }),
        false => Either::Right(view! { <span id=id class="field-note">{text}</span> }),
    }
}
