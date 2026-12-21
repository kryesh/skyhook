//! What a new entry, skill or machine is to be, where its maker has more than one choice:
//! whose it is, an admin's own or the system's, or what kind of entry it is; each drawn as a
//! row of the settings beside it.

use leptos::prelude::*;
use skyhook_base::decode::Layer;

use super::{Segment, Segmented, Size, slug};
use crate::entries::Owner;

#[component]
pub fn ChoiceRow<K: Clone + Eq + std::hash::Hash + Send + Sync + 'static>(
    label: &'static str,
    options: Vec<Segment<K>>,
    #[prop(into)] value: Signal<K>,
    #[prop(into)] on_change: Callback<K>,
) -> impl IntoView {
    (options.len() > 1).then(|| {
        let key = slug(label);
        let label_id = format!("settings-{key}-label");
        view! {
            <div class="setting-rows">
                <div data-setting=key class="setting-rows-row">
                    <span class="setting-rows-label"><span id=label_id.clone() class="setting-rows-words">{label}</span></span>
                    <div class="setting-rows-control">
                        <Segmented
                            attr:aria-labelledby=label_id
                            options=options
                            value=value
                            size=Size::Toolbar
                            on_change=on_change
                        />
                    </div>
                </div>
            </div>
        }
    })
}

#[component]
pub fn OwnerChoice(
    /// The layers it may be made in, each as whose it then is.
    choices: Vec<Layer>,
    #[prop(into)] value: Signal<Layer>,
    #[prop(into)] on_change: Callback<Layer>,
) -> impl IntoView {
    let options = choices
        .into_iter()
        .map(|layer| Segment::new(layer, Owner::in_layer(layer).words()))
        .collect::<Vec<_>>();
    view! { <ChoiceRow label="Owner" options value on_change/> }
}
