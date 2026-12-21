//! Control sizes and the markup for a phone follow the same screen query. Panes
//! that change their contents independently can observe their own available width.

use leptos::{html, prelude::*};
use wasm_bindgen::{JsCast as _, closure::Closure};
use web_sys::{ResizeObserver, ResizeObserverEntry};

#[derive(Clone, Copy)]
struct Narrow(Signal<bool>);

pub fn narrow() -> Signal<bool> {
    use_context::<Narrow>().map_or_else(|| Signal::stored(false), |narrow| narrow.0)
}

#[component]
pub fn Screen(children: Children) -> impl IntoView {
    let narrow = RwSignal::new(false);
    let probe = NodeRef::<html::Span>::new();
    probe.on_load(move |element| {
        // The probe changes size only when the screen crosses the CSS breakpoint.
        narrow.set(element.offset_width() != 0);
        observe_width(&element, narrow, |width| width != 0.0);
    });
    provide_context(Narrow(narrow.into()));
    view! {
        <div data-sk-screen="true" class="screen">
            <span data-sk-probe aria-hidden="true" node_ref=probe></span>
            {children()}
        </div>
    }
}

pub fn observe_width<T>(
    element: &web_sys::Element,
    value: RwSignal<T>,
    measure: impl Fn(f64) -> T + 'static,
) where
    T: Copy + PartialEq + Send + Sync + 'static,
{
    let observe = Closure::<dyn Fn(js_sys::Array)>::new(move |entries: js_sys::Array| {
        if let Ok(entry) = entries.get(0).dyn_into::<ResizeObserverEntry>() {
            let next = measure(entry.content_rect().width());
            if value.get_untracked() != next {
                value.set(next);
            }
        }
    });
    if let Ok(observer) = ResizeObserver::new(observe.as_ref().unchecked_ref()) {
        observer.observe(element);
        let held = StoredValue::new_local((observer, observe));
        on_cleanup(move || held.with_value(|(observer, _)| observer.disconnect()));
    }
}
