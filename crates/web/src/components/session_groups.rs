//! A phone's list of sessions: those that need a person first under their label, the rest
//! after them, labelled only where something needs a person, each a two-line row; and the
//! ask for more at the end.

use leptos::prelude::*;

use crate::listing::Line;

use super::{Density, LoadMore, More, MoreKind, MoreVariant, SessionSection, Tone};

#[component]
pub fn SessionGroups(
    /// Those that need a person.
    #[prop(into)]
    needing: Signal<Vec<Line>>,
    /// The rest.
    #[prop(into)]
    rest: Signal<Vec<Line>>,
    /// The time what the rows say of the time is said at.
    #[prop(into)]
    now: Signal<i64>,
    #[prop(into)] more: Signal<Option<More>>,
) -> impl IntoView {
    let any_needs = Memo::new(move |_| !needing.with(Vec::is_empty));
    let any_rest = Memo::new(move |_| !rest.with(Vec::is_empty));
    view! {
        <div class="session-groups">
            {move || any_needs.get().then(|| view! {
                <SessionSection label="Needs you" tone=Tone::Warn lines=needing now=now density=Density::Phone/>
            })}
            {move || any_rest.get().then(|| view! {
                <SessionSection label="Recent" headed=any_needs.get() lines=rest now=now density=Density::Phone/>
            })}
        </div>
        {move || more.get().map(|more| view! {
            <div class="session-groups-more">
                <LoadMore shown=more.shown total=more.total kind=MoreKind::More variant=MoreVariant::Link on_more=more.on_more/>
            </div>
        })}
    }
}
