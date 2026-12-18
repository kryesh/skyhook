//! A share of a total: one fill whatever its level, and the number in ink. A meter states
//! a share and never judges it.

use leptos::prelude::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MeterSize {
    Thin,
    #[default]
    Regular,
    Thick,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Readout {
    None,
    #[default]
    End,
}

#[component]
pub fn Meter(
    value: f64,
    #[prop(default = 100.0)] total: f64,
    #[prop(optional)] size: MeterSize,
    /// Fills from the end rather than the start.
    #[prop(optional)]
    from_end: bool,
    #[prop(optional)] readout: Readout,
) -> impl IntoView {
    let total = if total > 0.0 { total } else { 100.0 };
    let share = (value / total).clamp(0.0, 1.0);
    let percent = format!("{}%", (share * 100.0).round());
    let least = if value > 0.0 { "2px" } else { "0" };
    let size = match size {
        MeterSize::Thin => "meter-thin",
        MeterSize::Regular => "meter-regular",
        MeterSize::Thick => "meter-thick",
    };
    view! {
        <span class=format!("meter {size}") class:meter-end=from_end>
            <span class="meter-track">
                <span
                    class="meter-fill"
                    style:width=format!("{}%", share * 100.0)
                    style:min-width=least
                ></span>
            </span>
            {(readout == Readout::End).then(|| view! { <span class="meter-readout">{percent}</span> })}
        </span>
    }
}
