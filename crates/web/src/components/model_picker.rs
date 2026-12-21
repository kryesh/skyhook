//! A delegation or model for the next message. A live session keeps the switcher
//! with the visit, not with the button in the (sometimes hidden) composer.

use leptos::prelude::*;
use skyhook_display::config::delegation::ModelChoice;

use crate::draft::{Choice, named};

use super::{
    Icon, IconName, PickerButton, ProductBadge, Shortcut, SwitchItem, Switcher, SwitcherHandle,
};

const TITLE: &str = "Choose model";

#[derive(Clone, Copy)]
pub struct ModelPicker {
    pub handle: SwitcherHandle,
    pub choices: Signal<Vec<Choice>>,
    pub value: Signal<Option<ModelChoice>>,
    pub on_pick: Callback<ModelChoice>,
    /// Chosen in place of what the root runs on.
    pub changed: Signal<bool>,
    /// The unavailable model for the next message.
    pub gone: Signal<Option<String>>,
}

impl ModelPicker {
    pub fn draft(
        choices: Signal<Vec<Choice>>,
        value: Signal<Option<ModelChoice>>,
        on_pick: Callback<ModelChoice>,
    ) -> Self {
        Self {
            handle: SwitcherHandle::new(Shortcut::MODEL),
            choices,
            value,
            on_pick,
            changed: Signal::stored(false),
            gone: Signal::stored(None),
        }
    }

    pub fn button(self) -> impl IntoView {
        let shown = Memo::new(move |_| {
            let value = self.value.get()?;
            Some(self.choices.with(|choices| named(choices, &value)))
        });
        let value = Signal::derive(move || {
            shown.with(|choice| {
                choice
                    .as_ref()
                    .map(|choice| choice.title.clone())
                    .unwrap_or_default()
            })
        });
        view! {
            <PickerButton handle=self.handle title=TITLE value changed=self.changed>
                {move || {
                    let choice = shown.get();
                    let delegation = choice.as_ref().is_some_and(Choice::delegation);
                    let (title, detail) = choice.map_or_else(
                        || (TITLE.to_owned(), String::new()),
                        |choice| (choice.title, choice.detail),
                    );
                    view! {
                        {delegation.then(|| view! {
                            <span class="picker-icon"><Icon icon=IconName::Delegation size=14/></span>
                        })}
                        <span class="picker-value">{title}</span>
                        {(delegation && !detail.is_empty()).then(|| view! {
                            <span class="model-picker-model">"· "{detail}</span>
                        })}
                    }
                }}
            </PickerButton>
        }
    }

    pub fn switcher(self) -> impl IntoView {
        let items = move || {
            let current = self.value.get();
            self.choices.get().into_iter().map(|row| {
                let delegation = row.delegation();
                let Choice { choice, title, detail, badge } = row;
                let detail = if delegation { format!("Delegation · {detail}") } else { detail };
                let selected = current.as_ref() == Some(&choice);
                SwitchItem::new(
                    choice,
                    format!("{title} {detail}"),
                    selected,
                    view! {
                        <Icon icon=if delegation { IconName::Delegation } else { IconName::Layers } size=14/>
                        {badge.map(|badge| view! { <ProductBadge badge/> })}
                        <span class="switcher-label">{title}<small>{detail}</small></span>
                    },
                )
            }).collect()
        };
        view! { <Switcher handle=self.handle title=TITLE items on_pick=self.on_pick/> }
    }
}
