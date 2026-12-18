//! The jobs of the agent watched that nest under no parent: those running now, as the
//! session holds them, or all of them, a table its source pages in the order its reader
//! sorts it by, each row kept as the session moves its job, a new one leading where the
//! table reads newest first. A row opens onto where its job ran and its output, followed
//! while the row is open; a job still going is cancelled once its reader confirms it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use leptos::prelude::*;
use skyhook_base::job::JobId;
use skyhook_display::identity::AgentId;
use skyhook_display::interaction::Asked;
use skyhook_display::job::{JobEnvelope, RunTiming};
use skyhook_display::remote::Viewer;
use skyhook_display::session::{SessionEvent, SortedPage, SortedStart};
use skyhook_display::words::Precision;
use skyhook_display::{JobAt, JobColumn, JobRows, Refusal};

use crate::components::{
    Action, Button, Cell, Column, Confirm, Content, DataTable, Detail, Frame, KeyValue, Pair, Row,
    Segment, Segmented, Size, Sorted, Span, Tone, Variant, Width, by_key,
};
use crate::conversation::tools::{RowState, ToolRow};
use crate::page::Tasks;
use crate::table::{Direction, SortKey};
use crate::workbench::jobs::{listed, running, said};

use super::output::ToolDetails;
use super::paged::{Batch, Paged, Source};
use super::{Live, Shown};

/// What the Jobs table and the inspector show from the same observation, without paging.
#[derive(Clone, Copy)]
pub struct Active {
    pub running: Memo<Vec<JobEnvelope>>,
    pub approving: Memo<HashSet<JobId>>,
}

impl Active {
    pub fn new(live: Live, watched: Memo<Option<AgentId>>) -> Self {
        let running = Memo::new(move |_| {
            let Some(agent) = watched.get() else {
                return Vec::new();
            };
            live.observed.track();
            live.events.track();
            live.snapshot.with_untracked(|snapshot| {
                snapshot
                    .iter()
                    .flat_map(|snapshot| snapshot.jobs.values())
                    .filter(|job| listed(job, &agent) && running(job))
                    .cloned()
                    .collect()
            })
        });
        // The jobs the session asks whoever attends it to approve, which their rows say.
        let approving = Memo::new(move |_| {
            live.observed.track();
            live.events.track();
            live.snapshot.with_untracked(|snapshot| {
                (snapshot
                    .iter()
                    .flat_map(|snapshot| snapshot.views.prompts.values()))
                .filter_map(|asked| match &**asked {
                    Asked::Approval(request) => Some(request.job),
                    Asked::Questions { .. } => None,
                })
                .collect::<HashSet<_>>()
            })
        });
        Self { running, approving }
    }
}

/// Which jobs the table holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Filter {
    Running,
    All,
}

/// Which jobs the table holds and how they are sorted, kept for the session's visit.
#[derive(Clone, Copy)]
pub struct Choice {
    filter: RwSignal<Filter>,
    sort: RwSignal<Sorted>,
    /// A job to show open among all of them, once its row is read.
    shown: RwSignal<Option<JobId>>,
}

impl Choice {
    pub fn new() -> Self {
        Self {
            filter: RwSignal::new(Filter::All),
            sort: RwSignal::new(Sorted {
                column: JobColumn::Number.to_string(),
                direction: Direction::Descending,
            }),
            shown: RwSignal::new(None),
        }
    }

    /// Show `job` open among all of them.
    pub fn reveal(&self, job: JobId) {
        self.filter.set(Filter::All);
        self.shown.set(Some(job));
    }
}

/// An agent's list of jobs in an order.
#[derive(Clone, PartialEq)]
struct Jobs {
    agent: AgentId,
    column: JobColumn,
    direction: Direction,
}

impl Source for Jobs {
    type Row = JobEnvelope;

    fn newest_first(&self) -> bool {
        self.column == JobColumn::Number && self.direction == Direction::Descending
    }

    fn frontier(&self, live: &super::Live) -> Option<JobId> {
        live.snapshot.with_untracked(|snapshot| {
            snapshot
                .as_ref()?
                .jobs
                .values()
                .rfind(|job| listed(job, &self.agent))
                .map(|job| job.id)
        })
    }

    fn read(
        &self,
        viewer: Viewer,
        after: Option<JobAt>,
        count: usize,
    ) -> impl Future<Output = Result<Batch<JobEnvelope>, Refusal>> + 'static {
        let start = after.map_or(SortedStart::First(self.column), SortedStart::After);
        let rows = JobRows {
            agent: self.agent.clone(),
            sorted: SortedPage {
                start,
                direction: self.direction,
            },
            count,
        };
        async move { viewer.call(rows).await }
    }
}

#[component]
pub fn JobsView() -> impl IntoView {
    let shown = expect_context::<Shown>();
    let live = shown.live;
    let choice = shown.bench.jobs;
    let (paged, list) = Paged::agent(shown, super::AgentTab::Jobs, move |agent| {
        if choice.filter.get() != Filter::All {
            return None;
        }
        let sort = choice.sort.get();
        Some(Jobs {
            agent,
            column: sort.column.parse().ok()?,
            direction: sort.direction,
        })
    });
    paged.follow(move |source, snapshot, record| {
        let take = |job: &JobEnvelope| {
            if listed(job, &source.agent) {
                paged.moved(job.clone());
            }
        };
        match record.map(|record| &record.event) {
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
    let running_jobs = shown.active_jobs.running;
    let tasks = Tasks::here();
    let cancelling = RwSignal::new(None::<JobId>);
    let refused = RwSignal::new(None::<String>);
    // A job as the session holds it, else as its list read it.
    let job_of = move |id: JobId| {
        Signal::derive(move || {
            let held = live
                .snapshot
                .with(|snapshot| snapshot.as_ref()?.jobs.get(&id).cloned());
            held.or_else(|| paged.held.with(|held| held.as_ref()?.get(id).cloned()))
        })
    };
    // Each open row's detail is one drawing for as long as the row stays open.
    let open = RwSignal::new(HashMap::<JobId, Detail>::new());
    // Job ids are session-wide. Only a drawn row runs the view and follows output.
    Effect::watch(
        move || shown.watched.get(),
        move |_, _, _| {
            choice.shown.set(None);
            cancelling.set(None);
        },
        false,
    );
    let toggle = move |id: JobId, to: bool| {
        open.update(|open| {
            if !to {
                open.remove(&id);
                return;
            }
            open.entry(id).or_insert_with(|| {
                Detail::View(Arc::new(ViewFn::from(move || {
                    view! { <JobDetail job=job_of(id) on_cancel=Callback::new(move |()| {
                        refused.set(None);
                        cancelling.set(Some(id));
                    })/> }
                })))
            });
        })
    };
    // A job asked to be shown opens once its row is read, the pages after the first read
    // until one holds it.
    Effect::new(move |_| {
        let Some(job) = choice.shown.get() else {
            return;
        };
        let read = paged.held.with(|held| {
            let held = held.as_ref()?;
            Some((held.get(job).is_some(), held.next.is_some()))
        });
        match read {
            Some((true, _)) => {
                toggle(job, true);
                choice.shown.set(None);
                crate::components::reveal_row("jobs", job.get().to_string());
            }
            Some((false, true)) => paged.more(),
            Some((false, false)) => choice.shown.set(None),
            None => {}
        }
    });
    let filter = choice.filter;
    let approving = shown.active_jobs.approving;
    let items = move || {
        let open = open.read();
        let approving = approving.get();
        let jobs = match filter.get() {
            Filter::Running if list.agent.with(Option::is_some) => running_jobs.get(),
            Filter::Running => Vec::new(),
            Filter::All => paged
                .held
                .with(|held| held.iter().flat_map(|held| held.rows()).cloned().collect()),
        };
        (jobs.into_iter())
            .map(|job| {
                let opened = open.get(&job.id).cloned();
                let asked = approving.contains(&job.id);
                (job, opened, asked)
            })
            .collect::<Vec<_>>()
    };
    let rows = by_key(
        items,
        |(job, ..)| job.id.to_string(),
        move |(job, detail, asked)| job_row(job, *asked, detail.clone(), toggle, shown),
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
        let running = running_jobs.with(Vec::len);
        Some((running as u64, total))
    });
    let filters = Signal::derive(move || {
        let (running, total) = counts.get().unwrap_or_default();
        vec![
            Segment {
                count: Some(running),
                ..Segment::new("running", "Running")
            },
            Segment {
                count: Some(total),
                ..Segment::new("all", "All")
            },
        ]
    });
    let columns = vec![
        Column::new(JobColumn::Number.as_str(), "No.", Width::Px(52)).sorts(),
        Column::new(JobColumn::Tool.as_str(), "Tool", Width::Px(64)).sorts(),
        Column::new("job", "Job", Width::Fr(1.0)),
        Column {
            right: true,
            ..Column::new(JobColumn::State.as_str(), "State", Width::Px(132)).sorts()
        },
        Column {
            right: true,
            ..Column::new(JobColumn::Took.as_str(), "Time", Width::Px(60)).sorts()
        },
    ];
    let cancel = move |()| {
        if let Some(job) = cancelling.get_untracked() {
            let done = move || cancelling.set(None);
            shown.cancels.cancel(live, tasks, job, refused, done);
        }
    };
    // Asked only while the job can still be cancelled: one that ends closes it.
    let asked = Memo::new(move |_| {
        let job = cancelling.get()?;
        let envelope = job_of(job).get().filter(|job| !job.state.is_terminal())?;
        let row = ToolRow::job(&envelope, 0, std::iter::empty());
        Some((job, format!("{} {}", row.tool, row.text)))
    });
    view! {
        <div class="session-list" node_ref=list.node on:scroll=move |_| list.scrolled()>
            <div class="session-list-filters">
                <Segmented
                    options=filters
                    value=Signal::derive(move || match filter.get() {
                        Filter::Running => "running".to_owned(),
                        Filter::All => "all".to_owned(),
                    })
                    on_change=move |value: String| filter.set(if value == "running" { Filter::Running } else { Filter::All })
                />
            </div>
            <div class="session-list-table">
                {move || {
                    let sourced = filter.get() == Filter::All;
                    view! {
                        <DataTable
                            columns=columns.clone()
                            rows=rows
                            key="jobs"
                            on:scroll=move |_| list.scrolled()
                            frame=Frame::List
                            dense=true
                            sourced=sourced
                            sort=Signal::derive(move || Some(choice.sort.get()))
                            on_sort=move |sorted: Sorted| choice.sort.set(sorted)
                        />
                    }
                }}
                {paged.footer("session-list-more", move |_| counts.get().map_or(0, |(_, total)| total))}
            </div>
            {move || asked.get().map(|(job, what)| view! {
                <Confirm
                    title=format!("Cancel job {job}?")
                    text=what
                    confirm="Cancel job"
                    id="job-cancel"
                    refused=refused
                    on_confirm=cancel
                    on_cancel=move |()| cancelling.set(None)
                />
            })}
        </div>
    }
}

/// Approval changes redraw the affected rows, not every update to the snapshot.
pub(super) fn tool_row(live: Live, job: &JobEnvelope, asked: bool) -> ToolRow {
    if !asked {
        return ToolRow::job(job, 0, std::iter::empty());
    }
    live.snapshot.with_untracked(|snapshot| {
        let prompts = snapshot
            .iter()
            .flat_map(|snapshot| snapshot.views.prompts.values());
        ToolRow::job(job, 0, prompts.map(|asked| &**asked))
    })
}

/// A job's row: its number under its state's mark, its tool, what it ran and where, a
/// mark of a job launched in the background, what its state says and how long it took.
fn job_row(
    job: &JobEnvelope,
    asked: bool,
    detail: Option<Detail>,
    toggle: impl Fn(JobId, bool) + Send + Sync + 'static,
    shown: Shown,
) -> Row {
    let row = tool_row(shown.live, job, asked);
    let id = job.id;
    let number = id.get();
    let tone = row.state.tone();
    let mut what = Vec::new();
    if let Some(target) = &row.target {
        what.push(Span::new(format!("@{target} ")).mono().tone(Tone::Accent));
    }
    let faded = row.state == RowState::Stopped;
    what.push(Span::new(row.text.clone()).mono().tone(if faded {
        Tone::Second
    } else {
        Tone::Current
    }));
    let mut what = Cell::text(what);
    if job.spec.background {
        what = what.tag("Background", crate::components::TagTone::Neutral);
    }
    let said = said(job, &row);
    let state_key = SortKey::Text(job.state.word().to_owned());
    let took_tone = match row.ran {
        crate::conversation::tools::Ran::Since(_) => Tone::Accent,
        _ => Tone::Muted,
    };
    let took = Cell::text(
        row.ran
            .time()
            .map(|time| Span::time(time).mono().tone(took_tone)),
    );
    let took_key = match job.timing {
        RunTiming::Took { since, until } => Some(SortKey::Number((until - since) as f64)),
        _ => None,
    };
    let mut number_cell = Cell::text([Span::new(number.to_string()).mono().tone(Tone::Muted)])
        .sorted(SortKey::Number(number as f64));
    if let Content::Text { glyph, .. } = &mut number_cell.content {
        *glyph = Some(row.state.glyph());
    }
    let mut took = took;
    took.sort = took_key;
    let cells = vec![
        number_cell,
        Cell::text([Span::new(row.tool.clone()).mono().strong().tone(Tone::Info)])
            .sorted(SortKey::Text(row.tool.clone())),
        what,
        Cell::text([Span::new(said).mono().tone(tone)]).sorted(state_key),
        took,
    ];
    Row {
        open: detail.is_some(),
        detail: detail.into_iter().collect(),
        opens: true,
        on_toggle: Some(Callback::new(move |to| toggle(id, to))),
        ..Row::new(number.to_string(), cells)
    }
}

/// What an open job's row shows: where it ran, following its output and cancelling it while
/// it goes, and its output.
#[component]
fn JobDetail(job: Signal<Option<JobEnvelope>>, on_cancel: Callback<()>) -> impl IntoView {
    let held = expect_context::<crate::pages::shell::Held>();
    let machine = Memo::new(move |_| {
        held.shown(|row| match &row.site {
            skyhook_display::Site::Machine { name, .. } => name.clone(),
            skyhook_display::Site::Client { name, .. } => Some(name.clone()),
            _ => None,
        })
        .flatten()
    });
    let envelope = Memo::new(move |_| job.get());
    let row = Memo::new(move |_| {
        envelope.with(|job| {
            job.as_ref()
                .map(|job| ToolRow::job(job, 0, std::iter::empty()))
        })
    });
    let follow = RwSignal::new(true);
    // An ended job has nothing more to follow: its output is read whole once.
    let ended = Memo::new(move |_| {
        envelope.with(|job| job.as_ref().is_some_and(|job| job.state.is_terminal()))
    });
    let followed = Signal::derive(move || follow.get() || ended.get());
    let going = Memo::new(move |_| {
        envelope.with(|job| job.as_ref().is_some_and(|job| !job.state.is_terminal()))
    });
    let facts = Memo::new(move |_| {
        let row = row.get()?;
        let started = match row.ran {
            crate::conversation::tools::Ran::Since(since)
            | crate::conversation::tools::Ran::Took { since, .. } => Some(since),
            crate::conversation::tools::Ran::Unstarted => None,
        };
        let mut facts = Vec::new();
        if let Some(since) = started {
            facts.push(Pair::new(
                "Started",
                [Span::new(crate::page::local_time(
                    since,
                    Precision::Seconds,
                ))],
            ));
        }
        if let Some((workspace, target)) = row.place {
            let host = target.or_else(|| machine.get());
            // A fetch reaches out from where it ran, rather than working in a directory there.
            match (skyhook_display::tool::hints::reaches(&row.tool), host) {
                (true, Some(host)) => facts.push(Pair::new("From", [Span::new(host)])),
                (true, None) => {}
                (false, host) => {
                    let mut on = Vec::new();
                    if let Some(host) = host {
                        on.push(Span::new(host));
                        on.push(Span::new(" in ").tone(Tone::Muted));
                    }
                    on.push(Span::new(workspace).mono());
                    facts.push(Pair::new("On", on));
                }
            }
        }
        Some(facts)
    });
    view! {
        <div class="session-job">
            {move || facts.get().map(|facts| view! { <KeyValue rows=facts inline=true/> })}
            {move || going.get().then(|| view! {
                <span class="session-job-actions">
                    <Button
                        label="Follow"
                        variant=Variant::Neutral
                        size=Size::Row
                        pressed=Signal::derive(move || Some(follow.get()))
                        on_press=move |()| follow.update(|follow| *follow = !*follow)
                    />
                    {Action {
                        on_press: Some(on_cancel),
                        ..Action::new("Cancel job", Variant::Danger)
                    }
                    .button(Size::Row)}
                </span>
            })}
            <ToolDetails row=row followed=followed/>
        </div>
    }
}
