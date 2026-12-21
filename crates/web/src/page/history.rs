//! Write the browser entry first, then give the router the same URL it reads on
//! Back and Forward. Leptos Router 0.8.17 decides whether to push from a path
//! stack that doesn't follow Forward or replacement. Leave traversal and route
//! lifetimes to the router, but don't ask that stack to decide any writes.

use leptos::{ev::MouseEvent, prelude::*};
use leptos_router::{
    components::Router,
    location::{BrowserUrl, LocationProvider, Url},
};
use wasm_bindgen::{JsCast as _, JsValue, closure::Closure};
use web_sys::HtmlAnchorElement;

/// A link followed in another tab or window must leave this one alone.
pub fn follows(event: &MouseEvent) -> bool {
    !event.default_prevented()
        && event.button() == 0
        && !event.ctrl_key()
        && !event.meta_key()
        && !event.alt_key()
        && !event.shift_key()
}

#[component]
pub fn BrowserRouter(children: Children) -> impl IntoView {
    let base = super::base().pathname();
    let base = base.trim_end_matches('/').to_owned();
    let routes = move || {
        History::install();
        children()
    };
    view! { <Router base=base>{routes()}</Router> }
}

#[derive(Clone, Copy)]
pub struct History {
    url: RwSignal<Url>,
    pub selected: Trigger,
    pub reselected: Trigger,
}

impl History {
    fn install() {
        let router = expect_context::<BrowserUrl>();
        let history = Self {
            url: router.as_url().clone().into(),
            selected: Trigger::new(),
            reselected: Trigger::new(),
        };
        provide_context(history);
        let click = Closure::<dyn Fn(MouseEvent)>::new(move |event| history.click(event));
        document()
            .add_event_listener_with_callback("click", click.as_ref().unchecked_ref())
            .expect("a document accepts a click listener");
        let click = StoredValue::new_local(click);
        on_cleanup(move || {
            click.with_value(|click| {
                let _ = document()
                    .remove_event_listener_with_callback("click", click.as_ref().unchecked_ref());
            })
        });
    }

    /// Handle ordinary links as they bubble to the document, before the
    /// router's window listener. The anchor already resolved the document base.
    fn click(self, event: MouseEvent) {
        if !follows(&event) {
            return;
        }
        let Some(link) = event
            .composed_path()
            .iter()
            .find_map(|node| node.dyn_into::<HtmlAnchorElement>().ok())
        else {
            return;
        };
        if !link.target().is_empty()
            || link.has_attribute("download")
            || link
                .rel()
                .split_ascii_whitespace()
                .any(|rel| rel == "external")
        {
            return;
        }
        let href = link.href();
        let base = super::base();
        if !href.starts_with(&base.href()) {
            // The router's prefix test would also claim e.g. /application under /app/.
            if link.origin() == base.origin() {
                event.stop_propagation();
            }
            return;
        }
        event.prevent_default();
        self.go(&href, false);
    }

    pub fn visit(self, path: &str) {
        self.go(&format!("{}{path}", super::base().href()), false);
    }

    pub fn replace(self, path: &str) {
        self.go(&format!("{}{path}", super::base().href()), true);
    }

    fn go(self, href: &str, replace: bool) {
        let window = window();
        if window.location().href().as_deref() != Ok(href) {
            let history = window.history().expect("a window has history");
            let result = if replace {
                history.replace_state_with_url(&JsValue::NULL, "", Some(href))
            } else {
                history.push_state_with_url(&JsValue::NULL, "", Some(href))
            };
            if let Err(error) = result {
                web_sys::console::error_1(&error);
                return;
            }
        } else if replace {
            return;
        } else {
            self.reselected.notify();
        }
        // Reselecting a link still reveals a heading or focuses a composer.
        self.url
            .set(BrowserUrl::current().expect("the browser holds a URL"));
        if !replace {
            self.selected.notify();
        }
    }
}

pub fn redirect(path: &str) {
    expect_context::<History>().replace(path);
}
