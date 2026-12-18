//! A card that asks before its holder's action is taken: what it asks, then its buttons at
//! its end. It opens as a modal dialog over the page, which stays where it is and cannot be
//! reached until the card closes; its holder opens it by drawing it and closes it by no longer
//! drawing it. Focus starts on what comes first in it that takes focus, so a card puts any
//! field before its buttons and its Cancel before its action, and goes back on closing to the
//! control that had it.

use leptos::{html, prelude::*};
use wasm_bindgen::JsValue;

#[component]
pub fn AskCard(
    /// The id of what names it.
    #[prop(into)]
    dialog: String,
    /// The id of what describes it.
    #[prop(optional, into)]
    described: MaybeProp<String>,
    /// It asks to confirm an action, rather than for what a form takes.
    #[prop(optional)]
    alert: bool,
    /// Told when it is dismissed, by Escape or a press on the page behind it, as by its own
    /// Cancel; its holder closes it.
    #[prop(into)]
    on_cancel: Callback<()>,
    #[prop(into)] buttons: ViewFn,
    children: Children,
) -> impl IntoView {
    let card = NodeRef::<html::Dialog>::new();
    card.on_load(move |card| {
        // Fails only on a card already open or not in the document, neither of which a card
        // just drawn is.
        let _ = card.show_modal();
        // Closed while still in the document, the browser gives focus back to what had it
        // as the card opened; a card taken out of the document gives it to nothing.
        let card = StoredValue::new_local(card);
        on_cleanup(move || card.with_value(|card| card.close()));
    });
    // A press that began inside the card and ended outside it (text selected past its edge)
    // is not a press on the page behind it.
    let pressed_behind = StoredValue::new(false);
    let behind = move |event: &web_sys::Event| {
        let card = card.get_untracked().map(JsValue::from);
        event.target().map(JsValue::from) == card
    };
    view! {
        <dialog
            node_ref=card
            role=alert.then_some("alertdialog")
            aria-labelledby=dialog
            aria-describedby=described
            class="ask-card-dialog"
            on:cancel=move |event: web_sys::Event| {
                event.prevent_default();
                on_cancel.run(());
            }
            on:pointerdown=move |event| pressed_behind.set_value(behind(&event))
            on:click=move |event| {
                if pressed_behind.get_value() && behind(&event) {
                    on_cancel.run(());
                }
            }
        >
            <div class="ask-card">
                {children()}
                <div class="ask-card-buttons">{buttons.run()}</div>
            </div>
        </dialog>
    }
}
