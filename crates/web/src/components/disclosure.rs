//! A row that opens what is under it; whoever holds it owns whether it is open and draws
//! what it shows.

use leptos::prelude::*;

use super::{Glyph, Icon, IconName, Span, Spans, StateGlyph, Tone};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DisclosureStyle {
    Row,
    Toolbar,
    Panel,
    Inline,
    Heading,
    Compact,
}

#[component]
pub fn Disclosure(
    #[prop(into)] open: Signal<bool>,
    #[prop(into)] summary: Signal<Vec<Span>>,
    #[prop(optional, into)] meta: Signal<Vec<Span>>,
    #[prop(optional, into)] glyph: MaybeProp<Glyph>,
    style: DisclosureStyle,
    /// The id of what the row opens.
    #[prop(optional, into)]
    controls: Option<String>,
    #[prop(into)] on_toggle: Callback<bool>,
) -> impl IntoView {
    let class = match style {
        DisclosureStyle::Row => "disclosure disclosure-row",
        DisclosureStyle::Toolbar => "disclosure disclosure-toolbar",
        DisclosureStyle::Panel => "disclosure disclosure-panel",
        DisclosureStyle::Inline => "disclosure disclosure-inline",
        DisclosureStyle::Heading => "disclosure disclosure-inline disclosure-heading",
        DisclosureStyle::Compact => "disclosure disclosure-inline disclosure-compact",
    };
    let toggle = move |_| on_toggle.run(!open.get_untracked());
    view! {
        <button
            type="button"
            aria-expanded=move || open.get().to_string()
            aria-controls=controls
            data-sk-hover=(style != DisclosureStyle::Panel).to_string()
            class=class
            on:click=toggle
        >
            <Icon icon=IconName::ChevronRight size=10 tone=Tone::Muted/>
            {move || glyph.get().map(|glyph| view! { <StateGlyph glyph=glyph size=12/> })}
            <span class="disclosure-summary"><Spans spans=summary/></span>
            {move || (!meta.with(Vec::is_empty)).then(|| view! {
                <span class="disclosure-meta"><Spans spans=meta/></span>
            })}
        </button>
    }
}
