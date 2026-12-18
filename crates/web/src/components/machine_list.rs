//! The hosts to browse or pick from, found by name: picking, it is a form's field under its
//! own heading.

use leptos::prelude::*;

use super::{Field, HostLine, HostTable, HostView, SectionLabel, Size, Sorted};

#[component]
pub fn MachineList(
    #[prop(into)] hosts: Signal<Vec<HostLine>>,
    /// How many sessions the server's own place holds, where it is listed.
    #[prop(optional, into)]
    server: Signal<Option<u32>>,
    #[prop(optional)] view: HostView,
    #[prop(optional, into)] selected: Signal<Option<String>>,
    #[prop(optional, into)] on_pick: Option<Callback<String>>,
    #[prop(into)] sort: Signal<Option<Sorted>>,
    #[prop(into)] on_sort: Callback<Sorted>,
    #[prop(into)] search: Signal<String>,
    #[prop(into)] on_search: Callback<String>,
) -> impl IntoView {
    let pick = view == HostView::Pick;
    let sought = Memo::new(move |_| search.with(|search| search.trim().to_lowercase()));
    let found = Memo::new(move |_| {
        let sought = sought.get();
        hosts.with(|hosts| {
            (hosts.iter())
                .filter(|line| line.host.name.to_lowercase().contains(&sought))
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let server = Signal::derive(move || server.get().filter(|_| sought.with(String::is_empty)));
    view! {
        <section class="machine-list" class:machine-list-pick=pick>
            {pick.then(|| view! { <SectionLabel text="Machine"/> })}
            <Field
                input_type="search"
                value=search
                placeholder="Find a machine"
                size=Size::Toolbar
                on_change=on_search
            />
            <div class="machine-list-hosts">
                <HostTable
                    hosts=found
                    server=server
                    view=view
                    key=if pick { "machine" } else { "machines" }
                    selected=selected
                    on_pick=super::forward(on_pick)
                    sort=sort
                    on_sort=on_sort
                />
            </div>
        </section>
    }
}
