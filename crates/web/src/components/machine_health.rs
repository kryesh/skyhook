//! The selected peer's readings alongside the history observed since the page opened.

use crate::listing::load::Load;
use leptos::prelude::*;

use super::{Sparkline, StatTile};

/// A host's readings of its processor and memory, in hundredths, the newest last.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Samples {
    pub cpu: Vec<f64>,
    pub memory: Vec<f64>,
}

#[component]
pub fn MachineHealth(
    #[prop(into)] load: Signal<Option<Load>>,
    #[prop(into)] samples: Signal<Samples>,
) -> impl IntoView {
    let loaded = Memo::new(move |_| load.with(Option::is_some));
    let tiles = move || {
        let load = load.get()?;
        Some(view! {
            <StatTile title="CPU" measure=load.cpu/>
            <StatTile title="Memory" measure=load.memory/>
            {load.storage.map(|measure| view! { <StatTile title="Storage" measure/> })}
        })
    };
    move || {
        loaded.get().then(|| {
            view! {
                <div class="machine-health">
                    <div class="machine-health-tiles">{tiles}</div>
                    <Sparkline samples/>
                </div>
            }
        })
    }
}
