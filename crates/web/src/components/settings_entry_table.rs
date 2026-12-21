//! A kind's entries as one table, each row saying whose it is, under the plus where the
//! list takes a new one; picking a row opens that entry's settings, which the caller draws
//! below. A table with nothing in it and no way to add to it says None.

use leptos::prelude::*;

use super::{Button, Choose, Column, DataTable, IconName, Plus, Row, Size, Sorted, Variant};

#[component]
pub fn SettingsEntryTable<K>(
    /// What its radio group and its key are made from.
    #[prop(into)]
    key: String,
    columns: Vec<Column<String>>,
    /// Each entry by its key, with its row.
    #[prop(into)]
    rows: Signal<Vec<(K, Row)>>,
    /// The plus, where the list takes a new entry.
    #[prop(optional, into)]
    plus: Signal<Option<Plus>>,
    #[prop(into)] selected: Signal<Option<K>>,
    #[prop(into)] on_pick: Callback<K>,
    /// The sort it is in, which its caller holds.
    #[prop(into)]
    sort: Signal<Option<Sorted<String>>>,
    #[prop(into)] on_sort: Callback<Sorted<String>>,
) -> impl IntoView
where
    K: Clone + PartialEq + Send + Sync + 'static,
{
    let radio = format!("entries-{key}");
    // The table stays drawn for its life; its rows are given again as its entries or the
    // pick change, and it draws again only the rows that did.
    let picked = Memo::new_with_compare(
        move |_| {
            let selected = selected.get();
            rows.with(|rows| {
                (rows.iter().cloned())
                    .map(|(picked, row)| Row {
                        selected: selected.as_ref() == Some(&picked),
                        on_pick: Some(Callback::new(move |()| on_pick.run(picked.clone()))),
                        ..row
                    })
                    .collect::<Vec<_>>()
            })
        },
        |_, _| true,
    );
    let any = Memo::new(move |_| picked.with(|rows| !rows.is_empty()));
    let table = move || {
        any.get().then(|| {
            view! {
                <div class="settings-entry-table-rows">
                    <DataTable
                        key=key.clone()
                        columns=columns.clone()
                        rows=picked
                        choose=Choose::Radio
                        group=radio.clone()
                        sort=sort
                        on_sort=on_sort
                    />
                </div>
            }
        })
    };
    let none = move || !any.get() && plus.with(Option::is_none);
    view! {
        <section role="group" class="settings-entry-table">
            {move || plus.get().map(|Plus { label, on_add }| view! {
                <span class="settings-entry-table-plus">
                    <Button label=label variant=Variant::Text size=Size::Row icon=IconName::Plus on_press=on_add/>
                </span>
            })}
            {table}
            {move || none().then(|| view! { <span class="settings-entry-table-none">"None"</span> })}
        </section>
    }
}
