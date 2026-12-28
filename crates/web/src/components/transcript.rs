//! An agent's conversation as a column of what it holds: messages, reasoning, runs of tool
//! calls and job events, failures, compactions and its host's statuses, then where its turn
//! stands. In a chat, finished steps share a summary. Each answer ends with its model, how
//! long it took and a way to copy it. Its holder owns what is open.

use std::collections::HashMap;
use std::sync::Arc;

use leptos::prelude::*;
use skyhook_base::job::JobId;
use skyhook_display::session::{CheckpointBody, CompactionCheckpoint};
use skyhook_display::words;
use skyhook_display::words::Precision;
use skyhook_media::AttachmentRef;

use crate::conversation::chat;
use crate::conversation::events::{self, Delivery};
use crate::conversation::tools::{RowKey, ToolRow};
use crate::conversation::{Failure, Item, Items, Key, Kind, Lapsed, ReasoningShown, Time, Under};

use super::{
    CallPages, CopyButton, Disclosure, DisclosureStyle, Elapsed, FailureCard, Glyph, Markdown,
    MarkdownSize, Message, Reasoning, SectionLabel, Span, StateGlyph, TodoList, Tone, ToolCalls,
    ToolSection, output_part,
};

/// What the column's holder owns and tells it: what is open, and how a row's output and an
/// attachment are drawn.
#[derive(Clone, Copy)]
pub struct Opened {
    /// The reasoning, steps and job events their reader opened or closed.
    pub chosen: RwSignal<HashMap<Key, bool>>,
    pub rows: RwSignal<Vec<RowKey>>,
    pub panel: Callback<Memo<Option<ToolRow>>, AnyView>,
    pub families: Memo<crate::workbench::jobs::Running>,
    pub cards: Memo<chat::Cards>,
    /// What shows under the row of the job a script runs, and the way to read more of its
    /// calls.
    pub under: Callback<JobId, Memo<Vec<Under>>>,
    pub pages: CallPages,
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
    items: Memo<Vec<ArcRwSignal<Items>>>,
    tail: impl Fn(&Items) -> Vec<Item> + Copy + Send + Sync + 'static,
    #[prop(into)] chat: Signal<bool>,
    opened: Opened,
    #[prop(into)] standing: Signal<Option<Standing>>,
) -> impl IntoView {
    let working = Memo::new(move |_| standing.with(Option::is_some));
    view! {
        <div class="transcript">
            {move || {
                let chat = chat.get();
                view! {
                    <For each=move || items.get() key=Clone::clone let:range>
                        {
                            let range = RwSignal::from(range);
                            let show = move |items: &Items, rows| {
                                if !chat {
                                    return rows;
                                }
                                let working = items.last && working.get();
                                // Only resident jobs can have active descendants or prompts.
                                if items.resident() {
                                    chat::fold(rows, working, &opened.families.read(), &opened.cards.read())
                                } else {
                                    chat::fold(rows, working, &Default::default(), &Default::default())
                                }
                            };
                            let history = Memo::new(move |_| range.with(|items| show(items, items.settled(chat))));
                            let tail = Memo::new(move |_| range.with(|items| show(items, tail(items))));
                            entries(history, tail, chat, opened)
                        }
                    </For>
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

fn entries(
    items: Memo<Vec<Item>>,
    tail: Memo<Vec<Item>>,
    chat: bool,
    opened: Opened,
) -> impl IntoView {
    // A response keeps its keys when it commits. Only a change to the keys in the
    // tail needs to tell the list, and only the rows in the tail read it.
    let rows = move |rows: Memo<Vec<Item>>| {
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
        <ForEnumerate each=move || past.get().into_iter().chain(next.get()) key=Clone::clone let(index, key)>
            <Entry item=at(index, key.clone()) key=key chat=chat opened=opened/>
        </ForEnumerate>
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
            Some(Kind::User { text, .. } | Kind::Text(text)) => text.clone(),
            _ => Arc::default(),
        })
    });
    match &*item.read_untracked() {
        Some(Kind::User { sender, .. }) => {
            let meta = Signal::derive(move || {
                item.with(|item| {
                    let Some(Kind::User { at, ran, .. }) = item else {
                        return String::new();
                    };
                    let time = crate::page::local_time(*at, Precision::Minutes);
                    match ran {
                        Some(ran) => format!("{time} · {}", ran.words()),
                        None => time,
                    }
                })
            });
            view! { <div class="transcript-item"><Message text=text input=(*sender, meta) chat=chat/></div> }.into_any()
        }
        Some(Kind::Text(_)) => {
            // What it was made from is named, its record or the request that streamed
            // it, so a pane can bring it into view.
            let record = match &key {
                Key::Part(record, _) => Some(record.to_string()),
                Key::Response(request, _) => Some(request.to_string()),
                _ => None,
            };
            view! { <div class="transcript-item" data-record=record><Message text=text chat=chat/></div> }.into_any()
        }
        Some(Kind::Attachment(attachment)) => {
            view! { <div class="transcript-item transcript-attachment">{opened.attachment.run(attachment.clone())}</div> }.into_any()
        }
        Some(Kind::Reasoning(_)) => reasoning(key, item, chat, opened).into_any(),
        Some(Kind::Steps { .. }) => steps_row(key, item, opened),
        Some(Kind::Events(_)) => events_row(key, item, opened),
        Some(Kind::Tools(_)) => {
            let rows = Memo::new(move |_| {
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
                <div class="transcript-item transcript-tools">
                    <ToolCalls rows=rows open=opened.rows on_toggle=toggle panel=opened.panel under=opened.under pages=opened.pages/>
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
        Some(Kind::Note(told)) => view! {
            <div class="transcript-item transcript-note">{*told}</div>
        }
        .into_any(),
        Some(Kind::Compaction(_)) => compaction_row(key, item, opened),
        Some(Kind::Answered { .. }) => {
            let text = Signal::derive(move || item.with(|item| match item {
                Some(Kind::Answered { text, .. }) => text.joined(),
                _ => String::new(),
            }));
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

/// Reasoning starts open in agent sessions and folded in chat, even inside a summary.
fn reasoning(key: Key, item: Memo<Option<Kind>>, chat: bool, opened: Opened) -> impl IntoView {
    let live =
        Memo::new(move |_| item.with(|item| matches!(item, Some(Kind::Reasoning(r)) if r.live)));
    let (open, toggle) = chosen(opened, key.clone(), Signal::stored(!chat));
    let title = Memo::new(move |_| {
        item.with(|item| {
            let Some(Kind::Reasoning(r)) = item else {
                return None;
            };
            match &r.shown {
                ReasoningShown::Folded { title, suffix, .. } => Some((title.clone(), *suffix)),
                ReasoningShown::Inline(_) => None,
            }
        })
    });
    let text = Signal::derive(move || {
        item.with(|item| {
            let Some(Kind::Reasoning(r)) = item else {
                return String::new();
            };
            match &r.shown {
                ReasoningShown::Inline(text) | ReasoningShown::Folded { body: text, .. } => {
                    text.clone()
                }
            }
        })
    });
    let time = Memo::new(move |_| {
        item.with(|item| match item {
            Some(Kind::Reasoning(r)) => r.time(),
            _ => None,
        })
    });
    let id = format!("reasoning-{}", super::slug(&format!("{key:?}")));
    view! {
        <div class="transcript-item transcript-reasoning">
            <Reasoning title=title text=text time=time live=live open=open on_toggle=toggle id=id/>
        </div>
    }
}

/// Chat groups completed steps under a single disclosure.
fn steps_row(key: Key, item: Memo<Option<Kind>>, opened: Opened) -> AnyView {
    let id = format!("steps-{}", super::slug(&format!("{key:?}")));
    let (open, toggle) = chosen(opened, key, Signal::stored(false));
    let header = Memo::new(move |_| {
        item.with(|item| match item {
            Some(Kind::Steps { count, steps }) => chat::summary(steps, *count),
            _ => Default::default(),
        })
    });
    let summary = Signal::derive(move || vec![Span::new(header.read().0.clone())]);
    let meta = Signal::derive(move || {
        let took = header.read().1;
        took.into_iter()
            .map(|ms| Span::time(Time::Took(ms)).mono())
            .collect::<Vec<_>>()
    });
    let inner = Memo::new(move |_| {
        item.with(|item| match item {
            Some(Kind::Steps { steps, .. }) => steps.clone(),
            _ => Vec::new(),
        })
    });
    view! {
        <div class="transcript-item">
            <Disclosure open=open summary=summary meta=meta style=DisclosureStyle::Inline controls=id.clone() on_toggle=toggle/>
            <Show when=move || open.get()>
                <div id=id.clone() class="transcript-steps-inner">
                    <div class="transcript">
                        {entries(inner, Memo::new(|_| Vec::new()), true, opened)}
                    </div>
                </div>
            </Show>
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
            <Disclosure open=open summary=summary style=DisclosureStyle::Inline controls=id.clone() on_toggle=toggle/>
            <Show when=move || open.get()>
                <div id=id.clone() class="transcript-events">
                    <For each=move || batches.get() key=Delivery::key let(batch)>
                        {job_events(batch)}
                    </For>
                </div>
            </Show>
        </div>
    }.into_any()
}

/// A compaction says what triggered it, and opens onto the parts its checkpoint holds.
fn compaction_row(key: Key, item: Memo<Option<Kind>>, opened: Opened) -> AnyView {
    let id = format!("compaction-{}", super::slug(&format!("{key:?}")));
    let (open, toggle) = chosen(opened, key, Signal::stored(false));
    let checkpoint = move || {
        item.with(|item| match item {
            Some(Kind::Compaction(checkpoint)) => Some(checkpoint.clone()),
            _ => None,
        })
    };
    let summary = Signal::derive(move || {
        let status = checkpoint().map(|checkpoint| checkpoint.get().trigger.status());
        vec![Span::new(status.unwrap_or_default()).tone(Tone::Muted)]
    });
    view! {
        <div class="transcript-item">
            <Disclosure open=open summary=summary style=DisclosureStyle::Inline controls=id.clone() on_toggle=toggle/>
            <Show when=move || open.get()>
                <div id=id.clone() class="transcript-checkpoint">
                    {move || checkpoint().map(|checkpoint| checkpoint_parts(checkpoint.get()))}
                </div>
            </Show>
        </div>
    }.into_any()
}

fn checkpoint_parts(checkpoint: &CompactionCheckpoint) -> impl IntoView + use<> {
    let parts = checkpoint.parts().into_iter().map(|part| {
        let body = match part.body {
            CheckpointBody::Entries(entries) => (entries.iter())
                .map(|entry| view! {
                    <div class="transcript-checkpoint-entry"><Markdown text=entry.clone() size=MarkdownSize::Small/></div>
                })
                .collect_view()
                .into_any(),
            CheckpointBody::Todos(todos) => view! { <TodoList todos=todos.to_vec() failed=false/> }.into_any(),
            CheckpointBody::Lines(lines) => (lines.into_iter())
                .map(|line| view! { <div class="transcript-checkpoint-line">{line}</div> })
                .collect_view()
                .into_any(),
        };
        view! {
            <section class="transcript-checkpoint-part">
                <SectionLabel text=part.title level=Some(3)/>
                {body}
            </section>
        }
    });
    parts.collect_view()
}

fn job_events(batch: Delivery) -> impl IntoView {
    batch.events().iter().enumerate().map(|(index, event)| {
        let title = events::heading(event);
        let parts = events::output(event);
        let batch = batch.clone();
        let json = Signal::derive(move || events::json(&batch.events()[index]));
        view! {
            <div class="transcript-event">
                <ToolSection title json>{parts.into_iter().map(output_part).collect_view()}</ToolSection>
            </div>
        }
    }).collect_view()
}
