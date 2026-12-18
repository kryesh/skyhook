//! A new chat: the mark above a column holding its heading, its first message with what it
//! runs on and attaches, and the chats before it.

use leptos::prelude::*;
use skyhook_display::{
    Attendance, Draft, DraftPlace, Place, config::delegation::ModelChoice,
    tool::policy::ModeCapabilities,
};

use crate::{
    components::{
        Composer, ComposerKind, ComposerModel, Density, Icon, IconName, Meta, PageHeader,
        SessionSection,
    },
    draft::{self, Chosen, Starter},
    live,
    pages::{
        opening::{current, note, offered, sender},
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
            chosen.with(|chosen| {
                let product = chosen.product(Starter::Chat, offered)?;
                Some((product.profile.host.clone(), product.profile.badge.clone()))
            })
        })
    });
    let draft = live::follow(held.link, move || {
        Some(Draft {
            product: product.get()?.0,
            place: DraftPlace::Scratch,
            attendance: Attendance::Attended,
            blocked: ModeCapabilities::empty(),
        })
    });
    let picking = RwSignal::new(false);
    let choices = Signal::derive(move || {
        offered(draft, |catalog| draft::choices(&catalog.catalog)).unwrap_or_default()
    });
    let choice = Signal::derive(move || {
        chosen
            .with(|chosen| offered(draft, |catalog| chosen.choice(catalog).cloned()))
            .flatten()
    });
    // What would start now, from what is offered and chosen.
    let sending = sender(chosen, move |attached| {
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
    let model = ComposerModel {
        choices,
        value: choice,
        on_pick: Callback::new(move |next: ModelChoice| {
            chosen.update(|chosen| chosen.choice = Some(next))
        }),
        open: picking.into(),
        on_open: Callback::new(move |open| picking.set(open)),
        changed: Signal::stored(false),
        gone: Signal::stored(None),
    };
    let refused = note(sending, draft, chosen);
    let recent = held.lines(held.chats);
    view! {
        <div class="new-chat">
            <div class="new-chat-mark"><Icon icon=IconName::Logo size=160/></div>
            <div class="new-chat-column">
                <div class="new-chat-start">
                    <PageHeader title="New chat" badge=badge/>
                    <Composer
                        kind=ComposerKind::Chat
                        placeholder="Ask anything"
                        text=Signal::derive(move || chosen.with(|chosen| chosen.message.clone()))
                        on_text=move |typed| chosen.update(|chosen| chosen.message = typed)
                        sendable=sending.sendable
                        on_send=sending.send
                        model=Some(model)
                        attach=sending.attach
                        refused=refused
                    />
                </div>
                <SessionSection label="Recent" lines=recent now=held.now density=Density::Compact meta=Meta::When/>
            </div>
            <div class="new-chat-end"></div>
        </div>
    }
}
