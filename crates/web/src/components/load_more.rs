//! Asking for the next page, explicitly or by scrolling to the end of a list.

use leptos::{either::Either, html, prelude::*};
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{IntersectionObserver, IntersectionObserverEntry, IntersectionObserverInit};

use super::{Button, Size, Variant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoreVariant {
    Bar,
    Link,
}

#[component]
pub fn LoadMore(
    shown: u64,
    total: u64,
    variant: MoreVariant,
    #[prop(into)] on_more: Callback<()>,
) -> impl IntoView {
    if shown >= total {
        return None;
    }
    Some(match variant {
        MoreVariant::Bar => Either::Left(view! {
            <button
                type="button"
                data-sk-hover="true"
                class="load-more-bar"
                on:click=move |_| on_more.run(())
            >
                "Show more"
            </button>
        }),
        MoreVariant::Link => Either::Right(view! {
            <Button label="Show more" variant=Variant::Text size=Size::Row on_press=on_more/>
        }),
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
            on_more.run(());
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
            // The callback lives as long as the observer that calls it, which the place's
            // end disconnects.
            let held = StoredValue::new_local((observer, seen));
            on_cleanup(move || held.with_value(|(observer, _)| observer.disconnect()));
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
