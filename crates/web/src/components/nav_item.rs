//! A place the rail leads to, marked while it is the page shown. In a phone's tab bar,
//! its icon sits above its name and shows an alert when something needs a person.

use leptos::prelude::*;

use super::{Icon, IconName};

#[component]
pub fn NavItem(
    label: &'static str,
    icon: IconName,
    href: &'static str,
    /// How many need a person, where any do.
    #[prop(optional, into)]
    alert: Signal<Option<u64>>,
    #[prop(into)] current: Signal<bool>,
) -> impl IntoView {
    view! {
        <a
            href=href
            aria-current=move || current.get().then_some("page")
            data-sk-hover=move || (!current.get()).to_string()
            class="nav-item"
            class:nav-item-current=current
        >
            <span class="nav-item-icon">
                <Icon icon=icon size=14/>
                {move || alert.get().filter(|alert| *alert > 0).map(|alert| view! { <span class="nav-item-alert">{alert}</span> })}
            </span>
            {label}
        </a>
    }
}
