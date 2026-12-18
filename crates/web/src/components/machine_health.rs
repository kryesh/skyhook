//! A host's health: its name and state, a new session there where one can start, and a
//! tile for each measure of its load, with the trend the page has seen of it.

use crate::listing::load::Load;
use leptos::prelude::*;

use super::{Action, Glyph, Level, PageHeader, StatTile, Variant};

/// A host's readings of its processor and memory, in hundredths, the newest last.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Samples {
    pub cpu: Vec<f64>,
    pub memory: Vec<f64>,
}

#[component]
pub fn MachineHealth(
    #[prop(into)] name: Signal<String>,
    #[prop(into)] health: Signal<Option<Glyph>>,
    #[prop(into)] load: Signal<Option<Load>>,
    /// What the page has been told of its processor and memory, the newest last.
    #[prop(into)]
    samples: Signal<Samples>,
    /// Where a new session on it starts, while one can.
    #[prop(into)]
    new_session: Signal<Option<String>>,
) -> impl IntoView {
    let header = move || {
        let actions = new_session.get().map(|href| Action {
            href: Some(href),
            ..Action::new("New session here", Variant::Primary)
        });
        view! { <PageHeader level=Level::Detail title=name health=health actions=actions.into_iter().collect()/> }
    };
    let tiles = move || {
        let load = load.get()?;
        let samples = samples.get();
        let tile = |title: &'static str,
                    measure: &crate::listing::load::Measure,
                    samples: Vec<f64>,
                    mono: bool| {
            view! {
                <StatTile
                    title=title
                    aside=measure.aside.clone()
                    aside_mono=mono
                    value=measure.value
                    total=measure.total
                    samples=samples
                    foot=measure.foot.clone().unwrap_or_default()
                />
            }
        };
        Some(view! {
            <div class="machine-health-tiles">
                {tile("CPU", &load.cpu, samples.cpu, false)}
                {tile("Memory", &load.memory, samples.memory, false)}
                {load.storage.as_ref().map(|storage| tile("Storage", storage, Vec::new(), true))}
            </div>
        })
    };
    view! {
        <div class="machine-health">
            {header}
            {tiles}
        </div>
    }
}
