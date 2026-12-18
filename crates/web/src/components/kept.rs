//! A child built the first time it is shown, then kept in the page and only hidden while it
//! is not: what the browser holds of its elements (their scroll, an editor's cursor and
//! history, an open disclosure) is there again each time it is shown. Hidden, it still
//! holds what it follows and reads.

use leptos::prelude::*;

#[component]
pub fn Kept(
    #[prop(into)] shown: Signal<bool>,
    /// The class of the child's container, which lays it out while it is shown.
    class: &'static str,
    children: Children,
) -> impl IntoView {
    let children = StoredValue::new_local(Some(children));
    // Once built it reads `shown` no more, so it is never built again.
    let built = Memo::new(move |built| built == Some(&true) || shown.get());
    move || {
        built.get().then(|| {
            let child = children.try_update_value(Option::take).flatten();
            view! {
                <div class=class hidden=move || !shown.get()>
                    {untrack(|| child.map(|child| child()))}
                </div>
            }
        })
    }
}
