//! The list beside a settings pane: a kind's entries, each saying whose it is, under the
//! plus where the list takes a new one. Its caller owns the selection, and each entry's key.

use leptos::prelude::*;

use super::{Badge, Button, Glyph, IconName, SettingsListRow, Size, TagTone, Variant};

#[derive(Clone)]
pub struct ListItem<K> {
    pub key: K,
    pub name: String,
    /// The badge of the product it is of, where it is a product's own.
    pub badge: Option<Badge>,
    /// Shown only to those who may see it; the caller leaves it out otherwise.
    pub detail: Option<String>,
    /// What kind of thing it is, where a list holds more than one kind.
    pub kind: Option<String>,
    /// Whose it is, in a word.
    pub owner: Option<String>,
    /// It replaces a shared entry of the same name, which it says in place of its detail.
    pub replaces: bool,
    /// It is what every configuration holds unless a layer declares it.
    pub built_in: bool,
    /// Its state, and the words shown beside it.
    pub glyph: Option<(Glyph, Option<String>)>,
    /// Its columns' words, where its kind is drawn as a table.
    /// Each one's words, and whether they are words a machine reads.
    pub cells: Vec<(String, bool)>,
    /// Its switch, where it is switched on and off.
    pub switch: Option<Switched>,
}

/// A row's switch: whether it is on, and what is told as it is switched.
#[derive(Clone)]
pub struct Switched {
    pub on: bool,
    pub on_toggle: Callback<bool>,
}

impl<K> ListItem<K> {
    pub fn new(key: K, name: impl Into<String>) -> Self {
        Self {
            key,
            name: name.into(),
            badge: None,
            detail: None,
            kind: None,
            owner: None,
            replaces: false,
            built_in: false,
            glyph: None,
            cells: Vec::new(),
            switch: None,
        }
    }

    /// It, keyed as `key` makes its key, as a list that holds more than one kind of row
    /// keys it.
    pub fn keyed<J>(self, key: impl FnOnce(K) -> J) -> ListItem<J> {
        ListItem {
            key: key(self.key),
            name: self.name,
            badge: self.badge,
            detail: self.detail,
            kind: self.kind,
            owner: self.owner,
            replaces: self.replaces,
            built_in: self.built_in,
            glyph: self.glyph,
            cells: self.cells,
            switch: self.switch,
        }
    }
}

/// What a list's plus adds, in words, and what is told as it is pressed.
#[derive(Clone)]
pub struct Plus {
    pub label: String,
    pub on_add: Callback<()>,
}

#[component]
pub fn SettingsList<K>(
    #[prop(default = "New".to_owned(), into)] placeholder: String,
    #[prop(into)] rows: Signal<Vec<ListItem<K>>>,
    /// The plus, where the list takes a new entry.
    #[prop(optional, into)]
    plus: Signal<Option<Plus>>,
    /// Additional kinds of entry the list can create.
    #[prop(optional, into)]
    more: Signal<Vec<Plus>>,
    #[prop(into)] selected: Signal<Option<K>>,
    #[prop(into)] on_pick: Callback<K>,
) -> impl IntoView
where
    K: Clone + PartialEq + Send + Sync + 'static,
{
    let drawn = move || {
        rows.get()
            .into_iter()
            .map(|row| {
                let (picked, is) = (row.key.clone(), row.key);
                let note = match (row.replaces, row.built_in) {
                    (true, _) => Some(("Replaces shared".to_owned(), TagTone::Warn)),
                    (_, true) => Some(("Built in".to_owned(), TagTone::Neutral)),
                    _ => None,
                };
                let detail = note.is_none().then_some(row.detail).flatten();
                view! {
                    <SettingsListRow
                        title=row.name
                        badge=row.badge
                        detail=detail
                        kind=row.kind
                        owner=row.owner
                        glyph=row.glyph
                        placeholder=placeholder.clone()
                        selected=Signal::derive(move || selected.get().as_ref() == Some(&is))
                        note=note
                        switch=row.switch
                        on_pick=move |()| on_pick.run(picked.clone())
                    />
                }
            })
            .collect_view()
    };
    view! {
        <nav class="settings-list">
            {move || plus.get().into_iter().chain(more.get()).map(|Plus { label, on_add }| view! {
                <span class="settings-list-plus">
                    <Button label=label variant=Variant::Text size=Size::Row icon=IconName::Plus on_press=on_add/>
                </span>
            }).collect_view()}
            {drawn}
        </nav>
    }
}
