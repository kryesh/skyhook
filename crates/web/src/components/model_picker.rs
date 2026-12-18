//! What a session runs on, as a field or a chip naming it that opens the one list to choose
//! from: a delegation by its mark, its name and the model it runs on, a model by its name;
//! a choice the list leaves out, by its name alone. Its holder owns the choice and whether
//! the list is open; one chosen in place of what was running is marked.

use crate::draft::{Choice, named};
use leptos::prelude::*;
use skyhook_display::config::delegation::ModelChoice as Chosen;

use super::{Icon, IconName, ListPanel, ModelChoice};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PickerLook {
    /// A form's field.
    #[default]
    Field,
    /// A chip in a composer's bar.
    Chip,
}

#[component]
pub fn ModelPicker(
    #[prop(into)] choices: Signal<Vec<Choice>>,
    #[prop(into)] value: Signal<Option<Chosen>>,
    #[prop(into)] on_pick: Callback<Chosen>,
    #[prop(into)] open: Signal<bool>,
    #[prop(into)] on_open: Callback<bool>,
    #[prop(optional)] look: PickerLook,
    /// Chosen in place of what was running, which the control marks.
    #[prop(optional, into)]
    changed: Signal<bool>,
) -> impl IntoView {
    let shown = Memo::new(move |_| {
        value.with(|value| {
            let value = value.as_ref()?;
            Some(choices.with(|choices| named(choices, value)))
        })
    });
    let delegation =
        Signal::derive(move || shown.with(|shown| shown.as_ref().is_some_and(Choice::delegation)));
    let name = move || {
        shown.with(|shown| {
            shown
                .as_ref()
                .map_or_else(|| "Choose a model".to_owned(), |shown| shown.title.clone())
        })
    };
    let model = move || {
        shown.with(|shown| match shown {
            Some(shown) if !shown.detail.is_empty() => format!("· {}", shown.detail),
            _ => String::new(),
        })
    };
    let class = match look {
        PickerLook::Field => "model-picker model-picker-field",
        PickerLook::Chip => "model-picker model-picker-chip",
    };
    let pick = move |chosen: Chosen| {
        on_open.run(false);
        on_pick.run(chosen);
    };
    // A chip sits at the foot of what it is in, so its list opens above it.
    let up = look == PickerLook::Chip;
    view! {
        <div class=class>
            <button
                type="button"
                aria-haspopup="true"
                aria-expanded=move || open.get().to_string()
                data-sk-hover="true"
                class="model-picker-button"
                class:model-picker-empty=move || shown.with(Option::is_none)
                class:model-picker-changed=changed
                on:click=move |_| on_open.run(!open.get_untracked())
            >
                {move || delegation.get().then(|| view! { <Icon icon=IconName::Delegation size=12/> })}
                <span class="model-picker-name">{name}</span>
                {move || delegation.get().then(|| view! { <span class="model-picker-model">{model}</span> })}
                <span class="model-picker-gap"></span>
                <Icon icon=IconName::ChevronDown size=10/>
            </button>
            {move || open.get().then(|| view! {
                <ListPanel up=up>
                    <ModelChoice choices=choices value=value on_pick=pick/>
                </ListPanel>
            })}
        </div>
    }
}
