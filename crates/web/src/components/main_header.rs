//! The strip a screen's main starts with, holding its page header, ruled off from what
//! follows where that is a form or panes rather than a list.

use leptos::prelude::*;

#[component]
pub fn MainHeader(#[prop(optional)] ruled: bool, children: Children) -> impl IntoView {
    view! { <div class="main-header" class:main-header-ruled=ruled>{children()}</div> }
}
