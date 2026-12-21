//! Asking for the next page, explicitly or by scrolling to the end of a list.

use leptos::{html, prelude::*};
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{IntersectionObserver, IntersectionObserverEntry, IntersectionObserverInit};

use super::{Button, Size, Variant};

#[component]
pub fn LoadMore(shown: u64, total: u64, #[prop(into)] on_more: Callback<()>) -> impl IntoView {
    (shown < total).then(|| {
        view! { <Button label="Show more" variant=Variant::Text size=Size::Row on_press=on_more/> }
    })
}

/// Mount at the end of each page. If it still fits, the new marker asks again.
#[component]
pub fn ScrollMore(
    #[prop(into)] label: Signal<String>,
    #[prop(into)] failed: Signal<bool>,
    #[prop(into)] on_more: Callback<()>,
) -> impl IntoView {
    let unsupported = RwSignal::new(false);
    let visible = RwSignal::new(false);
    Effect::new(move |_| {
        if visible.get() && !failed.get() {
            untrack(|| on_more.run(()));
        }
    });
    let place = NodeRef::<html::Div>::new();
    place.on_load(move |element| {
        let seen = Closure::<dyn Fn(js_sys::Array)>::new(move |entries: js_sys::Array| {
            if let Some(entry) = entries.iter().next_back()
                && let Ok(entry) = entry.dyn_into::<IntersectionObserverEntry>()
            {
                visible.try_set(entry.is_intersecting());
            }
        });
        let near = IntersectionObserverInit::new();
        near.set_root_margin("400px");
        if let Ok(observer) =
            IntersectionObserver::new_with_options(seen.as_ref().unchecked_ref(), &near)
        {
            observer.observe(&element);
            // Disconnecting stops new observations, but queued entries can still call
            // the closure. Discard them before its owner drops it.
            let held = StoredValue::new_local((observer, seen));
            on_cleanup(move || {
                held.with_value(|(observer, _)| {
                    observer.disconnect();
                    let _ = observer.take_records();
                });
            });
        } else {
            unsupported.set(true);
        }
    });
    view! {
        <div class="scroll-more" aria-live="polite">
            <div node_ref=place class="scroll-more-place"></div>
            {move || (failed.get() || unsupported.get()).then(|| view! {
                <Button label size=Size::Row variant=Variant::Text on_press=on_more/>
            })}
        </div>
    }
}
