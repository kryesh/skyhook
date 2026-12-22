//! Each tool gets a line. Opening it mounts its details and follows its output. A script's
//! calls stay visible under its line whether or not its details are open.

use std::collections::HashMap;
use std::sync::Arc;

use leptos::prelude::*;
use skyhook_base::job::JobId;
use skyhook_display::job::{JobState, Nested};
use skyhook_display::tool::hints::Subject;

use crate::conversation::tools::{JobLine, RowKey, ToolRow};
use crate::conversation::{Time, Under};
use crate::workbench::counted;

use super::{Disclosure, DisclosureStyle, Glyph, ScrollMore, Span, Tone};

/// The same continuation can be visible in the transcript and in Jobs.
#[derive(Clone, Copy)]
pub struct CallPages {
    pub observed: ReadSignal<u64>,
    pub read: Callback<(JobId, Option<JobId>)>,
    pub failed: Callback<(JobId, Option<JobId>), bool>,
}

impl JobLine {
    pub fn glyph(&self) -> Glyph {
        if self.status.waiting.is_some() {
            return Glyph::Needs;
        }
        match self.status.state {
            JobState::Queued | JobState::Pending => Glyph::Pending,
            JobState::Running => Glyph::Working,
            JobState::WaitingInput => Glyph::Needs,
            JobState::Completed => Glyph::Done,
            JobState::Failed => Glyph::Failed,
            JobState::Cancelled => Glyph::Cancelled,
            JobState::Interrupted => Glyph::Paused,
        }
    }

    pub fn tone(&self) -> Tone {
        match self.status.state {
            _ if self.status.waiting.is_some() => Tone::Warn,
            JobState::Running => Tone::Accent,
            JobState::Failed => Tone::Bad,
            _ => Tone::Muted,
        }
    }
}

#[component]
pub fn ToolCalls(
    rows: Memo<Vec<Arc<ToolRow>>>,
    #[prop(into)] open: Signal<Vec<RowKey>>,
    #[prop(into)] on_toggle: Callback<(RowKey, bool)>,
    /// The details of an open row, as the row now stands.
    #[prop(into)]
    panel: Callback<Memo<Option<ToolRow>>, AnyView>,
    /// What shows under the row of the job a script runs.
    #[prop(into)]
    under: Callback<JobId, Memo<Vec<Under>>>,
    pages: CallPages,
) -> impl IntoView {
    let keys = Memo::new(move |_| {
        rows.with(|rows| rows.iter().map(|row| row.key.clone()).collect::<Vec<_>>())
    });
    let drawn = Drawn {
        open,
        on_toggle,
        panel,
        under,
        pages,
    };
    view! {
        <div class="tool-calls">
            <ForEnumerate each=move || keys.get() key=Clone::clone let(index, key)>
                {
                    let row = Memo::new(move |_| {
                        let at = index.get();
                        rows.with(|rows| rows.get(at).filter(|row| row.key == key).cloned())
                    });
                    tool_row(row, drawn, None)
                }
            </ForEnumerate>
        </div>
    }
}

#[derive(Clone, Copy)]
struct Drawn {
    open: Signal<Vec<RowKey>>,
    on_toggle: Callback<(RowKey, bool)>,
    panel: Callback<Memo<Option<ToolRow>>, AnyView>,
    under: Callback<JobId, Memo<Vec<Under>>>,
    pages: CallPages,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum UnderKey {
    Row(RowKey),
    More(Option<JobId>),
}

/// One index for the whole tree. A change to a call updates only its row, and a new page
/// only the order under its parent. Each script's last key asks for its next page.
#[derive(Clone, Copy)]
struct Calls {
    held: StoredValue<HashMap<RowKey, ArcRwSignal<Arc<ToolRow>>>>,
    keys: Memo<HashMap<JobId, Vec<UnderKey>>>,
}

impl Calls {
    fn new(under: Memo<Vec<Under>>) -> Self {
        let held = StoredValue::new(HashMap::<RowKey, ArcRwSignal<Arc<ToolRow>>>::new());
        let keys = Memo::new(move |_| {
            let mut keys = HashMap::<JobId, Vec<UnderKey>>::new();
            under.with(|under| {
                let mut held = held.write_value();
                for item in under {
                    let (parent, key) = match item {
                        Under::Row(parent, row) => {
                            match held.get(&row.key) {
                                Some(cell) if Arc::ptr_eq(&cell.get_untracked(), row) => {}
                                Some(cell) => cell.set(row.clone()),
                                None => drop(
                                    held.insert(row.key.clone(), ArcRwSignal::new(row.clone())),
                                ),
                            }
                            (*parent, UnderKey::Row(row.key.clone()))
                        }
                        Under::More(parent, after) => (*parent, UnderKey::More(*after)),
                    };
                    keys.entry(parent).or_default().push(key);
                }
            });
            keys
        });
        Self { held, keys }
    }

    fn children(self, parent: JobId) -> Memo<Vec<UnderKey>> {
        Memo::new(move |_| {
            self.keys
                .with(|keys| keys.get(&parent).cloned().unwrap_or_default())
        })
    }

    fn child(self, key: UnderKey, parent: JobId, drawn: Drawn) -> AnyView {
        match key {
            UnderKey::Row(key) => {
                let cell = self.held.with_value(|held| held.get(&key).cloned());
                let row = Memo::new(move |_| cell.as_ref().map(Get::get));
                tool_row(row, drawn, Some(self))
            }
            UnderKey::More(after) => {
                view! { <MoreCalls page=(parent, after) pages=drawn.pages/> }.into_any()
            }
        }
    }
}

/// Where a script's calls are left to read, which asks for them as it comes near the view.
/// Drawn anew after each page, so a page that leaves it in view asks for the next.
#[component]
pub fn MoreCalls(page: (JobId, Option<JobId>), pages: CallPages) -> impl IntoView {
    let failed = Memo::new(move |_| pages.failed.run(page));
    view! {
        <ScrollMore label=format!("Retry loading calls from job {}", page.0)
            failed=Signal::derive(move || {
                // Observing again cancels outstanding reads without moving the marker.
                pages.observed.track();
                failed.get()
            })
            on_more=move |()| pages.read.run(page)/>
    }
}

fn summary(row: &ToolRow) -> Vec<Span> {
    let summary = &row.line.summary;
    let mut spans = vec![Span::new(row.tool()).tone(Tone::Info)];
    if let Some(target) = &summary.target {
        spans.push(Span::new(format!(" @{target}")).tone(Tone::Accent));
    }
    let (directory, subject) = summary.subject.first_line();
    if summary.subject != Subject::Script && !(directory.is_empty() && subject.is_empty()) {
        spans.push(Span::new(" "));
        if !directory.is_empty() {
            spans.push(Span::new(directory).mono().tone(Tone::Muted));
        }
        spans.push(Span::new(subject).mono());
    }
    spans
}

fn call_count(keys: &[UnderKey]) -> String {
    match keys.last() {
        Some(UnderKey::More(None)) => "Calls".to_owned(),
        Some(UnderKey::More(Some(_))) => format!("{}+ calls", keys.len() - 1),
        _ => counted(keys.len() as u64, "call", "calls"),
    }
}

fn tool_row(row: Memo<Option<Arc<ToolRow>>>, drawn: Drawn, calls: Option<Calls>) -> AnyView {
    let Some((key, depth, script)) = row.with_untracked(|row| {
        let row = row.as_ref()?;
        Some((
            row.key.clone(),
            row.depth,
            row.line.summary.subject == Subject::Script,
        ))
    }) else {
        return ().into_any();
    };
    let id = format!("tool-row-{}", super::slug(&format!("{key:?}")));
    let summary =
        Signal::derive(move || row.with(|row| row.as_deref().map(summary).unwrap_or_default()));
    let glyph = Memo::new(move |_| row.with(|row| Some(row.as_ref()?.line.glyph())));
    let children = match key {
        RowKey::Job(parent) if script && Nested::at(depth).children => {
            let calls = calls.unwrap_or_else(|| Calls::new(drawn.under.run(parent)));
            Some((parent, calls, calls.children(parent)))
        }
        _ => None,
    };
    // Only this row's choice should remount its details and restart its subscription.
    let held = key.clone();
    let open = Memo::new(move |_| drawn.open.with(|open| open.contains(&held)));
    let toggle = move |show| drawn.on_toggle.run((key.clone(), show));
    let meta = Memo::new(move |_| {
        row.with(|row| {
            let Some(row) = row else { return Vec::new() };
            let mut spans = Vec::new();
            if let Some(note) = row.note() {
                spans.push(Span::new(note).tone(row.line.tone()));
            } else if let Some((_, _, keys)) = children {
                spans.push(Span::new(keys.with(|keys| call_count(keys))).tone(Tone::Muted));
            }
            if let Some(time) = Time::of_run(row.line.timing) {
                spans.push(Span::time(time).tone(row.line.tone()));
            }
            spans
        })
    });
    let children = children.map(|(parent, calls, keys)| {
        let indent = Nested::at(depth + 1).indent > Nested::at(depth).indent;
        view! {
            <div class="tool-calls-children" class:tool-calls-indent=indent>
                <For each=move || keys.get() key=Clone::clone let:key>
                    {calls.child(key, parent, drawn)}
                </For>
            </div>
        }
    });
    view! {
        <div>
            <Disclosure open=open summary=summary meta=meta glyph=glyph controls=id.clone() style=DisclosureStyle::Compact on_toggle=toggle/>
            {move || open.get().then(|| {
                let details = Memo::new(move |_| row.with(|row| row.as_deref().cloned()));
                view! { <div id=id.clone() class="tool-calls-body">{drawn.panel.run(details)}</div> }
            })}
            {children}
        </div>
    }.into_any()
}
