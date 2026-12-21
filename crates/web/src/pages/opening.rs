//! Opening a new session from a form, the one way a new session's and a new chat's forms
//! send: opened as the person chose it, carrying its first message, and then shown, its
//! screen taking the viewer it was opened with.
//!
//! Where the opening is refused, the form keeps what was typed and says what was refused:
//! nothing of the session is left, so sending again opens it afresh. Where its answer is
//! lost with the connection, the form keeps what was typed and says the connection was
//! lost; a session the opening made is listed once the connection is back, holding its
//! message. One press opens one session at most: the form sends nothing more while it
//! starts.

use leptos::{html, prelude::*};
use skyhook_display::{DraftCatalog, Opening, PreferencesFor, Refusal};
use skyhook_media::Attachment;

use crate::{
    components::{ComposerAttach, SwitcherHandle, focus_message},
    draft::{Chosen, Starter},
    listing::Detail,
    live::{self, Drafting, Followed},
    pages::shell::{Compose, Held, Navigation},
};

/// A draft can be written before its workspace catalog arrives.
pub fn draft_field(starter: Starter) -> NodeRef<html::Textarea> {
    let navigation = expect_context::<Navigation>();
    let field = NodeRef::<html::Textarea>::new();
    Effect::new(move |_| {
        if let Some(field) = field.get()
            && navigation.take_selection(Compose::Draft(starter))
        {
            focus_message(&field);
        }
    });
    field
}

/// Opening and attachment refusals are separate so selecting a file doesn't
/// clear the reason an opening failed.
#[derive(Clone, Copy)]
pub struct Sending {
    pub send: Callback<()>,
    pub sendable: Signal<bool>,
    pub refused: RwSignal<Option<String>>,
    pub attach: ComposerAttach,
}

pub fn follow(
    chosen: RwSignal<Chosen>,
    request: impl Fn() -> Option<PreferencesFor> + Send + Sync + 'static,
) -> (Followed<Drafting>, ComposerAttach) {
    let held = expect_context::<Held>();
    let attach = ComposerAttach::new();
    let picking = SwitcherHandle::picking();
    let follow_defaults = Signal::derive(move || {
        chosen.with(|chosen| chosen.follows_defaults(picking.get(), attach.unfinished()))
    });
    let defaults = StoredValue::new(crate::draft::Defaults::default());
    let draft = live::follow(held.link, move || {
        Some(Drafting {
            request: request()?,
            defaults,
            follow_defaults,
        })
    });
    Effect::watch(
        move || follow_defaults.get(),
        move |follow, _, _| {
            if *follow {
                draft.held.maybe_update(|held| match held {
                    Some(Ok(catalog)) => defaults.write_value().refresh(catalog),
                    _ => false,
                });
            }
        },
        false,
    );
    (draft, attach)
}

/// Both the button and its callback need a complete opening, including every file.
pub fn sender(
    chosen: RwSignal<Chosen>,
    attach: ComposerAttach,
    opening: impl Fn(&[Attachment]) -> Option<Opening> + Send + Sync + 'static,
) -> Sending {
    let held = expect_context::<Held>();
    let history = expect_context::<crate::page::History>();
    let (busy, refused) = (RwSignal::new(false), RwSignal::new(None::<String>));
    crate::page::protect(move || {
        busy.get() || attach.unfinished() || chosen.with(|chosen| *chosen != Chosen::default())
    });
    let started = Signal::derive(move || attach.ready(&opening).flatten());
    let sendable = Signal::derive(move || !busy.get() && started.with(Option::is_some));
    let send = Callback::new(move |()| {
        if busy.get_untracked() {
            return;
        }
        let Some(opening) = started.get_untracked() else {
            return;
        };
        let Some(sessions) = held.link.0.get_untracked() else {
            refused.set(Some(Refusal::Disconnected.to_string()));
            return;
        };
        busy.set(true);
        refused.set(None);
        let draft = window().location().href();
        let sent = chosen.get_untracked();
        attach.submit();
        held.submissions.spawn(async move {
            let result = sessions.open(opening).await;
            if busy.is_disposed() {
                return;
            }
            busy.set(false);
            match result {
                Ok(viewer) => {
                    // Query-only navigation keeps this form mounted. A late
                    // acceptance must not take over a different or edited draft.
                    let unchanged = chosen.write().accepted(&sent);
                    attach.accepted();
                    if unchanged
                        && window().location().href() == draft
                        && !untrack(|| attach.unfinished())
                    {
                        let detail = Detail::from(viewer.facts());
                        held.opened.set_value(Some((detail.id, viewer)));
                        history.replace(&detail.to_string());
                    }
                }
                Err(refusal) => refused.set(Some(refusal.to_string())),
            }
        });
    });
    Sending {
        send,
        sendable,
        refused,
        attach,
    }
}

/// Why opening was refused, else why the draft cannot be offered.
pub fn note(
    sending: Sending,
    draft: Followed<Drafting>,
    chosen: RwSignal<Chosen>,
) -> Signal<Option<String>> {
    Signal::derive(move || {
        let offered = draft
            .held
            .with(|held| held.as_ref()?.as_ref().err().map(Refusal::to_string));
        let followed = draft
            .refused
            .with(|refused| refused.as_ref().map(Refusal::to_string));
        sending.refused.get().or(offered).or(followed).or_else(|| {
            current(draft, |catalog| {
                chosen.with(|chosen| chosen.unavailable(catalog))
            })
            .flatten()
        })
    })
}

/// What `pick` reads of the draft's catalog, while it offers one: an earlier draft's, shown
/// until the draft named now is answered.
pub fn offered<T>(draft: Followed<Drafting>, pick: impl FnOnce(&DraftCatalog) -> T) -> Option<T> {
    draft
        .held
        .with(|held| held.as_ref()?.as_ref().ok().map(pick))
}

/// What `pick` reads of the catalog of the draft named now, while it offers one: what a form
/// opens is never read from an earlier draft's catalog shown meanwhile.
pub fn current<T>(draft: Followed<Drafting>, pick: impl FnOnce(&DraftCatalog) -> T) -> Option<T> {
    draft.now(|held| held.as_ref().ok().map(pick)).flatten()
}
