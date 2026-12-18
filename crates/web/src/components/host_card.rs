//! A place sessions run as a phone lists it: its name and, a host's, its state, its
//! processor, memory and storage as meters while it is online, and how many sessions it
//! holds; leading to its view where it has one. What it shows is read as it changes.

use leptos::prelude::*;

use crate::listing::{host::held, load::Load};

use super::{Glyph, Meter, Readout, StateGlyph};

#[component]
pub fn HostCard(
    #[prop(into)] name: Signal<String>,
    #[prop(optional, into)] health: Signal<Option<Glyph>>,
    #[prop(optional, into)] load: Signal<Option<Load>>,
    #[prop(into)] sessions: Signal<u32>,
    #[prop(optional, into)] href: Option<String>,
) -> impl IntoView {
    let loaded = Memo::new(move |_| load.with(Option::is_some));
    let meters = move || {
        load.get().map(|load| {
            let rows = [
                ("CPU", Some(load.cpu)),
                ("Mem", Some(load.memory)),
                ("Storage", load.storage),
            ];
            let rows = rows.into_iter().filter_map(|(label, measure)| {
                let measure = measure?;
                Some(view! {
                    <span class="host-card-label">{label}</span>
                    <Meter value=measure.value total=measure.total readout=Readout::End/>
                })
            });
            view! { <span class="host-card-meters">{rows.collect_view()}</span> }
        })
    };
    view! {
        <a href=href class="host-card" class:host-card-loaded=loaded>
            <span class="host-card-head">
                <span class="host-card-name">{name}</span>
                {move || health.get().map(|glyph| view! { <StateGlyph glyph=glyph word=true/> })}
            </span>
            {meters}
            <span class="host-card-foot">{move || held(sessions.get())}</span>
        </a>
    }
}
