//! A list beside the pane of what it picks, the list no wider than its holder says, or, with
//! a handle, as wide as its reader drags it; narrow, the pane follows the list.

use leptos::prelude::*;

use super::SplitPane;

#[component]
pub fn ListBeside(
    #[prop(into)] list: ViewFn,
    /// How wide the list is beside the pane, in pixels, at first where it has a handle.
    #[prop(default = 280)]
    width: u32,
    /// A handle between the list and the pane, which drags the list's width.
    #[prop(optional)]
    handle: bool,
    children: Children,
) -> impl IntoView {
    let initial = f64::from(width);
    let dragged = RwSignal::new(None::<f64>);
    let width = move || format!("{}px", dragged.get().unwrap_or(initial));
    let size = move |px: Option<f64>| dragged.set(px);
    view! {
        <div class="list-beside" class:list-beside-handled=handle data-split>
            <div class="list-beside-list" style:--list-beside-width=width>{list.run()}</div>
            {handle.then(|| view! {
                <div class="list-beside-handle">
                    <SplitPane
                        min=160.0
                        min_end=240.0
                        default_size=initial
                        on_size=size
                    />
                </div>
            })}
            <div class="list-beside-pane">{children()}</div>
        </div>
    }
}
