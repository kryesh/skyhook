//! What the sessions table shows: a search of titles and first prompts, a filter by state
//! with how many are in each, what to do with the sessions picked, and the order. Its
//! holder owns each.

use leptos::prelude::*;
use skyhook_display::{Direction, FilterCounts, Order, SortKey, StateGroup};

use super::{Button, Field, FieldNote, Glyph, ListSearch, Segment, Segmented, Size, Variant};

const BY_PLACE: Order = Order {
    key: SortKey::Place,
    direction: Direction::Ascending,
};

#[component]
pub fn SessionFilters(
    search: ListSearch,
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
    /// Where roots vary, offer the choice of ordering by place or recency.
    #[prop(optional_no_strip)]
    order: Option<RwSignal<Order>>,
) -> impl IntoView {
    let groups = [
        (StateGroup::NeedsYou, "Needs you", Some(Glyph::Needs)),
        (StateGroup::Working, "Working", None),
        (StateGroup::Stopped, "Stopped", None),
        (StateGroup::Idle, "Idle", None),
    ];
    let filters = Signal::derive(move || {
        let counts = counts.get().unwrap_or_default();
        let all = counts.all();
        let every = Segment {
            count: Some(u64::from(all)),
            ..Segment::new("all", "All")
        };
        let mut counts = counts;
        let each = groups.iter().map(|(group, label, glyph)| Segment {
            count: Some(u64::from(*counts.of(*group))),
            glyph: *glyph,
            warn: *group == StateGroup::NeedsYou,
            ..Segment::new(group.as_str(), *label)
        });
        std::iter::once(every)
            .chain(each.collect::<Vec<_>>())
            .collect::<Vec<_>>()
    });
    // Its buttons stay one drawing while the count changes, so the one that asked for a
    // deletion takes the focus back once it is answered.
    let any_picked = Memo::new(move |_| picked.get() > 0);
    let filter = Signal::derive(move || state.get().map_or("all", StateGroup::as_str).to_owned());
    let pick = move |value: String| {
        let group = groups
            .iter()
            .map(|(group, ..)| *group)
            .find(|group| group.as_str() == value);
        on_state.run(group);
    };
    let ordering = order.map(|order| {
        let options = vec![
            Segment::new("recent", "Recent first"),
            Segment::new("place", "By place"),
        ];
        let value = Signal::derive(move || {
            match order.get() {
                Order::NEWEST => "recent",
                BY_PLACE => "place",
                _ => "",
            }
            .to_owned()
        });
        view! {
            <span class="session-filters-order">
                <Segmented options value size=Size::Row on_change=move |value: String| {
                    order.set(match value.as_str() {
                        "place" => BY_PLACE,
                        _ => Order::NEWEST,
                    });
                }/>
            </span>
        }
    });
    view! {
        <div class="session-filters">
            <span class="session-filters-search">
                <Field
                    input_type="search"
                    value=search.text
                    placeholder=search.placeholder
                    size=Size::Toolbar
                    on_change=search.on_text
                />
            </span>
            <Segmented pills=true options=filters value=filter on_change=pick/>
            <span class="session-filters-gap"></span>
            {move || any_picked.get().then(|| view! {
                <span class="session-filters-picked">{move || format!("{} selected", picked.get())}</span>
                <Button label="Delete" variant=Variant::Danger size=Size::Toolbar on_press=on_delete/>
                <Button label="Clear" variant=Variant::Neutral size=Size::Toolbar on_press=on_clear/>
            })}
            {ordering}
            {move || refused.get().map(|refused| view! {
                <span class="session-filters-refused"><FieldNote id="session-filters-refused" text=refused error=true/></span>
            })}
        </div>
    }
}
