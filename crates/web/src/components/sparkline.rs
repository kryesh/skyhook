//! Processor and memory on the same scale. Readings arrive on change, not on a clock:
//! horizontal positions index observations rather than promising a fixed time interval.

use leptos::{html, prelude::*};

use super::Samples;

#[component]
pub fn Sparkline(#[prop(into)] samples: Signal<Samples>) -> impl IntoView {
    let plot = NodeRef::<html::Div>::new();
    let inspect = RwSignal::new(None::<f64>);
    let traces = move || {
        let samples = samples.get();
        let last = samples.cpu.len().checked_sub(1)?;
        let trace = |values: &[f64], class| {
            let points = values
                .iter()
                .enumerate()
                .map(|(i, value)| format!("{i},{}", 100.0 - value))
                .collect::<Vec<_>>()
                .join(" ");
            view! {
                <svg class=class viewBox=format!("0 0 {} 100", last.max(1)) preserveAspectRatio="none" aria-hidden="true">
                    <polygon points=format!("0,100 {points} {last},100") fill="currentColor" opacity="0.09"/>
                    <polyline points=points fill="none" stroke="currentColor" stroke-width="1.6" vector-effect="non-scaling-stroke"/>
                </svg>
            }
        };
        Some(view! {
            {trace(&samples.memory, "sparkline-memory")}
            {trace(&samples.cpu, "sparkline-cpu")}
        })
    };
    let marker = move || {
        let fraction = inspect.get();
        let (x, cpu, memory) = samples.with(|samples| {
            let last = samples.cpu.len().checked_sub(1)?;
            let index = (fraction.unwrap_or(1.0) * last as f64).round() as usize;
            let x = if last == 0 {
                100.0
            } else {
                100.0 * index as f64 / last as f64
            };
            Some((x, samples.cpu[index], samples.memory[index]))
        })?;
        Some(view! {
            <span class="sparkline-marker" class:sparkline-inspecting=fraction.is_some() style:left=format!("{x}%")>
                <span class="sparkline-dot sparkline-cpu" style:top=format!("{}%", 100.0 - cpu)></span>
                <span class="sparkline-dot sparkline-memory" style:top=format!("{}%", 100.0 - memory)></span>
                {fraction.map(|_| view! {
                    <span class="sparkline-sample" class:sparkline-end=(x > 50.0)>
                        {format!("CPU {cpu}%")}<br/>{format!("Memory {memory}%")}
                    </span>
                })}
            </span>
        })
    };
    view! {
        <div class="sparkline" role="img" aria-label="CPU and memory usage by reading, newest last">
            <div node_ref=plot class="sparkline-plot"
                on:pointerleave=move |_| inspect.set(None)
                on:pointermove=move |event| {
                    if let Some(plot) = plot.get_untracked() {
                        let bounds = plot.get_bounding_client_rect();
                        let fraction = (f64::from(event.client_x()) - bounds.left()) / bounds.width();
                        inspect.set(Some(fraction.clamp(0.0, 1.0)));
                    }
                }
            >
                {[100, 50, 0].map(|n| view! {
                    <span class="sparkline-grid" style:top=format!("{}%", 100 - n)><span>{format!("{n}%")}</span></span>
                })}
                {traces}
                {marker}
            </div>
            <div class="sparkline-axis"><span>"Earlier"</span><span>"Latest"</span></div>
        </div>
    }
}
