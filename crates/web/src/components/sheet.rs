//! A sheet risen over a phone's screen from its foot, the screen dimmed behind it: what it
//! asks or offers, and where it was raised for a prompt, the way to what needs a person
//! next. Its holder draws it while it stands.

use leptos::prelude::*;

use crate::listing::Line;

use super::{Icon, IconName, StateGlyph, Tone, session_row::glyph, session_table::tone};

#[component]
pub fn Sheet(
    /// The id of the heading inside it, which names it.
    #[prop(into)]
    labelled: String,
    /// What needs a person after this, which it ends with.
    #[prop(optional, into)]
    next: Signal<Option<Line>>,
    #[prop(into)] now: Signal<i64>,
    /// What a press on the dimmed screen does, where it closes the sheet.
    #[prop(optional_no_strip)]
    on_close: Option<Callback<()>>,
    children: Children,
) -> impl IntoView {
    let then = move || {
        next.get().map(|line| {
            let standing = line.shown.standing;
            view! {
                <a href=line.detail.to_string() data-sk-hover="true" class="sheet-next">
                    <span class="sheet-next-then">"Then"</span>
                    <StateGlyph glyph=glyph(standing) size=10/>
                    <span class="sheet-next-title">{line.title.clone()}</span>
                    <span class="sheet-next-words" style:color=tone(standing).ink()>{line.shown.words(now.get())}</span>
                    <Icon icon=IconName::ChevronRight size=10 tone=Tone::Muted/>
                </a>
            }
        })
    };
    view! {
        <div class="sheet-scrim" on:click=move |_| {
            if let Some(close) = on_close {
                close.run(());
            }
        }></div>
        <section role="dialog" aria-labelledby=labelled class="sheet">
            <div class="sheet-grip"><span></span></div>
            <div class="sheet-body" class:sheet-body-ended=move || next.with(Option::is_none)>{children()}</div>
            {then}
        </section>
    }
}
