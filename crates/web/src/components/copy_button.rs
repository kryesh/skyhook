//! A copy icon named by what it copies. Read the current text only on a click, including
//! for code still streaming or a tool payload that needs serializing.

use leptos::prelude::*;

use super::{Button, IconName, Size, Variant};

#[component]
pub fn CopyButton(
    #[prop(into)] text: Signal<String>,
    #[prop(default = "Copy")] tip: &'static str,
) -> impl IntoView {
    let result = RwSignal::new(None::<bool>);
    let copy = move |()| {
        let write = text.with_untracked(|text| crate::page::copy(text));
        leptos::task::spawn_local(async move {
            let copied = match write {
                Some(write) => write.await.is_ok(),
                None => false,
            };
            result.try_set(Some(copied));
            crate::page::wait(1500).await;
            result.try_set(None);
        });
    };
    let label = move || {
        match result.get() {
            None => tip,
            Some(true) => "Copied",
            Some(false) => "Copy failed",
        }
        .to_owned()
    };
    let icon = move || {
        Some(match result.get() {
            None => IconName::Copy,
            Some(true) => IconName::Check,
            Some(false) => IconName::Triangle,
        })
    };
    view! {
        <Button label=label variant=Variant::Ghost size=Size::Row icon=icon icon_only=true on_press=copy/>
    }
}
