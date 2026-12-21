//! The handle between two panes: dragged, or moved by the arrow keys, it reports the start
//! pane's width, kept between the start pane's least and the end pane's; a double click
//! asks for the default again. The two panes are its caller's, in a row marked
//! `data-split`, which bounds the drag.

use leptos::prelude::*;
use wasm_bindgen::JsCast as _;
use web_sys::{Element, KeyboardEvent, PointerEvent};

pub const SPLIT_WIDTH: f64 = 4.0;

#[component]
pub fn SplitPane(
    /// The start pane's width the caller draws, until the row can be measured.
    #[prop(default = 260.0)]
    default_size: f64,
    #[prop(default = 160.0)] min: f64,
    #[prop(default = 240.0)] min_end: f64,
    /// Told the start pane's new width, or none to take the default again.
    #[prop(into)]
    on_size: Callback<Option<f64>>,
) -> impl IntoView {
    let drag = StoredValue::new(None::<(f64, f64, f64)>);
    let active = RwSignal::new(false);
    // The start pane's width and the most it may take, read from the row; without one the
    // default stands in and only the minimum binds.
    let measure = move |handle: &Element| match handle.closest("[data-split]").ok().flatten() {
        Some(row) => {
            let row = row.get_bounding_client_rect();
            let own = handle.get_bounding_client_rect();
            (own.left() - row.left(), row.width() - own.width() - min_end)
        }
        None => (default_size, f64::INFINITY),
    };
    let clamp = move |px: f64, max: f64| px.min(max).max(min).round();
    let target = |event: &web_sys::Event| {
        event
            .current_target()
            .and_then(|t| t.dyn_into::<Element>().ok())
    };
    let start = move |event: PointerEvent| {
        if event.button() != 0 {
            return;
        }
        event.prevent_default();
        let Some(handle) = target(&event) else { return };
        let _ = handle.set_pointer_capture(event.pointer_id());
        let (at, max) = measure(&handle);
        drag.set_value(Some((f64::from(event.client_x()), at, max)));
        active.set(true);
    };
    let moved = move |event: PointerEvent| {
        if let Some((x, at, max)) = drag.get_value() {
            on_size.run(Some(clamp(at + f64::from(event.client_x()) - x, max)));
        }
    };
    let end = move |_| {
        if drag.get_value().is_some() {
            drag.set_value(None);
            active.set(false);
        }
    };
    let nudge = move |event: KeyboardEvent| {
        let step = match event.key().as_str() {
            "ArrowLeft" => -24.0,
            "ArrowRight" => 24.0,
            _ => return,
        };
        event.prevent_default();
        if let Some(handle) = target(&event) {
            let (at, max) = measure(&handle);
            on_size.run(Some(clamp(at + step, max)));
        }
    };
    view! {
        <button
            type="button"
            title="Drag to resize. Double-click to reset"
            data-sk-hover="true"
            class="split-pane"
            style:width=format!("{SPLIT_WIDTH}px")
            on:pointerdown=start
            on:pointermove=moved
            on:pointerup=end
            on:pointercancel=end
            on:lostpointercapture=end
            on:dblclick=move |_| on_size.run(None)
            on:keydown=nudge
        >
            <span class="split-pane-grip" class:split-pane-active=active></span>
        </button>
    }
}
