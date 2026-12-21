//! A mode for the next message, with each offered mode's description.

use leptos::prelude::*;

use super::{Icon, IconName, PickerButton, SwitchItem, Switcher, SwitcherHandle};

const TITLE: &str = "Choose mode";

#[derive(Clone, Copy)]
pub struct ModePicker {
    pub handle: SwitcherHandle,
    pub modes: Signal<Vec<(String, String)>>,
    pub value: Signal<String>,
    pub on_pick: Callback<String>,
}

impl ModePicker {
    pub fn button(self) -> impl IntoView {
        view! {
            <PickerButton handle=self.handle title=TITLE value=self.value>
                <span class="picker-icon mode-picker-icon"><Icon icon=IconName::Sliders size=14/></span>
                <span class="picker-value">{self.value}</span>
            </PickerButton>
        }
    }

    pub fn switcher(self) -> impl IntoView {
        let items = move || {
            let current = self.value.get();
            self.modes.get().into_iter().map(|(name, description)| {
                SwitchItem::new(
                    name.clone(),
                    format!("{name} {description}"),
                    current == name,
                    view! {
                        <Icon icon=IconName::Sliders size=14/>
                        <span class="switcher-label">{name}
                            {(!description.is_empty()).then(|| view! { <small>{description}</small> })}
                        </span>
                    },
                )
            }).collect()
        };
        view! { <Switcher handle=self.handle title=TITLE items on_pick=self.on_pick/> }
    }
}
