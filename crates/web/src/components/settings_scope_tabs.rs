//! Which of what a settings screen holds it shows: what the account owns, or all of it, for
//! every account; or, on a screen of values, an admin's own or the system's. An admin sees
//! it marked as one; and, where the screen has one, a link to where the rest of the
//! settings are set.

use leptos::prelude::*;
use skyhook_base::decode::Layer;

use crate::entries::Tab;

use super::{Segment, Segmented, Tag, TagTone};

/// What the choice chooses: a list's tab, or the layer a screen of values writes.
#[derive(Clone, Copy)]
pub enum Scoped {
    Tab(RwSignal<Tab>),
    Values(RwSignal<Layer>),
}

#[component]
pub fn SettingsScopeTabs(
    scoped: Scoped,
    #[prop(into)] admin: Signal<bool>,
    /// Where the settings this screen does not hold are set, and its words.
    #[prop(optional_no_strip)]
    link: Option<(String, String)>,
) -> impl IntoView {
    let pick = move || {
        let segmented = match scoped {
            Scoped::Tab(tab) => {
                let options = vec![Segment::new("mine", "Mine"), Segment::new("all", "All")];
                let value = Signal::derive(move || match tab.get() {
                    Tab::Mine => "mine".to_owned(),
                    Tab::All => "all".to_owned(),
                });
                let on_change = move |next: String| {
                    tab.set(if next == "mine" { Tab::Mine } else { Tab::All });
                };
                view! { <Segmented options=options value=value on_change=on_change/> }.into_any()
            }
            // Only an admin writes the system's values.
            Scoped::Values(_) if !admin.get() => return None,
            Scoped::Values(layer) => {
                let options = vec![
                    Segment::new("mine", "Mine"),
                    Segment::new("shared", "Shared"),
                ];
                let value = Signal::derive(move || match layer.get() {
                    Layer::User => "mine".to_owned(),
                    Layer::System => "shared".to_owned(),
                });
                let on_change = move |next: String| {
                    layer.set(if next == "shared" {
                        Layer::System
                    } else {
                        Layer::User
                    });
                };
                view! { <Segmented options=options value=value on_change=on_change/> }.into_any()
            }
        };
        Some(view! {
            <span class="settings-scope-tabs-pick">
                {segmented}
                {move || admin.get().then(|| view! { <Tag text="Admin" tone=TagTone::Caution/> })}
            </span>
        })
    };
    let link =
        link.map(|(href, text)| view! { <a class="settings-scope-tabs-link" href=href>{text}</a> });
    view! {
        <div class="settings-scope-tabs">
            {pick}
            <span class="settings-scope-tabs-gap"></span>
            {link}
        </div>
    }
}
