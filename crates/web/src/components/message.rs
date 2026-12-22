//! Input sits in a bubble on the right under its sender, the agent's reply in one on
//! the left. Every text is Markdown no one vouches for.

use std::sync::Arc;

use leptos::prelude::*;
use skyhook_display::session::Sender;

#[component]
pub fn Message(
    #[prop(into)] text: Signal<Arc<str>>,
    /// For input to the agent: who sent it and when and on what its turn ran.
    #[prop(optional)]
    input: Option<(Sender, Signal<String>)>,
    /// Use the chat's reader size and omit turn metadata.
    #[prop(optional)]
    chat: bool,
) -> impl IntoView {
    let class = if input.is_some() {
        "message message-user"
    } else {
        "message message-agent"
    };
    view! {
        <div class=class>
            {input.map(|(sender, _)| view! { <div class="message-sender">{sender.as_str()}</div> })}
            <div class="message-bubble">{super::markdown::message(text, chat)}</div>
            {input.filter(|_| !chat).map(|(_, meta)| view! { <div class="message-meta">{meta}</div> })}
        </div>
    }
}
