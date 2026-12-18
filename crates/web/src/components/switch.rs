//! The one drawing of a switch, with its words beside it or alone.

use leptos::prelude::*;

#[component]
pub fn Switch(
    #[prop(optional, into)] id: MaybeProp<String>,
    #[prop(into)] on: Signal<bool>,
    /// Its words, shown beside it.
    #[prop(optional, into)]
    label: MaybeProp<String>,
    #[prop(optional, into)] disabled: Signal<bool>,
    #[prop(into)] on_toggle: Callback<bool>,
) -> impl IntoView {
    view! {
        <label class="switch" class:switch-on=on>
            {move || label.get().map(|label| view! { <span>{label}</span> })}
            <button
                type="button"
                role="switch"
                id=id
                aria-checked=move || on.get().to_string()
                disabled=disabled
                class="switch-track"
                on:click=move |_| on_toggle.run(!on.get_untracked())
            >
                <span class="switch-knob"></span>
            </button>
        </label>
    }
}
