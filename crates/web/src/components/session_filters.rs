//! What the sessions table shows: a search of titles and first prompts, a filter by state
//! with how many are in each, what to do with the sessions picked, and the order. Its
//! holder owns each.

use leptos::prelude::*;
use skyhook_display::{Direction, FilterCounts, Order, SortKey, StateGroup};

use crate::listing::Collection;

use super::{Button, Field, FieldNote, Opt, Select, Size, Tab, TabAside, Tabs, Variant};

/// Keep every sort available even when its column no longer fits.
fn ordering(collection: &'static Collection, order: RwSignal<Order>) -> impl IntoView {
    let options = [
        (SortKey::LastActive, "Oldest first", "Recent first"),
        (SortKey::Title, "Title A–Z", "Title Z–A"),
        (SortKey::Product, "Product A–Z", "Product Z–A"),
        (SortKey::Place, "Place A–Z", "Place Z–A"),
        (SortKey::State, "State ↑", "State ↓"),
    ]
    .into_iter()
    .filter(|(key, ..)| collection.shows(*key))
    .flat_map(|(key, up, down)| {
        [(Direction::Ascending, up), (Direction::Descending, down)]
            .map(|(direction, label)| Opt::new(Order { key, direction }, label))
    })
    .collect::<Vec<_>>();
    view! { <Select label="Sort by" options value=order size=Size::Toolbar on_change=move |next| order.set(next)/> }
}

#[component]
pub fn SessionFilters(
    collection: &'static Collection,
    search: RwSignal<String>,
    #[prop(into)] counts: Signal<Option<FilterCounts>>,
    /// The state shown, none for every one.
    #[prop(into)]
    state: Signal<Option<StateGroup>>,
    #[prop(into)] on_state: Callback<Option<StateGroup>>,
    /// How many sessions are picked.
    #[prop(into)]
    picked: Signal<usize>,
    #[prop(into)] on_delete: Callback<()>,
    #[prop(into)] on_clear: Callback<()>,
    /// What the server refused of a deletion.
    #[prop(into)]
    refused: Signal<Option<String>>,
    order: RwSignal<Order>,
) -> impl IntoView {
    let groups = [
        (StateGroup::NeedsYou, "Needs you"),
        (StateGroup::Working, "Working"),
        (StateGroup::Stopped, "Stopped"),
        (StateGroup::Idle, "Idle"),
    ];
    let filters = Signal::derive(move || {
        let mut counts = counts.get();
        let mut tabs = vec![Tab {
            count: counts.as_ref().map(|counts| u64::from(counts.all())),
            ..Tab::new(None, "All")
        }];
        tabs.extend(groups.map(|(group, label)| Tab {
            count: counts.as_mut().map(|counts| u64::from(*counts.of(group))),
            live: group == StateGroup::Working,
            note: (group == StateGroup::NeedsYou).then_some(TabAside::Warn),
            ..Tab::new(Some(group), label)
        }));
        tabs
    });
    // Its buttons stay one drawing while the count changes, so the one that asked for a
    // deletion takes the focus back once it is answered.
    let any_picked = Memo::new(move |_| picked.get() > 0);
    view! {
        <div class="session-filters">
            <div class="session-filters-states">
                <Tabs tabs=filters active=state on_pick=on_state panel=false inset=0/>
            </div>
            <span class="session-filters-search">
                <Field
                    input_type="search"
                    value=search
                    placeholder=collection.search
                    size=Size::Toolbar
                    on_change=move |value| search.set(value)
                />
            </span>
            <span class="session-filters-sort">{ordering(collection, order)}</span>
            {move || any_picked.get().then(|| view! {
                <div class="session-filters-picked">
                    <span>{move || format!("{} selected", picked.get())}</span>
                    <Button label="Clear" variant=Variant::Neutral size=Size::Row on_press=on_clear/>
                    <Button label="Delete" variant=Variant::Danger size=Size::Row on_press=on_delete/>
                </div>
            })}
            {move || refused.get().map(|refused| view! {
                <span class="session-filters-refused"><FieldNote id="session-filters-refused" text=refused error=true/></span>
            })}
        </div>
    }
}
