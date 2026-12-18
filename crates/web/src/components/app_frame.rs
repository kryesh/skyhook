//! A signed-in screen: the rail beside the screen's own main. Narrow, the rail is the bar
//! of tabs under the main, which a screen pushed over the tabs (a session's) covers.

use leptos::prelude::*;

#[component]
pub fn AppFrame(
    rail: ViewFn,
    /// Whether the screen shown is pushed over the tabs.
    #[prop(into)]
    pushed: Signal<bool>,
    children: Children,
) -> impl IntoView {
    view! {
        <div class="app-frame" class:app-frame-pushed=pushed>
            <div class="app-frame-rail">{rail.run()}</div>
            <main class="app-frame-main">{children()}</main>
        </div>
    }
}
