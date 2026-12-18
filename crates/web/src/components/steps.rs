//! Numbered steps: a check once done, accent on the step in hand. A step may end in a
//! button or a state, and carry a secret or a view of its holder's under its words.

use leptos::prelude::*;

use super::{Action, Glyph, Icon, IconName, SecretField, Size, StateGlyph, Tone};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StepState {
    #[default]
    Todo,
    Current,
    Done,
}

/// A secret a step shows, as its holder holds it: its label and value, whether it is
/// masked, and what rotating it does.
#[derive(Clone)]
pub struct StepSecret {
    pub label: String,
    pub value: Signal<String>,
    pub rotating: String,
    pub masked: Signal<bool>,
    pub on_mask: Callback<bool>,
    pub on_rotate: Option<Callback<()>>,
}

#[derive(Clone, Default)]
pub struct Step {
    pub text: Option<String>,
    pub state: StepState,
    pub actions: Vec<Action>,
    pub status: Option<(Glyph, String)>,
    pub secret: Option<StepSecret>,
    /// What the step holds under its words, such as a download.
    pub body: Option<ViewFn>,
}

#[component]
pub fn Steps(steps: Vec<Step>) -> impl IntoView {
    view! {
        <ol class="steps">
            {steps
                .into_iter()
                .enumerate()
                .map(|(at, step)| {
                    let state = match step.state {
                        StepState::Todo => "steps-todo",
                        StepState::Current => "steps-current",
                        StepState::Done => "steps-done",
                    };
                    let done = step.state == StepState::Done;
                    view! {
                        <li aria-current=(step.state == StepState::Current).then_some("step") class=format!("steps-step {state}")>
                            <span aria-hidden="true" class="steps-marker">
                                {match done {
                                    true => view! { <Icon icon=IconName::Check size=12 tone=Tone::Good/> }.into_any(),
                                    false => (at + 1).to_string().into_any(),
                                }}
                            </span>
                            <div class="steps-body">
                                <div class="steps-line">
                                    {step.text.map(|text| view! {
                                        <span class="steps-text">{text}</span>
                                    })}
                                    {(!step.actions.is_empty()).then(|| view! {
                                        <span class="steps-actions">
                                            {step.actions.into_iter().map(|action| action.button(Size::Toolbar)).collect_view()}
                                        </span>
                                    })}
                                    {step.status.map(|(glyph, text)| view! {
                                        <span class="steps-status"><StateGlyph glyph=glyph text=text/></span>
                                    })}
                                </div>
                                {step.secret.map(|secret| view! {
                                    <SecretField
                                        label=secret.label
                                        value=secret.value
                                        rotating=secret.rotating
                                        masked=secret.masked
                                        on_mask=secret.on_mask
                                        on_rotate=super::forward(secret.on_rotate)
                                    />
                                })}
                                {step.body.map(|body| body.run())}
                            </div>
                        </li>
                    }
                })
                .collect_view()}
        </ol>
    }
}
