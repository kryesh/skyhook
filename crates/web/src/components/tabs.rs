//! A strip of views: tabs that pick a view in place, or links where each view has its
//! own address; a sub strip picks within a page. Its caller owns the active tab.

use leptos::{either::Either, prelude::*};

use super::{Badge, Button, ChangeMark, Icon, IconName, Mark, ProductBadge, Size, Tone, Variant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TabVariant {
    #[default]
    Underline,
    Sub,
}

/// What a tab shows after its label: a short note, or the mark of a warning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabAside {
    Words(String),
    Warn,
}

#[derive(Clone, Debug, Default)]
pub struct Tab {
    pub key: String,
    pub label: String,
    pub count: Option<u64>,
    /// The count runs live, in the accent.
    pub live: bool,
    /// A product's own tab wears its badge; the first is set off by a divider.
    pub badge: Option<Badge>,
    pub note: Option<TabAside>,
    pub href: Option<String>,
    pub mark: Option<Mark>,
    pub on_close: Option<Callback<()>>,
}

impl Tab {
    pub fn new(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            ..Self::default()
        }
    }
}

#[component]
pub fn Tabs(
    #[prop(into)] tabs: Signal<Vec<Tab>>,
    #[prop(optional, into)] active: Signal<String>,
    #[prop(optional)] variant: TabVariant,
    /// The strip draws the panel ground under it.
    #[prop(default = true)]
    panel: bool,
    #[prop(default = 8)] inset: u32,
    /// Told the tab picked; links need none.
    #[prop(optional, into)]
    on_pick: Option<Callback<String>>,
) -> impl IntoView {
    let sub = variant == TabVariant::Sub;
    let links = move || tabs.with(|tabs| tabs.iter().any(|tab| tab.href.is_some()));
    let strip = move || {
        let tabs = tabs.get();
        let first = tabs.first().map(|tab| tab.key.clone()).unwrap_or_default();
        let active = Signal::derive(move || {
            let active = active.get();
            if active.is_empty() {
                first.clone()
            } else {
                active
            }
        });
        let mut previous_badge = true;
        tabs.into_iter()
            .map(|tab| {
                let divider = tab.badge.is_some() && !previous_badge;
                previous_badge = tab.badge.is_some();
                let key = tab.key.clone();
                let on = Signal::derive(move || active.get() == key);
                let Tab {
                    key,
                    label,
                    count,
                    live,
                    badge,
                    note,
                    href,
                    mark,
                    on_close,
                } = tab;
                let inner = view! {
                    {label.clone()}
                    {count.map(|count| view! { <span class="tabs-count" class:tabs-live=live>{count}</span> })}
                    {badge.map(|badge| view! { <ProductBadge badge/> })}
                    {note.map(|note| match note {
                        TabAside::Warn => Either::Left(view! { <Icon icon=IconName::Diamond size=8 tone=Tone::Warn/> }),
                        TabAside::Words(text) => Either::Right(view! { <span class="tabs-note">{text}</span> }),
                    })}
                    {mark.map(|mark| view! { <ChangeMark mark/> })}
                };
                let tab = match href {
                    Some(href) => Either::Left(view! {
                        <a
                            href=href
                            aria-current=move || on.get().then_some("page")
                            data-sk-hover=move || (!on.get()).to_string()
                            class="tabs-tab"
                            class:tabs-on=on
                        >
                            {inner}
                        </a>
                    }),
                    None => Either::Right(view! {
                        <button
                            type="button"
                            role="tab"
                            aria-selected=move || on.get().to_string()
                            data-sk-hover=move || (!on.get()).to_string()
                            class="tabs-tab"
                            class:tabs-on=on
                            on:click=move |_| {
                                if let Some(pick) = on_pick {
                                    pick.run(key.clone());
                                }
                            }
                        >
                            {inner}
                        </button>
                    }),
                };
                let close = on_close.map(|close| {
                    view! {
                        <span class="tabs-close">
                            <Button
                                label="Close"
                                variant=Variant::Ghost
                                size=Size::Row
                                icon=IconName::Close
                                icon_only=true
                                on_press=close
                            />
                        </span>
                    }
                });
                view! {
                    {divider.then(|| view! { <span aria-hidden="true" class="tabs-divider"></span> })}
                    {tab}
                    {close}
                }
            })
            .collect_view()
    };
    let class = format!(
        "tabs{}{}",
        if sub { " tabs-sub" } else { "" },
        if panel && !sub { " tabs-panel" } else { "" }
    );
    view! {
        <div class=class style:padding=format!("0 {inset}px")>
            {move || match links() {
                true => Either::Left(view! { <nav class="tabs-strip">{strip()}</nav> }),
                false => Either::Right(view! { <div role="tablist" class="tabs-strip">{strip()}</div> }),
            }}
        </div>
    }
}
