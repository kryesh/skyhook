//! A list that opens over the page from the control it belongs to: under it, or above it
//! where the control sits at the foot of what it is in, covering what is there and moving
//! none of it. Its rows are hairline rows, the first drawn without its rule.

use leptos::prelude::*;

#[component]
pub fn ListPanel(
    /// It opens above its control.
    #[prop(optional)]
    up: bool,
    /// It is as wide as its control rather than its own width.
    #[prop(optional)]
    fill: bool,
    #[prop(optional, into)] id: Option<String>,
    #[prop(optional)] role: Option<&'static str>,
    /// The id of what names it.
    #[prop(optional, into)]
    labelled_by: Option<String>,
    children: Children,
) -> impl IntoView {
    view! {
        <div id=id role=role aria-labelledby=labelled_by class="list-panel" class:list-panel-up=up class:list-panel-fill=fill>
            <div class="list-panel-rows">{children()}</div>
        </div>
    }
}
