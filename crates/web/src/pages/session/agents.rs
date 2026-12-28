//! The live agent tree and the detail of the agent watched. Folding a subtree never changes
//! which agent the rest of the session shows.

use std::collections::HashSet;

use leptos::prelude::*;
use skyhook_base::job::JobId;
use skyhook_display::identity::AgentId;
use skyhook_display::job::{AgentMessage, JobEnvelope, JobRole, JobState, RunTiming};
use skyhook_display::product::form::FieldKind;
use skyhook_display::provider::protocol::UsageTotals;
use skyhook_display::session::{AgentDisplayState, AgentOutline, ContextUsage, TodoStatus};
use skyhook_display::words::Precision;
use skyhook_display::{AgentGrants, Grants, Replies, words};
use wasm_bindgen::JsCast as _;

use crate::components::{
    Button, Confirm, Disclosure, DisclosureStyle, Elapsed, Glyph, Icon, IconName, KeyValue, Pair,
    SectionLabel, Shortcut, Size, Span, StateGlyph, SwitchItem, Switcher, SwitcherHandle, Tag,
    TagTone, TodoList, Tone, Variant, scope_words,
};
use crate::conversation::Time;
use crate::conversation::asking::Grant;
use crate::conversation::standing::{Health, Server};
use crate::conversation::tools::JobLine;
use crate::page::Tasks;
use crate::workbench::adjacent;
use crate::workbench::agents::{
    Availability, Branch, Direction, Fold, McpRow, Step, Told, cancel_words, children, mcp_servers,
    navigate, so_far, tree,
};

use super::{Shown, composer};

/// What an agent's row shows, read from the session as it stands.
#[derive(Clone, Debug, PartialEq)]
struct Line {
    agent: AgentId,
    name: String,
    target: Option<String>,
    standing: AgentDisplayState,
    /// Why it failed, where it stands failed.
    failure: Option<String>,
    usage: UsageTotals,
    context: Option<ContextUsage>,
    /// Time on this turn, the job running a child, or the root’s last finished turn.
    time: Option<Time>,
}

/// The switcher and cycling work before the Agents pane has ever been opened.
#[derive(Clone, Copy)]
pub(super) struct Agents {
    lines: Memo<Vec<Line>>,
}

impl Agents {
    pub(super) fn new(shown: Shown) -> Self {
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
                    let time = Time::of_run(snapshot.agent_timing(agent, owner, &turns));
                    Line {
                        agent: agent.clone(),
                        name: agent.display_name(owner),
                        target: outline.location.target.name().map(ToString::to_string),
                        standing,
                        failure: outline.failed(standing).map(ToString::to_string),
                        usage: snapshot.usage.get(agent).copied().unwrap_or_default(),
                        context: snapshot.views.context.get(agent).cloned(),
                        time,
                    }
                })
                .collect::<Vec<_>>()
        });
        for (key, forward) in [(Shortcut::PREV_AGENT, false), (Shortcut::NEXT_AGENT, true)] {
            key.bind(move || {
                let Some(agent) = shown.watched.get_untracked() else {
                    return;
                };
                let next = lines.with_untracked(|lines| {
                    adjacent(lines, |line| line.agent == agent, forward)
                        .map(|line| line.agent.clone())
                });
                if let Some(next) = next {
                    shown.open_agent(next);
                }
            });
        }
        Self { lines }
    }

    pub(super) fn switcher(self, shown: Shown) -> impl IntoView {
        let handle = SwitcherHandle::new(Shortcut::AGENT);
        let items = move || {
            let watched = shown.watched.get();
            self.lines.with(|lines| {
                branches(lines, &HashSet::new())
                    .into_iter()
                    .map(|branch| {
                        let line = &lines[branch.source];
                        let current = watched.as_ref() == Some(&line.agent);
                        let search = format!(
                            "{} {} {} {}",
                            line.name,
                            line.agent.label(),
                            line.standing.label(),
                            line.target.as_deref().unwrap_or_default()
                        );
                        let agent = line.agent.clone();
                        let cells = agent_cells(line.clone(), branch, None);
                        SwitchItem::new(agent, search, current, cells)
                    })
                    .collect()
            })
        };
        view! {
            <Switcher handle title="Choose agent" items on_pick=move |agent| shown.open_agent(agent) header=move || columns(false)/>
        }
    }
}

fn branches(lines: &[Line], closed: &HashSet<AgentId>) -> Vec<Branch> {
    tree(
        lines.iter().map(|line| (&line.agent, &line.standing)),
        closed,
    )
}

#[component]
pub(super) fn AgentsView(agents: Agents) -> impl IntoView {
    let shown = expect_context::<Shown>();
    let lines = agents.lines;
    let standing = Memo::new(move |_| {
        let agent = shown.watched.get()?;
        lines.with(|lines| {
            let index = lines.binary_search_by(|line| line.agent.cmp(&agent)).ok()?;
            Some(lines[index].standing)
        })
    });
    let closed = RwSignal::new(HashSet::<AgentId>::new());
    let rows =
        Memo::new(move |_| lines.with(|lines| closed.with(|closed| branches(lines, closed))));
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
        if let Some(agent) = shown.watched.get() {
            // A switch from outside this pane may have landed inside a folded subtree.
            closed.maybe_update(|closed| {
                let count = closed.len();
                closed.retain(|ancestor| *ancestor == agent || !agent.is_within(ancestor));
                count != closed.len()
            });
        }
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
            <div class="agent-tree-heading">
                <h2 id="agent-tree-title">"Agent tree"</h2>
                <span>{move || active.get()}</span>
            </div>
            <div class="agent-tree-scroll">
                <div role="treegrid" aria-labelledby="agent-tree-title" class="agent-tree">
                    {columns(true)}
                    <ForEnumerate each=move || rows.with(|rows| rows.iter().map(|row| row.agent.clone()).collect::<Vec<_>>())
                        key=Clone::clone let(index, agent)>
                        {agent_row(agent, index, rows, lines, closed, shown)}
                    </ForEnumerate>
                </div>
                {move || totals.get().map(|all| view! { <div class="session-agents-totals">{all}</div> })}
            </div>
            <div class="agent-detail-scroll" node_ref=detail><AgentDetail standing/></div>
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
    let disclose = Callback::new(move |()| toggle());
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
        <div role="row" class="agent-row" id=format!("agent-row-{label}")
            style:--agent-level=level.to_string()
            aria-expanded=move || expanded().map(|open| open.to_string())
            aria-selected=move || selected().to_string()
            tabindex=move || if tab_stop() { "0" } else { "-1" }
            class:agent-completed=completed
            on:click=move |_| {
                // In a single pane, keep the detail and cancellation controls in reach.
                shown.live.watch(agent.get_value());
                if untrack(|| shown.mode.split()) {
                    shown.show_conversation();
                }
            }
            on:keydown=key>
            {move || Some(agent_cells(line.get()?, branch.get()?, Some(disclose)))}
        </div>
    }
    .attr("aria-level", level)
}

fn columns(panel: bool) -> impl IntoView {
    let column = panel.then_some("columnheader");
    view! {
        <div role=panel.then_some("row") class="agent-cells agent-columns">
            <span role=column>"Agent"</span>
            <span role=column>"Status"</span>
            <span role=column>"In"<span>"put"</span><span class="agent-uncached">" (uncached)"</span></span>
            <span role=column>"Out"<span>"put"</span></span>
            <span role=column>"Time"</span>
            <span role=column>"Context"</span>
        </div>
    }
}

fn agent_cells(line: Line, branch: Branch, toggle: Option<Callback<()>>) -> impl IntoView {
    let words = line.standing.label();
    use AgentDisplayState as State;
    let (glyph, tone, status) = match line.standing {
        State::Ready => (Glyph::Idle, Tone::Muted, words.as_str()),
        state if state.needs_you() => (Glyph::Needs, Tone::Warn, "Needs you"),
        State::Waiting(_) => (Glyph::Waiting, Tone::Warn, "Waiting"),
        State::Job(JobState::Completed) => (Glyph::Done, Tone::Good, words.as_str()),
        State::Job(JobState::Failed) => (Glyph::Failed, Tone::Bad, words.as_str()),
        State::Job(JobState::Interrupted) => (Glyph::Paused, Tone::Caution, words.as_str()),
        State::Job(_) => (Glyph::Cancelled, Tone::Muted, words.as_str()),
        _ => (Glyph::Working, Tone::Accent, words.as_str()),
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
    let cell = toggle.map(|_| "gridcell");
    let disclosure = toggle.zip(branch.fold.expanded()).map(|(toggle, open)| {
        view! {
            <button type="button" class="agent-toggle" tabindex="-1" aria-label=line.name.clone()
                aria-expanded=open.to_string() on:click=move |event| {
                    event.stop_propagation();
                    toggle.run(());
                }>
                <Icon icon=if open { IconName::ChevronDown } else { IconName::ChevronRight } size=11/>
            </button>
        }
    });
    let input = line.usage.all_input();
    let output = line.usage.output_tokens;
    let read = format!(
        "{} input tokens ({} uncached)",
        words::grouped(input),
        words::grouped(line.usage.input_tokens)
    );
    view! {
        <span class="agent-cells" role=toggle.map(|_| "presentation")>
            <span role=cell class="agent-identity">
                <span class="agent-guides">{guides}</span>
                {disclosure}
                <StateGlyph glyph size=12/>
                <span class="agent-name" title=line.name.clone()>{line.name.clone()}</span>
                {if let Fold::Closed { hidden, asking } = branch.fold {
                    Some(view! {
                        <span class="agent-hidden">
                            {format!("+{hidden}")}
                            {asking.then(|| view! { <StateGlyph glyph=Glyph::Needs size=10/> })}
                        </span>
                    })
                } else { None }}
                {line.target.map(|target| view! { <span class="agent-target">{format!("@{target}")}</span> })}
            </span>
            <span role=cell title=words style:color=tone.ink()>{status.to_owned()}</span>
            <span role=cell class="agent-count" title=read>
                {words::count(input)}<span class="agent-uncached">{format!(" ({})", words::count(line.usage.input_tokens))}</span>
            </span>
            <span role=cell class="agent-count" title=format!("{} output tokens", words::grouped(output))>{words::count(output)}</span>
            <span role=cell class="agent-time">{match line.time {
                Some(time) => view! { <Elapsed time/> }.into_any(),
                None => "—".into_any(),
            }}</span>
            <span role=cell><ContextRing context=line.context name=line.name/></span>
            {line.failure.map(|failure| view! { <span role=cell class="agent-failure" title=failure.clone()>{failure.clone()}</span> })}
        </span>
    }
}

/// A context window is a reading from one response, not the agent's cumulative input.
#[component]
pub(super) fn ContextRing(
    context: Option<ContextUsage>,
    name: String,
    #[prop(optional)] caption: bool,
) -> impl IntoView {
    let share = context
        .as_ref()
        .and_then(|gauge| words::percent(gauge.tokens, gauge.capacity));
    let title = match context {
        Some(gauge) if share.is_some() => format!(
            "{name} · {} / {} context tokens",
            words::grouped(gauge.tokens),
            words::grouped(gauge.capacity)
        ),
        Some(gauge) => format!("{name} · {} context tokens", words::grouped(gauge.tokens)),
        None => format!("{name} · Context usage unavailable"),
    };
    let reading = share.map_or_else(|| "—".to_owned(), |percent| format!("{percent}%"));
    let label = format!("{reading} context · {title}");
    view! {
        <span class="context-ring" role="img" aria-label=label title=title>
            <svg viewBox="0 0 24 24" aria-hidden="true">
                <circle cx="12" cy="12" r="9"/>
                <circle cx="12" cy="12" r="9" pathLength="100" stroke-dasharray=format!("{} 100", share.unwrap_or_default())/>
            </svg>
            <span>{reading}{caption.then_some(" context")}</span>
        </span>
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
                style=DisclosureStyle::Row controls=id on_toggle=move |next| open.set(next)/>
            {move || open.get().then(|| view! { <div id=id class="agent-fold-body">{children()}</div> })}
        </div>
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
            <DetailSection id="agents-scope" label=Signal::derive(label)>
                {move || (!scope.with(Vec::is_empty)).then(|| view! { <KeyValue rows=scope.get() inline=true/> })}
                {move || (!grants.with(Vec::is_empty)).then(|| view! {
                    <ul class="agent-detail-list">
                        {grants.get().into_iter().map(|grant| {
                            let root = grant.on.root;
                            let on = Signal::derive(move || shown.machine().filter(|_| root));
                            view! { <li>{scope_words(&grant, on, false)}</li> }
                        }).collect_view()}
                    </ul>
                })}
            </DetailSection>
        </Show>
    }
}

/// What the watched agent is doing, before the details of its run.
#[component]
fn AgentDetail(standing: Memo<Option<AgentDisplayState>>) -> impl IntoView {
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
                None => Span::new(shown.machine().unwrap_or_else(|| "Server".to_owned())),
            };
            facts.push(Pair::new("Target", [target]));
            if let Some(RunTiming::Since(since) | RunTiming::Took { since, .. }) =
                owner.with(|job| job.as_ref().map(|job| job.timing))
            {
                let time = crate::page::local_time(since, Precision::Seconds);
                facts.push(Pair::new("Started", [Span::new(time).mono()]));
            }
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
                </div>
                <Show when=move || !todos.with(Vec::is_empty)>
                    <div class="agent-detail-block">
                        <SectionLabel text=Signal::derive(counts) level=Some(3)/>
                        <TodoList todos=todos failed=Signal::derive(failed)/>
                    </div>
                </Show>
                <RunningJobs/>
                {move || brief.get().filter(|brief| !brief.is_empty()).map(|brief| view! {
                    <div class="agent-detail-block">
                        <SectionLabel text="Brief" level=Some(3)/>
                        <span class="agent-detail-text">{brief}</span>
                    </div>
                })}
                <Usage/>
                <Environment outline=outline/>
                <div>
                    <SessionInfo/>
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
                        on_confirm=move |()| shown.cancels.cancel(live, job, refused, move || { asking.try_set(None); })
                        on_cancel=move |()| asking.set(None)
                    />
                })}
            }
        })}
    }
}

#[component]
fn RunningJobs() -> impl IntoView {
    let shown = expect_context::<Shown>();
    let jobs = shown.active_jobs.running;
    view! {
        {move || jobs.with(|held| {
            if held.is_empty() { return None }
            let approving = shown.active_jobs.approving.read();
            let rows = held.iter().map(|job| {
                let id = job.id;
                let row = JobLine::new(job, approving.contains(&id));
                let state = row.status.label();
                let (dir, subject) = row.summary.subject.first_line();
                let target = row.summary.target.as_ref().map(|name| format!("@{name} "));
                let contents = view! {
                    <StateGlyph glyph=row.glyph() size=12/>
                    <span class="agent-job-tool">{format!("#{} {}", id.get(), job.spec.tool)}</span>
                    <span style:color=row.tone().ink()>{state}</span>
                    <span class="agent-job-time">{Time::of_run(row.timing).map(|time| view! { <Elapsed time/> })}</span>
                    <span class="agent-job-summary">
                        {target}{format!("{dir}{subject}")}
                    </span>
                };
                if job.spec.role == JobRole::Agent && let Some(child) = shown.live.child(id) {
                    let select = move |_| {
                        let child = child.clone();
                        shown.live.watch(child.clone());
                        request_animation_frame(move || focus(&child));
                    };
                    view! {
                        <li>
                            <button type="button" class="agent-job" title="Select agent" data-sk-hover="true" on:click=select>
                                {contents}
                            </button>
                        </li>
                    }.into_any()
                } else {
                    view! { <li class="agent-job">{contents}</li> }.into_any()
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
            if let Some(context) = snapshot.views.context.get(&agent) {
                let tokens = words::grouped(context.tokens);
                let value = match context.share() {
                    Some(percent) => format!(
                        "{tokens} / {} ({percent})",
                        words::grouped(context.capacity)
                    ),
                    None => tokens,
                };
                rows.push(Pair::new("Context", [Span::new(value).mono()]));
            }
            let progress = live
                .outlines
                .with(|outlines| so_far(&agent, snapshot, outlines));
            if !progress.is_empty() {
                rows.push(Pair::new("So far", [Span::new(progress)]));
            }
            (!rows.is_empty()).then_some(rows)
        })
    });
    move || {
        rows.get().map(|rows| {
            view! {
                <div class="agent-detail-block">
                    <SectionLabel text="Usage and context" level=Some(3)/>
                    <KeyValue rows/>
                </div>
            }
        })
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
            <div class="agent-detail-block">
                <SectionLabel text=label level=Some(3)/>
                <SectionLabel text="Workspace" level=None/>
                <code>{move || workspace.get()}</code>
                {move || running().filter(|set| !set.is_empty()).map(|set| view! {
                    <SectionLabel text="Capabilities" level=None/>
                    <div class="agent-detail-tags">
                        {live.facts.with(|facts| {
                            let declared = facts.as_ref().map_or(&[][..], |f| f.catalog.profile.capabilities.as_slice());
                            set.iter().map(|cap| view! { <Tag text=cap.title(declared).to_owned()/> }).collect_view()
                        })}
                    </div>
                })}
                {move || servers.get().map(|(rows, mode)| view! {
                    <SectionLabel text="MCP servers" level=None/>
                    {mode.map(|mode| view! {
                        <span>"Next mode: "<code>{mode.to_string()}</code></span>
                    })}
                    <ul class="agent-detail-list">
                        {rows.into_iter().map(mcp_server).collect_view()}
                    </ul>
                })}
            </div>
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
    live.on_record(move |record, _| {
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
