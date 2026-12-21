//! Two or three states of one setting side by side, or pills that filter a list. Its
//! caller owns the value.

use leptos::prelude::*;

use super::{Glyph, Icon, IconName, Size, StateGlyph};

#[derive(Clone, Debug, PartialEq)]
pub struct Segment<K> {
    pub value: K,
    pub label: String,
    pub count: Option<u64>,
    pub glyph: Option<Glyph>,
    pub icon: Option<IconName>,
    /// The icon alone, the label its tip.
    pub icon_only: bool,
    /// Its words in the warning tone, and as a pill its edge.
    pub warn: bool,
}

impl<K> Segment<K> {
    pub fn new(value: K, label: impl Into<String>) -> Self {
        Self {
            value,
            label: label.into(),
            count: None,
            glyph: None,
            icon: None,
            icon_only: false,
            warn: false,
        }
    }
}

#[component]
pub fn Segmented<K: Clone + Eq + std::hash::Hash + Send + Sync + 'static>(
    #[prop(into)] options: Signal<Vec<Segment<K>>>,
    #[prop(into)] value: MaybeProp<K>,
    /// Pills, each with its own edge, rather than segments sharing one.
    #[prop(optional)]
    pills: bool,
    #[prop(default = Size::Toolbar)] size: Size,
    #[prop(optional)] mono: bool,
    /// The segments share the width it is given.
    #[prop(optional)]
    fill: bool,
    #[prop(into)] on_change: Callback<K>,
) -> impl IntoView {
    let class = format!(
        "segmented segmented-{}{}{}{}",
        size.name(),
        if pills { " segmented-pills" } else { "" },
        if mono { " segmented-mono" } else { "" },
        if fill { " segmented-fill" } else { "" },
    );
    // Each segment is drawn once for as long as its value is offered, its words and count
    // read as they now stand.
    let options = Memo::new(move |_| options.get());
    let segments = view! {
        <ForEnumerate each=move || options.get() key=|segment| segment.value.clone() let(at, initial)>
            {
                let own_value = initial.value.clone();
                let segment = Memo::new(move |_| {
                    options.with(|options| options.get(at.get()).unwrap_or(&initial).clone())
                });
                let read = move |pick: fn(&Segment<K>) -> bool| Signal::derive(move || segment.with(pick));
                let icon_only = read(|segment| segment.icon_only && segment.icon.is_some());
                let warn = read(|segment| segment.warn);
                let label = Signal::derive(move || segment.with(|segment| segment.label.clone()));
                let on = {
                    let own_value = own_value.clone();
                    Signal::derive(move || value.with(|held| held.as_ref() == Some(&own_value)))
                };
                let pick = move |_| on_change.run(own_value.clone());
                view! {
                    <button
                        type="button"
                        aria-pressed=move || on.get().to_string()
                        title=move || icon_only.get().then(|| label.get())
                        data-sk-hover=move || (!on.get()).to_string()
                        class="segmented-option"
                        class:segmented-on=on
                        class:segmented-warn=warn
                        class:segmented-icon-only=icon_only
                        on:click=pick
                    >
                        {move || segment.with(|segment| segment.glyph).map(|glyph| view! { <StateGlyph glyph=glyph size=9/> })}
                        {move || segment.with(|segment| segment.icon).map(|icon| view! { <Icon icon=icon size=16/> })}
                        {move || (!icon_only.get()).then(|| view! { <span>{label}</span> })}
                        {move || segment.with(|segment| segment.count).map(|count| view! { <span>{count}</span> })}
                    </button>
                }
            }
        </ForEnumerate>
    };
    view! { <div role="group" class=class>{segments}</div> }
}
