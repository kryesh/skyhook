//! The live agent tree and the detail of the agent watched. Folding a subtree never changes
//! which agent the rest of the session shows.

use std::collections::HashSet;

use leptos::prelude::*;
use skyhook_base::job::JobId;
use skyhook_display::identity::AgentId;
use skyhook_display::job::{AgentMessage, JobEnvelope, JobRole, JobState, RunTiming};
use skyhook_display::product::form::FieldKind;
use skyhook_display::provider::protocol::UsageTotals;
use skyhook_display::session::{
    AgentDisplayState, AgentOutline, ContextUsage, TodoStatus, WaitReason,
};
use skyhook_display::words::Precision;
use skyhook_display::{AgentGrants, Grants, Replies, Site, words};
use wasm_bindgen::JsCast as _;

use crate::components::{
    Button, Confirm, Disclosure, Elapsed, Glyph, Icon, IconName, KeyValue, Meter, Pair, Readout,
    SectionLabel, Size, Span, StateGlyph, Tag, TagTone, TodoList, Tone, Variant, scope_words,
};
use crate::conversation::Time;
use crate::conversation::asking::Grant;
use crate::conversation::standing::{Health, Server};
use crate::page::Tasks;
use crate::workbench::agents::{
    Availability, Branch, Direction, Fold, McpRow, Step, Told, cancel_words, children, mcp_servers,
    navigate, so_far, tree,
};
use crate::workbench::jobs::said;

use super::{Shown, composer, jobs};

/// What an agent's row shows, read from the session as it stands.
#[derive(Clone, Debug, PartialEq)]
struct Line {
    agent: AgentId,
    name: String,
    target: Option<String>,
    standing: AgentDisplayState,
    usage: UsageTotals,
    context: Option<String>,
    /// Time on this turn, the job running a child, or the root’s last finished turn.
    time: Option<Time>,
}

#[component]
pub fn AgentsView() -> impl IntoView {
    let shown = expect_context::<Shown>();
    let live = shown.live;
    let lines = Memo::new(move |_| {
        // Only observation events change the tree. Streamed text belongs to the transcript.
        live.events.track();
        live.observed.track();
        let held = live.snapshot.read_untracked();
        let Some(snapshot) = held.as_ref() else {
            return Vec::new();
        };
        let outlines = live.outlines.read();
        let owners = live.owners.read();
        let turns = live.turns.read();
        outlines
            .iter()
            .map(|(agent, outline)| {
                let owner = outline
                    .owner_job
                    .and_then(|job| outlines.owner(snapshot, &owners, &job));
                let standing = snapshot.agent_status(
                    agent,
                    owner.map(|job| job.state),
                    snapshot.views.prompts.values(),
                );
                let time = match snapshot.agent_timing(agent, owner, &turns) {
                    RunTiming::Unstarted => None,
                    RunTiming::Since(since) => Some(Time::Since(since)),
                    RunTiming::Took { since, until } => Some(Time::Took(until - since)),
                };
                Line {
                    agent: agent.clone(),
                    name: super::state::agent_name(agent, owner),
                    target: outline.location.target.name().map(ToString::to_string),
                    standing,
                    usage: snapshot.usage.get(agent).copied().unwrap_or_default(),
                    context: snapshot
                        .views
                        .context
                        .get(agent)
                        .and_then(|context| context.share()),
                    time,
                }
            })
            .collect::<Vec<_>>()
    });
    let standing = Memo::new(move |_| {
        let agent = shown.watched.get()?;
        lines.with(|lines| {
            let index = lines.binary_search_by(|line| line.agent.cmp(&agent)).ok()?;
            Some(lines[index].standing)
        })
    });
    let closed = RwSignal::new(HashSet::<AgentId>::new());
    let rows = Memo::new(move |_| {
        lines.with(|lines| {
            let agents = lines.iter().map(|line| (&line.agent, &line.standing));
            closed.with(|closed| tree(agents, closed))
        })
    });
    let active = Memo::new(move |_| {
        lines.with(|lines| {
            let active = lines
                .iter()
                .filter(|line| {
                    line.standing.running()
                        || matches!(line.standing, AgentDisplayState::Waiting(_))
                })
                .count();
            format!("{active}/{} active", lines.len())
        })
    });
    let detail = NodeRef::<leptos::html::Div>::new();
    Effect::new(move |_| {
        shown.watched.track();
        if let Some(node) = detail.get() {
            node.set_scroll_top(0);
        }
    });
    let totals = Memo::new(move |_| {
        lines.with(|lines| {
            (lines.len() > 1).then(|| {
                let mut all = UsageTotals::default();
                lines.iter().for_each(|line| all.merge(line.usage));
                format!(
                    "all agents: {} out · {}",
                    words::count(all.output_tokens),
                    words::input(&all),
                )
            })
        })
    });
    view! {
        <div class="session-agents">
            <div class="session-agents-totals">
                <span>{move || active.get()}</span>
                <span>{move || totals.get()}</span>
            </div>
            <div class="agent-tree-scroll">
                <SessionInfo/>
                <table role="treegrid" aria-labelledby="agent-column" class="agent-tree">
                    <thead>
                        <tr>
                            <th id="agent-column">"Agent"</th>
                            <th class="agent-state"><span class="state-heading">"State"</span></th>
                            <th class="agent-output">"Output"</th>
                            <th class="agent-input">"Input (uncached)"</th>
                            <th class="agent-context">"Context"</th>
                            <th class="agent-time">"Time"</th>
                        </tr>
                    </thead>
                    <tbody>
                        <ForEnumerate each=move || rows.with(|rows| rows.iter().map(|row| row.agent.clone()).collect::<Vec<_>>())
                            key=Clone::clone let(index, agent)>
                            {agent_row(agent, index, rows, lines, closed, shown)}
                        </ForEnumerate>
                    </tbody>
                </table>
            </div>
            <div class="agent-detail-scroll" node_ref=detail><AgentDetail standing closed/></div>
        </div>
    }
}

fn focus(agent: &AgentId) {
    let id = format!("agent-row-{}", agent.label());
    if let Some(row) = document().get_element_by_id(&id)
        && let Ok(row) = row.dyn_into::<web_sys::HtmlElement>()
    {
        let _ = row.focus();
    }
}

/// Keep the row itself, including its focus, as its cells change or siblings come and go.
fn agent_row(
    agent: AgentId,
    index: ReadSignal<usize>,
    rows: Memo<Vec<Branch>>,
    lines: Memo<Vec<Line>>,
    closed: RwSignal<HashSet<AgentId>>,
    shown: Shown,
) -> impl IntoView {
    let label = agent.label();
    let level = agent.depth() + 1;
    let agent = StoredValue::new(agent);
    let branch = Memo::new(move |_| {
        rows.with(|rows| {
            rows.get(index.get())
                .filter(|row| agent.with_value(|id| row.agent == *id))
                .cloned()
        })
    });
    let line = Memo::new(move |_| {
        let source = branch.with(|row| row.as_ref().map(|row| row.source))?;
        lines.with(|lines| lines.get(source).cloned())
    });
    let expanded = move || branch.with(|row| row.as_ref()?.fold.expanded());
    let selected = move || {
        shown
            .watched
            .with(|watched| agent.with_value(|id| watched.as_ref() == Some(id)))
    };
    // A folded branch stands in as the tab stop for a selection it hides.
    let tab_stop = move || {
        selected()
            || (expanded() == Some(false)
                && shown.watched.with(|watched| {
                    watched
                        .as_ref()
                        .is_some_and(|watched| agent.with_value(|id| watched.is_within(id)))
                }))
    };
    let toggle = move || {
        agent.with_value(|id| {
            focus(id);
            closed.update(|closed| {
                if !closed.remove(id) {
                    closed.insert(id.clone());
                }
            });
        });
    };
    let key = move |event: web_sys::KeyboardEvent| {
        if event.alt_key() || event.ctrl_key() || event.meta_key() || event.shift_key() {
            return;
        }
        let direction = match event.key().as_str() {
            "ArrowUp" => Direction::Up,
            "ArrowDown" => Direction::Down,
            "ArrowLeft" => Direction::Left,
            "ArrowRight" => Direction::Right,
            "Home" => Direction::Home,
            "End" => Direction::End,
            "Enter" => {
                event.prevent_default();
                shown.open_agent(agent.get_value());
                return;
            }
            _ => return,
        };
        event.prevent_default();
        match rows.with_untracked(|rows| navigate(rows, index.get_untracked(), direction)) {
            Some(Step::Watch(next)) => {
                focus(&next);
                shown.live.watch(next);
            }
            Some(Step::Toggle) => toggle(),
            None => {}
        }
    };
    let completed = move || {
        line.with(|line| {
            matches!(
                line.as_ref().map(|line| &line.standing),
                Some(AgentDisplayState::Job(JobState::Completed))
            )
        })
    };
    view! {
        <tr id=format!("agent-row-{label}")
            aria-expanded=move || expanded().map(|open| open.to_string())
            aria-selected=move || selected().to_string()
            tabindex=move || if tab_stop() { "0" } else { "-1" }
            class:agent-completed=completed
            on:click=move |_| shown.live.watch(agent.get_value())
            on:keydown=key>
            {move || Some(agent_cells(line.get()?, branch.get()?, toggle))}
        </tr>
    }
    .attr("aria-level", level)
}

fn agent_cells(line: Line, branch: Branch, toggle: impl Fn() + 'static) -> impl IntoView {
    let words = line.standing.label();
    use AgentDisplayState as State;
    let glyph = match line.standing {
        State::Ready => Glyph::Idle,
        State::Waiting(WaitReason::Input | WaitReason::Permission) => Glyph::Needs,
        State::Waiting(_) => Glyph::Waiting,
        State::Job(JobState::Completed) => Glyph::Done,
        State::Job(JobState::Failed) => Glyph::Failed,
        State::Job(JobState::Interrupted) => Glyph::Paused,
        State::Job(_) => Glyph::Cancelled,
        _ => Glyph::Working,
    };
    let guides = branch
        .guides
        .into_iter()
        .map(|continues| {
            view! {
                <span class="agent-guide" class:agent-continues=continues></span>
            }
        })
        .collect_view();
    let name = format!("agent-name-{}", line.agent.label());
    view! {
        <td>
            <div class="agent-identity">
                <span class="agent-guides">{guides}</span>
                {branch.fold.expanded().map(|open| view! {
                    <button type="button" class="agent-toggle" tabindex="-1" aria-labelledby=name.clone()
                        aria-expanded=open.to_string() on:click=move |event| {
                            event.stop_propagation();
                            toggle();
                        }>
                        <Icon icon=if open { IconName::ChevronDown } else { IconName::ChevronRight } size=11/>
                    </button>
                })}
                <span class="agent-name" id=name title=line.name>{line.name.clone()}</span>
                {if let Fold::Closed { hidden, asking } = branch.fold {
                    Some(view! {
                        <span class="agent-hidden">
                            {format!("+{hidden}")}
                            {asking.then(|| view! { <StateGlyph glyph=Glyph::Needs size=10/> })}
                        </span>
                    })
                } else { None }}
                {line.target.map(|target| view! { <span class="agent-target">{format!("@{target}")}</span> })}
            </div>
        </td>
        <td class="agent-state" title=words><StateGlyph glyph text=words.clone() size=10/></td>
        <td class="agent-output">{words::count(line.usage.output_tokens)}</td>
        <td class="agent-input">{words::input(&line.usage)}</td>
        <td class="agent-context">{line.context.unwrap_or_else(|| "—".to_owned())}</td>
        <td class="agent-time">{match line.time {
            Some(time) => view! { <Elapsed time/> }.into_any(),
            None => "—".into_any(),
        }}</td>
    }
}

/// Lower-priority facts can stay folded while the work above them moves on.
#[component]
fn DetailSection(
    id: &'static str,
    #[prop(into)] label: Signal<String>,
    children: ChildrenFn,
) -> impl IntoView {
    let open = RwSignal::new(false);
    view! {
        <div class="agent-fold">
            <Disclosure open=open summary=Signal::derive(move || vec![Span::new(label.get()).strong()])
                size=Size::Row controls=id on_toggle=move |next| open.set(next)/>
            {move || open.get().then(|| view! { <div id=id class="agent-fold-body">{children()}</div> })}
        </div>
    }
}

fn machine(site: &Option<Site>) -> Option<String> {
    match site.as_ref()? {
        Site::Machine { name, .. } => name.clone(),
        Site::Client { name, .. } => Some(name.clone()),
        _ => None,
    }
}

/// The scope and approvals belong to the session, whoever is watched.
#[component]
fn SessionInfo() -> impl IntoView {
    let shown = expect_context::<Shown>();
    let live = shown.live;
    let scope = Memo::new(move |_| {
        live.scope.with(|scope| {
            (scope.iter().flat_map(|scope| &scope.fields))
                .map(|field| {
                    let value = match &field.kind {
                        FieldKind::Choice(choice) => choice.options()[choice.selected()].clone(),
                        FieldKind::Integer { value, .. } => value.to_string(),
                    };
                    Pair::new(field.name.clone(), [Span::new(value).mono()])
                })
                .collect::<Vec<_>>()
        })
    });
    let grants = Memo::new(move |_| {
        live.events.track();
        live.observed.track();
        live.facts.with(|facts| {
            let Some(facts) = facts else {
                return Vec::new();
            };
            live.snapshot.with_untracked(|snapshot| {
                (snapshot
                    .iter()
                    .flat_map(|snapshot| snapshot.views.grants.iter()))
                .map(|grant| Grant::of(grant, &facts.catalog.profile.capabilities))
                .collect::<Vec<_>>()
            })
        })
    });
    let label = move || match (scope.with(Vec::is_empty), grants.with(Vec::len)) {
        (_, 0) => "Session scope".to_owned(),
        (true, count) => format!("Granted this session · {count}"),
        (false, count) => format!("Session scope and grants · {count}"),
    };
    view! {
        <Show when=move || !scope.with(Vec::is_empty) || !grants.with(Vec::is_empty)>
            <div class="agents-session-info">
                <DetailSection id="agents-scope" label=Signal::derive(label)>
                    {move || (!scope.with(Vec::is_empty)).then(|| view! { <KeyValue rows=scope.get() inline=true/> })}
                    {move || (!grants.with(Vec::is_empty)).then(|| view! {
                        <ul class="agent-detail-list">
                            {grants.get().into_iter().map(|grant| {
                                let root = grant.on.root;
                                let on = Signal::derive(move || shown.site.with(machine).filter(|_| root));
                                view! { <li>{scope_words(&grant, on, false)}</li> }
                            }).collect_view()}
                        </ul>
                    })}
                </DetailSection>
            </div>
        </Show>
    }
}

/// What the watched agent is doing, before the details of its run.
#[component]
fn AgentDetail(
    standing: Memo<Option<AgentDisplayState>>,
    closed: RwSignal<HashSet<AgentId>>,
) -> impl IntoView {
    let shown = expect_context::<Shown>();
    let live = shown.live;
    let agent = shown.watched;
    let outline = Memo::new(move |_| {
        let agent = agent.get()?;
        live.outlines.with(|outlines| outlines.get(&agent).cloned())
    });
    let job = Memo::new(move |_| outline.with(|outline| outline.as_ref()?.owner_job));
    let owner = Memo::new(move |_| live.owner(job.get()?, Clone::clone));
    let name = Memo::new(move |_| agent.get().map(|agent| live.name(&agent)));
    let parent = Memo::new(move |_| Some(live.name(&agent.get()?.parent()?)));
    let started = Memo::new(move |_| {
        let by = parent.get().unwrap_or_else(|| "you".to_owned());
        let since = owner.with(|job| match job.as_ref()?.timing {
            RunTiming::Since(since) | RunTiming::Took { since, .. } => Some(since),
            RunTiming::Unstarted => None,
        });
        match since {
            Some(at) => format!(
                "Started by {by} at {}",
                crate::page::local_time(at, Precision::Seconds)
            ),
            None => format!("Started by {by}"),
        }
    });
    let identity = Memo::new(move |_| {
        outline.with(|outline| {
            let outline = outline.as_ref()?;
            let mut facts = vec![Pair::new(
                "Model",
                [Span::new(outline.model.to_string()).mono()],
            )];
            if let Some(mode) = &outline.mode {
                facts.push(Pair::new("Mode", [Span::new(mode.to_string()).mono()]));
            }
            if let Some(delegation) = &outline.delegation {
                facts.push(Pair::new(
                    "Delegation",
                    [Span::new(delegation.to_string()).mono()],
                ));
            }
            let target = match outline.location.target.name() {
                Some(name) => Span::new(format!("@{name}")).mono().tone(Tone::Accent),
                None => Span::new(
                    shown
                        .site
                        .with(machine)
                        .unwrap_or_else(|| "Server".to_owned()),
                ),
            };
            facts.push(Pair::new("Target", [target]));
            Some(facts)
        })
    });
    let todos = Memo::new(move |_| {
        outline.with(|outline| {
            outline
                .as_ref()
                .map(|outline| outline.todos.clone())
                .unwrap_or_default()
        })
    });
    let counts = move || {
        todos.with(|todos| {
            let done = todos
                .iter()
                .filter(|todo| todo.status == TodoStatus::Completed)
                .count();
            format!("Todos · {done}/{}", todos.len())
        })
    };
    let failed = move || {
        matches!(
            standing.get(),
            Some(AgentDisplayState::Job(
                JobState::Failed | JobState::Cancelled | JobState::Interrupted
            ))
        )
    };
    let brief = Memo::new(move |_| outline.with(|outline| outline.as_ref()?.brief.clone()));
    view! {
        <Show when=move || outline.with(Option::is_some)>
            <section aria-labelledby="agent-detail-title" class="agent-detail">
                <div class="agent-detail-head">
                    <h2 id="agent-detail-title" class="agent-detail-title">{move || name.get()}</h2>
                    {move || standing.get().map(|state| state.label())}
                    <CancelAgent owner=owner name=name/>
                </div>
                <div class="agent-detail-block">
                    {move || identity.get().map(|rows| view! { <KeyValue rows=rows inline=true/> })}
                    <span class="agent-detail-started">{move || started.get()}</span>
                </div>
                <Show when=move || !todos.with(Vec::is_empty)>
                    <div class="agent-detail-block">
                        <SectionLabel text=Signal::derive(counts) level=Some(3)/>
                        <TodoList todos=todos failed=Signal::derive(failed)/>
                    </div>
                </Show>
                <RunningJobs closed/>
                {move || brief.get().filter(|brief| !brief.is_empty()).map(|brief| view! {
                    <div class="agent-detail-block">
                        <SectionLabel text="Brief" level=Some(3)/>
                        <span class="agent-detail-text">{brief}</span>
                    </div>
                })}
                <div>
                    <Usage/>
                    <Environment outline=outline/>
                    <Messages job=job parent=parent/>
                </div>
            </section>
        </Show>
    }
}

#[component]
fn CancelAgent(owner: Memo<Option<JobEnvelope>>, name: Memo<Option<String>>) -> impl IntoView {
    let shown = expect_context::<Shown>();
    let live = shown.live;
    let agent = shown.watched;
    let tasks = Tasks::here();
    // Cancelling stops the children and their descendants too.
    let below = Memo::new(move |_| {
        let agent = agent.get()?;
        live.outlines.with(|outlines| {
            let mut below = Vec::new();
            let mut next = vec![agent];
            while let Some(at) = next.pop() {
                for child in children(&at, outlines) {
                    below.push(live.name(child));
                    next.push(child.clone());
                }
            }
            Some(below)
        })
    });
    let label = Memo::new(move |_| {
        let agent = agent.get()?;
        Some(
            live.outlines
                .with(|outlines| cancel_words(children(&agent, outlines).count())),
        )
    });
    let cancellable = Memo::new(move |_| {
        owner.with(|job| {
            let job = job.as_ref()?;
            (!job.state.is_terminal()).then_some(job.id)
        })
    });
    let asking = RwSignal::new(None::<JobId>);
    let refused = RwSignal::new(None::<String>);
    view! {
        {move || cancellable.get().map(|job| {
            let label = label.get().unwrap_or_default();
            view! {
                <div class="agent-detail-cancel">
                    <Button label=label variant=Variant::Danger size=Size::Row on_press=move |()| {
                        refused.set(None);
                        asking.set(Some(job));
                    }/>
                </div>
                {move || (asking.get() == Some(job)).then(|| view! {
                    <Confirm
                        title=Signal::derive(move || format!("Cancel {}?", name.get().unwrap_or_default()))
                        confirm=label
                        id="agent-cancel"
                        items=Signal::derive(move || below.get().unwrap_or_default())
                        refused=refused
                        on_confirm=move |()| shown.cancels.cancel(live, tasks, job, refused, move || asking.set(None))
                        on_cancel=move |()| asking.set(None)
                    />
                })}
            }
        })}
    }
}

#[component]
fn RunningJobs(closed: RwSignal<HashSet<AgentId>>) -> impl IntoView {
    let shown = expect_context::<Shown>();
    let jobs = shown.active_jobs.running;
    view! {
        {move || jobs.with(|held| {
            if held.is_empty() { return None }
            let approving = shown.active_jobs.approving.read();
            let rows = held.iter().map(|job| {
                let id = job.id;
                let row = jobs::tool_row(shown.live, job, approving.contains(&id));
                let state = said(job, &row);
                let agent = job.spec.role == JobRole::Agent;
                let title = if agent { "Select agent" } else { "Show in Jobs" };
                let select = move |_| {
                    if !agent {
                        return shown.show_jobs(id);
                    }
                    if let Some(child) = shown.live.child(id) {
                        closed.update(|folds| folds.retain(|ancestor| !child.is_within(ancestor) || *ancestor == child));
                        shown.live.watch(child.clone());
                        request_animation_frame(move || focus(&child));
                    }
                };
                view! {
                    <li>
                        <button type="button" class="agent-job" title=title data-sk-hover="true" on:click=select>
                            <StateGlyph glyph=row.state.glyph() size=12/>
                            <span class="agent-job-tool">{format!("#{} {}", id.get(), row.tool)}</span>
                            <span style:color=row.state.tone().ink()>{state}</span>
                            <span class="agent-job-time">{row.ran.time().map(|time| view! { <Elapsed time/> })}</span>
                            <span class="agent-job-summary">
                                {row.target.map(|name| format!("@{name} "))}{row.text}
                            </span>
                        </button>
                    </li>
                }
            }).collect_view();
            Some(view! {
                <div class="agent-detail-block">
                    <SectionLabel text=format!("Running jobs · {}", held.len()) level=Some(3)/>
                    <ul class="agent-detail-list">{rows}</ul>
                </div>
            })
        })}
    }
}

#[component]
fn Usage() -> impl IntoView {
    let shown = expect_context::<Shown>();
    let live = shown.live;
    let rows = Memo::new(move |_| {
        let agent = shown.watched.get()?;
        live.observed.track();
        live.events.track();
        live.snapshot.with_untracked(|snapshot| {
            let snapshot = snapshot.as_ref()?;
            let mut rows = Vec::new();
            if let Some(usage) = snapshot.usage.get(&agent) {
                for (label, count) in [
                    ("Input", usage.all_input()),
                    ("Uncached input", usage.input_tokens),
                    ("Cached", usage.cached_input_tokens),
                    ("Cache writes", usage.cache_write_input_tokens),
                    ("Output", usage.output_tokens),
                ] {
                    if count != 0 {
                        rows.push(Pair::new(label, [Span::new(words::grouped(count)).mono()]));
                    }
                }
            }
            let context = snapshot.views.context.get(&agent).cloned();
            let progress = live
                .outlines
                .with(|outlines| so_far(&agent, snapshot, outlines));
            if !progress.is_empty() {
                rows.push(Pair::new("So far", [Span::new(progress)]));
            }
            (!rows.is_empty() || context.is_some()).then_some((rows, context))
        })
    });
    view! {
        <Show when=move || rows.with(Option::is_some)>
            <DetailSection id="agent-usage" label="Usage and context">
                {move || rows.get().map(|(rows, context)| view! {
                    {(!rows.is_empty()).then(|| view! { <KeyValue rows=rows inline=true/> })}
                    {context.map(context_usage)}
                })}
            </DetailSection>
        </Show>
    }
}

fn context_usage(context: ContextUsage) -> impl IntoView {
    let tokens = words::grouped(context.tokens);
    let share = context.share();
    let value = match &share {
        Some(percent) => format!(
            "{tokens} / {} ({percent})",
            words::grouped(context.capacity)
        ),
        None => tokens,
    };
    let rows = vec![Pair::new("Context", [Span::new(value).mono()])];
    view! {
        <div class="agent-context-usage">
            <KeyValue rows=rows inline=true/>
            {share.map(|_| view! {
                <Meter value=context.tokens as f64 total=context.capacity as f64 readout=Readout::None/>
            })}
        </div>
    }
}

#[component]
fn Environment(outline: Memo<Option<AgentOutline>>) -> impl IntoView {
    let shown = expect_context::<Shown>();
    let live = shown.live;
    // A todo or brief update leaves the contract alone. Until the session answers,
    // show what the journal recorded, which a reopened session may have narrowed.
    let contract = Memo::new(move |_| {
        outline.with(|outline| {
            let outline = outline.as_ref()?;
            Some((outline.mode.clone(), outline.capabilities.clone()))
        })
    });
    let granted = RwSignal::new(None);
    Effect::new(move |_| {
        let agent = shown.watched.get();
        live.observed.track();
        let Some((_, capabilities)) = contract.get() else {
            granted.set(None);
            return;
        };
        granted.set(Some(AgentGrants {
            running: Some(capabilities),
            sent: Default::default(),
        }));
        let (Some(agent), Some(viewer)) = (agent, live.viewer()) else {
            return;
        };
        // Each run of the effect owns its read: a change of agent, contract or
        // observation cancels the previous one before its answer can replace this one.
        Tasks::here().spawn(async move {
            if let Ok(held) = viewer.call(Grants { agent }).await {
                granted.set(Some(held));
            }
        });
    });
    let workspace = Memo::new(move |_| {
        outline.with(|outline| Some(outline.as_ref()?.location.workspace.as_str().to_owned()))
    });
    let running = move || granted.with(|held| held.as_ref()?.running.clone());
    let next = Memo::new(move |_| composer::next_mode(shown, shown.live.draft));
    let servers = Memo::new(move |_| {
        let granted = granted.read();
        let granted = granted.as_ref()?;
        let facts = live.facts.read();
        let catalog = &facts.as_ref()?.catalog;
        live.events.track();
        live.observed.track();
        let snapshot = live.snapshot.read_untracked();
        let snapshot = snapshot.as_ref()?;
        let mode = if granted.sent.is_empty() {
            None
        } else {
            next.get()
        };
        let rows = mcp_servers(&catalog.mcp, snapshot, granted, mode.as_ref());
        if rows.is_empty() {
            return None;
        }
        let changed = rows
            .iter()
            .any(|row| row.availability != Availability::Current);
        Some((rows, mode.filter(|_| changed)))
    });
    let label = Signal::derive(move || {
        servers.with(|servers| match servers {
            Some((_, Some(_))) => "Environment · MCP changes on send".to_owned(),
            Some((rows, None)) => format!(
                "Environment · {}",
                crate::workbench::counted(rows.len() as u64, "MCP server", "MCP servers")
            ),
            None => "Environment".to_owned(),
        })
    });
    view! {
        <Show when=move || workspace.with(Option::is_some)>
            <DetailSection id="agent-environment" label=label>
                <div class="agent-detail-block">
                    <SectionLabel text="Workspace" level=Some(3)/>
                    <code>{move || workspace.get()}</code>
                </div>
                {move || running().filter(|set| !set.is_empty()).map(|set| view! {
                    <div class="agent-detail-block">
                        <SectionLabel text="Capabilities" level=Some(3)/>
                        <div class="agent-detail-tags">
                            {live.facts.with(|facts| {
                                let declared = facts.as_ref().map_or(&[][..], |f| f.catalog.profile.capabilities.as_slice());
                                set.iter().map(|cap| view! { <Tag text=cap.title(declared).to_owned()/> }).collect_view()
                            })}
                        </div>
                    </div>
                })}
                {move || servers.get().map(|(rows, mode)| view! {
                    <div class="agent-detail-block">
                        <SectionLabel text="MCP servers" level=Some(3)/>
                        {mode.map(|mode| view! {
                            <span>"Next mode: "<code>{mode.to_string()}</code></span>
                        })}
                        <ul class="agent-detail-list">
                            {rows.into_iter().map(mcp_server).collect_view()}
                        </ul>
                    </div>
                })}
            </DetailSection>
        </Show>
    }
}

fn mcp_server(row: McpRow) -> impl IntoView {
    let Server {
        word,
        health,
        reason,
    } = row.status;
    let change = match row.availability {
        Availability::Current => None,
        Availability::Added => Some(("Added on send", TagTone::Good)),
        Availability::Removed => Some(("Removed on send", TagTone::Caution)),
    };
    let tone = match health {
        Health::Good => Tone::Good,
        Health::Bad => Tone::Bad,
        Health::Muted => Tone::Muted,
    };
    view! {
        <li>
            <code>{row.name}</code>" · "<span style:color=tone.ink()>{word}</span>
            {change.map(|(text, tone)| view! { " "<Tag text=text tone=tone/> })}
            {reason.map(|reason| view! { <div class="agent-detail-reason">{reason}</div> })}
        </li>
    }
}

/// What it told the agent that started it, re-read after each observation and
/// extended by each record that tells that agent more.
#[component]
fn Messages(job: Memo<Option<JobId>>, parent: Memo<Option<String>>) -> impl IntoView {
    let live = expect_context::<Shown>().live;
    let told = RwSignal::new_local(Told::default());
    live.on_record(move |record| {
        if let Some(job) = job.get_untracked() {
            told.maybe_update(|told| {
                let before = told.replies().len();
                told.fold(record, job);
                told.replies().len() != before
            });
        }
    });
    Effect::new(move |before: Option<Option<JobId>>| {
        let job = job.get();
        live.observed.track();
        if before.as_ref() != Some(&job) {
            told.set(Told::default());
        }
        if let (Some(job), Some(viewer)) = (job, live.viewer()) {
            Tasks::here().spawn(async move {
                if let Ok(replies) = viewer.call(Replies(job)).await {
                    told.update(|told| told.answered(replies));
                }
            });
        }
        job
    });
    let count = Memo::new(move |_| told.with(|told| told.replies().len()));
    let label = move || {
        format!(
            "Told {} · {}",
            parent.get().unwrap_or_default(),
            count.get()
        )
    };
    view! {
        <Show when=move || count.get() != 0>
            <DetailSection id="agent-messages" label=Signal::derive(label)>
                {move || told.with(|told| {
                    let rows = told.replies().iter().map(|(at, AgentMessage { text, .. })| {
                        Pair::new(
                            crate::page::local_time(*at, Precision::Minutes),
                            [Span::new(text.clone())],
                        )
                    }).collect();
                    view! { <div class="agent-detail-text"><KeyValue rows=rows label_width=44/></div> }
                })}
            </DetailSection>
        </Show>
    }
}
