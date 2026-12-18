//! The documentation: the contents and the page the address names, both drawn from the
//! documentation the build embeds. A page opens at the heading its address names, and the
//! contents mark the heading in view as it scrolls. Read in the client, beside its rail or
//! signed out, or as a site of its own.

mod contents;

use std::collections::HashMap;

use leptos::{html, prelude::*};
use leptos_router::{
    components::{Route, Router, Routes},
    hooks::use_url,
    path,
};
use wasm_bindgen::JsCast as _;
use wasm_bindgen_futures::JsFuture;
use web_sys::Element;

use crate::{
    DOCS,
    components::{Button, Icon, IconName, MarkdownPage, Screen, Size, Variant, Wordmark},
    docs::{self, Place, search::Paging, tree::Toggle},
    markdown::Target,
    page,
};

use contents::DocsContents;

/// The docs as a site of their own, with no server behind them.
#[component]
pub fn DocsSite() -> impl IntoView {
    crate::theme::apply();
    let base = page::base().pathname();
    let base = base.trim_end_matches('/').to_owned();
    view! {
        <Screen>
            <Router base=base>
                <Routes fallback=|| ()>
                    // One view for every page, kept as the page shown changes.
                    <Route path=path!("*page") view=|| view! { <PublicDocs><DocsView place=Place::Site/></PublicDocs> }/>
                </Routes>
            </Router>
        </Screen>
    }
}

/// The docs read without a sign-in, under a header of the wordmark and, where there is a
/// server to sign in to, the way to its sign-in. Signing in is a screen this page's router
/// cannot draw here, so the way to it loads its address as a new page.
#[component]
pub fn PublicDocs(
    /// Where signing in is, where there is anywhere to sign in.
    #[prop(optional, into)]
    sign_in: Option<String>,
    children: Children,
) -> impl IntoView {
    view! {
        <div class="docs-public">
            <header class="docs-public-header">
                <span class="docs-public-mark"><Wordmark/></span>
                {sign_in.map(|href| view! {
                    <Button
                        label="Sign in"
                        variant=Variant::Secondary
                        size=Size::Toolbar
                        href=Some(Signal::stored(href))
                        new_page=true
                    />
                })}
            </header>
            {children()}
        </div>
    }
}

/// How far below the top of the page a heading opened at sits, in pixels.
const OPENED_AT: f64 = 12.0;
/// How far below the top of the page a heading may sit and be the one in view.
const IN_VIEW: f64 = 24.0;

#[component]
pub fn DocsView(place: Place) -> impl IntoView {
    let base = page::base().pathname();
    let url = use_url();
    let route = Memo::new(move |_| {
        url.with(|url| place.route(url.path(), &base))
            .unwrap_or_default()
    });
    let browsing = RwSignal::new(false);
    let contents = &DOCS.contents;

    let main = NodeRef::<html::Main>::new();
    // The heading in view, and where the page was last scrolled to by the page itself.
    let active = RwSignal::new(None::<String>);
    let placed = StoredValue::new(None::<i32>);
    // A page opens at its top, or at the heading its address names, once it is drawn in the
    // fonts it is set in: a heading placed before they load moves as they do. Each placement
    // is of the address it was asked for, until the next address or until the reader moves
    // the page: a placement either comes before places nothing.
    let placing = StoredValue::new(0u64);
    let supersede = move || placing.update_value(|placing| *placing += 1);
    let tasks = page::Tasks::here();
    Effect::new(move |_| {
        // Following even the current link returns from a phone's contents to its page.
        let at = url.with(|url| {
            let hash = url.hash().trim_start_matches('#');
            (!hash.is_empty()).then(|| {
                js_sys::decode_uri_component(hash)
                    .ok()
                    .and_then(|it| it.as_string())
                    .unwrap_or_else(|| hash.to_owned())
            })
        });
        browsing.set(false);
        active.set(at.clone());
        supersede();
        let asked = placing.get_value();
        let fonts = document().fonts().ready();
        tasks.spawn(async move {
            if let Ok(fonts) = fonts {
                let _ = JsFuture::from(fonts).await;
            }
            request_animation_frame(move || {
                let Some(main) = main.get_untracked() else {
                    return;
                };
                if placing.get_value() != asked {
                    return;
                }
                let heading = at.and_then(|id| main.owner_document()?.get_element_by_id(&id));
                let top = heading.map_or(0.0, |heading| {
                    let offset = heading.get_bounding_client_rect().top()
                        - main.get_bounding_client_rect().top();
                    offset + f64::from(main.scroll_top()) - OPENED_AT
                });
                main.set_scroll_top(top as i32);
                placed.set_value(Some(main.scroll_top()));
            });
        });
    });
    // As a person scrolls the page, the heading in view is the last one scrolled to its top.
    let spy = move |_| {
        let Some(main) = main.get_untracked() else {
            return;
        };
        if placed
            .get_value()
            .take_if(|at| *at == main.scroll_top())
            .is_some()
        {
            placed.set_value(None);
            return;
        }
        placed.set_value(None);
        let top = main.get_bounding_client_rect().top();
        let mut seen = None;
        if let Ok(headings) = main.query_selector_all("[data-doc-heading]") {
            for at in 0..headings.length() {
                let Some(heading) = headings
                    .item(at)
                    .and_then(|node| node.dyn_into::<Element>().ok())
                else {
                    continue;
                };
                if heading.get_bounding_client_rect().top() - top > IN_VIEW {
                    break;
                }
                seen = Some(heading.id());
            }
        }
        if active.get_untracked() != seen {
            active.set(seen);
        }
    };

    let toggled = RwSignal::new(HashMap::<String, Toggle>::new());
    let query = RwSignal::new(String::new());
    let paging = RwSignal::new(Paging::default());
    let results = Memo::new(move |_| {
        let query = query.get();
        let shown = paging.with(|paging| paging.shown(&query));
        DOCS.search().find(&query, shown)
    });
    let on_more = Callback::new(move |()| {
        query.with_untracked(|query| paging.update(|paging| paging.more(query)));
    });

    // The current page and its neighbours in reading order.
    let pages = contents.pages();
    let steps = Memo::new(move |_| {
        let at = route.with(|route| pages.iter().position(|page| page.route == *route))?;
        Some((
            at.checked_sub(1).map(|before| pages[before]),
            pages[at].title.as_str(),
            pages.get(at + 1).copied(),
        ))
    });
    let title = move || match steps.get() {
        Some((Some(_), title, _)) => title,
        _ => "Documentation",
    };

    let article = move || {
        let route = route.get();
        let Some(blocks) = DOCS.page(&route) else {
            return view! {
                <div class="markdown markdown-reader markdown-page"><h1>"Page not found"</h1></div>
            }
            .into_any();
        };
        let href = Callback::new(move |target: Target| match target {
            Target::Route { path, fragment } => place.href(&path, fragment.as_deref()),
            Target::Fragment(fragment) => place.href(&route, Some(&fragment)),
            Target::External(address) => address,
            Target::Inert | Target::File { .. } => String::new(),
        });
        let foot = steps.get_untracked().map(|(before, _, after)| {
            let step = move |page: &'static docs::Page, next: bool| {
                let rel = if next { "next" } else { "prev" };
                view! {
                    <a href=place.href(&page.route, None) rel=rel class="docs-step">
                        {(!next).then(|| view! { <Icon icon=IconName::ChevronLeft size=10/> })}
                        <span>{page.title.as_str()}</span>
                        {next.then(|| view! { <Icon icon=IconName::ChevronRight size=10/> })}
                    </a>
                }
            };
            view! {
                <nav class="docs-steps">
                    {before.map(|before| step(before, false))}
                    <span class="docs-steps-gap"></span>
                    {after.map(|after| step(after, true))}
                </nav>
            }
        });
        view! { <MarkdownPage blocks=blocks href=href/>{foot} }.into_any()
    };

    view! {
        <div class="docs-view" data-docs=move || route.get() class:docs-browsing=browsing>
            <div class="docs-bar">
                <Button
                    label="Contents"
                    icon=Signal::derive(move || Some(if browsing.get() { IconName::Close } else { IconName::Docs }))
                    variant=Variant::Ghost
                    size=Size::Toolbar
                    pressed=browsing
                    on_press=move |()| browsing.update(|open| *open = !*open)
                />
                <span class="docs-title">{title}</span>
            </div>
            <DocsContents place contents route active toggled query results on_more/>
            <main node_ref=main class="docs-page-pane" on:scroll=spy
                on:wheel=move |_| supersede() on:touchstart=move |_| supersede() on:pointerdown=move |_| supersede() on:keydown=move |_| supersede()>
                <article class="docs-article">{article}</article>
            </main>
        </div>
    }
}
