//! The mark and the name.

use leptos::prelude::*;

use super::{Icon, IconName};

#[component]
pub fn Wordmark() -> impl IntoView {
    view! {
        <div class="wordmark">
            <Icon icon=IconName::Logo size=20/>
            <span class="wordmark-name">"Skyhook"</span>
        </div>
    }
}
