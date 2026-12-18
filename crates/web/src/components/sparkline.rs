//! A short history as a grey line, only its newest point in colour.

use leptos::prelude::*;

#[component]
pub fn Sparkline(samples: Vec<f64>) -> impl IntoView {
    let (width, height) = (96.0, 24.0);
    let step = (width - 6.0) / (samples.len() - 1) as f64;
    let round = |v: f64| (v * 10.0).round() / 10.0;
    let points: Vec<(f64, f64)> = samples
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let x = round(2.0 + i as f64 * step);
            let y = round(height - 2.0 - v.clamp(0.0, 100.0) / 100.0 * (height - 4.0));
            (x, y)
        })
        .collect();
    let join = |points: &[(f64, f64)]| {
        points
            .iter()
            .map(|(x, y)| format!("{x},{y}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let history = join(&points[..points.len() - 1]);
    let latest = join(&points[points.len() - 2..]);
    let (x, y) = points[points.len() - 1];
    view! {
        <svg width=width height=height viewBox=format!("0 0 {width} {height}") aria-hidden="true" class="sparkline">
            <polyline points=history fill="none" stroke-width="1.5" stroke-linejoin="round" stroke-linecap="round" class="sparkline-history"/>
            <polyline points=latest fill="none" stroke-width="2" stroke-linecap="round" class="sparkline-latest"/>
            <circle cx=x cy=y r="2.5" class="sparkline-point"/>
        </svg>
    }
}
