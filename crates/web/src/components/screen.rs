//! A screen's root, and the width mechanism: a size container as tall as the window, under
//! whose phone width every component inside takes the narrow set of the tokens, each
//! control step the touch step and each width switch flipped. Most components adapt to the
//! container in their stylesheets alone; one that draws other markup when narrow reads
//! [`Narrow`], which the screen tells from the same tokens, so the stylesheets' condition
//! is the only one.

use leptos::{html, prelude::*};
use wasm_bindgen::{JsCast as _, closure::Closure};
use web_sys::{ResizeObserver, ResizeObserverEntry};

/// Whether the screen is narrow: its width switches flipped.
#[derive(Clone, Copy)]
pub struct Narrow(pub Signal<bool>);

impl Narrow {
    pub fn get(self) -> bool {
        self.0.get()
    }
}

/// Whether the screen the caller is drawn on is narrow; wide where there is none.
pub fn narrow() -> Narrow {
    use_context::<Narrow>().unwrap_or(Narrow(Signal::stored(false)))
}

#[component]
pub fn Screen(children: Children) -> impl IntoView {
    let narrow = RwSignal::new(false);
    let probe = NodeRef::<html::Span>::new();
    let screen = NodeRef::<html::Div>::new();
    // Read from a child of the container, which its query sets the switches of.
    let read = move || {
        let Some(probe) = probe.get_untracked() else {
            return;
        };
        let style =
            web_sys::window().and_then(|window| window.get_computed_style(&probe).ok().flatten());
        let switched = style.and_then(|style| style.get_property_value("--sk-narrow").ok());
        let now = switched.is_some_and(|value| value.trim() == "contents");
        if narrow.get_untracked() != now {
            narrow.set(now);
        }
    };
    screen.on_load(move |element| {
        read();
        let observe = Closure::<dyn Fn(js_sys::Array)>::new(move |entries: js_sys::Array| {
            if entries.get(0).dyn_into::<ResizeObserverEntry>().is_ok() {
                read();
            }
        });
        if let Ok(observer) = ResizeObserver::new(observe.as_ref().unchecked_ref()) {
            observer.observe(&element);
            // The callback lives as long as the observer that calls it, which the screen's
            // end disconnects.
            let held = StoredValue::new_local((observer, observe));
            on_cleanup(move || held.with_value(|(observer, _)| observer.disconnect()));
        }
    });
    provide_context(Narrow(narrow.into()));
    view! {
        <div data-sk-screen="true" class="screen" node_ref=screen>
            <span class="screen-probe" node_ref=probe></span>
            {children()}
        </div>
    }
}
