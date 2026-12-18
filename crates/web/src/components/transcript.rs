//! An agent's conversation as a column of what it holds: messages, reasoning, runs of tool
//! calls and job events, failures and its host's statuses, then where its turn stands. In a
//! chat each run of reasoning and finished calls is one row of steps. Each answer ends with its model,
//! how long it took and a way to copy it. Each item is drawn once for as long as the
//! conversation holds it, as it now stands. Its holder owns what is open.

use std::collections::HashMap;

use leptos::prelude::*;
use skyhook_base::job::JobId;
use skyhook_display::code::Language;
use skyhook_display::session::JobEvent;
use skyhook_display::words;
use skyhook_display::words::Precision;
use skyhook_media::AttachmentRef;

use crate::conversation::chat::{self, Progress};
use crate::conversation::events::{self, Delivery};
use crate::conversation::tools::{RowKey, ToolRow};
use crate::conversation::{Failure, Item, Key, Kind, Lapsed, ReasoningShown, Time, Under};

use super::{
    Author, Button, Code, CodeBlock, CopyButton, Disclosure, Elapsed, FailureCard, Glyph, Markdown,
    MarkdownSize, Message, Reasoning, Size, Span, StateGlyph, Tone, ToolCalls, Variant,
};

/// What the column's holder owns and tells it: what is open, and how a row's output and an
/// attachment are drawn.
#[derive(Clone, Copy)]
pub struct Opened {
    /// The reasoning, steps and job events their reader opened or closed.
    pub chosen: RwSignal<HashMap<Key, bool>>,
    pub rows: RwSignal<Vec<RowKey>>,
    pub panel: Callback<Memo<Option<ToolRow>>, AnyView>,
    /// What shows under the row of the job a script runs, and the way to read more of its
    /// calls.
    pub under: Callback<JobId, Memo<Vec<Under>>>,
    pub more: Callback<JobId>,
    /// Told to show a row's job where its agent's jobs are listed; none where none are.
    pub jobs: Signal<Option<Callback<JobId>>>,
    pub attachment: Callback<AttachmentRef, AnyView>,
    /// The login a failure lapsed for lack of, while it has.
    pub lapsed: Callback<Failure, Signal<Option<Lapsed>>>,
}

/// Where an agent's turn stands, at the column's foot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Standing {
    pub glyph: Glyph,
    pub text: String,
    /// When it began standing so, for a turn still going.
    pub since: Option<i64>,
}

#[component]
pub fn Transcript(
    #[prop(into)] items: Signal<Vec<Item>>,
    #[prop(optional, into)] tail: Signal<Vec<Item>>,
    /// Whether it reads as a chat, which a session says once it is joined.
    #[prop(optional, into)]
    chat: Signal<bool>,
    opened: Opened,
    #[prop(optional, into)] standing: Signal<Option<Standing>>,
) -> impl IntoView {
    let working = Memo::new(move |_| standing.with(Option::is_some));
    // A response keeps its keys when it commits. Only a change to the keys in the
    // tail needs to tell the list, and only the rows in the tail read it.
    let rows = move |items: Signal<Vec<Item>>| {
        let rows = Memo::new(move |_| match chat.get() {
            true => chat::fold(items.get(), working.get()),
            false => items.get(),
        });
        let keys = Memo::new(move |_| {
            rows.with(|rows| rows.iter().map(|row| row.key.clone()).collect::<Vec<_>>())
        });
        (keys, rows)
    };
    let (past, history) = rows(items);
    let (next, tail) = rows(tail);
    let at = move |index: ReadSignal<usize>, key: Key| {
        Memo::new(move |_| {
            let index = index.get();
            let read = |rows: &[Item], at: usize| {
                rows.get(at)
                    .filter(|row| row.key == key)
                    .map(|row| row.kind.clone())
            };
            history.with(|rows| match index.checked_sub(rows.len()) {
                None => read(rows, index),
                Some(index) => tail.with(|rows| read(rows, index)),
            })
        })
    };
    view! {
        <div class="transcript" class:transcript-chat=chat>
            {move || {
                let chat = chat.get();
                view! {
                    <ForEnumerate each=move || past.get().into_iter().chain(next.get()) key=Clone::clone let(index, key)>
                        <Entry item=at(index, key.clone()) key=key chat=chat opened=opened/>
                    </ForEnumerate>
                }
            }}
            {move || standing.get().map(|standing| {
                let time = standing.since.map(|since| view! { <Elapsed time=Time::Since(since)/> });
                view! {
                    <div class="transcript-standing" class:transcript-working=standing.glyph == Glyph::Working>
                        <span class="transcript-standing-words"><StateGlyph glyph=standing.glyph text=standing.text.clone() size=12/></span>
                        <span class="transcript-standing-time">{time}</span>
                    </div>
                }
            })}
        </div>
    }
}

/// An item, drawn again only as it becomes another kind of item.
#[component]
fn Entry(key: Key, item: Memo<Option<Kind>>, chat: bool, opened: Opened) -> impl IntoView {
    let form = Memo::new(move |_| item.with(|item| item.as_ref().map(std::mem::discriminant)));
    move || form.get().map(|_| entry(key.clone(), item, chat, opened))
}

/// An item as its kind draws it.
fn entry(key: Key, item: Memo<Option<Kind>>, chat: bool, opened: Opened) -> AnyView {
    let text = Signal::derive(move || {
        item.with(|item| match item {
            Some(
                Kind::User { text, .. }
                | Kind::Brief { text, .. }
                | Kind::Text(text)
                | Kind::Answered { text, .. },
            ) => text.clone(),
            _ => String::new(),
        })
    });
    match &*item.read_untracked() {
        Some(Kind::User { .. }) => {
            let meta = Signal::derive(move || {
                item.with(|item| match item {
                    Some(Kind::User { ran, at, .. }) => Some(match ran {
                        Some(ran) => format!("{} · {}", crate::page::local_time(*at, Precision::Minutes), ran.words()),
                        None => crate::page::local_time(*at, Precision::Minutes),
                    }),
                    _ => None,
                })
            });
            view! { <div class="transcript-item"><Message author=Author::Person text=text meta=meta chat=chat/></div> }.into_any()
        }
        Some(Kind::Brief { from, .. }) => {
            view! { <div class="transcript-item"><Message author=Author::Parent(from.clone()) text=text/></div> }.into_any()
        }
        Some(Kind::Text(_)) => {
            // What it was made from is named, its record or the request that streamed
            // it, so a pane can bring it into view.
            let record = match &key {
                Key::Part(record, _) => Some(record.to_string()),
                Key::Response(request, _) => Some(request.to_string()),
                _ => None,
            };
            view! { <div class="transcript-item" data-record=record><Message author=Author::Agent text=text chat=chat/></div> }.into_any()
        }
        Some(Kind::Attachment(attachment)) => {
            view! { <div class="transcript-item transcript-attachment">{opened.attachment.run(attachment.clone())}</div> }.into_any()
        }
        Some(Kind::Reasoning(_)) => reasoning(key, item, opened).into_any(),
        Some(Kind::Steps { .. }) => steps_row(key, item, opened),
        Some(Kind::Events(_)) => events_row(key, item, opened),
        Some(Kind::Tools(_)) => {
            let rows = Signal::derive(move || {
                item.with(|item| match item {
                    Some(Kind::Tools(rows)) => rows.clone(),
                    _ => Vec::new(),
                })
            });
            let toggle = Callback::new(move |(row, open): (RowKey, bool)| {
                opened.rows.update(|rows| match open {
                    true => rows.push(row),
                    false => rows.retain(|held| *held != row),
                })
            });
            view! {
                <div class="transcript-item">
                    <ToolCalls rows=rows open=opened.rows on_toggle=toggle panel=opened.panel under=opened.under on_more=opened.more jobs=opened.jobs/>
                </div>
            }
            .into_any()
        }
        Some(Kind::Failure(failure)) => {
            let at = crate::page::local_time(failure.at, Precision::Seconds);
            let id = format!("failure-{}", super::slug(&format!("{key:?}")));
            let lapsed = opened.lapsed.run(failure.clone());
            view! { <div class="transcript-item"><FailureCard failure=failure.clone() at=at id=id lapsed=lapsed/></div> }.into_any()
        }
        Some(Kind::Status(said)) => view! {
            <div class="transcript-item transcript-status">{said.clone()}</div>
        }
        .into_any(),
        Some(Kind::Answered { .. }) => {
            let foot = Signal::derive(move || item.with(|item| match item {
                Some(Kind::Answered { model, took: Some(took), .. }) => format!("{model} · {}", words::duration(*took)),
                Some(Kind::Answered { model, .. }) => model.clone(),
                _ => String::new(),
            }));
            view! {
                <div class="transcript-item transcript-answered">
                    <span>{foot}</span>
                    <CopyButton text=text tip="Copy response"/>
                </div>
            }
            .into_any()
        }
        None => ().into_any(),
    }
}

/// Whether the item at `key` is open: as its reader chose, else as it starts, `starts`.
fn chosen(opened: Opened, key: Key, starts: Signal<bool>) -> (Signal<bool>, Callback<bool>) {
    let open = {
        let key = key.clone();
        Signal::derive(move || {
            (opened.chosen.with(|chosen| chosen.get(&key).copied())).unwrap_or_else(|| starts.get())
        })
    };
    let toggle = Callback::new(move |open: bool| {
        opened.chosen.update(|chosen| {
            chosen.insert(key.clone(), open);
        })
    });
    (open, toggle)
}

/// A part of reasoning, a line of its own or folded: open while it streams until its reader
/// closes it, closed once finished until its reader opens it.
fn reasoning(key: Key, item: Memo<Option<Kind>>, opened: Opened) -> impl IntoView {
    let reasoning = Memo::new(move |_| {
        item.with(|item| match item {
            Some(Kind::Reasoning(reasoning)) => Some(reasoning.clone()),
            _ => None,
        })
    });
    let live = Signal::derive(move || reasoning.with(|r| r.as_ref().is_some_and(|r| r.live)));
    let (open, toggle) = chosen(opened, key.clone(), live);
    let title = Signal::derive(move || {
        reasoning.with(|r| match &r.as_ref()?.shown {
            ReasoningShown::Folded { title, suffix, .. } => Some((title.clone(), *suffix)),
            ReasoningShown::Inline(_) => None,
        })
    });
    let text = Signal::derive(move || {
        reasoning.with(|r| match r.as_ref().map(|r| &r.shown) {
            Some(ReasoningShown::Inline(text) | ReasoningShown::Folded { body: text, .. }) => {
                text.clone()
            }
            None => String::new(),
        })
    });
    let time = Memo::new(move |_| reasoning.with(|r| r.as_ref()?.time()));
    let id = format!("reasoning-{}", super::slug(&format!("{key:?}")));
    view! {
        <div class="transcript-item">
            <Reasoning title=title text=text time=time live=live open=open on_toggle=toggle id=id/>
        </div>
    }
}

/// A chat's row of steps, folded until its reader opens it onto them, working while it
/// runs.
fn steps_row(key: Key, item: Memo<Option<Kind>>, opened: Opened) -> AnyView {
    let (open, toggle) = chosen(opened, key.clone(), Signal::stored(false));
    let header = Memo::new(move |_| {
        item.with(|item| match item {
            Some(Kind::Steps {
                count, progress, ..
            }) => (*count, *progress),
            _ => (0, Progress::Done),
        })
    });
    let glyph = Memo::new(move |_| {
        matches!(header.get().1, Progress::Running { .. }).then_some(Glyph::Working)
    });
    let meta = Signal::derive(move || match header.get().1 {
        Progress::Running { since: Some(since) } => {
            vec![Span::time(Time::Since(since)).tone(Tone::Muted).mono()]
        }
        Progress::Running { since: None } | Progress::Done => Vec::new(),
    });
    let summary =
        Signal::derive(move || vec![Span::new(chat::steps(header.get().0)).tone(Tone::Muted)]);
    let inner = Signal::derive(move || {
        item.with(|item| match item {
            Some(Kind::Steps { steps, .. }) => steps.clone(),
            _ => Vec::new(),
        })
    });
    let id = format!("steps-{}", super::slug(&format!("{key:?}")));
    view! {
        <div class="transcript-item transcript-steps">
            <Disclosure open=open summary=summary meta=meta glyph=glyph size=Size::Row controls=id.clone() on_toggle=toggle/>
            {move || open.get().then(|| view! {
                <div id=id.clone() class="transcript-steps-inner">
                    <Transcript items=inner opened=opened/>
                </div>
            })}
        </div>
    }
    .into_any()
}

/// A run of deliveries can grow at either end. Keep the choice made before an earlier
/// page joined the run, and draw each delivery only once while open.
fn events_row(key: Key, item: Memo<Option<Kind>>, opened: Opened) -> AnyView {
    let batches = Memo::new(move |_| {
        item.with(|item| match item {
            Some(Kind::Events(batches)) => batches.clone(),
            _ => Vec::new(),
        })
    });
    let prior = Signal::derive(move || {
        let chosen = opened.chosen.read();
        batches
            .read()
            .iter()
            .skip(1)
            .find_map(|batch| chosen.get(&batch.key()).copied())
            .unwrap_or(false)
    });
    let (open, toggle) = chosen(opened, key.clone(), prior);
    let summary =
        Signal::derive(move || vec![Span::new(events::summary(&batches.read())).tone(Tone::Muted)]);
    let id = format!("events-{}", super::slug(&format!("{key:?}")));
    view! {
        <div class="transcript-item">
            <Disclosure open=open summary=summary size=Size::Row controls=id.clone() on_toggle=toggle/>
            <Show when=move || open.get()>
                <div id=id.clone() class="transcript-events">
                    <For each=move || batches.get() key=Delivery::key let(batch)>
                        {batch.events().iter().map(|event| job_event(event, opened)).collect_view()}
                    </For>
                </div>
            </Show>
        </div>
    }.into_any()
}

fn job_event(event: &JobEvent, opened: Opened) -> impl IntoView + use<> {
    let literal = |text, language| {
        let code = Code::Text {
            text,
            language,
            mark: None,
        };
        view! { <CodeBlock code=code plain=true wrap=true/> }.into_any()
    };
    let markdown = |text: &str| view! { <Markdown text=text.to_owned() size=MarkdownSize::Small/> };
    let heading = events::heading(event);
    let mut job = None;
    let body = match event {
        JobEvent::Message(message) => markdown(&message.text).into_any(),
        JobEvent::Job(view) => {
            // A script's calls nest under its row rather than having their own entry in Jobs.
            if view.meta.as_ref().and_then(|meta| meta.parent).is_none() {
                job = view.id;
            }
            let error = view
                .error
                .clone()
                .map(|error| view! { <span class="transcript-event-error">{error}</span> });
            let questions = view
                .presentation
                .iter()
                .flat_map(|p| p.questions())
                .map(|question| markdown(question.prompt.as_str()))
                .collect_view();
            let reply = events::reply(view).map(markdown);
            view! { {error} {questions} {reply} }.into_any()
        }
        JobEvent::Host(host) => literal(
            serde_json::to_string_pretty(host.view.fields()).unwrap_or_default(),
            Some(Language::Named("json".into())),
        ),
        JobEvent::Edited { paths } => literal(
            paths
                .iter()
                .map(|path| path.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            None,
        ),
    };
    view! {
        <div class="transcript-event">
            <div class="transcript-event-head">
                <span>{heading}</span>
                {move || job.zip(opened.jobs.get()).map(|(job, jobs)| view! {
                    <Button label="Open in Jobs" variant=Variant::Text size=Size::Row on_press=move |()| jobs.run(job)/>
                })}
            </div>
            {body}
        </div>
    }
}
