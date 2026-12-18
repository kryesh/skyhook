//! A choice large enough to describe itself: the chosen one is told by its filled control
//! and raised ground, never by a coloured outline.

use leptos::prelude::*;
use wasm_bindgen::JsCast;

use super::{Badge, Check, CheckKind, ProductBadge, Tag, TagTone};

#[component]
pub fn OptionCard(
    #[prop(into)] title: String,
    #[prop(optional, into)] description: Option<String>,
    #[prop(into)] selected: Signal<bool>,
    /// A check of several rather than one of a group.
    #[prop(optional)]
    checkbox: bool,
    #[prop(into)] group: String,
    #[prop(into)] value: String,
    #[prop(optional)] compact: bool,
    #[prop(optional_no_strip)] tag: Option<(String, TagTone)>,
    #[prop(optional, into)] badge: MaybeProp<Badge>,
    #[prop(into)] on_pick: Callback<()>,
    /// One of a group pressed again while chosen is picked again, which its holder may
    /// take as taking it back.
    #[prop(optional)]
    again: bool,
) -> impl IntoView {
    let kind = match checkbox {
        true => CheckKind::Box,
        false => CheckKind::Radio(group),
    };
    // A chosen radio changes nothing when pressed again, so that press is told from its
    // click, which reaches the input once whether the input or its words were pressed.
    let pressed = move |event: leptos::ev::MouseEvent| {
        let on_input = (event.target())
            .is_some_and(|target| target.dyn_into::<web_sys::HtmlInputElement>().is_ok());
        if again && !checkbox && on_input && selected.get_untracked() {
            on_pick.run(());
        }
    };
    view! {
        <label
            data-sk-hover=move || (!selected.get()).to_string()
            class="option-card"
            class:option-card-on=selected
            class:option-card-compact=compact
            on:click=pressed
        >
            <span class="option-card-input">
                <Check kind=kind checked=selected value=value on_toggle=move |_| on_pick.run(())/>
            </span>
            <span class="option-card-words">
                <span class="option-card-head">
                    <span class="option-card-title">{title}</span>
                    {move || badge.get().map(|badge| view! { <ProductBadge badge/> })}
                    {tag.map(|(text, tone)| view! { <Tag text=text tone=tone/> })}
                </span>
                {description.map(|description| view! { <span class="option-card-description">{description}</span> })}
            </span>
        </label>
    }
}
