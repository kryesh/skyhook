//! Facts as labels and values: a grid of two columns, or pairs that wrap in a line.

use leptos::prelude::*;

use super::{Span, Spans};

#[derive(Clone, Debug, PartialEq)]
pub struct Pair {
    pub label: String,
    pub value: Vec<Span>,
}

impl Pair {
    pub fn new(label: impl Into<String>, value: impl IntoIterator<Item = Span>) -> Self {
        Self {
            label: label.into(),
            value: value.into_iter().collect(),
        }
    }
}

#[component]
pub fn KeyValue(
    rows: Vec<Pair>,
    /// Each pair wraps as one unit in a line, rather than a grid's two cells.
    #[prop(optional)]
    inline: bool,
    #[prop(default = 96)] label_width: u32,
) -> impl IntoView {
    view! {
        <dl
            class="key-value"
            class:key-value-inline=inline
            style:grid-template-columns=(!inline).then(|| format!("{label_width}px minmax(0, 1fr)"))
        >
            {rows
                .into_iter()
                .map(|Pair { label, value }| view! {
                    <div class="key-value-pair">
                        <dt class="key-value-label">{label}</dt>
                        <dd class="key-value-value"><Spans spans=value/></dd>
                    </div>
                })
                .collect_view()}
        </dl>
    }
}
