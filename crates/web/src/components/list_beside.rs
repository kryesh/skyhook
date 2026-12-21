//! A list beside its details. A resizable list stacks above them or opens in a drawer
//! when the panes no longer fit side by side.

use leptos::{either::Either, prelude::*};

use super::SplitPane;

#[derive(Default)]
pub enum ListLayout {
    #[default]
    Fluid,
    Stack(u32),
    /// The list and detail can show their drawer buttons with `display: var(--list-beside-toggle)`.
    Drawer {
        width: u32,
        open: RwSignal<bool>,
        dismiss: &'static str,
    },
}

#[component]
pub fn ListBeside(
    #[prop(into)] list: ViewFn,
    #[prop(optional)] layout: ListLayout,
    children: Children,
) -> impl IntoView {
    let list = list.run();
    let pane = view! { <div class="list-beside-pane">{children()}</div> };
    let (initial, drawer) = match layout {
        ListLayout::Fluid => {
            return Either::Left(view! {
                <div class="list-beside list-beside-fluid">
                    <div class="list-beside-list">{list}</div>
                    {pane}
                </div>
            });
        }
        ListLayout::Stack(width) => (width, None),
        ListLayout::Drawer {
            width,
            open,
            dismiss,
        } => (width, Some((open, dismiss))),
    };
    let initial = f64::from(initial);
    let width = RwSignal::new(initial);
    let pixels = move || format!("{}px", width.get());
    let on_size = move |px: Option<f64>| width.set(px.unwrap_or(initial));
    let open = move || drawer.is_some_and(|(open, _)| open.get());
    Either::Right(view! {
        <div class="list-beside list-beside-handled">
            <div class="list-beside-row" data-split
                class:list-beside-stack=drawer.is_none()
                class:list-beside-drawer=drawer.is_some()
                class:list-beside-open=open>
                <div class="list-beside-list" style:--list-beside-width=pixels>{list}</div>
                <div class="list-beside-handle">
                    <SplitPane default_size=initial on_size/>
                </div>
                {drawer.map(|(open, dismiss)| view! {
                    <button type="button" class="list-beside-shade" aria-label=dismiss on:click=move |_| open.set(false)></button>
                })}
                {pane}
            </div>
        </div>
    })
}
