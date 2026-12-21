//! Show the account's own entries or all it can see. Mark an admin's view and, where
//! applicable, link to the rest of the settings.

use leptos::prelude::*;

use crate::entries::Tab;

use super::{Segment, Segmented, Tag, TagTone};

#[component]
pub fn SettingsScopeTabs(
    tab: RwSignal<Tab>,
    #[prop(into)] admin: Signal<bool>,
    /// Where the settings this screen does not hold are set, and its words.
    #[prop(optional_no_strip)]
    link: Option<(String, String)>,
) -> impl IntoView {
    let options = vec![
        Segment::new(Tab::Mine, "Mine"),
        Segment::new(Tab::All, "All"),
    ];
    let link =
        link.map(|(href, text)| view! { <a class="settings-scope-tabs-link" href=href>{text}</a> });
    view! {
        <div class="settings-scope-tabs">
            <span class="settings-scope-tabs-pick">
                <Segmented options=options value=tab on_change=move |next| tab.set(next)/>
                {move || admin.get().then(|| view! { <Tag text="Admin" tone=TagTone::Caution/> })}
            </span>
            <span class="settings-scope-tabs-gap"></span>
            {link}
        </div>
    }
}
