//! The one drawing of a choice of several in a list: its options, one of which may be what
//! leaving the choice out gives, read as a placeholder while it is chosen.

use leptos::prelude::*;

use super::{Edge, Size};

/// An option: its value, its words, and the group it is shown under, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opt {
    pub value: String,
    pub label: String,
    pub group: Option<String>,
}

impl Opt {
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            group: None,
        }
    }
}

#[component]
pub fn Select(
    #[prop(optional, into)] id: MaybeProp<String>,
    #[prop(into)] options: Signal<Vec<Opt>>,
    #[prop(into)] value: Signal<String>,
    #[prop(optional)] size: Size,
    #[prop(optional, into)] mono: Signal<bool>,
    #[prop(optional, into)] edge: Signal<Edge>,
    #[prop(optional, into)] described: MaybeProp<String>,
    #[prop(optional, into)] disabled: Signal<bool>,
    #[prop(into)] on_change: Callback<String>,
) -> impl IntoView {
    // The option that leaves the choice out has no value, and reads as a placeholder.
    // The value is set again once the options are drawn, since options drawn anew keep
    // whichever place the person last chose.
    let select = NodeRef::<leptos::html::Select>::new();
    Effect::new(move |_| {
        options.track();
        let value = value.get();
        if let Some(select) = select.get() {
            select.set_value(&value);
        }
    });
    let left = move || {
        value.with(String::is_empty)
            && options.with(|options| options.first().is_some_and(|first| first.value.is_empty()))
    };
    view! {
        <select
            node_ref=select
            id=id
            prop:value=value
            aria-invalid=move || (edge.get() != Edge::Plain).then_some("true")
            aria-describedby=described
            disabled=disabled
            class=move || format!("select control-{} {}", size.name(), edge.get().class())
            class:select-mono=mono
            class:select-left=left
            on:change=move |event| on_change.run(event_target_value(&event))
        >
            {move || {
                let chosen = value.get();
                let option = |Opt { value, label, .. }: Opt| {
                    let selected = value == chosen;
                    view! { <option value=value selected=selected>{label}</option> }
                };
                // Options of one group, next to each other, are shown under its label.
                let mut runs: Vec<(Option<String>, Vec<Opt>)> = Vec::new();
                for opt in options.get() {
                    match runs.last_mut() {
                        Some((group, run)) if *group == opt.group => run.push(opt),
                        _ => runs.push((opt.group.clone(), vec![opt])),
                    }
                }
                runs.into_iter()
                    .map(|(group, run)| {
                        let run = run.into_iter().map(option).collect_view();
                        match group {
                            Some(group) => view! { <optgroup label=group>{run}</optgroup> }.into_any(),
                            None => run.into_any(),
                        }
                    })
                    .collect_view()
            }}
        </select>
    }
}
