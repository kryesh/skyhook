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

use leptos::prelude::*;
use leptos_router::{NavigateOptions, hooks::use_navigate};
use skyhook_display::{Draft, DraftCatalog, Opening, Refusal};
use skyhook_media::Attachment;

use crate::{
    components::ComposerAttach, draft::Chosen, listing::Detail, live::Followed, pages::shell::Held,
};

/// Open a new session as `opening` says, keeping its viewer for its screen.
async fn start(held: Held, opening: Opening) -> Result<Detail, Refusal> {
    let sessions = held.link.0.get_untracked().ok_or(Refusal::Disconnected)?;
    let viewer = sessions.open(opening).await?;
    let detail = Detail::from(viewer.facts());
    held.opened.set_value(Some((detail.id, viewer)));
    Ok(detail)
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

/// Both the button and its callback need a complete opening, including every file.
pub fn sender(
    chosen: RwSignal<Chosen>,
    opening: impl Fn(&[Attachment]) -> Option<Opening> + Send + Sync + 'static,
) -> Sending {
    let held = expect_context::<Held>();
    let tasks = crate::page::Tasks::here();
    let navigate = use_navigate();
    let (busy, refused) = (RwSignal::new(false), RwSignal::new(None::<String>));
    let attach = ComposerAttach::new(RwSignal::new(None));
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
        busy.set(true);
        refused.set(None);
        attach.refused.set(None);
        let navigate = navigate.clone();
        tasks.spawn(async move {
            match start(held, opening).await {
                Ok(detail) => navigate(&format!("/{detail}"), NavigateOptions::default()),
                Err(refusal) => {
                    refused.try_set(Some(refusal.to_string()));
                }
            }
            busy.try_set(false);
        });
    });
    Sending {
        send,
        sendable,
        refused,
        attach,
    }
}

/// What a form says under its message: why the file chosen last could not be attached,
/// else what its start was refused, else why its draft cannot be offered.
pub fn note(
    sending: Sending,
    draft: Followed<Draft>,
    chosen: RwSignal<Chosen>,
) -> Signal<Option<String>> {
    Signal::derive(move || {
        let offered = draft
            .held
            .with(|held| held.as_ref()?.as_ref().err().map(Refusal::to_string));
        let followed = draft
            .refused
            .with(|refused| refused.as_ref().map(Refusal::to_string));
        (sending.attach.refused.get())
            .or(sending.refused.get())
            .or(offered)
            .or(followed)
            .or_else(|| {
                current(draft, |catalog| {
                    chosen.with(|chosen| chosen.unavailable(catalog))
                })
                .flatten()
            })
    })
}

/// What `pick` reads of the draft's catalog, while it offers one: an earlier draft's, shown
/// until the draft named now is answered.
pub fn offered<T>(draft: Followed<Draft>, pick: impl FnOnce(&DraftCatalog) -> T) -> Option<T> {
    draft
        .held
        .with(|held| held.as_ref()?.as_ref().ok().map(pick))
}

/// What `pick` reads of the catalog of the draft named now, while it offers one: what a form
/// opens is never read from an earlier draft's catalog shown meanwhile.
pub fn current<T>(draft: Followed<Draft>, pick: impl FnOnce(&DraftCatalog) -> T) -> Option<T> {
    draft.now(|held| held.as_ref().ok().map(pick)).flatten()
}
