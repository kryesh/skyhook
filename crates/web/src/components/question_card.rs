//! An agent's questions, every batch it asks in one card: a pill each, marked once
//! answered; the question shown, its options and an answer or comment of a person's own,
//! beside the preview of the option chosen; confirmed one at a time, then reviewed together,
//! each answer leading back to its question, and sent, each batch on its own. On a narrow
//! screen a bar says how far through they are.
//! Its holder owns the answers, the question shown and whether they are reviewed.

use leptos::prelude::*;

use crate::conversation::asking::{Answers, Chosen, Questions, said};

use super::{
    Action, Button, CardFrame, CardHeader, Field, FieldNote, Glyph, Markdown, MarkdownSize, Meter,
    MeterSize, OptionCard, Readout, SectionLabel, Segment, Segmented, Size, TagTone, Variant,
};

#[component]
pub fn QuestionCard(
    #[prop(into)] questions: Signal<Questions>,
    /// The agent that asks, by its name.
    #[prop(into)]
    from: Signal<String>,
    answers: RwSignal<Answers>,
    /// The place of the question shown among them all.
    at: RwSignal<usize>,
    reviewing: RwSignal<bool>,
    /// Why the answers sent were refused, said under the button that sends them.
    #[prop(optional, into)]
    refused: Signal<Option<String>>,
    /// Answers are out, which take no other until they come back.
    #[prop(optional, into)]
    busy: Signal<bool>,
    /// Told to send the answers of each batch they answer.
    #[prop(into)]
    on_send: Callback<()>,
    #[prop(into)] on_dismiss: Callback<()>,
) -> impl IntoView {
    let count = Memo::new(move |_| questions.with(Questions::count));
    let shown = Memo::new(move |_| {
        let at = at.get();
        questions.with(|card| {
            let (prompt, question) = card.each().nth(at).or_else(|| card.each().next())?;
            Some((prompt, question.clone()))
        })
    });
    let key = move || {
        shown.with(|shown| {
            shown
                .as_ref()
                .map(|(prompt, q)| (*prompt, q.header.to_string()))
        })
    };
    let chosen = Memo::new(move |_| {
        shown.with(|shown| {
            let (prompt, question) = shown.as_ref()?;
            let held = answers.with(|answers| {
                answers
                    .get(&(*prompt, question.header.to_string()))
                    .cloned()
            });
            Some(held.unwrap_or_else(|| Chosen::preset(question)))
        })
    });
    let title = Signal::derive(move || {
        let count = count.get();
        let noun = if count == 1 { "question" } else { "questions" };
        format!("{} has {count} {noun}", from.get())
    });
    let tabs = Signal::derive(move || {
        questions.with(|card| {
            answers.with(|answers| {
                (card.each().enumerate())
                    .map(|(index, (prompt, question))| {
                        let answered = answers.contains_key(&(prompt, question.header.to_string()));
                        Segment {
                            glyph: Some(if answered {
                                Glyph::Done
                            } else {
                                Glyph::Pending
                            }),
                            warn: true,
                            ..Segment::new(index.to_string(), question.header.to_string())
                        }
                    })
                    .collect::<Vec<_>>()
            })
        })
    });
    let set = move |change: &dyn Fn(&mut Chosen)| {
        let (Some(key), Some(mut held)) = (key(), chosen.get_untracked()) else {
            return;
        };
        change(&mut held);
        answers.update(|answers| drop(answers.insert(key, held)));
    };
    let following = Memo::new(move |_| {
        let next = at.get() + 1;
        questions.with(|card| {
            card.each()
                .nth(next)
                .map(|(_, question)| question.header.to_string())
        })
    });
    let confirm_label = Signal::derive(move || match following.get() {
        Some(next) => format!("Confirm and go to {next}"),
        None => "Confirm and review".to_owned(),
    });
    let confirm = move |()| {
        set(&|_| {});
        match following.get_untracked() {
            Some(_) => at.update(|at| *at += 1),
            None => reviewing.set(true),
        }
    };
    let dismiss = vec![Action {
        wide: true,
        on_press: Some(on_dismiss),
        ..Action::new("Dismiss", Variant::Ghost)
    }];
    let position = Signal::derive(move || format!("{} of {}", at.get() + 1, count.get()));
    view! {
        <CardFrame labelled="question-title">
            <CardHeader glyph=Glyph::Needs id="question-title" title=title meta=position meta_narrow=true actions=dismiss actions_wide=true ruled=false/>
            <div class="question-card-tabs">
                <Segmented
                    options=tabs
                    value=Signal::derive(move || at.get().to_string())
                    pills=true
                    size=Size::Toolbar
                    on_change=move |value: String| {
                        at.set(value.parse().unwrap_or(0));
                        reviewing.set(false);
                    }
                />
                <span class="question-card-gap"></span>
                <Button
                    label=Signal::derive(move || format!("Review all {}", count.get()))
                    variant=Variant::Neutral
                    size=Size::Toolbar
                    pressed=Signal::derive(move || Some(reviewing.get()))
                    on_press=move |()| reviewing.update(|on| *on = !*on)
                />
            </div>
            <div class="question-card-progress">
                {move || view! {
                    <Meter value=(at.get() + 1) as f64 total=count.get().max(1) as f64 size=MeterSize::Thin readout=Readout::None/>
                }}
                <span class="question-card-step">{move || shown.with(|shown| shown.as_ref().map(|(_, q)| q.header.to_string()))}</span>
            </div>
            {move || match reviewing.get() {
                true => review(questions, answers, at, reviewing, refused, busy, on_send).into_any(),
                false => view! {
                    <div class="question-card-body">
                        <div class="question-card-grid">
                            {move || shown.get().map(|(prompt, question)| {
                                let group = format!("q-{}-{}", prompt.0, super::slug(question.header.as_str()));
                                let options = (question.options.iter().enumerate())
                                    .map(|(index, option)| {
                                        let picked = Signal::derive(move || chosen.with(|chosen| chosen.as_ref().is_some_and(|c| c.picked.contains(&index))));
                                        let multiple = question.multiple;
                                        let pick = move |()| set(&|held: &mut Chosen| held.press(index, multiple));
                                        view! {
                                            <OptionCard
                                                title=option.label.to_string()
                                                description=option.description.to_string()
                                                tag=option.recommended.then_some(("Recommended".to_owned(), TagTone::Good))
                                                selected=picked
                                                checkbox=multiple
                                                group=group.clone()
                                                value=index.to_string()
                                                compact=true
                                                on_pick=pick
                                                again=true
                                            />
                                        }
                                    })
                                    .collect_view();
                                view! {
                                    <fieldset class="question-card-question">
                                        <legend class="question-card-prompt"><Markdown text=question.prompt.to_string() size=MarkdownSize::Lead/></legend>
                                        {options}
                                        <Field
                                            id=format!("answer-{group}")
                                            placeholder="Your own answer, or a comment"
                                            size=Size::Form
                                            value=Signal::derive(move || chosen.with(|chosen| chosen.as_ref().map(|c| c.written.clone()).unwrap_or_default()))
                                            on_change=move |text: String| set(&|held: &mut Chosen| held.written = text.clone())
                                        />
                                    </fieldset>
                                }
                            })}
                            {move || preview(shown, chosen)}
                        </div>
                        <div class="question-card-confirm">
                            <Button label=confirm_label variant=Variant::Primary size=Size::Form on_press=confirm/>
                        </div>
                        <div class="question-card-dismiss">
                            <Button label="Dismiss" variant=Variant::Ghost size=Size::Form on_press=on_dismiss/>
                        </div>
                    </div>
                }
                .into_any(),
            }}
        </CardFrame>
    }
}

/// The preview of the option chosen of the question shown, where it has one.
fn preview(
    shown: Memo<
        Option<(
            skyhook_display::interaction::PromptId,
            skyhook_display::agent::Question,
        )>,
    >,
    chosen: Memo<Option<Chosen>>,
) -> Option<impl IntoView> {
    let (_, question) = shown.get()?;
    let at = *chosen.get()?.picked.first()?;
    let option = question.options.get(at)?;
    let preview = option.preview.as_ref()?.to_string();
    // Markdown by its field's contract: the snippet it fences is drawn as a code block.
    Some(view! {
        <div class="question-card-preview">
            <SectionLabel text=format!("Preview · {}", option.label) level=Some(3)/>
            <Markdown text=preview/>
        </div>
    })
}

/// Every question and the answer chosen of it, each pressed to show its question again, then
/// the button that sends them.
fn review(
    questions: Signal<Questions>,
    answers: RwSignal<Answers>,
    at: RwSignal<usize>,
    reviewing: RwSignal<bool>,
    refused: Signal<Option<String>>,
    busy: Signal<bool>,
    on_send: Callback<()>,
) -> impl IntoView {
    let rows = move || {
        questions.with(|card| {
            answers.with(|answers| {
                (card.each().enumerate())
                    .map(|(index, (prompt, question))| {
                        let header = question.header.to_string();
                        let answer = answers.get(&(prompt, header.clone()));
                        let said = answer.and_then(|chosen| chosen.reply(question)).map(|reply| said(&reply));
                        let show = move |_| {
                            at.set(index);
                            reviewing.set(false);
                        };
                        view! {
                            <li>
                                <button type="button" class="question-card-answer" data-sk-hover="true" on:click=show>
                                    <span class="question-card-answer-header">{header}</span>
                                    <span class:question-card-unanswered=said.is_none()>{said.clone().unwrap_or_else(|| "Not answered".to_owned())}</span>
                                </button>
                            </li>
                        }
                    })
                    .collect_view()
            })
        })
    };
    view! {
        <div class="question-card-body">
            <ol class="question-card-answers">{rows}</ol>
            <div class="question-card-confirm">
                <Button label="Send answers" variant=Variant::Primary size=Size::Form disabled=busy on_press=on_send/>
            </div>
            {move || refused.get().map(|text| view! { <FieldNote text error=true/> })}
        </div>
    }
}
