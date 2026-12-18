//! The heading a conversation's card starts with: its state's mark and title, what it is
//! about, where it stands among others and what can be done from it. The state is carried
//! by the mark and the title's ink alone; the card around it stays neutral.

use leptos::prelude::*;

use super::{Action, Glyph, Size, StateGlyph};

#[component]
pub fn CardHeader(
    glyph: Glyph,
    #[prop(into)] title: Signal<String>,
    /// The id the card is labelled by.
    #[prop(into)]
    id: String,
    #[prop(optional, into)] text: Signal<String>,
    #[prop(optional, into)] meta: Signal<String>,
    #[prop(optional, into)] actions: Signal<Vec<Action>>,
    /// Ruled off from what follows; unruled, its holder draws more of the heading under it.
    #[prop(default = true)]
    ruled: bool,
    /// Its meta shown on a narrow screen alone.
    #[prop(optional)]
    meta_narrow: bool,
    /// Its actions shown on a wide screen alone.
    #[prop(optional)]
    actions_wide: bool,
) -> impl IntoView {
    let tone = match glyph {
        Glyph::Needs => "card-header-needs",
        Glyph::Failed => "card-header-failed",
        _ => "card-header-paused",
    };
    view! {
        <div class=format!("card-header {tone}") class:card-header-ruled=ruled>
            <span class="card-header-mark"><StateGlyph glyph=glyph size=12/></span>
            <h2 id=id class="card-header-title">{title}</h2>
            {move || (!text.with(String::is_empty)).then(|| view! { <span class="card-header-text">{text}</span> })}
            <span class="card-header-gap"></span>
            {move || (!meta.with(String::is_empty)).then(|| view! {
                <span class="card-header-meta" class:card-header-meta-narrow=meta_narrow>{meta}</span>
            })}
            {move || {
                let actions = actions.get();
                (!actions.is_empty()).then(|| view! {
                    <span class="card-header-actions" class:card-header-actions-wide=actions_wide>
                        {actions.into_iter().map(|action| action.button(Size::Row)).collect_view()}
                    </span>
                })
            }}
        </div>
    }
}
