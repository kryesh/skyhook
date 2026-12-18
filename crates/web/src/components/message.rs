//! A message of a conversation: what a person wrote, in a bubble at the end of the line
//! with when and on what its turn ran under it; a child agent's brief from its parent, in a
//! frame; or what an agent wrote, on its own ground, or across the pane as a reader reads a
//! chat. Every text is Markdown no one vouches for.

use leptos::prelude::*;

use super::{Markdown, SectionLabel};

/// Who wrote a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Author {
    /// A person, the line under the bubble saying when and on what its turn ran.
    Person,
    /// The parent agent that briefed a child, by its name.
    Parent(String),
    Agent,
}

#[component]
pub fn Message(
    author: Author,
    #[prop(into)] text: Signal<String>,
    /// Under a person's message: when and on what its turn ran, as that is known.
    #[prop(optional, into)]
    meta: Signal<Option<String>>,
    /// Read as a chat is: an agent's text across the pane at a reader's size.
    #[prop(optional)]
    chat: bool,
) -> impl IntoView {
    match author {
        Author::Person => view! {
            <div class="message message-person" class:message-chat=chat>
                <div class="message-bubble"><Markdown text=text reader=chat/></div>
                {move || meta.get().filter(|_| !chat).map(|meta| view! { <div class="message-meta">{meta}</div> })}
            </div>
        }
        .into_any(),
        Author::Parent(from) => view! {
            <div class="message message-brief">
                <SectionLabel text=format!("Brief from {from}") level=None/>
                <Markdown text=text/>
            </div>
        }
        .into_any(),
        Author::Agent => view! {
            <div class="message message-agent" class:message-chat=chat>
                <Markdown text=text reader=chat/>
            </div>
        }
        .into_any(),
    }
}
