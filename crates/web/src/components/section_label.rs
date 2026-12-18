//! A section's small capitalised label, as a heading of a rank or as words in a line.

use leptos::{either::EitherOf3, prelude::*};

use super::Tone;

#[component]
pub fn SectionLabel(
    #[prop(into)] text: Signal<String>,
    /// The heading's rank, or none for words in a line.
    #[prop(default = Some(2))]
    level: Option<u8>,
    #[prop(optional, into)] id: MaybeProp<String>,
    #[prop(default = Tone::Muted)] tone: Tone,
) -> impl IntoView {
    match level {
        Some(2) => EitherOf3::A(view! {
            <h2 id=id class="section-label" style:color=tone.ink()>{text}</h2>
        }),
        Some(_) => EitherOf3::B(view! {
            <h3 id=id class="section-label" style:color=tone.ink()>{text}</h3>
        }),
        // Its line is as tall as a line of the words around it, as a heading's is not, so it
        // stands as far above the control it names as the canvas sets it.
        None => EitherOf3::C(view! {
            <span class="section-label-line">
                <span id=id class="section-label section-label-plain" style:color=tone.ink()>{text}</span>
            </span>
        }),
    }
}
