//! Two or three states of one setting side by side, or pills that filter a list. Its
//! caller owns the value.

use leptos::prelude::*;

use super::{Badge, Glyph, Icon, IconName, ProductBadge, Size, StateGlyph};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Segment {
    pub value: String,
    pub label: String,
    pub count: Option<u64>,
    pub glyph: Option<Glyph>,
    pub icon: Option<IconName>,
    /// The icon alone, the label its tip.
    pub icon_only: bool,
    /// Its words in the warning tone, and as a pill its edge.
    pub warn: bool,
    /// The badge of the product it is, after its words.
    pub badge: Option<Badge>,
}

impl Segment {
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            ..Self::default()
        }
    }
}

#[component]
pub fn Segmented(
    #[prop(into)] options: Signal<Vec<Segment>>,
    #[prop(into)] value: Signal<String>,
    /// Pills, each with its own edge, rather than segments sharing one.
    #[prop(optional)]
    pills: bool,
    #[prop(default = Size::Toolbar)] size: Size,
    #[prop(optional)] mono: bool,
    /// The segments share the width it is given.
    #[prop(optional)]
    fill: bool,
    #[prop(into)] on_change: Callback<String>,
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
    let values = Memo::new(move |_| {
        options.with(|options| {
            options
                .iter()
                .map(|segment| segment.value.clone())
                .collect::<Vec<_>>()
        })
    });
    let segments = view! {
        <For each=move || values.get() key=Clone::clone let:own_value>
            {
                let segment = {
                    let own_value = own_value.clone();
                    Memo::new(move |held: Option<&Segment>| {
                        let now = options.with(|options| options.iter().find(|segment| segment.value == own_value).cloned());
                        now.or_else(|| held.cloned()).unwrap_or_default()
                    })
                };
                let read = move |pick: fn(&Segment) -> bool| Signal::derive(move || segment.with(pick));
                let icon_only = read(|segment| segment.icon_only && segment.icon.is_some());
                let warn = read(|segment| segment.warn);
                let label = Signal::derive(move || segment.with(|segment| segment.label.clone()));
                let on = {
                    let own_value = own_value.clone();
                    Signal::derive(move || value.get() == own_value)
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
                        {move || segment.with(|segment| segment.badge.clone()).map(|badge| view! { <ProductBadge badge/> })}
                    </button>
                }
            }
        </For>
    };
    view! { <div role="group" class=class>{segments}</div> }
}
