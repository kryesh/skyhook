//! A row of the list beside a settings pane: the entry's name, a short detail where its
//! reader may see it or a note in its place, what kind of thing it is where the list holds
//! more than one, whose it is, its state's mark, and its switch.

use leptos::prelude::*;

use super::{Badge, Glyph, ProductBadge, StateGlyph, Switch, Switched, Tag, TagTone};

#[component]
pub fn SettingsListRow(
    #[prop(into)] title: String,
    /// The badge of the product it is of, where it is a product's own.
    #[prop(optional_no_strip)]
    badge: Option<Badge>,
    #[prop(optional_no_strip)] detail: Option<String>,
    #[prop(optional_no_strip)] kind: Option<String>,
    /// Whose it is, in a word.
    #[prop(optional_no_strip)]
    owner: Option<String>,
    /// Its state, and the words shown beside it.
    #[prop(optional_no_strip)]
    glyph: Option<(Glyph, Option<String>)>,
    /// What an entry with no name yet is called.
    #[prop(default = "New".to_owned(), into)]
    placeholder: String,
    #[prop(into)] selected: Signal<bool>,
    /// A note in place of the detail, such as that it replaces a shared entry.
    #[prop(optional_no_strip)]
    note: Option<(String, TagTone)>,
    #[prop(optional_no_strip)] switch: Option<Switched>,
    #[prop(into)] on_pick: Callback<()>,
) -> impl IntoView {
    let unnamed = title.is_empty();
    let name = if unnamed { placeholder } else { title };
    view! {
        <div class="settings-list-row" class:settings-list-row-on=selected>
            <button
                type="button"
                aria-pressed=move || selected.get().to_string()
                data-sk-hover=move || (!selected.get()).to_string()
                class="settings-list-row-pick"
                class:settings-list-row-unnamed=unnamed
                on:click=move |_| on_pick.run(())
            >
                <span class="settings-list-row-name" class:settings-list-row-mono=!unnamed>{name.clone()}</span>
                {badge.map(|badge| view! { <ProductBadge badge/> })}
                <span class="settings-list-row-gap"></span>
                {note.map(|(text, tone)| view! { <Tag text=text tone=tone/> })}
                {detail.filter(|detail| !detail.is_empty()).map(|detail| view! {
                    <span class="settings-list-row-detail">{detail}</span>
                })}
                {kind.map(|kind| view! { <span class="settings-list-row-kind">{kind}</span> })}
                {owner.map(|owner| view! { <span class="settings-list-row-owner">{owner}</span> })}
                {glyph.map(|(glyph, words)| view! { <StateGlyph glyph=glyph size=11 text=words/> })}
            </button>
            {switch.map(|Switched { on, on_toggle }| view! {
                <span class="settings-list-row-switch">
                    <Switch name=name on=on on_toggle=on_toggle/>
                </span>
            })}
        </div>
    }
}
