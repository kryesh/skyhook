//! Items written one by one: each a tag with its remove button, then a field that adds the
//! next on Enter, after a choice of its kind where items have kinds.

use crate::settings::{Choice, Item};
use leptos::prelude::*;

use super::{Button, IconName, Input, Opt, Select, Size, Tag, Variant};

/// An item as the list shows it: its kind's name, then its text.
fn shown(item: &Item) -> String {
    match &item.kind {
        Some(kind) => format!("{kind} {}", item.text),
        None => item.text.clone(),
    }
}

#[component]
pub fn ItemList(
    #[prop(into)] items: Signal<Vec<Item>>,
    /// The kinds an item may be.
    #[prop(optional, into)]
    kinds: Signal<Vec<Choice>>,
    #[prop(optional, into)] placeholder: MaybeProp<String>,
    #[prop(optional)] mono: bool,
    #[prop(optional, into)] disabled: Signal<bool>,
    #[prop(optional, into)] id: Option<String>,
    #[prop(into)] on_add: Callback<Item>,
    #[prop(into)] on_remove: Callback<usize>,
) -> impl IntoView {
    let draft = RwSignal::new(String::new());
    crate::page::protect(move || !draft.with(String::is_empty));
    // The kind chosen, else the first the list offers now.
    let chosen = RwSignal::new(None::<String>);
    let kind = Signal::derive(move || {
        let offered = kinds.with(|kinds| kinds.first().map(|kind| kind.name.clone()));
        chosen
            .get()
            .filter(|name| kinds.with(|kinds| kinds.iter().any(|kind| kind.name == *name)))
            .or(offered)
    });
    let add = move |text: String| {
        let text = text.trim().to_owned();
        if text.is_empty() {
            return;
        }
        on_add.run(Item {
            kind: kind.get_untracked(),
            text,
        });
        draft.set(String::new());
    };
    let listed = {
        move || {
            items
                .get()
                .into_iter()
                .enumerate()
                .map(|(at, item)| {
                    let shown = shown(&item);
                    view! {
                        <span class="item-list-item">
                            <Tag text=shown.clone() mono=mono/>
                            <Button
                                label="Remove"
                                variant=Variant::Ghost
                                size=Size::Row
                                icon=IconName::Close
                                icon_only=true
                                on_press=move |()| on_remove.run(at)
                            />
                        </span>
                    }
                })
                .collect_view()
        }
    };
    let options = Signal::derive(move || {
        kinds.with(|kinds| {
            (kinds.iter())
                .map(|kind| Opt::new(kind.name.clone(), kind.label.clone()))
                .collect::<Vec<_>>()
        })
    });
    let has_kinds = Memo::new(move |_| kinds.with(|kinds| !kinds.is_empty()));
    let choose = move || {
        (has_kinds.get() && !disabled.get()).then(|| {
            view! {
                <span class="item-list-kind">
                    <Select
                        options=options
                        value=Signal::derive(move || kind.get().unwrap_or_default())
                        size=Size::Row
                        on_change=move |next: String| chosen.set(Some(next))
                    />
                </span>
            }
        })
    };
    view! {
        {listed}
        {choose}
        <span class="item-list-add" class:item-list-add-words=!mono>
            <Input
                id=id
                value=draft
                placeholder=placeholder
                size=Size::Row
                mono=mono
                disabled=disabled
                on_input=move |next: String| draft.set(next)
                on_enter=Some(Callback::new(add))
            />
        </span>
    }
}
