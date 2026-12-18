//! A short framed word: a role, a state of an entry, a kind.

use leptos::prelude::*;

use super::TagTone;

#[component]
pub fn Tag(
    #[prop(into)] text: Signal<String>,
    #[prop(optional, into)] tone: Signal<TagTone>,
    #[prop(optional)] mono: bool,
) -> impl IntoView {
    view! {
        <span class=move || format!("tag tag-{}{}", tone.get().name(), if mono { " tag-mono" } else { "" })>
            {text}
        </span>
    }
}
