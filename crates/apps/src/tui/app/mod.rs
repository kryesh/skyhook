use crate::tui::format;
use events::Gesture;
pub use events::{Hit, Operation, Work};
pub use input::{InputTarget, StartOn};
use lifecycle::{Claim, Creation};
use line::Ask;
pub use menus::{Emphasis, ItemRef, Menu, MenuId, MenuKind, MenuLayout, SavedStatus, SessionRef};
use prompts::UiPrompt;
pub use queue::{Paused, QueuedInput, QueuedInputId};
use skyhook_display::config::mode::ModeName;
use skyhook_display::interaction::ApprovalMode;
use skyhook_display::provider::model::ModelRef;
use std::cell::Cell;
mod commands;
mod events;
mod extensions;
pub use extensions::Shown;
mod input;
mod lifecycle;
mod observation;
use observation::ActiveObservation;
pub use observation::PreparedObservation;
mod menus;
mod output;
mod pages;
mod projection;
pub use prompts::{QuestionPage, TabState};
mod line;
#[cfg(test)]
pub(super) mod played;
mod prompts;
mod queue;
mod scope;
mod scroll;
mod session;
mod tree;
pub use session::{HostRequest, Peer, PeerSession, SlotKey};

use super::{
    composer::{Composer, Submission},
    model::{self, Entry, OutputStore, Projection, Tab, Ticket, Views},
    viewport::Viewport,
};
use crate::state::Prefs;
use crossterm::event::KeyEvent;
#[cfg(test)]
use ratatui::layout::Rect;
use skyhook::display::{Sessions, local};
use skyhook_display::identity::{AgentId, HostName, SessionId};
use skyhook_display::session::{ObservationSnapshot, SessionTitle};
use skyhook_display::tool::policy::ModeCapabilities;
use skyhook_display::{Attendance, Catalog, DraftCatalog, Refusal, wire::ViewerRequest};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

/// Characters of text kept for a session title or a menu row.
const TITLE_CHARS: usize = 100;
/// Rows a mouse wheel step scrolls.
const SCROLL_STEP: isize = 3;
/// How long a toast stays up.
const TOAST_TTL: Duration = Duration::from_secs(2);
/// Pasted text with more lines than this becomes one inline paste item.
const PASTE_COLLAPSE_LINES: usize = 12;

/// The pane that takes the keys while no menu or prompt does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pane {
    Composer,
    Tree,
    Content,
    /// The draft's scope panel above the conversation.
    Scope,
}
fn draft_root() -> AgentId {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = SessionId::generate().unwrap_or_else(|_| {
        SessionId::from_bytes(
            u128::from(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)).to_be_bytes(),
        )
    });
    AgentId::root(id)
}

/// What each draft of the terminal opens from, shared by every open session: what each
/// session it creates blocks, its command line's, and the catalog of a draft so blocked,
/// asked as the terminal starts and again whenever it may no longer hold. A session it
/// resumes or joins keeps its own.
pub struct Drafts {
    product: HostName,
    blocked: ModeCapabilities,
    catalog: std::cell::RefCell<Arc<DraftCatalog>>,
}

impl Drafts {
    /// What the drafts of `product`'s sessions in `sessions` blocking `blocked` open from.
    pub async fn ask(
        sessions: &Sessions,
        product: &HostName,
        blocked: ModeCapabilities,
    ) -> Result<Self, Refusal> {
        let catalog = crate::catalog(sessions, product, Attendance::Attended, &blocked);
        let catalog = std::cell::RefCell::new(Arc::new(catalog.await?));
        let product = product.clone();
        Ok(Self {
            product,
            blocked,
            catalog,
        })
    }

    pub fn catalog(&self) -> Arc<DraftCatalog> {
        self.catalog.borrow().clone()
    }

    /// The drafts' catalog asked again of `sessions`, as it is configured now.
    fn asked_again(
        &self,
        sessions: &Sessions,
    ) -> impl Future<Output = Result<DraftCatalog, Refusal>> + Send + 'static {
        let (sessions, product) = (sessions.clone(), self.product.clone());
        let blocked = self.blocked.clone();
        async move { crate::catalog(&sessions, &product, Attendance::Attended, &blocked).await }
    }
}

/// Recall that started from an empty draft; editing the recalled text ends it.
struct HistoryBrowse {
    index: usize,
    /// Empty, but its undo history comes back with it.
    draft: Composer,
    /// The composer revision the recalled entry was set at.
    revision: u64,
}

/// A draft becomes a session with its first submission or script; the draft's
/// root identity then names what was noticed before the session existed.
enum Phase {
    Draft {
        root: AgentId,
        creation: Creation,
    },
    Open {
        observation: ActiveObservation,
        /// Where what the app tells and asks of its session is sent, in order.
        line: mpsc::UnboundedSender<Ask>,
        claim: Claim,
    },
}
impl Phase {
    /// What a session in this phase is offered: the drafts' until it opens, then its own.
    fn catalog(&self, drafts: &Drafts) -> Arc<Catalog> {
        match self {
            Self::Draft { .. } => drafts.catalog().catalog.clone(),
            Self::Open { observation, .. } => observation.viewer.facts().catalog.clone(),
        }
    }

    fn open(observation: ActiveObservation, tx: mpsc::UnboundedSender<Work>) -> Self {
        let line = line::open(observation.viewer.clone(), tx);
        Self::Open {
            observation,
            line,
            claim: Claim::Free,
        }
    }
}

/// Whether the slot runs, is shutting its session down, or has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Running,
    Stopping,
    Stopped,
}

pub struct App {
    phase: Phase,
    /// What this app's session was, or will be, opened from.
    pub sessions: Sessions,
    /// The directory the terminal runs in: its own files are attached from there.
    pub workspace: Rc<Path>,
    /// UI-only choice, captured by each submitted user message.
    pub model: ModelRef,
    /// UI-only choice like `model`; a new session starts in it.
    pub mode: ModeName,
    /// The approval mode chosen for the run of the terminal, shared by every open session:
    /// its drafts' catalog's when the terminal starts, none where it offers no choice. A
    /// session this terminal creates runs in it: its opening names it, and one chosen
    /// after the opening was sent is set as the session starts. A session joined or
    /// resumed keeps its own.
    approvals: Rc<Cell<Option<ApprovalMode>>>,
    drafts: Rc<Drafts>,
    /// The state file's settings, as the process last saved them: shared by every
    /// open session.
    pub prefs: Rc<Prefs>,
    pub snapshot: ObservationSnapshot,
    pub projection: Projection,
    /// The viewed agent's tab, loaded around the view; none while out of view.
    pub window: Option<model::Window>,
    pub selected: AgentId,
    /// Shared across agents; reading and expansion state remain in `views`.
    pub tab: Tab,
    pub panel: Shown,
    pub(crate) extensions: extensions::Extensions,
    pub views: Views,
    pub focus: Pane,
    pub tree_cursor: usize,
    pub tree_view: Viewport,
    pub editor: Composer,
    pub history: Vec<String>,
    history_browse: Option<HistoryBrowse>,
    /// What the session has not been given, in order.
    pub queue: VecDeque<QueuedInput>,
    next_queued_id: u64,
    /// Batches sent to the session, until it shows them.
    sending: VecDeque<queue::Sending>,
    /// Rows the session refused, never sent again, in the order they were queued: the
    /// composer's once every batch on its way is answered.
    refused: Vec<QueuedInput>,
    /// Busy until the snapshot reaches this revision, from which it shows the work a
    /// continuation set running.
    activity_revision: u64,
    /// Why queue delivery is paused, if it is.
    pub paused: Option<Paused>,
    pub prompts: VecDeque<UiPrompt>,
    /// The factory's form, edited while the draft is written, then frozen in view.
    pub scope: Option<scope::ScopePanel>,
    /// The menu over the conversation, which takes the keys.
    pub menu: Option<Menu>,
    /// Taken by the host after each event.
    pub host: Option<HostRequest>,
    /// Every open session not closing, this one included; kept current by the host.
    pub peers: Vec<Peer>,
    /// This session as the others last saw it, and what that was drawn from.
    peer: Option<(session::PeerKey, Peer)>,
    next_menu_id: MenuId,
    // Pending attachment reads belong to one composer draft, not the next submission/session.
    // Local edits, clear, and composer-only history navigation preserve it.
    draft_ticket: Ticket,
    // UI-only notices, including startup diagnostics and failed status writes.
    unsaved_status: Vec<model::UnsavedStatus>,
    /// The session's title as the session list shows it.
    pub title: Option<SessionTitle>,
    title_ticket: Ticket,
    /// The agent whose grants the session was last asked for, and its answer once it
    /// lands.
    grants: Option<(session::GrantsKey, Option<skyhook_display::AgentGrants>)>,
    pub stage: Stage,
    pub details: bool,
    pub outputs: OutputStore,
    /// Held by each task the session stays open for: an export or the activation of a
    /// picked model.
    tasks: std::sync::Arc<()>,
    pub tx: mpsc::UnboundedSender<Work>,
    pub leader: Option<KeyEvent>,
    pub toast: Option<(String, Instant)>,
    pub dirty: bool,
    pub content_dirty: bool,
    /// The composer's first shown row while scrolled away from the cursor; none
    /// follows the cursor.
    pub composer_scroll: Option<usize>,
    pub(super) content_cache: model::ContentCache,
    pub tick_count: usize,
    /// The wall time timings are shown at, advanced each tick.
    pub clock: format::Clock,
    pub clipboard: Option<String>,
    pub selection: Option<super::render::Selection>,
    gesture: Gesture,
    pub hover: Option<(u16, u16)>,
    pub render: super::render::RenderState,
    /// What the viewed tab's window reads and keeps.
    pub budget: model::Budget,
    /// Every record observed, in order, for tests to read what the session journaled.
    #[cfg(test)]
    pub journal: Vec<std::sync::Arc<skyhook_display::session::EventRecord>>,
}
impl App {
    pub fn entries(&self) -> &[Entry] {
        self.content_cache.entries()
    }

    /// What its session is offered: its product, models, modes and MCP servers; a
    /// draft's, until the session it is written for opens.
    pub fn catalog(&self) -> Arc<Catalog> {
        self.phase.catalog(&self.drafts)
    }

    fn advance_draft(&mut self) {
        self.draft_ticket = Ticket::default();
    }

    fn replace_draft(&mut self, submission: Submission) {
        self.advance_draft();
        self.editor.set_submission(submission);
        self.history_browse = None;
    }

    /// Call `op` of the session off the event loop; what `reply` makes of its answer
    /// returns as work. Nothing is called before the session exists.
    fn call<O>(
        &self,
        op: O,
        reply: impl FnOnce(Result<O::Reply, Refusal>) -> Option<Work> + Send + 'static,
    ) -> Option<tokio::task::JoinHandle<()>>
    where
        O: skyhook_display::Perform<local::Viewer> + Into<ViewerRequest>,
    {
        let (viewer, tx) = (self.viewer()?.clone(), self.tx.clone());
        Some(tokio::spawn(async move {
            if let Some(work) = reply(viewer.call(op).await) {
                let _ = tx.send(work);
            }
        }))
    }

    /// Save the preferences as they are now; a failure toasts what it saved.
    fn save_prefs(&mut self, what: &'static str) {
        let tx = self.tx.clone();
        self.prefs.save(move |saved| {
            if let Err(error) = saved {
                let _ = tx.send(Work::Toast(format!("Could not save {what}: {error}")));
            }
        });
    }

    /// A new session starts on `model` and in `mode` where its catalog offers them,
    /// and on its defaults otherwise, and in the drafts' approval mode. An opened
    /// session's root keeps its own model, and its own mode where the session still
    /// offers it. Each session it creates is drafted as `drafts` says.
    pub fn new(
        observation: Option<PreparedObservation>,
        sessions: Sessions,
        workspace: Rc<Path>,
        selection: (Option<&ModelRef>, Option<&ModeName>),
        prefs: Rc<Prefs>,
        drafts: Drafts,
        tx: mpsc::UnboundedSender<Work>,
    ) -> Self {
        let approvals = Rc::new(Cell::new(drafts.catalog().catalog.approvals));
        let shared = (approvals, Rc::new(drafts));
        Self::sharing(
            observation,
            sessions,
            workspace,
            selection,
            prefs,
            shared,
            tx,
        )
    }

    /// [`App::new`], its new sessions opening in the approval mode `approvals` holds, and
    /// each session it creates drafted as `drafts` says.
    fn sharing(
        observation: Option<PreparedObservation>,
        sessions: Sessions,
        workspace: Rc<Path>,
        (model, mode): (Option<&ModelRef>, Option<&ModeName>),
        prefs: Rc<Prefs>,
        (approvals, drafts): (Rc<Cell<Option<ApprovalMode>>>, Rc<Drafts>),
        tx: mpsc::UnboundedSender<Work>,
    ) -> Self {
        let draft = observation.is_none();
        let mut scope = None;
        let (phase, snapshot, projection, window, budget) = match observation {
            Some(PreparedObservation {
                active,
                scope: opened,
                budget,
                shown:
                    observation::Shown {
                        snapshot,
                        projection,
                        window,
                        ..
                    },
            }) => (
                {
                    scope = opened.and_then(scope::ScopePanel::sent);
                    Phase::open(active, tx.clone())
                },
                *snapshot,
                *projection,
                window.map(|window| *window),
                budget,
            ),
            None => (
                Phase::Draft {
                    root: draft_root(),
                    creation: Creation::Idle,
                },
                ObservationSnapshot::default(),
                Projection::empty(&drafts.catalog().catalog.profile.host),
                None,
                model::Budget::DEFAULT,
            ),
        };
        let selected = match &phase {
            Phase::Draft { root, .. } => root.clone(),
            Phase::Open { observation, .. } => observation.viewer.facts().root.clone(),
        };
        // An open session's root then selects what its outline says it runs in.
        let drafted = drafts.catalog();
        let mut app = Self {
            model: drafted.model_of(model).clone(),
            mode: drafted.default_mode.clone(),
            approvals,
            drafts,
            prefs,
            phase,
            sessions,
            workspace,
            snapshot,
            projection,
            window,
            selected: selected.clone(),
            tab: Tab::default(),
            panel: Shown::Transcript,
            extensions: Default::default(),
            views: Views::default(),
            focus: Pane::Composer,
            tree_cursor: 0,
            tree_view: Viewport::default(),
            editor: Composer::default(),
            history: vec![],
            history_browse: None,
            queue: VecDeque::new(),
            next_queued_id: 0,
            sending: VecDeque::new(),
            refused: Vec::new(),
            activity_revision: 0,
            paused: None,
            prompts: VecDeque::new(),
            scope,
            menu: None,
            host: None,
            peers: Vec::new(),
            peer: None,
            next_menu_id: MenuId::default(),
            draft_ticket: Ticket::default(),
            unsaved_status: Vec::new(),
            title: None,
            title_ticket: Ticket::default(),
            grants: None,
            stage: Stage::Running,
            details: false,
            outputs: OutputStore::default(),
            tasks: Default::default(),
            tx: tx.clone(),
            leader: None,
            toast: None,
            dirty: true,
            content_dirty: true,
            composer_scroll: None,
            content_cache: model::ContentCache::default(),
            tick_count: 0,
            clock: format::Clock::now(),
            clipboard: None,
            selection: None,
            gesture: Gesture::Released,
            hover: None,
            render: super::render::RenderState::new(selected, tx),
            budget,
            #[cfg(test)]
            journal: Vec::new(),
        };
        app.refresh();
        app.sync_prompts();
        if let Some(mode) = mode {
            app.select_mode(mode);
        }
        let mut agents = app.projection.agents.iter();
        let root = agents.find(|agent| agent.id == app.selected);
        if let Some(root) = root {
            app.model = root.outline.model.clone();
            if let Some(mode) = root.outline.mode.clone() {
                app.select_mode(&mode);
            }
        }
        app.show_warnings(&[]);
        app.load_title();
        if draft {
            app.open_scope_panel();
        }
        app
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::state::{self, SavedState};
    use crate::tests::CONFIG;
    pub(super) use crate::tests::bounded;
    use crate::tui::model::View;
    use crossterm::event::Event;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers as M;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEventKind;
    pub(super) use serde_json::json;
    use skyhook::agent::QuestionError;
    use skyhook::agent::SessionHandle;
    use skyhook::display::Viewer;
    use skyhook_display::Attendance::Attended;
    pub(super) use skyhook_display::agent::{
        Question, QuestionAnswer, QuestionOption, QuestionReply,
    };
    use skyhook_display::session::SessionEvent;
    use skyhook_display::session::{ObservedEvent, RuntimeEvent};
    use skyhook_display::{
        CancelJob, Load, Loaded, Note, Noted, Opening, Outcome, Outline, Read, Refusal, Scripted,
        Shutdown, StartScript, Update, Want,
    };
    use skyhook_media::Attachment;
    use skyhook_worker::job::JobId;
    use std::sync::Arc;

    impl App {
        /// A new session opened from what this app opens its sessions from, as the
        /// launch selected its root.
        pub(crate) async fn create(&self) -> Viewer {
            let mut opening = new_session(&self.sessions).await;
            if let Opening::New { mode, .. } = &mut opening {
                *mode = Some(self.mode.clone());
            }
            bounded(self.sessions.open(opening)).await.unwrap()
        }

        /// The saved session `session`, opened from what this app opens its sessions
        /// from.
        pub(crate) async fn resume(&self, session: SessionId) -> Viewer {
            let opening = Opening::resume(session, Attended);
            bounded(self.sessions.open(opening)).await.unwrap()
        }
    }

    /// Where `app`'s sessions are kept.
    pub(crate) fn sessions_directory(app: &App) -> std::path::PathBuf {
        crate::workspace::sessions(&app.workspace)
    }

    pub(crate) use crate::tests::{new_session, served, sessions_of};

    impl App {
        /// Open this app's next sessions as `product`'s, configured by `yaml`, its drafts
        /// asked again.
        pub(crate) async fn relaunch(
            &mut self,
            product: &(impl skyhook::product::Product<Launch = ()> + Clone),
            yaml: &str,
        ) {
            self.sessions = sessions_of(product, &self.workspace, yaml).await;
            let (host, blocked) = (product.profile().host, self.drafts.blocked.clone());
            let drafts = Drafts::ask(&self.sessions, &host, blocked);
            self.drafts = Rc::new(bounded(drafts).await.unwrap());
        }

        /// [`App::relaunch`] as Skyhook, its root in the default mode.
        pub(crate) async fn reconfigure(&mut self, yaml: &str) {
            self.relaunch(&skyhook::product::Skyhook, yaml).await
        }
    }

    /// What the drafts of the product `sessions` offer first open from, blocking
    /// `blocked`.
    pub(crate) async fn drafts_blocking(sessions: &Sessions, blocked: ModeCapabilities) -> Drafts {
        let product = &sessions.offered()[0].profile.host;
        bounded(Drafts::ask(sessions, product, blocked))
            .await
            .unwrap()
    }

    /// [`drafts_blocking`] nothing.
    pub(crate) async fn drafts(sessions: &Sessions) -> Drafts {
        drafts_blocking(sessions, ModeCapabilities::empty()).await
    }

    pub(in super::super) async fn draft_fixture() -> (tempfile::TempDir, App) {
        let root = tempfile::tempdir().unwrap();
        let skyhook = skyhook::product::Skyhook;
        let sessions = sessions_of(&skyhook, root.path(), CONFIG).await;
        let (tx, _) = mpsc::unbounded_channel();
        let general = "general".parse().unwrap();
        let (prefs, _) = Prefs::load(root.path(), "state.json");
        let prefs = Rc::new(prefs);
        let workspace = std::fs::canonicalize(root.path()).unwrap().into();
        let drafts = drafts(&sessions).await;
        let app = App::new(
            None,
            sessions,
            workspace,
            (None, Some(&general)),
            prefs,
            drafts,
            tx,
        );
        // Unit fixtures must not change the user's global model preference.
        let mut saved = app.prefs.saved.borrow_mut();
        saved.model = Some("test/first".parse().unwrap());
        saved.mode = Some("general".parse().unwrap());
        drop(saved);
        (root, app)
    }
    pub(in super::super) async fn fixture() -> (tempfile::TempDir, App) {
        fixture_within(model::Budget::DEFAULT).await
    }
    /// [`fixture`], its windows reading and keeping `budget`.
    pub(in super::super) async fn fixture_within(
        budget: model::Budget,
    ) -> (tempfile::TempDir, App) {
        let (root, mut app) = draft_fixture().await;
        app.budget = budget;
        let viewer = app.create().await;
        attach(&mut app, viewer).await;
        (root, app)
    }
    /// An app open on a played session that approves every call, and the session, which
    /// [`asking`] asks through.
    pub(crate) async fn asking_fixture() -> (tempfile::TempDir, App, SessionHandle) {
        let (root, app, _, session) = played::played_fixture().await;
        (root, app, session)
    }
    /// Shut `app`'s session down, as leaving it does.
    pub(crate) async fn shut_down(app: &App) {
        shutdown(app.viewer().expect("an open session")).await;
    }
    /// Stop `viewer`'s session, releasing it to be opened again.
    pub(crate) async fn shutdown(viewer: &Viewer) {
        bounded(viewer.call(Shutdown)).await.unwrap();
    }
    /// Leave `message` in `agent`'s conversation as a status of `viewer`'s session.
    pub(crate) async fn record_status(
        viewer: &Viewer,
        agent: AgentId,
        message: String,
    ) -> Result<Noted, Refusal> {
        viewer.call(Note { agent, message }).await
    }
    /// Run `source` on `viewer`'s session as a host script, to its end.
    pub(crate) async fn execute(
        viewer: &Viewer,
        source: impl Into<String>,
    ) -> Result<skyhook_display::job::JobEnd, Refusal> {
        let source = source.into();
        let Scripted { job } = viewer.call(StartScript { source }).await?;
        Ok(viewer.call(Outcome { job }).await?.end)
    }
    /// Cancel `job` of `viewer`'s session.
    pub(crate) async fn cancel_job(
        viewer: &Viewer,
        job: JobId,
    ) -> Result<skyhook_display::job::JobState, Refusal> {
        viewer.call(CancelJob { job }).await
    }
    /// A session that approves every tool call, attached.
    pub(crate) async fn approving_fixture() -> (tempfile::TempDir, App) {
        let (root, mut app) = draft_fixture().await;
        app.reconfigure(&format!("{CONFIG}default_approvals: allow\n"))
            .await;
        let viewer = app.create().await;
        attach(&mut app, viewer).await;
        (root, app)
    }
    /// Load `job`'s output as the UI does, shown or not.
    pub(crate) async fn fetch_output(app: &mut App, job: JobId) {
        let mut rx = capture_work(app);
        draw(app);
        // A no-op once drawing began this job's load.
        app.fetch_output(job);
        loop {
            let work = recv(&mut rx).await;
            let loaded = matches!(&work, Work::Output { attempt, .. } if attempt.job() == job);
            app.work(work);
            if loaded {
                break;
            }
        }
    }
    /// `viewer`'s session observed, as opening it reads it.
    pub(crate) async fn prepared(viewer: Viewer) -> PreparedObservation {
        prepared_within(viewer, model::Budget::DEFAULT).await
    }
    /// [`prepared`], its windows reading and keeping `budget`.
    async fn prepared_within(viewer: Viewer, budget: model::Budget) -> PreparedObservation {
        crate::tests::bounded(PreparedObservation::load(viewer, budget))
            .await
            .unwrap()
    }
    /// Every record `viewer`'s session journaled, in order, read page by page.
    pub(crate) async fn journal(
        viewer: &Viewer,
    ) -> Vec<std::sync::Arc<skyhook_display::session::EventRecord>> {
        crate::tests::bounded(async {
            let agents = viewer.call(Outline).await.unwrap().agents;
            let mut records = Vec::new();
            for agent in agents.agents {
                let mut page = Some(skyhook_display::session::Page::First);
                let size = model::Budget::DEFAULT.page;
                while let Some(read) = page {
                    let load = Load {
                        agent: agent.agent.clone(),
                        want: Want::Transcript(read),
                        page: size,
                        list: size,
                    };
                    let Loaded { read, .. } = viewer.call(load).await.unwrap();
                    let Read::Transcript(_, read) = read else {
                        panic!("a transcript page");
                    };
                    page = (read.records.len() == size).then(|| {
                        skyhook_display::session::Page::After(read.first + size as u64 - 1)
                    });
                    records.extend(read.records);
                }
            }
            records.sort_unstable_by_key(|record| record.sequence);
            records
        })
        .await
    }
    /// What the app shows of one agent's conversation, read whole from a store.
    pub(crate) struct Whole {
        pub(crate) live: skyhook_display::session::ObservationSnapshot,
        pub(crate) window: model::Window,
        pub(crate) projection: Projection,
        pub(crate) catalog: Arc<Catalog>,
    }

    impl Whole {
        /// The entries a fresh build shows, every detail `open` or none.
        pub(crate) fn entries(&self, outputs: &OutputStore, open: bool) -> Vec<Entry> {
            let view = View::default();
            let presentation = model::EntryView {
                agent: &self.window.agent,
                tab: self.window.tab,
                view: &view,
                all_details: open,
                today: Default::default(),
                scope: None,
            };
            model::entries(self.inputs(presentation, outputs), true)
        }

        pub(crate) fn inputs<'a>(
            &'a self,
            presentation: model::EntryView<'a>,
            outputs: &'a OutputStore,
        ) -> model::Inputs<'a> {
            model::Inputs {
                live: &self.live,
                window: &self.window,
                projection: &self.projection,
                presentation,
                outputs,
                unsaved: &[],
                catalog: &self.catalog,
            }
        }
    }

    /// What `app` shows of `agent`'s conversation, read whole from its session's
    /// store: its live slice, every page of it, and every agent's summary.
    pub(crate) async fn read(app: &App, agent: &AgentId) -> Whole {
        crate::tests::bounded(async {
            let viewer = app.viewer().unwrap();
            let prepared = prepared(viewer.clone()).await;
            let (window, read) = pages::whole(viewer, agent).await.unwrap();
            let mut projection = *prepared.shown.projection;
            projection.read(read);
            Whole {
                live: *prepared.shown.snapshot,
                window,
                projection,
                catalog: app.catalog().clone(),
            }
        })
        .await
    }

    /// The viewed conversation as a fresh build shows it once `app` has applied every
    /// record: its pages read whole from the store, beside what `app` holds live.
    pub(crate) async fn whole_entries(app: &mut App, details: bool) -> Vec<Entry> {
        let viewer = app.viewer().unwrap().clone();
        let newest = journal(&viewer).await.last().map(|record| record.sequence);
        let applied = |app: &App| Some(app.snapshot.applied) >= newest;
        played::observe_until(app, applied).await;
        let mut read = read(app, &app.selected).await;
        read.live = app.snapshot.clone();
        read.entries(&app.outputs, details)
    }
    /// Observe the session again as a lagged app does, installing what it reads.
    pub(crate) async fn resubscribed(app: &mut App) {
        let mut rx = capture_work(app);
        app.resubscribe();
        bounded(async {
            loop {
                let work = rx.recv().await.expect("work channel open");
                let observed = matches!(work, Work::Observed { .. });
                app.work(work);
                if observed {
                    break;
                }
            }
        })
        .await;
    }
    /// `viewer`'s session attached to `app`, its windows reading and keeping `app`'s
    /// budget.
    pub(crate) async fn attach(app: &mut App, viewer: Viewer) {
        let observation = prepared_within(viewer, app.budget).await;
        *app = app.sibling(Some(observation), app.sessions.clone(), app.tx.clone());
    }
    /// A 1x1 PNG.
    pub(super) fn png() -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(1, 1)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }
    /// An image attachment of [`png`].
    pub(super) async fn png_attachment(name: &str) -> Attachment {
        Attachment::Image {
            file: Some(name.into()),
            image: skyhook_media::Image::decode(png()).await.unwrap(),
        }
    }
    /// The entries a fresh build of `app`'s view shows from what the app holds.
    pub(crate) fn fresh(app: &App) -> Vec<Entry> {
        let view = View::default();
        let presentation = model::EntryView {
            agent: &app.selected,
            tab: app.tab,
            view: app.viewed().unwrap_or(&view),
            all_details: app.details,
            today: app.clock.day(),
            scope: None,
        };
        let inputs = model::Inputs {
            live: &app.snapshot,
            window: app.window.as_ref().expect("a viewed window"),
            projection: &app.projection,
            presentation,
            outputs: &app.outputs,
            unsaved: &app.unsaved_status,
            catalog: &app.catalog(),
        };
        model::entries(inputs, true)
    }
    /// An app of its own viewing the `tab` of `viewer`'s session, its first page loaded.
    pub(crate) async fn viewing(viewer: &Viewer, tab: Tab) -> (tempfile::TempDir, App) {
        viewing_within(viewer, tab, model::Budget::DEFAULT).await
    }
    /// [`viewing`], its windows reading and keeping `budget`.
    pub(crate) async fn viewing_within(
        viewer: &Viewer,
        tab: Tab,
        budget: model::Budget,
    ) -> (tempfile::TempDir, App) {
        let (root, mut app) = draft_fixture().await;
        app.budget = budget;
        attach(&mut app, viewer.clone()).await;
        app.tab = tab;
        settled(&mut app).await;
        (root, app)
    }
    /// Draw until the viewed tab has loaded what the view shows, applying the work
    /// its loads send.
    pub(crate) async fn settled(app: &mut App) {
        let mut rx = capture_work(app);
        bounded(async {
            loop {
                draw(app);
                if !app.window.as_ref().is_some_and(model::Window::loading) {
                    break;
                }
                let work = rx.recv().await.expect("work channel open");
                app.work(work);
            }
        })
        .await;
    }
    /// Ask the session what `app`'s viewed agent holds, as drawing the sidebar does,
    /// and apply its answer.
    pub(crate) async fn grants_read(app: &mut App) {
        let mut work = capture_work(app);
        app.grants = None;
        app.read_grants();
        bounded(async {
            while app.grants().is_none() {
                let work = work.recv().await.expect("work channel open");
                app.work(work);
            }
        })
        .await;
    }
    /// What `app` sends as work from now on, its line opened again to report there.
    pub(crate) fn capture_work(app: &mut App) -> mpsc::UnboundedReceiver<Work> {
        let (tx, rx) = mpsc::unbounded_channel();
        app.tx = tx;
        if let Phase::Open {
            observation, line, ..
        } = &mut app.phase
        {
            *line = line::open(observation.viewer.clone(), app.tx.clone());
        }
        rx
    }
    /// Hold what `app` tells and asks of its session until `release` is sent, then pass
    /// it on in order.
    pub(crate) fn hold_line(app: &mut App) -> tokio::sync::oneshot::Sender<()> {
        let (held, mut asked) = mpsc::unbounded_channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let Phase::Open { line, .. } = &mut app.phase else {
            panic!("an open session");
        };
        let line = std::mem::replace(line, held);
        tokio::spawn(async move {
            let _ = released.await;
            while let Some(ask) = asked.recv().await {
                let _ = line.send(ask);
            }
        });
        release
    }
    /// Observe records until a title change, which is returned.
    pub(super) async fn next_title_change(app: &mut App) -> SessionEvent {
        bounded(async {
            loop {
                let update = app.recv_observation().await.expect("observation open");
                let title = match &update {
                    Update::Event(ObservedEvent {
                        event: RuntimeEvent::Record(record),
                        ..
                    }) => matches!(
                        record.event,
                        SessionEvent::TitleSet { .. } | SessionEvent::TitleCleared
                    )
                    .then(|| record.event.clone()),
                    _ => None,
                };
                app.observe(update);
                if let Some(title) = title {
                    return title;
                }
            }
        })
        .await
    }
    pub(super) async fn next_lifecycle(rx: &mut mpsc::UnboundedReceiver<Work>) -> Work {
        bounded(async {
            loop {
                let work = rx.recv().await.expect("work channel open");
                if matches!(work, Work::Started { .. } | Work::Stopped) {
                    return work;
                }
            }
        })
        .await
    }
    pub(super) fn key(app: &mut App, code: KeyCode, modifiers: M) {
        app.event(Event::Key(KeyEvent::new(code, modifiers)));
    }
    pub(crate) async fn question(
        app: &mut App,
        asks: &SessionHandle,
        prompt: String,
        options: Vec<QuestionOption>,
    ) -> QuestionReceiver {
        questions(app, asks, false, vec![("answer", &prompt, options)]).await
    }
    /// A reply answering each question header with plain text.
    pub(super) fn texts(answers: &[(&str, &str)]) -> QuestionReply {
        let answers = answers.iter();
        let text = |text: &str| QuestionAnswer::Text(text.into());
        answers
            .map(|(header, answer)| (header.parse().unwrap(), text(answer)))
            .collect()
    }
    /// A suggestion labelled `label`, described by `description`.
    pub(crate) fn option(label: &str, description: &str) -> QuestionOption {
        QuestionOption {
            label: label.parse().unwrap(),
            description: description.parse().unwrap(),
            recommended: false,
            preview: None,
        }
    }
    /// A question titled `header` asking `prompt`, taking one answer.
    pub(crate) fn titled(header: &str, prompt: &str, options: Vec<QuestionOption>) -> Question {
        Question {
            header: header.parse().unwrap(),
            prompt: prompt.parse().unwrap(),
            options,
            multiple: false,
        }
    }
    pub(super) async fn questions(
        app: &mut App,
        asks: &SessionHandle,
        background: bool,
        questions: Vec<(&str, &str, Vec<QuestionOption>)>,
    ) -> QuestionReceiver {
        let questions = questions
            .into_iter()
            .map(|(header, prompt, options)| titled(header, prompt, options));
        asking(app, asks, background, questions.collect()).await
    }
    /// Have the root ask `questions` of whoever attends its session as one batch, from a
    /// host script of `asks`, each in the background where `background` says, and
    /// observe until `app` is asked.
    pub(crate) async fn asking(
        app: &mut App,
        asks: &SessionHandle,
        background: bool,
        questions: Vec<Question>,
    ) -> QuestionReceiver {
        let headers: Vec<_> = questions
            .iter()
            .map(|question| question.header.clone())
            .collect();
        let questions = serde_json::to_string(&questions).unwrap();
        let session = asks.clone();
        let answer = tokio::spawn(async move {
            let answers = match background {
                false => format!(
                    "return await Promise.all({questions}.map(async question => \
                     (await tool.ask(question)).unwrap()));"
                ),
                true => {
                    let source = format!(
                        "return await Promise.all({questions}.map(async question => \
                         (await tool.ask({{...question, bg: true}})).id));"
                    );
                    let jobs = scripted(&session, source).await?;
                    let jobs: Vec<JobId> = serde_json::from_value(jobs).unwrap();
                    ended(&session, &jobs).await;
                    let jobs = serde_json::to_string(&jobs).unwrap();
                    format!(
                        "return await Promise.all({jobs}.map(async job => \
                         (await tool.jobs({{job}})).unwrap()));"
                    )
                }
            };
            let answers = scripted(&session, answers).await?;
            let answers: Vec<QuestionAnswer> = serde_json::from_value(answers).unwrap();
            Ok(headers.into_iter().zip(answers).collect())
        });
        asked(app).await;
        QuestionReceiver {
            session: asks.clone(),
            answer,
        }
    }
    /// What the host script `source` returns on `session`.
    async fn scripted(
        session: &SessionHandle,
        source: String,
    ) -> Result<serde_json::Value, QuestionError> {
        let ran = session.run_script(source).await;
        let ran = ran.map_err(|error| QuestionError::Failed(error.to_string()))?;
        let value = ran.value.get("value").cloned();
        value.ok_or_else(|| QuestionError::Failed(ran.value.to_string()))
    }
    /// Once each of `jobs` of `session` has ended.
    async fn ended(session: &SessionHandle, jobs: &[JobId]) {
        let mut observed = session.store().observe();
        loop {
            let ended =
                |job| (observed.snapshot.jobs.get(job)).is_some_and(|job| job.state.is_terminal());
            if jobs.iter().all(ended) {
                return;
            }
            match observed.updates.recv().await {
                Ok(update) => drop(observed.snapshot.apply(update)),
                Err(_) => observed = session.store().observe(),
            }
        }
    }
    /// Observe until the session asks `app` something more.
    pub(crate) async fn asked(app: &mut App) {
        let held = app.prompts.len();
        played::observe_until(app, |app| app.prompts.len() > held).await;
    }
    /// The asker's view of a question batch: its answer, once it has one.
    pub(crate) struct QuestionReceiver {
        session: SessionHandle,
        answer: tokio::task::JoinHandle<Result<QuestionReply, QuestionError>>,
    }
    impl QuestionReceiver {
        /// Give up asking: each ask still open is cancelled, which withdraws it.
        pub(crate) fn abort(self) {
            self.answer.abort();
            let session = self.session;
            tokio::spawn(async move {
                let jobs = session.store().observe().snapshot.jobs.into_values();
                for ask in jobs.filter(|job| job.spec.tool == "ask" && !job.state.is_terminal()) {
                    let _ = session.cancel_job(ask.id).await;
                }
            });
        }
    }
    impl std::future::IntoFuture for QuestionReceiver {
        type Output = Result<Result<QuestionReply, QuestionError>, tokio::task::JoinError>;
        type IntoFuture = tokio::task::JoinHandle<Result<QuestionReply, QuestionError>>;
        fn into_future(self) -> Self::IntoFuture {
            self.answer
        }
    }
    pub(super) fn draw_buffer(app: &mut App) -> ratatui::buffer::Buffer {
        draw_sized_buffer(app, 60, 24)
    }
    /// A test terminal kept across frames, which repaints only the cells a frame changes.
    pub(crate) struct Screen(ratatui::Terminal<ratatui::backend::TestBackend>);
    impl Screen {
        pub(crate) fn new(width: u16, height: u16) -> Self {
            let backend = ratatui::backend::TestBackend::new(width, height);
            Self(ratatui::Terminal::new(backend).unwrap())
        }
        pub(crate) fn draw(&mut self, app: &mut App) -> &ratatui::buffer::Buffer {
            self.0
                .draw(|frame| crate::tui::render::draw(frame, app))
                .unwrap();
            self.0.backend().buffer()
        }
    }
    pub(crate) fn draw_sized_buffer(
        app: &mut App,
        width: u16,
        height: u16,
    ) -> ratatui::buffer::Buffer {
        Screen::new(width, height).draw(app).clone()
    }
    pub(in super::super) fn draw(app: &mut App) -> String {
        draw_sized(app, 60, 24)
    }
    pub(crate) fn draw_sized(app: &mut App, width: u16, height: u16) -> String {
        draw_sized_buffer(app, width, height)
            .content
            .chunks(width.into())
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }
    pub(super) fn mouse(app: &mut App, rect: Rect, kind: MouseEventKind) {
        app.event(Event::Mouse(crossterm::event::MouseEvent {
            kind,
            column: rect.x,
            row: rect.y,
            modifiers: M::NONE,
        }));
    }
    pub(super) fn click(app: &mut App, rect: Rect) {
        mouse(app, rect, MouseEventKind::Down(MouseButton::Left));
        mouse(app, rect, MouseEventKind::Up(MouseButton::Left));
    }
    pub(crate) async fn recv(rx: &mut mpsc::UnboundedReceiver<Work>) -> Work {
        bounded(rx.recv()).await.expect("work channel open")
    }
    /// The state file once every preference save `app` started has finished.
    pub(crate) async fn prefs_saved(app: &App) -> SavedState {
        // A successful save tells the app nothing: its writer going idle is all there is.
        bounded(async {
            while !app.prefs.written() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        state::load(&app.prefs.path).0
    }
    /// Press `Ctrl+X` followed by `code`.
    pub(super) fn chord(app: &mut App, code: KeyCode) {
        key(app, KeyCode::Char('x'), M::CONTROL);
        key(app, code, M::NONE);
    }
    /// Press each key without modifiers.
    pub(super) fn press(app: &mut App, codes: &[KeyCode]) {
        for code in codes {
            key(app, *code, M::NONE);
        }
    }
    /// Run a script to completion and observe what the app is told of it.
    pub(crate) async fn run_script(app: &mut App, source: &str) {
        let viewer = app.viewer().unwrap().clone();
        execute(&viewer, source).await.unwrap();
        let done = |app: &App| {
            app.snapshot
                .jobs
                .values()
                .all(|job| job.state.is_terminal())
        };
        played::observe_until(app, |app| !app.snapshot.jobs.is_empty() && done(app)).await;
    }
    pub(crate) fn job_named(app: &App, tool: &str) -> JobId {
        let mut jobs = app.snapshot.jobs.values();
        jobs.find(|job| job.spec.tool == tool).unwrap().id
    }
    /// Show `message` unsaved in `app`'s root conversation, after its entry `after`.
    pub(crate) fn unsaved_at(app: &mut App, after: Option<u64>, message: &str) {
        let agent = app.root_agent().clone();
        let message = message.to_owned();
        app.unsaved_status.push(model::UnsavedStatus {
            agent,
            after,
            message,
        });
        app.content_dirty = true;
    }
    /// The unsaved statuses shown in `agent`'s conversation.
    pub(crate) fn unsaved(app: &App, agent: &AgentId) -> Vec<String> {
        let statuses = app.unsaved_status.iter();
        let statuses = statuses.filter(|status| &status.agent == agent);
        statuses.map(|status| status.message.clone()).collect()
    }
    /// Startup warnings are shown once and survive rebuilds.
    async fn assert_startup_warnings_ui_only(app: &mut App) {
        let (warnings, root) = (app.snapshot.warnings.clone(), app.root_agent().clone());
        assert!(!warnings.is_empty());
        for warning in &warnings {
            let status = format!("Startup warning: {warning}");
            assert!(unsaved(app, &root).contains(&status));
        }
        for _ in 0..2 {
            app.refresh();
            app.rebuild_content();
            for warning in &warnings {
                let status = format!("Status · Startup warning: {warning}");
                let entries = app.entries().iter();
                assert_eq!(entries.filter(|entry| entry.text() == status).count(), 1);
            }
        }
    }
    /// A tethered terminal's server starts on its catalog's defaults, so a remembered
    /// model and mode reach a new session only here, and only where the catalog offers
    /// them.
    #[tokio::test]
    async fn a_draft_starts_on_a_remembered_selection_where_offered() {
        let root = tempfile::tempdir().unwrap();
        let modes = "modes:\n  ops:\n    capabilities: [read]\n";
        let yaml = crate::tests::models(&["second"]) + modes;
        let sessions = sessions_of(&skyhook::product::Skyhook, root.path(), &yaml);
        let sessions = sessions.await;
        let workspace: Rc<Path> = std::fs::canonicalize(root.path()).unwrap().into();
        for (remembered, started) in [
            (("test/second", "ops"), ("test/second", "ops")),
            (("test/removed", "removed"), ("test/first", "general")),
        ] {
            let model: ModelRef = remembered.0.parse().unwrap();
            let mode: ModeName = remembered.1.parse().unwrap();
            let (prefs, _) = Prefs::load(root.path(), "state.json");
            let (tx, _) = mpsc::unbounded_channel();
            let selection = (Some(&model), Some(&mode));
            let (sessions, workspace) = (sessions.clone(), workspace.clone());
            let drafts = drafts(&sessions).await;
            let app = App::new(
                None,
                sessions,
                workspace,
                selection,
                Rc::new(prefs),
                drafts,
                tx,
            );
            let app = (app.model.to_string(), app.mode.to_string());
            assert_eq!(app, (started.0.to_owned(), started.1.to_owned()));
        }
    }
    #[tokio::test]
    async fn startup_warnings_are_ui_only_on_initial_started_and_resumed_sessions() {
        let (_root, mut draft) = draft_fixture().await;
        let missing_command = draft.workspace.join("missing-mcp-server");
        draft
            .reconfigure(&format!(
                "{CONFIG}mcp:\n  unavailable:\n    transport: stdio\n    start_command: [{}]\n    startup_timeout_secs: 1",
                serde_json::to_string(&missing_command.to_string_lossy()).unwrap(),
            ))
            .await;
        let viewer = draft.create().await;
        let id = viewer.facts().id;
        let (tx, _) = mpsc::unbounded_channel();
        let observation = prepared(viewer.clone()).await;
        let drafts = drafts(&draft.sessions).await;
        let mut initial = App::new(
            Some(observation),
            draft.sessions.clone(),
            draft.workspace.clone(),
            (None, Some(&"general".parse().unwrap())),
            draft.prefs.clone(),
            drafts,
            tx,
        );
        assert_startup_warnings_ui_only(&mut initial).await;
        draft.session_started(prepared(viewer.clone()).await);
        assert_startup_warnings_ui_only(&mut draft).await;
        shutdown(&viewer).await;
        let mut resumed = draft.sibling(None, draft.sessions.clone(), draft.tx.clone());
        // Every viewer of the closed session leaves before it is opened again.
        drop((initial, draft, viewer));

        let viewer = resumed.resume(id).await;
        attach(&mut resumed, viewer).await;
        assert_startup_warnings_ui_only(&mut resumed).await;
        shut_down(&resumed).await;
    }
}
