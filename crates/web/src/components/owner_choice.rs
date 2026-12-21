//! Whose a new entry, skill or machine is to be, where its maker chooses: an admin's own, or
//! the system's; drawn as a row of the settings beside it.

use leptos::prelude::*;
use skyhook_base::decode::Layer;

use super::{Segment, Segmented, Size};
use crate::entries::Owner;

#[component]
pub fn OwnerChoice(
    /// The layers it may be made in, each as whose it then is.
    choices: Vec<Layer>,
    #[prop(into)] value: Signal<Layer>,
    #[prop(into)] on_change: Callback<Layer>,
) -> impl IntoView {
    const LABEL: &str = "settings-owner-label";
    let options = choices
        .into_iter()
        .map(|layer| Segment::new(layer, Owner::in_layer(layer).words()))
        .collect::<Vec<_>>();
    view! {
        <div class="setting-rows">
            <div data-setting="owner" class="setting-rows-row">
                <span class="setting-rows-label"><span id=LABEL class="setting-rows-words">"Owner"</span></span>
                <div class="setting-rows-control">
                    <Segmented
                        attr:aria-labelledby=LABEL
                        options=options
                        value=value
                        size=Size::Toolbar
                        on_change=on_change
                    />
                </div>
            </div>
        </div>
    }
}
