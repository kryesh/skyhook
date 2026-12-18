//! A row that opens what is under it; whoever holds it owns whether it is open and draws
//! what it shows.

use leptos::prelude::*;

use super::{Glyph, Icon, IconName, Size, Span, Spans, StateGlyph, Tone};

#[component]
pub fn Disclosure(
    #[prop(into)] open: Signal<bool>,
    #[prop(into)] summary: Signal<Vec<Span>>,
    #[prop(optional, into)] meta: Signal<Vec<Span>>,
    #[prop(optional, into)] glyph: MaybeProp<Glyph>,
    /// The chevron at the row's end rather than its start.
    #[prop(optional)]
    chevron_end: bool,
    #[prop(optional)] size: Size,
    /// The row sits on the panel ground.
    #[prop(optional)]
    panel: bool,
    #[prop(optional)] mono: bool,
    /// The id of what the row opens.
    #[prop(optional, into)]
    controls: Option<String>,
    #[prop(into)] on_toggle: Callback<bool>,
) -> impl IntoView {
    let chevron = move || {
        if open.get() {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        }
    };
    let toggle = move |_| on_toggle.run(!open.get_untracked());
    view! {
        <button
            type="button"
            aria-expanded=move || open.get().to_string()
            aria-controls=controls
            data-sk-hover=(!panel).to_string()
            class=format!("disclosure disclosure-{}", size.name())
            class:disclosure-panel=panel
            class:disclosure-mono=mono
            on:click=toggle
        >
            {(!chevron_end).then(|| view! { <Icon icon=chevron size=10 tone=Tone::Muted/> })}
            {move || glyph.get().map(|glyph| view! { <StateGlyph glyph=glyph size=12/> })}
            <span class="disclosure-summary"><Spans spans=summary/></span>
            {move || (!meta.with(Vec::is_empty)).then(|| view! {
                <span class="disclosure-meta"><Spans spans=meta/></span>
            })}
            {chevron_end.then(|| view! { <Icon icon=chevron size=10 tone=Tone::Muted/> })}
        </button>
    }
}
