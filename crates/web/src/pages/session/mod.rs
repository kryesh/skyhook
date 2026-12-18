//! A session joined for as long as it is shown. A chat reads in a column its reader may
//! narrow. A workbench shows one tab or two panes side by side as space and its reader's
//! preference allow.

mod agents;
mod asks;
mod changes;
mod composer;
mod files;
mod header;
mod jobs;
mod output;
mod paged;
mod pane;
mod pictures;
mod product;
mod requests;
mod state;
mod view_mode;
mod workbench;
mod workspace;

use std::collections::HashMap;

use leptos::prelude::*;
use leptos_router::{NavigateOptions, hooks::use_navigate};
use skyhook_base::enums::NamedEnum;
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::product::Presentation;
use skyhook_display::{HostId, Refusal, Site};

use crate::components::{FileLinks, FilePictures, Notice, NoticeTone};
use crate::listing::{
    Detail,
    host::{Host, HostState},
};
use crate::pages::shell::Held;

pub use state::{Live, Phase};

use asks::Asks;
use composer::Draft;
use pictures::{Pictures, Source};
use view_mode::ViewMode;
use workbench::{Side, View};

/// Only unfinished work belongs to the signed-in tab. The viewer, subscriptions and
/// transcript windows belong to a single visit.
#[derive(Clone, Copy)]
pub(super) struct Unfinished {
    owner: StoredValue<Owner>,
    sessions: StoredValue<HashMap<SessionId, Work>>,
}

#[derive(Clone, Copy)]
struct Work {
    draft: Draft,
    files: RwSignal<workspace::Opens, LocalStorage>,
    agent: StoredValue<Option<AgentId>>,
}

impl Unfinished {
    pub(super) fn new() -> Self {
        let sessions = StoredValue::new(HashMap::<SessionId, Work>::new());
        crate::page::protect(move || {
            sessions.with_value(|sessions| {
                sessions.values().any(|work| {
                    work.draft.unfinished() || work.files.with(workspace::Opens::unfinished)
                })
            })
        });
        Self {
            owner: StoredValue::new(Owner::new()),
            sessions,
        }
    }

    fn session(self, id: SessionId) -> Work {
        *self.sessions.write_value().entry(id).or_insert_with(|| {
            self.owner.with_value(|owner| {
                owner.with(|| Work {
                    draft: Draft::new(),
                    files: RwSignal::new_local(workspace::Opens::default()),
                    agent: StoredValue::new(None),
                })
            })
        })
    }
}

/// What the screen's parts read of the session shown.
#[derive(Clone, Copy)]
pub struct Shown {
    pub detail: Detail,
    pub live: Live,
    /// The session's root.
    pub root: Memo<Option<AgentId>>,
    /// The agent the pane shows.
    pub watched: Memo<Option<AgentId>>,
    /// The session reads as a chat.
    pub chat: Memo<bool>,
    /// The time live clocks read at, each second.
    pub now: Signal<i64>,
    pub asks: Asks,
    pub pending: asks::Pending,
    pub active_jobs: jobs::Active,
    pub cancels: Cancels,
    pub bench: Bench,
    /// How the screen is laid out now: a chat is read alone.
    mode: ViewMode,
    /// Where the session is rooted, as its row in the list says.
    pub site: Memo<Option<Site>>,
    /// The machine or terminal it is rooted on, as the hosts pushed tell it.
    pub host: Memo<Option<Host>>,
    /// The images of the session shown, held for the visit.
    pub pictures: Pictures,
}

/// The jobs whose cancelling is under way, held with the screen: a job takes no second
/// cancel until the first is answered, whichever card asked it.
#[derive(Clone, Copy)]
pub struct Cancels(RwSignal<std::collections::HashSet<skyhook_base::job::JobId>>);

impl Cancels {
    fn new() -> Self {
        Self(RwSignal::new(std::collections::HashSet::new()))
    }

    /// Cancel `job` on the viewer `live` is joined by, unless its cancelling is under way:
    /// `done` is told once it is cancelled, `refused` why it was not.
    pub fn cancel(
        self,
        live: Live,
        tasks: crate::page::Tasks,
        job: skyhook_base::job::JobId,
        refused: RwSignal<Option<String>>,
        done: impl FnOnce() + 'static,
    ) {
        if self.0.with_untracked(|held| held.contains(&job)) {
            return;
        }
        let Some(viewer) = live.viewer() else {
            refused.set(Some(Refusal::Disconnected.to_string()));
            return;
        };
        self.0.update(|held| {
            held.insert(job);
        });
        refused.set(None);
        tasks.spawn(async move {
            let cancelled = viewer.call(skyhook_display::CancelJob { job }).await;
            self.0.update(|held| {
                held.remove(&job);
            });
            match cancelled {
                Ok(_) => done(),
                Err(refusal) => refused.set(Some(refusal.to_string())),
            }
        });
    }
}

/// What the agent pane shows of the agent watched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
enum AgentTab {
    Conversation,
    Requests,
    Jobs,
}

/// What a person set of the screen for the session's visit, kept as the session is
/// joined again and dropped as the screen shows another session.
#[derive(Clone, Copy)]
pub struct Bench {
    /// Each pane keeps its selection. In a single pane the last selection wins.
    tab: RwSignal<AgentTab>,
    view: RwSignal<View>,
    last: RwSignal<Side>,
    dock: RwSignal<Option<f64>>,
    pub jobs: jobs::Choice,
    pub requests: requests::Choice,
    /// What its reader opened of each of the product's views.
    pub pages: product::Opened,
    pub workspace: workspace::Workspace,
}

impl Bench {
    fn new(live: Live, files: RwSignal<workspace::Opens, LocalStorage>) -> Self {
        Self {
            tab: RwSignal::new(AgentTab::Conversation),
            view: RwSignal::new(View::Agents),
            last: RwSignal::new(Side::Left),
            dock: RwSignal::new(None),
            jobs: jobs::Choice::new(),
            requests: requests::Choice::new(),
            pages: RwSignal::new(std::collections::HashMap::new()),
            workspace: workspace::Workspace::new(live, files),
        }
    }
}

#[component]
pub fn Session() -> impl IntoView {
    let held = expect_context::<Held>();
    // Bind the visit to the identity that opened it, including during teardown when the
    // address already names the next session.
    move || held.detail.get().map(|detail| visit(held, detail))
}

fn visit(held: Held, detail: Detail) -> impl IntoView {
    let id = detail.id;
    let work = expect_context::<Unfinished>().session(id);
    let live = Live::new(work.agent.get_value(), work.draft);
    // Held while the screen shows it, and again as the connection comes back; one just
    // opened here is taken as it was opened.
    Effect::new(move |_| {
        let sessions = held.link.0.get();
        let opened = held.opened.try_update_value(Option::take).flatten();
        let opened = opened
            .filter(|(opened, _)| *opened == id)
            .map(|(_, viewer)| viewer);
        match sessions {
            Some(sessions) => live.hold(sessions, id, opened),
            None => live.stop(),
        }
    });
    on_cleanup(move || {
        work.agent.set_value(live.watched.get_untracked());
        live.stop();
    });
    let root = Memo::new(move |_| live.facts.with(|facts| Some(facts.as_ref()?.root.clone())));
    let watched = Memo::new(move |_| live.watched.get().or_else(|| root.get()));
    let actual = Memo::new(move |_| live.facts.with(|facts| facts.as_ref().map(Detail::from)));
    let navigate = use_navigate();
    Effect::new(move |_| {
        if let Some(actual) = actual.get()
            && held.detail.get() == Some(detail)
            && detail.presentation != actual.presentation
        {
            navigate(
                &format!("/{actual}"),
                NavigateOptions {
                    replace: true,
                    ..Default::default()
                },
            );
        }
    });
    let chat =
        Memo::new(move |_| actual.get().unwrap_or(detail).presentation == Presentation::Chat);
    let now = held.now;
    let phone = crate::components::narrow();
    // The row can disappear before DELETE answers. Keep the header and its request
    // alive until the answer arrives.
    let deleting = RwSignal::new(false);
    // The screen is drawn again only as the session comes to be refused or not, never as
    // it is observed again.
    let refused = Memo::new(move |_| match live.phase.get() {
        Phase::Refused(refused) if !deleting.get() && !held.outdated.get() => Some(refused),
        _ => None,
    });
    // Listed once and then not, it was deleted: it reads as a session that is not kept.
    let seen = StoredValue::new(false);
    Effect::new(move |_| match held.listed() {
        Some(true) => seen.set_value(true),
        Some(false) if seen.get_value() => {
            live.stop();
            let gone = Refusal::NotKept(id).to_string();
            live.phase.set(Phase::Refused(gone));
        }
        _ => {}
    });
    let bench = Bench::new(live, work.files);
    let site = Memo::new(move |_| held.shown(|row| row.site.clone()));
    let host = Memo::new(move |_| {
        let host = site.with(|site| site.as_ref()?.host())?;
        held.hosts.held.with(|hosts| {
            let hosts = hosts.as_ref()?;
            match host {
                HostId::Machine(id) => {
                    let machine = hosts.machines.iter().find(|machine| machine.id == id)?;
                    Some(Host::machine(machine, 0))
                }
                HostId::Client(id) => {
                    let client = hosts.clients.iter().find(|client| client.id == id)?;
                    Some(Host::client(client, 0))
                }
            }
        })
    });
    // Whether the session's host can be reached, as the hosts pushed tell it: one not
    // known to be offline is taken as reachable, as a session rooted in the server's own
    // place or in scratch always is.
    Effect::new(move |_| {
        let unreached = host.with(|host| match host {
            Some(host) if host.state != HostState::Online => Some(unreached(&host.name)),
            _ => None,
        });
        live.unreached.set(unreached);
    });
    let mode = ViewMode::read(detail.presentation);
    let pictures = Pictures::new(live);
    let asks = Asks::new();
    provide_context(FilePictures(Callback::new(move |path| {
        pictures.shown(Source::File(path))
    })));
    let shown = Shown {
        detail,
        live,
        root,
        watched,
        chat,
        now,
        asks,
        pending: asks::Pending::of(live, asks),
        active_jobs: jobs::Active::new(live, watched),
        cancels: Cancels::new(),
        bench,
        mode,
        site,
        host,
        pictures,
    };
    provide_context(shown);
    // A chat has no view of its files.
    let open =
        Callback::new(move |(path, line): (String, _)| workbench::open_path(shown, &path, line));
    provide_context(FileLinks(Signal::derive(move || {
        (!chat.get()).then_some(open)
    })));
    let body = move || {
        match refused.get() {
            Some(refused) => view! {
                <div class="session-notice"><Notice tone=NoticeTone::Bad lines=vec![refused]/></div>
            }
            .into_any(),
            None => view! {
                <header::SessionHeader deleting/>
                {move || (!chat.get()).then(|| view! { <asks::InlineAsks/> })}
                {match mode {
                    ViewMode::Chat(_) => view! { <pane::AgentPane/> }.into_any(),
                    ViewMode::Workbench { room, .. } => view! { <workbench::Workbench room/> }.into_any(),
                }}
                // A phone asks in a sheet over the screen, not in the conversation's foot.
                {move || phone.get().then(|| view! { <asks::PromptSheet/> })}
            }
            .into_any(),
        }
    };
    view! {
        <div class="session" class:session-chat=chat>{body}</div>
    }
}

/// Why the host named `name` cannot be reached, in the server's words.
fn unreached(name: &str) -> String {
    match name.parse::<skyhook_config::target::MachineName>() {
        Ok(name) => Refusal::Offline(name).to_string(),
        Err(_) => skyhook_display::Closure::MachineStopped.to_string(),
    }
}
