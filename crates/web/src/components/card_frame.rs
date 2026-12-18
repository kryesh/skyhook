//! The light frame a conversation's card is drawn in, under its heading: an approval, a
//! question, a failed turn, the messages a stopped turn holds.

use leptos::prelude::*;

#[component]
pub fn CardFrame(
    /// The id of the heading it is named by.
    #[prop(into)]
    labelled: String,
    children: Children,
) -> impl IntoView {
    view! { <section aria-labelledby=labelled class="card-frame">{children()}</section> }
}
