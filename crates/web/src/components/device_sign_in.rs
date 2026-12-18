//! A device sign-in under way: what is being signed in, where its code is entered, the
//! code to copy, and that the service has not accepted it yet; and its Cancel.

use leptos::prelude::*;

use super::{Button, Glyph, Size, StateGlyph, Variant};

#[component]
pub fn DeviceSignIn(
    /// What is being signed in, by its name.
    #[prop(into)]
    name: String,
    /// Where the code is entered.
    #[prop(into)]
    url: String,
    #[prop(into)] code: String,
    #[prop(into)] on_cancel: Callback<()>,
) -> impl IntoView {
    let copied = code.clone();
    view! {
        <section aria-labelledby="device-sign-in" class="device-sign-in">
            <div class="device-sign-in-head">
                <StateGlyph glyph=Glyph::Needs/>
                <h3 id="device-sign-in" class="device-sign-in-title">{format!("Signing {name} in")}</h3>
                <Button label="Cancel" variant=Variant::Neutral size=Size::Row on_press=on_cancel/>
            </div>
            <div class="device-sign-in-code">
                <a class="device-sign-in-url" href=url.clone() target="_blank" rel="noopener noreferrer">{url.clone()}</a>
                <span class="device-sign-in-value">{code}</span>
                <Button label="Copy" variant=Variant::Neutral size=Size::Row on_press=move |()| drop(crate::page::copy(&copied))/>
            </div>
            <StateGlyph glyph=Glyph::Working text="Waiting for sign-in"/>
        </section>
    }
}
