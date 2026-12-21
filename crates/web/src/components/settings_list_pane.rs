//! A list of entries beside the picked draft. A section may also show rows
//! before or after the entries, with a pane of its own.

use leptos::prelude::*;

use crate::{editor::Editor, entries::Key};

use super::{ListBeside, ListItem, Notice, NoticeTone, Plus, SettingsList, SettingsPane, Span};

#[component]
pub(super) fn Unloaded(
    editor: Editor,
    #[prop(optional, into)] failure: Signal<Option<String>>,
) -> impl IntoView {
    move || {
        let (tone, said) = match editor.configured.said().or_else(|| failure.get()) {
            Some(said) => (NoticeTone::Bad, said),
            None if editor.loading() => (NoticeTone::Muted, "Loading configuration…".to_owned()),
            None => return None,
        };
        Some(view! {
            <div class="settings-list-pane-said">
                <Notice tone=tone spans=vec![Span::new(said)]/>
            </div>
        })
    }
}

#[derive(Clone, PartialEq)]
enum Pick<K> {
    Entry(Key),
    Extra(K),
}

#[component]
pub fn SettingsListPane<K>(
    editor: Editor,
    #[prop(optional_no_strip)] beneath: Option<ViewFn>,
    #[prop(optional_no_strip)] choice: Option<ViewFn>,
    #[prop(optional)] before: Signal<Vec<ListItem<K>>>,
    #[prop(optional)] after: Signal<Vec<ListItem<K>>>,
    #[prop(optional)] failure: Signal<Option<String>>,
    #[prop(optional)] extra: RwSignal<Option<K>>,
    #[prop(optional, into)] pane: ViewFn,
) -> impl IntoView
where
    K: Clone + PartialEq + Send + Sync + 'static,
{
    Effect::new(move |_| {
        editor.configured.tab.track();
        editor.configured.admin.track();
        extra.set(None);
    });
    let special = Memo::new(move |_| extra.get());
    let selected = Memo::new(move |_| {
        special
            .get()
            .map(Pick::Extra)
            .or_else(|| editor.picked().map(Pick::Entry))
    });
    let rows = Signal::derive(move || {
        let entries = editor.rows().into_iter().map(|row| row.keyed(Pick::Entry));
        let extras = |rows: Vec<ListItem<K>>| rows.into_iter().map(|row| row.keyed(Pick::Extra));
        extras(before.get())
            .chain(entries)
            .chain(extras(after.get()))
            .collect::<Vec<_>>()
    });
    let plus = Signal::derive(move || {
        editor.plus().map(|label| Plus {
            label,
            on_add: Callback::new(move |()| {
                extra.set(None);
                editor.add();
            }),
        })
    });
    let pick = move |key| match key {
        Pick::Entry(key) => {
            extra.set(None);
            editor.pick(key);
        }
        Pick::Extra(key) => extra.set(Some(key)),
    };
    let list = move || {
        view! {
            <SettingsList placeholder=editor.placeholder() rows plus selected on_pick=pick/>
        }
    };
    // Ordinary entries redraw only when a draft begins, not on each edit or
    // when a new entry gets its saved key. They never remount a special pane.
    let begun = Memo::new(move |_| editor.begun());
    view! {
        <ListBeside list=list>
            <div class="settings-list-pane">
                <Unloaded editor failure/>
                {move || {
                    if special.with(Option::is_some) {
                        return pane.run();
                    }
                    begun.get().map(|_| view! { <SettingsPane editor beneath=beneath.clone() choice=choice.clone()/> }).into_any()
                }}
            </div>
        </ListBeside>
    }
}
