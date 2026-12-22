//! The watched agent's jobs: running families from the observation or a paged list of
//! roots, both showing each script's calls below it in job id order. Opening a row follows
//! that job's output and leaves its calls in place.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use leptos::prelude::*;
use skyhook_base::job::JobId;
use skyhook_display::identity::AgentId;
use skyhook_display::job::{JobEnvelope, JobState};
use skyhook_display::session::SessionEvent;
use skyhook_display::{Direction, JobHeading};

use crate::components::{
    CallPages, Cell, Column, Content, DataTable, Detail, Frame, MoreCalls, Row, Segment, Segmented,
    Sorted, Span, Tone, Width, by_key,
};
use crate::conversation::Time;
use crate::conversation::tools::{JobLine, ToolRow};
use crate::workbench::jobs::{Families, Line, Running, listed};

use super::output::ToolDetails;
use super::paged::Paged;
use super::{Live, Shown};

/// What the Jobs table and the inspector show from the same observation, without paging.
#[derive(Clone, Copy)]
pub struct Active {
    pub(super) families: Memo<Running>,
    pub running: Memo<Vec<JobEnvelope>>,
    pub approving: Memo<HashSet<JobId>>,
}

impl Active {
    pub fn new(live: Live, watched: Memo<Option<AgentId>>) -> Self {
        let families = Memo::new(move |_| {
            let Some(agent) = watched.get() else {
                return Running::default();
            };
            live.observed.track();
            live.events.track();
            live.snapshot.with_untracked(|snapshot| {
                snapshot
                    .as_ref()
                    .map(|live| Running::new(live, &agent))
                    .unwrap_or_default()
            })
        });
        // The inspector lists only the roots that are themselves running.
        let running = Memo::new(move |_| {
            families.with(|held| {
                held.roots
                    .iter()
                    .filter(|job| job.running())
                    .cloned()
                    .collect()
            })
        });
        // The jobs the session asks whoever attends it to approve, which their rows say.
        let approving = Memo::new(move |_| {
            live.observed.track();
            live.events.track();
            live.snapshot.with_untracked(|snapshot| {
                snapshot
                    .iter()
                    .flat_map(|snapshot| snapshot.views.approval_jobs())
                    .collect::<HashSet<_>>()
            })
        });
        Self {
            families,
            running,
            approving,
        }
    }
}

/// Which jobs the table holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Filter {
    Running,
    All,
}

/// Which jobs the table holds and how they are sorted, kept for the session's visit.
#[derive(Clone, Copy)]
pub struct Choice {
    filter: RwSignal<Filter>,
    sort: RwSignal<Sorted<JobHeading>>,
}

impl Choice {
    pub fn new() -> Self {
        Self {
            filter: RwSignal::new(Filter::All),
            sort: RwSignal::new(Sorted {
                column: JobHeading::Number,
                direction: Direction::Descending,
            }),
        }
    }
}

#[component]
pub fn JobsView() -> impl IntoView {
    let shown = expect_context::<Shown>();
    let live = shown.live;
    let choice = shown.bench.jobs;
    let families = shown.active_jobs.families;
    // The timer text keeps ticking; the order changes only with the data or sort.
    let instant = Memo::new(move |_| {
        choice.sort.track();
        families.track();
        live.observed.track();
        shown.watched.track();
        js_sys::Date::now() as i64
    });
    let (paged, list) = Paged::<JobEnvelope>::agent(shown, super::AgentTab::Jobs, move || {
        (choice.filter.get() == Filter::All).then(|| {
            let sort = choice.sort.get();
            Sorted {
                column: sort.column.at(instant.get_untracked()),
                direction: sort.direction,
            }
        })
    });
    Effect::new(move |_| {
        if choice.sort.get().column == JobHeading::Took
            && choice.filter.get() == Filter::All
            && paged.between_pages()
        {
            let now = instant.get();
            paged.held.maybe_update(|held| {
                held.as_mut()
                    .is_some_and(|list| list.elapsed(now, &families.read()))
            });
        }
    });
    paged.follow(move |agent, snapshot, record| {
        let take = |job: &JobEnvelope| {
            if listed(job, agent) {
                paged.moved(job.clone());
            }
        };
        match record.map(|(record, _)| &record.event) {
            Some(
                SessionEvent::JobCreated { job, .. }
                | SessionEvent::JobStateChanged { job, .. }
                | SessionEvent::JobFinished { job, .. }
                | SessionEvent::JobCancelRequested { job },
            ) => {
                if let Some(job) = snapshot.jobs.get(job) {
                    take(job);
                }
            }
            None => snapshot.jobs.values().for_each(take),
            _ => {}
        }
    });
    let approving = shown.active_jobs.approving;
    // Live state first, then a paged root or a call held by the shared window.
    let row_of = move |id: JobId| {
        let job = Memo::new(move |_| {
            live.observed.track();
            live.events.track();
            let snapshot = live.snapshot.read_untracked();
            let snapshot = snapshot.as_ref()?;
            snapshot
                .jobs
                .get(&id)
                .cloned()
                .or_else(|| paged.held.with(|held| held.as_ref()?.get(id).cloned()))
                .or_else(|| {
                    live.windows
                        .with(|windows| windows.current()?.job(snapshot, id).cloned())
                })
        });
        Memo::new(move |_| {
            job.with(|job| {
                job.as_ref()
                    .map(|job| ToolRow::job(job, 0, approving.with(|ids| ids.contains(&job.id))))
            })
        })
    };
    // Each open row's detail is one drawing for as long as the row stays open.
    let open = RwSignal::new(HashMap::<JobId, Detail>::new());
    let toggle = move |id: JobId, to: bool| {
        open.update(|open| {
            if !to {
                open.remove(&id);
                return;
            }
            open.entry(id).or_insert_with(|| {
                Detail::View(Arc::new(ViewFn::from(move || {
                    view! { <ToolDetails row=row_of(id)/> }
                })))
            });
        })
    };
    let filter = choice.filter;
    let lines = Memo::new(move |_| {
        live.events.track();
        live.observed.track();
        let snapshot = live.snapshot.read_untracked();
        let (Some(snapshot), Some(agent)) = (snapshot.as_ref(), list.agent.get()) else {
            return Vec::new();
        };
        match filter.get() {
            Filter::Running => {
                let active = families.read();
                let sort = choice.sort.get();
                let roots = active.sorted(sort.column.at(instant.get()), sort.direction);
                Families::Running(&active).rows(snapshot, roots)
            }
            Filter::All => {
                let held = paged.held.read();
                let windows = live.windows.read();
                let (Some(held), Some(window)) = (held.as_ref(), windows.current()) else {
                    return Vec::new();
                };
                let roots = held.rows().filter(|job| job.agent == agent);
                Families::All(window).rows(snapshot, roots)
            }
        }
    });
    // A root page can name more scripts than it brings child pages for. Ask for
    // their first pages together; a continuation belongs to its own script alone.
    let unread = Memo::new(move |_| {
        lines.with(|lines| {
            lines
                .iter()
                .filter_map(|line| match line {
                    Line::More {
                        parent,
                        after: None,
                        ..
                    } => Some(*parent),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
    });
    Effect::new(move |_| {
        let unread = unread.get();
        if !unread.is_empty() {
            live.more_calls(unread.into_iter().map(|parent| (parent, None)));
        }
    });
    let items = move || {
        let open = open.read();
        let approving = approving.read();
        lines.with(|lines| {
            lines
                .iter()
                .map(|line| {
                    let (detail, asked) = match line {
                        Line::Job { job, .. } => {
                            (open.get(&job.id).cloned(), approving.contains(&job.id))
                        }
                        Line::More { .. } => (None, false),
                    };
                    (line.clone(), detail, asked)
                })
                .collect::<Vec<_>>()
        })
    };
    let pages = live.call_pages();
    let rows = by_key(
        items,
        |(line, ..)| match line {
            Line::Job { job, .. } => job.id.to_string(),
            Line::More { parent, .. } => format!("more-{parent}"),
        },
        move |(line, detail, asked)| match line {
            Line::Job { job, indent } => job_row(job, *indent, *asked, detail.clone(), toggle),
            Line::More {
                parent,
                indent,
                after,
            } => more_row((*parent, *after), *indent, pages),
        },
    );
    let counts = Memo::new(move |_| {
        let agent = shown.watched.get()?;
        let total = live.snapshot.with(|snapshot| {
            Some(
                snapshot
                    .as_ref()?
                    .views
                    .jobs
                    .get(&agent)
                    .map_or(0, |tally| tally.roots),
            )
        })?;
        let running = families.with(|held| held.roots.len());
        Some((running as u64, total))
    });
    let filters = Signal::derive(move || {
        let (running, total) = counts.get().unwrap_or_default();
        vec![
            Segment {
                count: Some(running),
                ..Segment::new(Filter::Running, "Running")
            },
            Segment {
                count: Some(total),
                ..Segment::new(Filter::All, "All")
            },
        ]
    });
    // Leave the deepest tool name the same room as an unindented one.
    let tool_width = Memo::new(move |_| {
        let widest = lines.with(|lines| {
            lines
                .iter()
                .filter_map(|line| match line {
                    Line::Job { indent, .. } => Some(inset(*indent)),
                    Line::More { .. } => None,
                })
                .max()
        });
        56 + widest.unwrap_or(0)
    });
    // Waiting says what the job needs. Reserve room for those longer labels only
    // while the table shows one, and keep the same tracks across all rows.
    let state_width = Memo::new(move |_| {
        let approving = approving.read();
        let waiting = lines.with(|lines| {
            lines.iter().any(|line| match line {
                Line::Job { job, .. } => job.status(approving.contains(&job.id)).waiting.is_some(),
                Line::More { .. } => false,
            })
        });
        if waiting { 148 } else { 78 }
    });
    let columns = vec![
        Column::new("No.", Width::Px(44)).sorts(JobHeading::Number),
        Column::new("Tool", Width::Live(tool_width)).sorts(JobHeading::Tool),
        Column::new("Time", Width::Px(78)).sorts(JobHeading::Took),
        Column::new("State", Width::Live(state_width)).sorts(JobHeading::State),
        Column::new("Job", Width::Fr(1.0)),
    ];
    view! {
        <div class="session-list" node_ref=list.node on:scroll=move |_| list.scrolled()>
            <div class="session-list-filters">
                <Segmented
                    options=filters
                    value=filter
                    on_change=move |value| filter.set(value)
                />
            </div>
            <div class="session-list-table">
                <DataTable
                    columns=columns
                    rows=rows
                    key="jobs"
                    on:scroll=move |_| list.scrolled()
                    frame=Frame::List
                    head=true
                    dense=true
                    gap=6
                    sourced=true
                    footer=move || paged.footer()
                    sort=choice.sort
                    on_sort=move |sorted| choice.sort.set(sorted)
                />
            </div>
        </div>
    }
}

fn inset(indent: usize) -> u32 {
    indent as u32 * 16
}

fn more_row(page: (JobId, Option<JobId>), indent: usize, pages: CallPages) -> Row {
    let more = Cell {
        indent: inset(indent),
        span: 5,
        ..Cell::of(Content::view(move || view! { <MoreCalls page pages/> }))
    };
    Row::new(format!("more-{}", page.0), vec![more])
}

/// The summary follows the aligned facts so it can use all the remaining space.
fn job_row(
    job: &JobEnvelope,
    indent: usize,
    asked: bool,
    detail: Option<Detail>,
    toggle: impl Fn(JobId, bool) + Send + Sync + 'static,
) -> Row {
    let row = JobLine::new(job, asked);
    let said = row.status.label();
    let id = job.id;
    let number = id.get();
    let tone = row.tone();
    let mut what = Vec::new();
    if let Some(target) = &row.summary.target {
        what.push(Span::new(format!("@{target} ")).mono().tone(Tone::Accent));
    }
    let faded = matches!(
        row.status.state,
        JobState::Cancelled | JobState::Interrupted
    );
    what.push(Span::new(row.summary.subject.text()).mono().tone(if faded {
        Tone::Second
    } else {
        Tone::Current
    }));
    let mut what = Cell::text(what);
    if job.spec.background {
        what = what.tag("Background", crate::components::TagTone::Neutral);
    }
    let took_tone = match row.timing {
        skyhook_display::job::RunTiming::Since(_) => Tone::Accent,
        _ => Tone::Muted,
    };
    let took =
        Cell::text(Time::of_run(row.timing).map(|time| Span::time(time).mono().tone(took_tone)));
    let mut number_cell = Cell::text([Span::new(number.to_string()).mono().tone(Tone::Muted)]);
    if let Content::Text { glyph, .. } = &mut number_cell.content {
        *glyph = Some(row.glyph());
    }
    let cells = vec![
        number_cell,
        Cell {
            indent: inset(indent),
            ..Cell::text([Span::new(&job.spec.tool).mono().strong().tone(Tone::Info)])
        },
        took,
        Cell::text([Span::new(said).mono().tone(tone)]),
        what,
    ];
    Row {
        open: detail.is_some(),
        detail: detail.into_iter().collect(),
        opens: true,
        on_toggle: Some(Callback::new(move |to| toggle(id, to))),
        ..Row::new(number.to_string(), cells)
    }
}
