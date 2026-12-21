//! A strip of views: tabs that pick a view in place, or links where each view has its
//! own address; a sub strip picks within a page. Its caller owns the active tab.

use leptos::{either::Either, prelude::*};

use super::{
    Badge, Button, ChangeMark, Icon, IconName, Mark, ProductBadge, Size, Span, Spans, Tone, Variant,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TabVariant {
    #[default]
    Underline,
    Sub,
}

/// What a tab shows after its label: a short note, or the mark of a warning.
#[derive(Clone, Debug, PartialEq)]
pub enum TabAside {
    Words(Span),
    Warn,
}

#[derive(Clone, Debug)]
pub struct Tab<K> {
    pub key: K,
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

impl<K> Tab<K> {
    pub fn new(key: K, label: impl Into<String>) -> Self {
        Self {
            key,
            label: label.into(),
            count: None,
            live: false,
            badge: None,
            note: None,
            href: None,
            mark: None,
            on_close: None,
        }
    }
}

#[component]
pub fn Tabs<K: Clone + Eq + Send + Sync + 'static>(
    #[prop(into)] tabs: Signal<Vec<Tab<K>>>,
    /// Without a selection the strip highlights the first tab.
    #[prop(into)]
    active: MaybeProp<K>,
    #[prop(optional)] variant: TabVariant,
    /// The strip draws the panel ground under it.
    #[prop(default = true)]
    panel: bool,
    #[prop(default = 8)] inset: u32,
    /// Told the tab picked; links need none.
    #[prop(optional, into)]
    on_pick: Option<Callback<K>>,
) -> impl IntoView {
    let sub = variant == TabVariant::Sub;
    let strip = move || {
        let tabs = tabs.get();
        let links = tabs.iter().any(|tab| tab.href.is_some());
        let closable = tabs.iter().any(|tab| tab.on_close.is_some());
        let bar = NodeRef::<leptos::html::Div>::new();
        let mut previous_badge = true;
        let items = tabs.into_iter().enumerate()
            .map(|(at, tab)| {
                let divider = tab.badge.is_some() && !previous_badge;
                previous_badge = tab.badge.is_some();
                let key = tab.key.clone();
                let on = Signal::derive(move || active.with(|active| match active {
                    Some(active) => *active == key,
                    None => at == 0,
                }));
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
                    {label}
                    {count.map(|count| view! { <span class="tabs-count" class:tabs-live=live>{count}</span> })}
                    {badge.map(|badge| view! { <ProductBadge badge/> })}
                    {note.map(|note| match note {
                        TabAside::Warn => Either::Left(view! { <Icon icon=IconName::Diamond size=8 tone=Tone::Warn/> }),
                        TabAside::Words(words) => Either::Right(view! { <span class="tabs-note"><Spans spans=vec![words]/></span> }),
                    })}
                    {mark.map(|mark| view! { <ChangeMark mark/> })}
                };
                let button = NodeRef::<leptos::html::Button>::new();
                let group = NodeRef::<leptos::html::Span>::new();
                if !links {
                    Effect::new(move |_| {
                        if on.get() && let Some(strip) = bar.get() {
                            if let Some(group) = group.get() {
                                reveal(&strip, &group);
                            } else if let Some(button) = button.get() {
                                reveal(&strip, &button);
                            }
                        }
                    });
                }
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
                            node_ref=button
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
                let tab = match on_close {
                    None => Either::Left(tab),
                    Some(close) => Either::Right(view! {
                        <span
                            node_ref=group
                            class="tabs-closable"
                            on:mousedown=|event| {
                                // Suppress middle-button autoscroll before the click.
                                if event.button() == 1 {
                                    event.prevent_default();
                                }
                            }
                            on:auxclick=move |event| {
                                if event.button() == 1 {
                                    event.prevent_default();
                                    close.run(());
                                }
                            }
                        >
                            {tab}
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
                        </span>
                    }),
                };
                view! {
                    {divider.then(|| view! { <span aria-hidden="true" class="tabs-divider"></span> })}
                    {tab}
                }
            })
            .collect_view();
        if links {
            Either::Left(view! { <nav class="tabs-strip">{items}</nav> })
        } else {
            Either::Right(view! {
                <div role="tablist" class="tabs-strip" class:tabs-scroll=closable node_ref=bar>{items}</div>
            })
        }
    };
    let class = format!(
        "tabs{}{}",
        if sub { " tabs-sub" } else { "" },
        if panel && !sub { " tabs-panel" } else { "" }
    );
    view! {
        <div class=class style:padding=format!("0 {inset}px")>
            {strip}
        </div>
    }
}

// Shortcuts and the file explorer may pick an offscreen tab. Scroll only the
// strip, including the close button when present.
fn reveal(strip: &web_sys::HtmlElement, tab: &web_sys::HtmlElement) {
    let view = strip.get_bounding_client_rect();
    let rect = tab.get_bounding_client_rect();
    let shift = (rect.left() - view.left()).min(0.0) + (rect.right() - view.right()).max(0.0);
    if shift != 0.0 {
        strip.set_scroll_left(strip.scroll_left() + shift.round() as i32);
    }
}
