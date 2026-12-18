//! A labelled list of sessions, such as those that need a person or the chats: each row as
//! its density draws it, and the older ones asked for at its end.

use leptos::prelude::*;
use skyhook_display::identity::SessionId;

use crate::listing::Line;

use super::{
    Density, LoadMore, Meta, MoreKind, MoreVariant, SectionLabel, SessionRow, Tone,
    session_row::keyed, slug,
};

/// How many a list shows of how many there are, what one of them is called in the ask for
/// more, and what asks for more.
#[derive(Clone, Copy)]
pub struct Older {
    pub shown: u64,
    pub total: u64,
    pub noun: &'static str,
    pub on_more: Callback<()>,
}

#[component]
pub fn SessionSection(
    #[prop(into)] label: String,
    /// The label's ink.
    #[prop(default = Tone::Muted)]
    tone: Tone,
    #[prop(into)] lines: Signal<Vec<Line>>,
    /// The time what the rows say of the time is said at.
    #[prop(into)]
    now: Signal<i64>,
    #[prop(optional)] density: Density,
    /// Whether its label is shown: a phone's list labels the rest of its sessions only
    /// beside those that need a person.
    #[prop(default = true)]
    headed: bool,
    #[prop(optional)] meta: Meta,
    #[prop(optional, into)] more: Signal<Option<Older>>,
    /// The session shown now.
    #[prop(optional, into)]
    current: Signal<Option<SessionId>>,
) -> impl IntoView {
    let id = format!("session-section-{}", slug(&label));
    let compact = density == Density::Compact;
    let phone = density == Density::Phone;
    let rows = keyed(lines, move |line| {
        let is = Signal::derive(move || line.with(|line| current.get() == Some(line.detail.id)));
        view! { <SessionRow line now density meta current=is/> }
    });
    view! {
        <section aria-labelledby=headed.then(|| id.clone()) class="session-section" class:session-section-compact=compact class:session-section-phone=phone>
            {headed.then(|| view! { <div class="session-section-head"><SectionLabel text=label id=id.clone() tone=tone/></div> })}
            {rows}
            {move || more.get().map(|more| view! {
                <span class="session-section-more">
                    <LoadMore shown=more.shown total=more.total kind=MoreKind::Older(more.noun) variant=MoreVariant::Link on_more=more.on_more/>
                </span>
            })}
        </section>
    }
}
