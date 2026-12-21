//! The pane that edits one entry of a kind: its header, with a tab for each group the
//! schema shows as one; the rows of the tab shown, its rare settings folded; and what the
//! server refused of a save, under each setting it names and, of the entry as a whole, as
//! the header's state, or, where its row changed since it was read, above the rows with what
//! settles it, as of a deletion or a switch refused so. Every kind's pane is this one, drawn from the entry's schema; an
//! entry read and not written here is its words.

use crate::settings::{Form, Note};
use leptos::prelude::*;

use crate::editor::Editor;
use crate::entries::Owner;

use super::{
    Glyph, Notes, OnEdit, OwnerChoice, PaneTab, Placed, SettingFolds, SettingRows,
    SettingsPaneHeader, StaleNotice, TabNote,
};

#[component]
pub fn SettingsPane(
    editor: Editor,
    /// Forms shown side by side need distinct label and input ids.
    #[prop(optional, into)]
    key: Option<String>,
    /// What the pane shows beneath the entry's settings, which its kind adds to them.
    #[prop(optional_no_strip)]
    beneath: Option<ViewFn>,
    /// What a new entry of the kind chooses before its owner.
    #[prop(optional_no_strip)]
    choice: Option<ViewFn>,
) -> impl IntoView {
    let title = Signal::derive(move || editor.title());
    let form = Memo::new(move |_| editor.form().unwrap_or_default());
    let placed = Placed {
        counted: form.with_untracked(|form| !form.tabs.is_empty()),
        located: Some(editor.located()),
        attention: Signal::derive(move || editor.attention()),
    };
    let read_only = editor.read_only();
    let refused = Memo::new(move |_| editor.refused());
    let name_error = Memo::new(move |_| editor.name_error());
    let notes: Signal<Notes> = Signal::derive(move || {
        let mut notes = refused.with(|refused| {
            refused
                .as_ref()
                .map(|refused| refused.notes.clone())
                .unwrap_or_default()
        });
        if let Some(error) = name_error.get() {
            notes.push((Vec::new(), error.to_string()));
        }
        notes
    });
    let tabs = Memo::new(move |_| {
        form.with(|form| {
            (form.tabs.iter())
                .map(|tab| {
                    let noted = notes.with(|notes| {
                        tab.rows
                            .iter()
                            .chain(tab.folds.iter().flat_map(|fold| &fold.rows))
                            .any(|row| {
                                notes.iter().any(|(path, _)| {
                                    path == &row.path
                                        || (!row.path.is_empty() && path.starts_with(&row.path))
                                })
                            })
                    });
                    // The tab that names the entry marks what stops sessions using it.
                    let names = tab.rows.iter().any(|row| row.path.is_empty());
                    let signed_out = names && editor.signed_out();
                    let note = match (noted || signed_out, tab.note()) {
                        (true, _) => Some(TabNote::Warn),
                        (false, Note::Count(count)) => Some(TabNote::Count(count as u64)),
                        (false, Note::Set(set)) => Some(TabNote::Set(set)),
                    };
                    PaneTab {
                        label: tab.label.clone(),
                        note: (!read_only).then_some(note).flatten(),
                    }
                })
                .collect::<Vec<_>>()
        })
    });
    // A new entry opens on the tab that names it.
    let named = (editor.unsaved())
        .then(|| {
            form.with_untracked(|form| {
                form.tabs
                    .iter()
                    .find(|tab| tab.rows.iter().any(|row| row.path.is_empty()))
                    .map(|tab| tab.label.clone())
            })
        })
        .flatten();
    let shown = RwSignal::new(named.unwrap_or_default());
    let tab = Signal::derive(move || {
        let shown = shown.get();
        tabs.with(|tabs| match tabs.iter().any(|tab| tab.label == shown) {
            true => shown,
            false => tabs
                .first()
                .map(|tab| tab.label.clone())
                .unwrap_or_default(),
        })
    });
    // What the kind adds beneath the settings shows on the tab that names the entry.
    let naming = Signal::derive(move || {
        let tab = tab.get();
        form.with(|form| {
            form.tabs.is_empty()
                || (form.tabs.iter()).any(|held| {
                    held.label == tab && held.rows.iter().any(|row| row.path.is_empty())
                })
        })
    });
    let on_edit: OnEdit = Callback::new(move |(path, edit)| editor.edit(path, edit));
    let part = move |pick: fn(&Form, &str) -> Option<Vec<crate::settings::Setting>>| {
        Signal::derive(move || form.with(|form| pick(form, &tab.get())).unwrap_or_default())
    };
    let rows = part(|form, tab| {
        let mut rows = form.rows.clone();
        let picked = form.tabs.iter().find(|held| held.label == tab);
        rows.extend(picked.into_iter().flat_map(|tab| tab.rows.clone()));
        // A text of many lines closes the entry, after every other setting.
        rows.sort_by_key(|row| {
            matches!(
                row.control,
                crate::settings::Control::Text {
                    writing: skyhook_base::decode::Writing::Document,
                    ..
                }
            )
        });
        Some(rows)
    });
    let folds = Signal::derive(move || {
        form.with(|form| {
            let tab = tab.get();
            let picked = form.tabs.iter().find(|held| held.label == tab);
            let mut folds = picked.map(|tab| tab.folds.clone()).unwrap_or_default();
            folds.extend(form.folds.iter().cloned());
            folds
        })
    });
    // A stale refusal is said in its notice, with what settles it, rather than as the state.
    let stale = Memo::new(move |_| editor.stale());
    let status = Signal::derive(move || {
        refused
            .with(|refused| {
                let refused = refused.as_ref().filter(|refused| refused.stale.is_none())?;
                refused.said.clone()
            })
            .map(|said| (Glyph::Failed, said))
            .or_else(|| editor.switch_refused().map(|said| (Glyph::Failed, said)))
            .or_else(|| editor.state())
    });
    view! {
        <section data-pane=move || super::slug(&title.get()) class="settings-pane">
            <SettingsPaneHeader
                title=title
                kind=Signal::derive(move || editor.kind())
                status=status
                tag=untrack(|| editor.picked()).map(|key| key.owner()).filter(|owner| *owner != Owner::You).map(|owner| owner.words())
                placeholder=editor.placeholder()
                dirty=Signal::derive(move || !read_only && editor.dirty())
                save_disabled=Signal::derive(move || name_error.get().is_some() || editor.saving())
                deletable=!read_only
                confirm_name=Signal::derive(move || editor.saved_name())
                tabs=tabs
                tab=tab
                on_tab=move |next: String| shown.set(next)
                on_save=move |()| editor.save()
                on_revert=move |()| editor.revert()
                on_delete=move |()| editor.delete()
                refused=editor.removal
                deleting=editor.deleting
            />
            {move || stale.get().map(|said| view! {
                <StaleNotice said=said on_overwrite=move |()| editor.overwrite() on_reload=move |()| editor.reload()/>
            })}
            <div class="settings-pane-rows">
                {choice.as_ref().map(ViewFn::run)}
                {move || editor.owners().map(|(choices, layer)| view! {
                    <OwnerChoice choices=choices value=layer on_change=move |next| editor.reown(next)/>
                })}
                <SettingRows key=key.clone().unwrap_or_else(|| "Settings".to_owned()) rows=rows notes=notes read_only=read_only placed=placed.clone() on_edit=on_edit/>
                {move || naming.get().then(|| beneath.as_ref().map(ViewFn::run))}
                <SettingFolds key=key.unwrap_or_default() folds=folds notes=notes read_only=read_only placed=placed on_edit=on_edit/>
            </div>
        </section>
    }
}
