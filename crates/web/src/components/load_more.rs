//! What asks for more of a list than is shown; its words come from the counts, so they never
//! disagree with what is left to show. Nothing is drawn once all is shown.

use leptos::{either::EitherOf3, prelude::*};

use super::{Button, Size, Variant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoreKind {
    Earlier,
    More,
    Older(&'static str),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MoreVariant {
    #[default]
    Button,
    Bar,
    Link,
}

#[component]
pub fn LoadMore(
    shown: u64,
    total: u64,
    kind: MoreKind,
    #[prop(optional)] variant: MoreVariant,
    #[prop(into)] on_more: Callback<()>,
) -> impl IntoView {
    let left = total.saturating_sub(shown);
    if left == 0 {
        return None;
    }
    let text = match kind {
        MoreKind::More => "Show more".to_owned(),
        MoreKind::Older(noun) => {
            let plural = if left == 1 { "" } else { "s" };
            format!("{left} older {noun}{plural}")
        }
        MoreKind::Earlier => format!("Show {left} earlier"),
    };
    Some(match variant {
        MoreVariant::Button => EitherOf3::A(view! {
            <Button label=text variant=Variant::Neutral size=Size::Toolbar on_press=on_more/>
        }),
        MoreVariant::Bar => EitherOf3::B(view! {
            <button
                type="button"
                data-sk-hover="true"
                class="load-more-bar"
                on:click=move |_| on_more.run(())
            >
                {text}
            </button>
        }),
        MoreVariant::Link => EitherOf3::C(view! {
            <Button label=text variant=Variant::Text size=Size::Row on_press=on_more/>
        }),
    })
}
