//! Asks before an action that cannot be taken back; its button names the action. What goes
//! may be listed, and the widest actions wait until the name of what goes is typed.

use leptos::prelude::*;

use super::{AskCard, Button, Field, FieldNote, Size, Variant};

#[component]
pub fn Confirm(
    #[prop(into)] title: Signal<String>,
    #[prop(optional, into)] text: MaybeProp<String>,
    #[prop(into)] confirm: String,
    #[prop(into)] id: String,
    /// What goes, which may change while it is asked.
    #[prop(optional, into)]
    items: Signal<Vec<String>>,
    /// The name that must be typed before the action is taken.
    #[prop(optional, into)]
    type_name: Option<String>,
    /// What the server refused of the action, which leaves it asked.
    #[prop(optional, into)]
    refused: Signal<Option<String>>,
    #[prop(into)] on_confirm: Callback<()>,
    #[prop(into)] on_cancel: Callback<()>,
) -> impl IntoView {
    let draft = RwSignal::new(String::new());
    let blocked = {
        let type_name = type_name.clone();
        move || {
            type_name
                .as_ref()
                .is_some_and(|name| draft.get().trim() != name)
        }
    };
    let typed = type_name.map(|_| {
        view! {
            <div class="confirm-typed">
                <Field
                    id=format!("{id}-name")
                    label="Type the name to confirm"
                    value=draft
                    mono=true
                    size=Size::Toolbar
                    on_change=move |next| draft.set(next)
                />
            </div>
        }
    });
    let buttons = move || {
        view! {
            <Button label="Cancel" variant=Variant::Neutral size=Size::Toolbar on_press=on_cancel/>
            <Button
                label=confirm.clone()
                variant=Variant::DangerSolid
                size=Size::Toolbar
                disabled=Signal::derive(blocked.clone())
                on_press=on_confirm
            />
        }
    };
    let text_id = format!("{id}-text");
    let described = {
        let text_id = text_id.clone();
        Signal::derive(move || {
            text.with(|text| text.as_ref().is_some_and(|text| !text.is_empty()))
                .then(|| text_id.clone())
        })
    };
    view! {
        <AskCard dialog=id.clone() described=described alert=true on_cancel=on_cancel buttons=buttons>
            <div class="confirm-words">
                <strong id=id.clone() class="confirm-title">{title}</strong>
                {move || text.get().filter(|text| !text.is_empty()).map(|text| view! { <span id=text_id.clone() class="confirm-text">{text}</span> })}
                {move || items.with(|items| (!items.is_empty()).then(|| view! {
                    <ul class="confirm-items">
                        {items.iter().map(|item| view! { <li>{item.clone()}</li> }).collect_view()}
                    </ul>
                }))}
            </div>
            {typed}
            {move || refused.get().map(|text| view! { <FieldNote text error=true/> })}
        </AskCard>
    }
}
