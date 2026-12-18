//! A kind of configuration entry as a list beside a pane: its entries, each saying whose it
//! is, under its plus, beside the picked entry's settings.

use leptos::prelude::*;

use crate::editor::Editor;

use super::{ListBeside, Notice, NoticeTone, Plus, SettingsList, SettingsPane, Span};

/// What the server said where no entry could be shown.
#[component]
pub(super) fn Unloaded(editor: Editor) -> impl IntoView {
    move || {
        editor.configured.said().map(|said| {
            view! {
                <div class="settings-list-pane-said">
                    <Notice tone=NoticeTone::Bad spans=vec![Span::new(said)]/>
                </div>
            }
        })
    }
}

#[component]
pub fn SettingsListPane(
    editor: Editor,
    /// What the pane shows beneath an entry's settings.
    #[prop(optional_no_strip)]
    beneath: Option<ViewFn>,
) -> impl IntoView {
    // The pane is drawn again for each draft begun, never for an edit of the one shown.
    let picked = Memo::new(move |_| editor.picked());
    let begun = Memo::new(move |_| editor.begun());
    let list = move || {
        view! {
            <SettingsList
                placeholder=editor.placeholder()
                rows=Signal::derive(move || editor.rows())
                plus=Signal::derive(move || editor.plus().map(|label| Plus {
                    label,
                    on_add: Callback::new(move |()| editor.add()),
                }))
                selected=picked
                on_pick=move |key| editor.pick(key)
            />
        }
    };
    view! {
        <ListBeside list=list>
            {move || {
                begun.get();
                let beneath = beneath.clone();
                match picked.with_untracked(Option::is_some) {
                    true => view! { <SettingsPane editor beneath/> }.into_any(),
                    false => view! { <Unloaded editor/> }.into_any(),
                }
            }}
        </ListBeside>
    }
}
