//! A page that holds one card in its middle, as wide as a card is: the sign-in card, or the
//! words a page says when it has nothing else to show.

use leptos::prelude::*;

#[component]
pub fn CenterFrame(children: Children) -> impl IntoView {
    view! {
        <main class="center-frame">
            <div class="center-frame-card">{children()}</div>
        </main>
    }
}
