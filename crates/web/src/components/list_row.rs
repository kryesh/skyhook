//! One flat row of a hairline list: one choice of several, a setting that switches, a line
//! with a button at its end, or an option of a list a text box completes from, each with
//! its name, its mark, its product's badge, what it says of itself and a tag. Wide, its
//! detail follows its name on one line, giving way before the name does; narrow, under it.

use leptos::{either::EitherOf5, prelude::*};

use super::{
    Badge, Button, Icon, IconName, ProductBadge, Size, Switch, Tag, TagTone, Tone, Variant,
};

/// What a row is beside its words.
#[derive(Clone)]
pub enum RowControl {
    /// One choice of several, checked while it is the one chosen.
    Choice {
        checked: Signal<bool>,
        on_press: Callback<()>,
    },
    /// A setting that switches; one that cannot be used yet greys its whole row.
    Switch {
        on: Signal<bool>,
        disabled: Signal<bool>,
        on_toggle: Callback<bool>,
    },
    /// A button at its end.
    Button {
        label: String,
        on_press: Callback<()>,
    },
    /// One option of a list a text box completes from, named `id` for the box to say
    /// which is highlighted; pressing it takes it, and leaves the focus in the box.
    Option {
        id: String,
        highlighted: Signal<bool>,
        on_press: Callback<()>,
    },
    /// Its words alone.
    Plain,
}

#[component]
pub fn ListRow(
    #[prop(into)] title: Signal<String>,
    #[prop(optional, into)] detail: Signal<String>,
    /// A mark before the title saying what kind of entry it is.
    #[prop(optional, into)]
    icon: Signal<Option<IconName>>,
    #[prop(optional, into)] badge: Signal<Option<Badge>>,
    #[prop(optional, into)] tag: Signal<Option<(String, TagTone)>>,
    /// The title is a name a machine gave, in the mono face a step under the words beside it.
    #[prop(optional)]
    mono: bool,
    /// A rule above it, as every row but a list's first has, which is so unless it is said.
    #[prop(optional, into)]
    ruled: MaybeProp<bool>,
    control: RowControl,
) -> impl IntoView {
    let words = view! {
        <span class="list-row-words">
            <span class="list-row-head">
                {move || icon.get().map(|icon| view! { <Icon icon=icon size=12 tone=Tone::Second/> })}
                <span class="list-row-title" class:list-row-mono=mono>{title}</span>
                {move || badge.get().map(|badge| view! { <ProductBadge badge/> })}
            </span>
            {move || {
                let detail = detail.get();
                (!detail.is_empty()).then(|| view! {
                    <span class="list-row-detail"><span class="list-row-dot">" · "</span>{detail}</span>
                })
            }}
        </span>
    };
    let tag = move || {
        tag.get()
            .map(|(text, tone)| view! { <Tag text=text tone=tone/> })
    };
    let ruled = move || ruled.get().unwrap_or(true);
    match control {
        RowControl::Choice { checked, on_press } => EitherOf5::A(view! {
            <button
                type="button"
                role="radio"
                aria-checked=move || checked.get().to_string()
                data-sk-hover="true"
                class="list-row list-row-choice"
                class:list-row-ruled=ruled
                on:click=move |_| on_press.run(())
            >
                {words}
                {tag}
                <span class="list-row-check">
                    {move || checked.get().then(|| view! { <Icon icon=IconName::Check size=14/> })}
                </span>
            </button>
        }),
        RowControl::Switch {
            on,
            disabled,
            on_toggle,
        } => EitherOf5::B(view! {
            <div class="list-row list-row-line" class:list-row-ruled=ruled class:list-row-disabled=disabled>
                {words}
                {tag}
                <Switch on=on disabled=disabled on_toggle=on_toggle/>
            </div>
        }),
        RowControl::Button { label, on_press } => EitherOf5::C(view! {
            <div class="list-row list-row-line" class:list-row-ruled=ruled>
                {words}
                {tag}
                <Button label=label variant=Variant::Neutral size=Size::Row on_press=on_press/>
            </div>
        }),
        RowControl::Option {
            id,
            highlighted,
            on_press,
        } => EitherOf5::D(view! {
            <div
                id=id
                role="option"
                aria-selected=move || highlighted.get().to_string()
                data-sk-hover="true"
                class="list-row list-row-option"
                class:list-row-ruled=ruled
                class:list-row-highlighted=highlighted
                on:mousedown=|event| event.prevent_default()
                on:click=move |_| on_press.run(())
            >
                {words}
                {tag}
            </div>
        }),
        RowControl::Plain => EitherOf5::E(view! {
            <div class="list-row list-row-line" class:list-row-ruled=ruled>
                {words}
                {tag}
            </div>
        }),
    }
}
