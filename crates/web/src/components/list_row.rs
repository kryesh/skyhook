//! A list row with an optional detail, tag and control.

use leptos::{either::EitherOf5, prelude::*};

use super::{Button, Icon, IconName, Size, Switch, Tag, TagTone, Variant};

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
            <span class="list-row-title" class:list-row-mono=mono>{title}</span>
            {move || {
                let detail = detail.get();
                (!detail.is_empty()).then(|| view! {
                    <span class="list-row-detail">{detail}</span>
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
                <Switch name=title on=on disabled=disabled on_toggle=on_toggle/>
            </div>
        }),
        RowControl::Button { label, on_press } => EitherOf5::C(view! {
            <div class="list-row list-row-line" class:list-row-ruled=ruled>
                {words}
                {tag}
                <Button label=label.clone() variant=Variant::Neutral size=Size::Row on_press=on_press
                    attr:aria-label=move || format!("{label}: {}", title.get())/>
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
