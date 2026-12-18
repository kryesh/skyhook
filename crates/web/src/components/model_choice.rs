//! What a session runs on, chosen from one list: the delegations, each marked and with the
//! model it runs on, then the models, each with what it can hold.

use crate::draft::Choice;
use leptos::prelude::*;
use skyhook_display::config::delegation::ModelChoice as Chosen;

use super::{IconName, ListRow, RowControl};

/// The key a choice is drawn by.
fn key(choice: &Choice) -> String {
    match choice.delegation() {
        true => format!("delegation:{}", choice.title),
        false => format!("model:{}", choice.title),
    }
}

#[component]
pub fn ModelChoice(
    #[prop(into)] choices: Signal<Vec<Choice>>,
    /// The choice held now.
    #[prop(into)]
    value: Signal<Option<Chosen>>,
    #[prop(into)] on_pick: Callback<Chosen>,
) -> impl IntoView {
    let keys =
        Memo::new(move |_| choices.with(|choices| choices.iter().map(key).collect::<Vec<_>>()));
    view! {
        <div role="radiogroup" class="model-choice">
            <For each=move || keys.get() key=Clone::clone let:drawn>
                {
                    let choice = Memo::new(move |held: Option<&Choice>| {
                        let now = choices.with(|choices| choices.iter().find(|choice| key(choice) == drawn).cloned());
                        now.or_else(|| held.cloned()).expect("a choice is drawn while it is offered")
                    });
                    let title = Signal::derive(move || choice.with(|choice| choice.title.clone()));
                    let detail = Signal::derive(move || choice.with(|choice| choice.detail.clone()));
                    let icon = Signal::derive(move || choice.with(Choice::delegation).then_some(IconName::Delegation));
                    let checked = Signal::derive(move || {
                        choice.with(|choice| value.with(|value| value.as_ref() == Some(&choice.choice)))
                    });
                    let press = move |()| on_pick.run(choice.with_untracked(|choice| choice.choice.clone()));
                    let badge = Signal::derive(move || choice.with(|choice| choice.badge.clone()));
                    let control = RowControl::Choice { checked, on_press: Callback::new(press) };
                    view! { <ListRow title detail icon badge mono=true control/> }
                }
            </For>
        </div>
    }
}
