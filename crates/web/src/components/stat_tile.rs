//! One current reading, its share in figures and the detail that gives it scale.

use crate::listing::load::Measure;
use leptos::prelude::*;

use super::{Meter, MeterSize, Readout};

#[component]
pub fn StatTile(title: &'static str, measure: Measure) -> impl IntoView {
    view! {
        <div class="stat-tile">
            <span class="stat-tile-label">
                <Meter value=measure.value total=measure.total size=MeterSize::Thick readout=Readout::None/>
                {title}
            </span>
            <span class="stat-tile-percent">{format!("{}%", measure.percent())}</span>
            <span class="stat-tile-aside">
                {measure.aside}
                {measure.foot.map(|foot| view! { <span>{foot}</span> })}
            </span>
        </div>
    }
}
