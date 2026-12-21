//! A new chat: the mark above a column holding its heading, its first message with what it
//! runs on and attaches, and the chats before it.

use leptos::prelude::*;
use skyhook_display::{Place, PreferencesFor, config::delegation::ModelChoice};

use crate::{
    components::{Composer, ComposerKind, Icon, IconName, ModelPicker, PageHeader, SessionSection},
    draft::{Chosen, Starter},
    pages::{
        opening::{current, draft_field, follow, note, sender},
        shell::Held,
    },
};

#[component]
pub fn NewChat() -> impl IntoView {
    let held = expect_context::<Held>();
    let chosen = RwSignal::new(Chosen::default());
    // The product chats are of.
    let product = Memo::new(move |_| {
        held.offered.with(|offered| {
            let product = Starter::Chat.product(offered, None)?;
            Some((product.profile.host.clone(), product.profile.badge.clone()))
        })
    });
    let (draft, attach) = follow(chosen, move || {
        Some(PreferencesFor {
            product: product.get()?.0,
            place: Place::Scratch,
        })
    });
    let choices = Signal::derive(move || {
        current(draft, |catalog| held.choices(&catalog.catalog)).unwrap_or_default()
    });
    let choice = Signal::derive(move || {
        chosen
            .with(|chosen| current(draft, |catalog| chosen.choice(catalog).cloned()))
            .flatten()
    });
    // What would start now, from what is offered and chosen.
    let sending = sender(chosen, attach, move |attached| {
        let (product, _) = product.get()?;
        chosen
            .with(|chosen| {
                current(draft, |catalog| {
                    chosen.start(catalog, &product, Place::Scratch, attached)
                })
            })
            .flatten()
    });
    let badge = Memo::new(move |_| product.get().and_then(|(_, badge)| badge));
    let model = ModelPicker::draft(
        choices,
        choice,
        Callback::new(move |next: ModelChoice| chosen.update(|chosen| chosen.choice = Some(next))),
    );
    let refused = note(sending, draft, chosen);
    let chats = expect_context::<super::shell::Navigation>().local;
    let recent =
        Memo::new(move |_| chats.with(|lines| lines.iter().take(3).cloned().collect::<Vec<_>>()));
    view! {
        <div class="new-chat">
            <div class="new-chat-mark"><Icon icon=IconName::Logo size=160/></div>
            <div class="new-chat-column">
                <div class="new-chat-start">
                    <PageHeader title="New chat" badge=badge/>
                    {model.switcher()}
                    <Composer
                        field=draft_field(Starter::Chat)
                        kind=ComposerKind::Chat
                        placeholder="Ask anything"
                        text=Signal::derive(move || chosen.with(|chosen| chosen.message.clone()))
                        on_text=move |typed| chosen.update(|chosen| chosen.message = typed)
                        sendable=sending.sendable
                        on_send=sending.send
                        attach=sending.attach
                        refused=refused>
                        {model.button()}
                    </Composer>
                </div>
                <SessionSection lines=recent now=held.now/>
            </div>
            <div class="new-chat-end"></div>
        </div>
    }
}
