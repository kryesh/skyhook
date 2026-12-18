//! The sign-in card: the mark and the name over what the page asks of whoever is signing
//! in: the ways the server signs browsers in, or, where the page is older than the server,
//! its reload.

use leptos::{ev::SubmitEvent, prelude::*};

use super::{Icon, IconName};

#[component]
pub fn SignInCard(children: Children) -> impl IntoView {
    // A press of its submit button, or Enter in one of its fields, is the button's own.
    let submit = |event: SubmitEvent| event.prevent_default();
    view! {
        <form class="sign-in-card" on:submit=submit>
            <div class="sign-in-card-mark"><Icon icon=IconName::Logo size=160/></div>
            <h1 class="sign-in-card-title">"Skyhook"</h1>
            {children()}
        </form>
    }
}
