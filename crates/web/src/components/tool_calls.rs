//! A run of tool calls in one frame, a row each: its state's mark, its tool, the target it
//! runs on and what it ran, then how it went and how long it took. A row opens onto the
//! facts of its run, the way to its job among its agent's jobs where its holder lists them
//! and the job nests under no other,
//! what its call was asked, and what its holder shows of its output. The calls a script made
//! are rows under the script's, a level in, as many as its holder holds, more read as where
//! they are left comes into view. Its holder owns which rows are open; each row is drawn once
//! for as long as the run holds it, as it now stands.

use std::collections::HashMap;
use std::sync::Arc;

use leptos::{html, prelude::*};
use skyhook_base::job::JobId;
use skyhook_display::job::Nested;
use skyhook_display::words::Precision;
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{IntersectionObserver, IntersectionObserverEntry, IntersectionObserverInit};

use crate::conversation::Under;
use crate::conversation::tools::{Ran, RowKey, RowState, ToolRow};

use super::{Button, Disclosure, Glyph, Size, Span, Tone, Variant};

impl RowState {
    pub fn glyph(self) -> Glyph {
        match self {
            Self::Queued => Glyph::Pending,
            Self::Running => Glyph::Working,
            Self::Waiting(_) => Glyph::Needs,
            Self::Done => Glyph::Done,
            Self::Failed => Glyph::Failed,
            Self::Stopped => Glyph::Cancelled,
        }
    }

    pub fn tone(self) -> Tone {
        match self {
            Self::Running => Tone::Accent,
            Self::Waiting(_) => Tone::Warn,
            Self::Failed => Tone::Bad,
            Self::Queued | Self::Done | Self::Stopped => Tone::Muted,
        }
    }
}

#[component]
pub fn ToolCalls(
    #[prop(into)] rows: Signal<Vec<ToolRow>>,
    #[prop(into)] open: Signal<Vec<RowKey>>,
    #[prop(into)] on_toggle: Callback<(RowKey, bool)>,
    /// What an open row shows under its facts, as the row now stands.
    #[prop(into)]
    panel: Callback<Memo<Option<ToolRow>>, AnyView>,
    /// What shows under the row of the job a script runs.
    #[prop(into)]
    under: Callback<JobId, Memo<Vec<Under>>>,
    /// Told to read more of the calls of the script with this job.
    #[prop(into)]
    on_more: Callback<JobId>,
    /// Told to show a row's job where its agent's jobs are listed; none where none are.
    #[prop(optional, into)]
    jobs: Signal<Option<Callback<JobId>>>,
) -> impl IntoView {
    let keys = Memo::new(move |_| {
        rows.with(|rows| rows.iter().map(|row| row.key.clone()).collect::<Vec<_>>())
    });
    let by_key = Memo::new(move |_| {
        rows.with(|rows| {
            (rows.iter())
                .map(|row| (row.key.clone(), row.clone()))
                .collect::<HashMap<_, _>>()
        })
    });
    let drawn = Drawn {
        open,
        on_toggle,
        panel,
        jobs,
    };
    view! {
        <div class="tool-calls">
            <For each=move || keys.get() key=|key| key.clone() let:key>
                {
                    let job = match key {
                        RowKey::Job(job) => Some(job),
                        RowKey::Call(..) => None,
                    };
                    let row = Memo::new(move |_| by_key.with(|rows| rows.get(&key).cloned()));
                    view! {
                        <ToolCallRow row=row drawn=drawn/>
                        {job.map(|job| view! { <UnderRows under=under.run(job) drawn=drawn on_more=on_more/> })}
                    }
                }
            </For>
        </div>
    }
}

/// What every row of a frame is drawn with.
#[derive(Clone, Copy)]
struct Drawn {
    open: Signal<Vec<RowKey>>,
    on_toggle: Callback<(RowKey, bool)>,
    panel: Callback<Memo<Option<ToolRow>>, AnyView>,
    jobs: Signal<Option<Callback<JobId>>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum UnderKey {
    Row(RowKey),
    More(JobId, Option<JobId>),
}

/// The rows under a script's row, each drawn once while it shows there. Each row holds a
/// signal of its own, told only as its own row changes: a change of one of a script's calls
/// wakes that call's row, however many there are. A script's calls nest under it, so no
/// list of its agent's jobs holds them.
#[component]
fn UnderRows(under: Memo<Vec<Under>>, drawn: Drawn, on_more: Callback<JobId>) -> impl IntoView {
    let drawn = Drawn {
        jobs: Signal::stored(None),
        ..drawn
    };
    let held = StoredValue::new_local(HashMap::<RowKey, ArcRwSignal<Arc<ToolRow>>>::new());
    let keys = Memo::new(move |_| {
        under.with(|under| {
            held.update_value(|held| {
                for under in under {
                    let Under::Row(row) = under else { continue };
                    match held.get(&row.key) {
                        // A row that stands is the same row: telling it apart costs nothing.
                        Some(cell) if Arc::ptr_eq(&cell.get_untracked(), row) => {}
                        Some(cell) => cell.set(row.clone()),
                        None => drop(held.insert(row.key.clone(), ArcRwSignal::new(row.clone()))),
                    }
                }
            });
            (under.iter())
                .map(|under| match under {
                    Under::Row(row) => UnderKey::Row(row.key.clone()),
                    Under::More(parent, after) => UnderKey::More(*parent, *after),
                })
                .collect::<Vec<_>>()
        })
    });
    view! {
        <For each=move || keys.get() key=Clone::clone let:key>
            {match key {
                UnderKey::Row(key) => {
                    let cell = held.with_value(|held| held.get(&key).cloned());
                    let row = Memo::new(move |_| cell.as_ref().map(|cell| (*cell.get()).clone()));
                    view! { <ToolCallRow row=row drawn=drawn/> }.into_any()
                }
                UnderKey::More(parent, _) => view! { <MoreCalls parent=parent on_more=on_more/> }.into_any(),
            }}
        </For>
    }
}

/// Where a script's calls are left to read, which asks for them as it comes near the view.
/// Drawn anew after each page, so a page that leaves it in view asks for the next.
#[component]
fn MoreCalls(parent: JobId, on_more: Callback<JobId>) -> impl IntoView {
    let place = NodeRef::<html::Div>::new();
    place.on_load(move |element| {
        let seen = Closure::<dyn Fn(js_sys::Array)>::new(move |entries: js_sys::Array| {
            let near = (entries.iter()).any(|entry| {
                entry
                    .dyn_into::<IntersectionObserverEntry>()
                    .is_ok_and(|entry| entry.is_intersecting())
            });
            if near {
                on_more.run(parent);
            }
        });
        let near = IntersectionObserverInit::new();
        near.set_root_margin("400px");
        if let Ok(observer) =
            IntersectionObserver::new_with_options(seen.as_ref().unchecked_ref(), &near)
        {
            observer.observe(&element);
            // The callback lives as long as the observer that calls it, which the place's
            // end disconnects.
            let held = StoredValue::new_local((observer, seen));
            on_cleanup(move || held.with_value(|(observer, _)| observer.disconnect()));
        }
    });
    view! { <div node_ref=place class="tool-calls-more"></div> }
}

/// The facts of a row's run: when it started, how its result says it went, and where it ran.
fn facts(row: Option<ToolRow>) -> impl IntoView {
    let row = row?;
    let started = match row.ran {
        Ran::Since(since) | Ran::Took { since, .. } => Some(since),
        Ran::Unstarted => None,
    };
    let started = started.map(|since| {
        format!(
            "Started {}",
            crate::page::local_time(since, Precision::Seconds)
        )
    });
    let place = row.place.map(|(workspace, target)| match target {
        Some(target) => format!("In {workspace} on {target}"),
        None => format!("In {workspace}"),
    });
    let facts = [started, row.outcome, place].into_iter().flatten();
    Some(
        facts
            .map(|fact| view! { <span>{fact}</span> })
            .collect_view(),
    )
}

#[component]
fn ToolCallRow(row: Memo<Option<ToolRow>>, drawn: Drawn) -> impl IntoView {
    let Drawn {
        open,
        on_toggle,
        panel,
        jobs,
    } = drawn;
    let key = row.with_untracked(|row| row.as_ref().map(|row| row.key.clone()));
    let Some(key) = key else {
        return ().into_any();
    };
    let id = format!("tool-row-{}", super::slug(&format!("{key:?}")));
    let is_open = {
        let key = key.clone();
        Signal::derive(move || open.with(|open| open.contains(&key)))
    };
    let summary = Signal::derive(move || {
        row.with(|row| {
            let Some(row) = row else { return Vec::new() };
            let mut spans = vec![Span::new(row.tool.clone()).tone(Tone::Info)];
            if let Some(target) = &row.target {
                spans.push(Span::new(format!(" @{target}")).tone(Tone::Accent));
            }
            spans.push(Span::new(format!("  {}", row.text)));
            spans
        })
    });
    let meta = Memo::new(move |_| {
        row.with(|row| {
            let Some(row) = row else { return Vec::new() };
            let tone = row.state.tone();
            let took = row.ran.time();
            let mut spans = Vec::new();
            if let Some(note) = &row.note {
                let joined = if took.is_some() { " · " } else { "" };
                spans.push(Span {
                    wide: true,
                    ..Span::new(format!("{note}{joined}")).tone(tone)
                });
            }
            spans.extend(took.map(|took| Span::time(took).tone(tone)));
            spans
        })
    });
    let glyph = Memo::new(move |_| row.with(|row| row.as_ref().map(|row| row.state.glyph())));
    // A row's place under the row it shows under never changes.
    let depth = row.with_untracked(|row| row.as_ref().map_or(0, |row| row.depth));
    let depth = (depth > 0).then(|| Nested::at(depth).indent.to_string());
    let toggle = {
        let key = key.clone();
        Callback::new(move |open: bool| on_toggle.run((key.clone(), open)))
    };
    view! {
        <div class="tool-calls-row" style:--tool-calls-depth=depth>
            <Disclosure open=is_open summary=summary meta=meta glyph=glyph controls=id.clone() mono=true panel=true size=Size::Form on_toggle=toggle/>
            {move || is_open.get().then(|| view! {
                <div id=id.clone() class="tool-calls-body">
                    <div class="tool-calls-facts">
                        {move || facts(row.get())}
                        {move || jobs.get().zip(row.with(|row| row.as_ref()?.job_id())).map(|(jobs, job)| view! {
                            <span class="tool-calls-jobs">
                                <Button label="Open in Jobs" variant=Variant::Text size=Size::Row on_press=move |()| jobs.run(job)/>
                            </span>
                        })}
                    </div>
                    {panel.run(row)}
                </div>
            })}
        </div>
    }
    .into_any()
}
