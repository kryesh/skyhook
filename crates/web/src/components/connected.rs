//! The server the page is connected to, or that it is reconnecting, with its mark.

use leptos::prelude::*;

use super::{Icon, IconName, Tone};
use crate::{live::Link, page};

#[component]
pub fn Connected(link: Link) -> impl IntoView {
    let host = Memo::new(move |_| link.0.with(Option::is_some).then(page::host));
    view! {
        <span class="connected">
            {move || {
                let tone = if host.get().is_some() { Tone::Good } else { Tone::Warn };
                view! { <Icon icon=IconName::Dot size=8 tone=tone/> }
            }}
            <span>{move || match host.get() {
                Some(host) => format!("Connected to {host}"),
                None => "Reconnecting".to_owned(),
            }}</span>
        </span>
    }
}
