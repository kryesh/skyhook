//! One strip for the whole workbench, or one over each pane. Only the strips change as
//! the panes fit side by side or not; each view stays mounted once opened.

use leptos::{html, prelude::*};
use skyhook_display::identity::AgentId;
use wasm_bindgen::JsCast as _;

use crate::components::{Kept, SPLIT_WIDTH, Shortcut, SplitPane, Tab, Tabs, focus, observe_width};
use crate::workbench::files::absolute;
use crate::workbench::{Pane, Side, View, adjacent};

use super::agents::{Agents, AgentsView};
use super::changes::ChangesView;
use super::files::FilesView;
use super::pane::AgentPane;
use super::product::ProductPage;
use super::workspace::{Unreadable, root};
use super::{AgentTab, Shown};

impl Shown {
    pub fn show_conversation(self) {
        self.show(Pane::Agent(AgentTab::Conversation));
    }

    pub fn open_agent(self, agent: AgentId) {
        self.live.watch(agent);
        self.show_conversation();
        request_animation_frame(move || {
            if let Ok(Some(pane)) = document().query_selector(".agent-pane-scroll")
                && let Ok(pane) = pane.dyn_into::<web_sys::HtmlElement>()
            {
                focus(&pane);
            }
        });
    }

    fn show(self, pane: Pane) {
        match pane {
            Pane::Agent(tab) => self.bench.tab.set(tab),
            Pane::Session(view) => self.bench.view.set(view),
        }
        self.bench.last.set(pane.side());
    }

    pub(super) fn visible(self, side: Side) -> bool {
        self.mode.split() || self.bench.last.get() == side
    }
}

/// Show `path`, absolute or in the session's workspace, a file's or a directory's, in the
/// session's Files view, brought up, a file at `line` where one is named.
pub fn open_path(shown: Shown, path: &str, line: Option<std::num::NonZeroU32>) {
    let root = root(shown);
    let path = absolute(root.as_deref().unwrap_or_default(), path);
    (shown.bench.workspace).open_path(root.as_deref(), path, line);
    shown.show(Pane::Session(View::Files));
}

const MIN: f64 = 380.0;
const MIN_END: f64 = 320.0;

fn tab(shown: Shown) -> impl Fn(Pane) -> Tab<Pane> + Copy + Send + Sync + 'static {
    let live = shown.live;
    let counts = Memo::new(move |_| {
        let agent = shown.watched.get()?;
        live.snapshot.with(|snapshot| {
            let snapshot = snapshot.as_ref()?;
            let requests = snapshot
                .requests
                .latest_number(&agent)
                .map_or(0, |number| number.0.get());
            let jobs = snapshot
                .views
                .jobs
                .get(&agent)
                .map_or(0, |tally| tally.roots);
            Some((requests, jobs))
        })
    });
    let workspace = shown.bench.workspace;
    let changed = Memo::new(move |_| workspace.diffed(<[_]>::len).unwrap_or(0) as u64);
    let agents = Memo::new(move |_| {
        live.outlines
            .with(|outlines| outlines.iter().count() as u64)
    });
    move |key| match key {
        Pane::Agent(AgentTab::Conversation) => Tab::new(key, "Conversation"),
        Pane::Agent(AgentTab::Requests) => Tab {
            count: Some(counts.get().unwrap_or_default().0),
            ..Tab::new(key, "Requests")
        },
        Pane::Agent(AgentTab::Jobs) => Tab {
            count: Some(counts.get().unwrap_or_default().1),
            ..Tab::new(key, "Jobs")
        },
        Pane::Session(View::Files) => Tab::new(key, "Files"),
        Pane::Session(View::Changes) => Tab {
            count: Some(changed.get()),
            ..Tab::new(key, "Changes")
        },
        Pane::Session(View::Agents) => Tab {
            count: Some(agents.get()),
            ..Tab::new(key, "Agents")
        },
        Pane::Session(View::Product(at)) => live.facts.with(|facts| {
            let facts = facts.as_ref();
            Tab {
                badge: facts.and_then(|facts| facts.catalog.profile.badge.clone()),
                ..Tab::new(
                    key,
                    facts
                        .and_then(|facts| facts.views.get(at))
                        .cloned()
                        .unwrap_or_default(),
                )
            }
        }),
    }
}

#[component]
pub fn Workbench(room: RwSignal<bool>) -> impl IntoView {
    let shown = expect_context::<Shown>();
    let row = NodeRef::<html::Div>::new();
    row.on_load(move |element| {
        observe_width(&element, room, |px| px >= MIN + MIN_END + SPLIT_WIDTH);
    });
    let split = Memo::new(move |_| shown.mode.split());
    let live = shown.live;
    let bench = shown.bench;
    let dock = move || {
        bench.dock.get().map_or_else(
            || "min(64%, 100% - 344px)".to_owned(),
            |px| format!("{px}px"),
        )
    };
    let views = Memo::new(move |_| {
        let products = live
            .facts
            .with(|facts| facts.as_ref().map_or(0, |facts| facts.views.len()));
        View::all(products)
    });
    let workspace = bench.workspace;
    let agents = Agents::new(shown);
    let shown_view = Memo::new(move |_| {
        let view = bench.view.get();
        if views.with(|views| views.contains(&view)) {
            view
        } else {
            View::Agents
        }
    });
    workspace.follow(Memo::new(move |_| {
        shown.visible(Side::Right) && shown_view.get() == View::Changes
    }));
    let order = Memo::new(move |_| views.with(|views| Pane::order(views, split.get())));
    let tab = tab(shown);
    let strip = move |side| {
        Signal::derive(move || {
            let split = split.get();
            order.with(|order| {
                order
                    .iter()
                    .copied()
                    .filter(|key| !split || key.side() == side)
                    .map(tab)
                    .collect::<Vec<_>>()
            })
        })
    };
    let left = strip(Side::Left);
    let right = strip(Side::Right);
    let active = Signal::derive(move || {
        if shown.visible(Side::Left) {
            Pane::Agent(bench.tab.get())
        } else {
            Pane::Session(shown_view.get())
        }
    });
    let pick = move |key| shown.show(key);
    // In split mode both strips have a selection. Continue from the last one used.
    for (key, forward) in [(Shortcut::PREV_TAB, false), (Shortcut::NEXT_TAB, true)] {
        key.bind(move || {
            let selected = match bench.last.get_untracked() {
                Side::Left => Pane::Agent(bench.tab.get_untracked()),
                Side::Right => Pane::Session(shown_view.get_untracked()),
            };
            if let Some(tab) = order
                .with_untracked(|order| adjacent(order, |tab| *tab == selected, forward).copied())
            {
                pick(tab);
            }
        });
    }
    // A file's changes, and a changed file in the editor, each shown from the other view.
    let see = Callback::new(move |path: String| {
        workspace.reveal.set(Some(path));
        shown.show(Pane::Session(View::Changes));
    });
    let edit = Callback::new(move |path: String| {
        workspace.open_file(root(shown).as_deref(), path);
        shown.show(Pane::Session(View::Files));
    });
    view! {
        <div class="session-panes" class:session-split=split data-split node_ref=row
            style:--session-dock=dock style:--session-min=format!("{MIN}px") style:--session-min-end=format!("{MIN_END}px")>
            {agents.switcher(shown)}
            <div class="session-dock">
                <Tabs tabs=left active on_pick=pick panel=false inset=0/>
                <Kept shown=Signal::derive(move || shown.visible(Side::Left)) class="session-agent">
                    <AgentPane/>
                </Kept>
            </div>
            <Kept shown=split class="session-handle">
                <SplitPane min=MIN min_end=MIN_END on_size=move |px| bench.dock.set(px)/>
            </Kept>
            <Kept shown=Signal::derive(move || shown.visible(Side::Right)) class="session-side">
                {move || split.get().then(|| view! {
                    <Tabs tabs=right inset=0 panel=false active=Signal::derive(move || Pane::Session(shown_view.get())) on_pick=pick/>
                })}
                <For each=move || views.get() key=|view| *view let(view)>
                    <Kept
                        shown=Signal::derive(move || shown_view.get() == view)
                        class=match view {
                            View::Files | View::Changes => "session-pane-view session-workspace",
                            _ => "session-pane-view",
                        }
                    >
                        {match view {
                            View::Agents => view! { <AgentsView agents/> }.into_any(),
                            View::Files => view! { <Unreadable workspace=workspace/><FilesView workspace=workspace on_changes=see/> }.into_any(),
                            View::Changes => view! { <Unreadable workspace=workspace/><ChangesView workspace=workspace on_open=edit/> }.into_any(),
                            View::Product(at) => view! { <ProductPage view=at opened=bench.pages/> }.into_any(),
                        }}
                    </Kept>
                </For>
            </Kept>
        </div>
    }
}
