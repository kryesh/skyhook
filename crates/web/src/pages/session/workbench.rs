//! One strip for the whole workbench, or one over each pane. Only the strips change as
//! the panes fit side by side or not; each view stays mounted once opened.

use leptos::{html, prelude::*};
use skyhook_base::{enums::NamedEnum, job::JobId};
use skyhook_display::identity::AgentId;
use wasm_bindgen::{JsCast as _, closure::Closure};
use web_sys::{ResizeObserver, ResizeObserverEntry};

use crate::components::{Kept, SplitPane, Tab, Tabs};
use crate::workbench::files::absolute;

use super::agents::AgentsView;
use super::changes::ChangesView;
use super::files::FilesView;
use super::pane::AgentPane;
use super::product::ProductPage;
use super::workspace::{Unreadable, root};
use super::{AgentTab, Shown};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Side {
    Left,
    Right,
}

/// A view of the session beside the agent pane.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum View {
    Agents,
    Files,
    Changes,
    Product(usize),
}

impl View {
    fn key(self) -> String {
        match self {
            Self::Agents => "agents".to_owned(),
            Self::Files => "files".to_owned(),
            Self::Changes => "changes".to_owned(),
            Self::Product(at) => format!("product-{at}"),
        }
    }
}

impl Shown {
    pub fn show_conversation(self) {
        self.show_tab(AgentTab::Conversation);
    }

    pub fn open_agent(self, agent: AgentId) {
        self.live.watch(agent);
        self.show_conversation();
        request_animation_frame(move || {
            if let Ok(Some(pane)) = document().query_selector(".agent-pane-scroll")
                && let Ok(pane) = pane.dyn_into::<web_sys::HtmlElement>()
            {
                let _ = pane.focus();
            }
        });
    }

    pub fn show_jobs(self, job: JobId) {
        self.bench.jobs.reveal(job);
        self.show_tab(AgentTab::Jobs);
    }

    fn show_tab(self, tab: AgentTab) {
        self.bench.tab.set(tab);
        self.bench.last.set(Side::Left);
    }

    fn show_view(self, view: View) {
        self.bench.view.set(view);
        self.bench.last.set(Side::Right);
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
    shown.show_view(View::Files);
}

const MIN: f64 = 320.0;
const MIN_END: f64 = 380.0;

/// Measure the row, not the window: the rail and any other neighbours take space too.
fn measure(room: RwSignal<bool>) -> NodeRef<html::Div> {
    let row = NodeRef::<html::Div>::new();
    row.on_load(move |element| {
        let observe = Closure::<dyn Fn(js_sys::Array)>::new(move |entries: js_sys::Array| {
            if let Ok(entry) = entries.get(0).dyn_into::<ResizeObserverEntry>() {
                // Allow for the handle (--sk-w-split) between the panes.
                let fits = entry.content_rect().width() >= MIN + MIN_END + 4.0;
                if fits != room.get_untracked() {
                    room.set(fits);
                }
            }
        });
        if let Ok(observer) = ResizeObserver::new(observe.as_ref().unchecked_ref()) {
            observer.observe(&element);
            let held = StoredValue::new_local((observer, observe));
            on_cleanup(move || held.with_value(|(observer, _)| observer.disconnect()));
        }
    });
    row
}

fn agent_tabs(shown: Shown) -> Signal<Vec<Tab>> {
    let live = shown.live;
    let counts = Memo::new(move |_| {
        let agent = shown.watched.get()?;
        live.snapshot.with(|snapshot| {
            let snapshot = snapshot.as_ref()?;
            let requests = (snapshot.requests.latest(&agent))
                .and_then(|latest| snapshot.requests.get(latest))
                .map_or(0, |request| request.number.0.get());
            let jobs = snapshot
                .views
                .jobs
                .get(&agent)
                .map_or(0, |tally| tally.roots);
            Some((requests, jobs))
        })
    });
    Signal::derive(move || {
        let (requests, jobs) = counts.get().unwrap_or_default();
        vec![
            Tab::new(AgentTab::Conversation.as_str(), "Conversation"),
            Tab {
                count: Some(requests),
                ..Tab::new(AgentTab::Requests.as_str(), "Requests")
            },
            Tab {
                count: Some(jobs),
                ..Tab::new(AgentTab::Jobs.as_str(), "Jobs")
            },
        ]
    })
}

#[component]
pub fn Workbench(room: RwSignal<bool>) -> impl IntoView {
    let shown = expect_context::<Shown>();
    let row = measure(room);
    let split = Memo::new(move |_| shown.mode.split());
    let live = shown.live;
    let bench = shown.bench;
    let dock = move || match bench.dock.get() {
        Some(px) => format!("0 1 {px}px"),
        None => "1 1 0".to_owned(),
    };
    let views = Memo::new(move |_| {
        let products = live
            .facts
            .with(|facts| facts.as_ref().map_or(0, |facts| facts.views.len()));
        [View::Agents, View::Files, View::Changes]
            .into_iter()
            .chain((0..products).map(View::Product))
            .collect::<Vec<_>>()
    });
    let workspace = bench.workspace;
    workspace.follow();
    let changed = Memo::new(move |_| workspace.diffed(<[_]>::len).unwrap_or(0) as u64);
    let agents = Memo::new(move |_| {
        live.outlines
            .with(|outlines| outlines.iter().count() as u64)
    });
    let right_tabs = Signal::derive(move || {
        let (titles, badge) = live.facts.with(|facts| match facts {
            Some(facts) => (facts.views.clone(), facts.catalog.profile.badge.clone()),
            None => (Vec::new(), None),
        });
        (views.get().into_iter())
            .map(|view| match view {
                View::Files => Tab::new(view.key(), "Files"),
                View::Changes => Tab {
                    count: Some(changed.get()),
                    ..Tab::new(view.key(), "Changes")
                },
                View::Agents => Tab {
                    count: Some(agents.get()),
                    ..Tab::new(view.key(), "Agents")
                },
                View::Product(at) => Tab {
                    badge: badge.clone(),
                    ..Tab::new(view.key(), titles.get(at).cloned().unwrap_or_default())
                },
            })
            .collect::<Vec<_>>()
    });
    let shown_view = Memo::new(move |_| {
        let view = bench.view.get();
        if views.with(|views| views.contains(&view)) {
            view
        } else {
            View::Agents
        }
    });
    let left_tabs = agent_tabs(shown);
    let tabs = Signal::derive(move || {
        let mut tabs = left_tabs.get();
        if !split.get() {
            let mut right = right_tabs.get().into_iter();
            // Agents follows Conversation in the single strip.
            tabs.splice(1..1, right.by_ref().take(1));
            tabs.extend(right);
        }
        tabs
    });
    let active = Signal::derive(move || {
        if shown.visible(Side::Left) {
            bench.tab.get().as_str().to_owned()
        } else {
            shown_view.get().key()
        }
    });
    let pick = move |key: String| {
        if let Some(tab) = AgentTab::parse(&key) {
            shown.show_tab(tab);
        } else if let Some(view) =
            views.with_untracked(|views| views.iter().copied().find(|view| view.key() == key))
        {
            shown.show_view(view);
        }
    };
    // A file's changes, and a changed file in the editor, each shown from the other view.
    let see = Callback::new(move |path: String| {
        workspace.reveal.set(Some(path));
        shown.show_view(View::Changes);
    });
    let edit = Callback::new(move |path: String| {
        workspace.open_file(root(shown).as_deref(), path);
        shown.show_view(View::Files);
    });
    view! {
        <div class="session-panes" class:session-split=split data-split node_ref=row
            style:--session-dock=dock style:--session-min-end=format!("{MIN_END}px")>
            <div class="session-dock">
                <Tabs tabs active on_pick=pick/>
                <Kept shown=Signal::derive(move || shown.visible(Side::Left)) class="session-agent">
                    <AgentPane/>
                </Kept>
            </div>
            <Kept shown=split class="session-handle">
                <SplitPane min=MIN min_end=MIN_END on_size=move |px| bench.dock.set(px)/>
            </Kept>
            <Kept shown=Signal::derive(move || shown.visible(Side::Right)) class="session-side">
                {move || split.get().then(|| view! {
                    <Tabs tabs=right_tabs active=Signal::derive(move || shown_view.get().key()) on_pick=pick/>
                })}
                <For each=move || views.get() key=|view| *view let(view)>
                    <Kept shown=Signal::derive(move || shown_view.get() == view) class="session-pane-view">
                        {match view {
                            View::Agents => view! { <AgentsView/> }.into_any(),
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
