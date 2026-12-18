//! An image from the page's own memory or from data its holder holds, no wider than its
//! holder and at most a reading width; in its place, until it can be drawn and where the
//! browser cannot draw it, what its holder shows instead.

use leptos::prelude::*;

#[component]
pub fn Image(
    /// Where it is drawn from, once known.
    #[prop(into)]
    source: Signal<Option<String>>,
    #[prop(into)] alt: String,
    #[prop(optional, into)] unshown: ViewFn,
) -> impl IntoView {
    let broken = RwSignal::new(false);
    move || match source.get().filter(|_| !broken.get()) {
        Some(source) => view! {
            <img class="image" src=source alt=alt.clone() on:error=move |_| broken.set(true)/>
        }
        .into_any(),
        None => unshown.run(),
    }
}
