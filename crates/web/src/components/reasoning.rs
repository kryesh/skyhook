//! A part of an agent's reasoning: a line of its own where it is one, else folded to a row
//! naming it, with how long its block took or a clock while it streams, opening onto its
//! text. Its holder owns whether it is open.

use leptos::prelude::*;

use crate::conversation::Time;

use super::{Disclosure, Elapsed, Markdown, MarkdownSize, Size, Span, Tone};

#[component]
pub fn Reasoning(
    /// What it is folded under and what follows that; none where it is a line of its own.
    #[prop(into)]
    title: Signal<Option<(String, Option<&'static str>)>>,
    /// Its line, or the text it opens onto, in Markdown.
    #[prop(into)]
    text: Signal<String>,
    #[prop(into)] time: Signal<Option<Time>>,
    /// Still streaming.
    #[prop(into)]
    live: Signal<bool>,
    #[prop(into)] open: Signal<bool>,
    #[prop(into)] on_toggle: Callback<bool>,
    /// The id of its text, which the row controls.
    #[prop(into)]
    id: String,
) -> impl IntoView {
    let tone = move || {
        if live.get() {
            Tone::Accent
        } else {
            Tone::Muted
        }
    };
    let meta = Signal::derive(move || {
        (time.get().into_iter())
            .map(|time| Span::time(time).tone(Tone::Muted).mono())
            .collect::<Vec<_>>()
    });
    // Drawn again only as it becomes a line of its own or stops being one.
    let inline = Memo::new(move |_| title.with(Option::is_none));
    move || {
        match inline.get() {
        true => view! {
            <div class="reasoning reasoning-inline">
                <div class="reasoning-line"><Markdown text=text size=MarkdownSize::Small quiet=true line=true/></div>
                <span class="reasoning-time">{move || time.get().map(|time| view! { <Elapsed time/> })}</span>
            </div>
        }
        .into_any(),
        false => {
            let summary = Signal::derive(move || {
                title.with(|title| {
                    let Some((title, suffix)) = title else {
                        return Vec::new();
                    };
                    let mut spans = vec![Span::new(title.clone()).tone(tone()).strong()];
                    spans.extend(suffix.map(|suffix| Span::new(suffix).tone(Tone::Muted)));
                    spans
                })
            });
            let shown = move || open.get() && !text.with(String::is_empty);
            let id = id.clone();
            view! {
                <div class="reasoning">
                    <Disclosure open=open summary=summary meta=meta size=Size::Row controls=id.clone() on_toggle=on_toggle/>
                    {move || shown().then(|| view! {
                        <div id=id.clone() class="reasoning-body"><Markdown text=text size=MarkdownSize::Small quiet=true/></div>
                    })}
                </div>
            }
            .into_any()
        }
    }
    }
}
