//! A kind of configuration entry as a table over a pane: its entries as one table, each row
//! saying whose it is, under its plus, and the picked entry's settings below it.

use crate::table::{Direction, SortKey};
use leptos::prelude::*;

use crate::editor::Editor;

use super::{
    Cell, Column, Content, Plus, Row, SectionLabel, SettingsEntryTable, SettingsPane, Sorted, Span,
    Switch, Switched, TagTone, Width, settings_list_pane::Unloaded,
};

#[component]
pub fn SettingsTablePane(
    editor: Editor,
    title: &'static str,
    /// What its table's radio group and its key are made from.
    #[prop(into)]
    key: String,
) -> impl IntoView {
    let picked = Memo::new(move |_| editor.picked());
    let sort = RwSignal::new(Some(Sorted {
        column: "name".to_owned(),
        direction: Direction::Ascending,
    }));
    let begun = Memo::new(move |_| editor.begun());
    let placeholder = editor.placeholder();
    // The columns are the schema's, drawn again only once it is read.
    let heads = Memo::new(move |_| editor.heads());
    let rows = Memo::new_with_compare(
        move |_| {
            // A cell for each of the schema's columns but the name, empty where the entry is
            // not read as written.
            let columns = heads.with(|heads| heads.len().saturating_sub(1));
            (editor.table().into_iter())
                .map(|item| {
                    let shown = match item.name.is_empty() {
                        true => placeholder.clone(),
                        false => item.name.clone(),
                    };
                    let name = Cell::text([Span::new(shown.clone()).mono()])
                        .sorted(SortKey::Text(item.name.clone()));
                    let name = match item.replaces {
                        true => name.tag("Replaces shared", TagTone::Warn),
                        false => name,
                    };
                    let cells = (item.cells.into_iter())
                        .chain(std::iter::repeat_with(Default::default))
                        .take(columns)
                        .map(|(words, mono)| {
                            let span = Span::new(words.clone());
                            let span = if mono { span.mono() } else { span };
                            Cell::text([span]).sorted(SortKey::Text(words))
                        });
                    let owner = item.owner.unwrap_or_default();
                    let owner = Cell::text([Span::new(owner.clone())]).sorted(SortKey::Text(owner));
                    let switch = item.switch.map(|Switched { on, on_toggle }| {
                        let view = move || view! { <Switch name=shown.clone() on=on on_toggle=on_toggle/> };
                        Cell::of(Content::view(view))
                            .sorted(SortKey::Number(f64::from(u8::from(on))))
                    });
                    let cells = std::iter::once(name)
                        .chain(cells)
                        .chain(std::iter::once(owner))
                        .chain(switch);
                    // Keyed by the entry, never its name: two new ones are two rows.
                    let row = Row::new(item.key.id(), cells.collect());
                    (item.key, row)
                })
                .collect::<Vec<_>>()
        },
        |_, _| true,
    );
    let heading = Signal::derive(move || rows.with(|rows| format!("{title} · {}", rows.len())));
    let plus = Signal::derive(move || {
        editor.plus().map(|label| Plus {
            label,
            on_add: Callback::new(move |()| editor.add()),
        })
    });
    // The switches' column, where the kind's entries are switched for the account.
    let switched = Memo::new(move |_| editor.switches());
    let form = key.clone();
    let tables = move || {
        let mut columns: Vec<Column<String>> = (heads.get().into_iter())
            .map(|head| match head.key.is_empty() {
                true => Column::new(head.label, Width::Fr(1.0)).sorts("name".to_owned()),
                false => Column {
                    priority: 2,
                    ..Column::new(head.label, Width::Fr(1.0)).sorts(head.key)
                },
            })
            .collect();
        columns.push(Column {
            priority: 1,
            ..Column::new("Owner", Width::Px(82)).sorts("owner".to_owned())
        });
        if switched.get() {
            columns.push(Column::new("On", Width::Px(64)).sorts("on".to_owned()));
        }
        view! {
            <SettingsEntryTable
                key=key.clone()
                columns=columns
                rows=rows
                plus=plus
                selected=picked
                on_pick=move |key| editor.pick(key)
                sort=sort
                on_sort=move |next| sort.set(Some(next))
            />
        }
    };
    view! {
        <section class="settings-table-pane">
            <SectionLabel text=heading level=Some(3)/>
            <div class="settings-table-pane-tables">{tables}</div>
            <Unloaded editor/>
            {move || begun.get().map(|_| view! { <SettingsPane editor key=form.clone()/> })}
        </section>
    }
}
