//! One measure of a host's load: its share in large figures, its trend, a meter and a line
//! under them.

use leptos::prelude::*;

use super::{Meter, MeterSize, Readout, SectionLabel, Sparkline};

#[component]
pub fn StatTile(
    #[prop(into)] title: String,
    #[prop(optional, into)] aside: String,
    #[prop(optional)] aside_mono: bool,
    value: f64,
    #[prop(default = 100.0)] total: f64,
    #[prop(optional)] samples: Vec<f64>,
    #[prop(optional, into)] foot: Option<String>,
) -> impl IntoView {
    let total = if total > 0.0 { total } else { 100.0 };
    let percent = format!("{}%", (value / total * 100.0).round());
    let trend = (samples.len() > 1).then(|| {
        view! { <Sparkline samples=samples/> }
    });
    view! {
        <div class="stat-tile">
            <div class="stat-tile-head">
                <SectionLabel text=title.clone() level=Some(3)/>
                <span class="stat-tile-aside" class:stat-tile-mono=aside_mono>{aside}</span>
            </div>
            <div class="stat-tile-figure">
                <span class="stat-tile-percent">{percent}</span>
                {trend}
            </div>
            <Meter value=value total=total size=MeterSize::Thick readout=Readout::None/>
            {foot.filter(|foot| !foot.is_empty()).map(|foot| view! { <span class="stat-tile-foot">{foot}</span> })}
        </div>
    }
}
