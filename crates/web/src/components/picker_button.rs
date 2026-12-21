//! A local trigger for a session choice.

use leptos::prelude::*;

use super::{Icon, IconName, SwitcherHandle};

#[component]
pub fn PickerButton(
    handle: SwitcherHandle,
    title: &'static str,
    #[prop(into)] value: Signal<String>,
    #[prop(optional, into)] changed: Signal<bool>,
    children: Children,
) -> impl IntoView {
    let label = move || {
        value.with(|value| {
            if value.is_empty() {
                title.to_owned()
            } else {
                format!("{title}: {value}")
            }
        })
    };
    view! {
        <button
            type="button"
            title=handle.hint(title)
            aria-label=label
            aria-haspopup="listbox"
            aria-expanded=move || handle.is_open().to_string()
            data-sk-hover="true"
            class="picker-button"
            class:picker-changed=changed
            on:click:capture=move |event| handle.toggle(event)
        >
            {children()}
            <Icon icon=IconName::ChevronDown size=10/>
        </button>
    }
}
