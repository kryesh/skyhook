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
    let options: Vec<Segment> = (choices.iter())
        .map(|layer| Segment::new(name(*layer), Owner::in_layer(*layer).words()))
        .collect();
    let picked = move |next: String| {
        let layer = choices.iter().copied().find(|layer| name(*layer) == next);
        if let Some(layer) = layer {
            on_change.run(layer);
        }
    };
    view! {
        <div role="group" class="setting-rows">
            <div data-setting="owner" class="setting-rows-row">
                <span class="setting-rows-label"><span class="setting-rows-words">"Owner"</span></span>
                <div class="setting-rows-control">
                    <Segmented
                        options=options
                        value=Signal::derive(move || name(value.get()).to_owned())
                        size=Size::Toolbar
                        on_change=picked
                    />
                </div>
            </div>
        </div>
    }
}

fn name(layer: Layer) -> &'static str {
    match layer {
        Layer::System => "system",
        Layer::User => "user",
    }
}
