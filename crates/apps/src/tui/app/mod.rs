use crate::tui::format;
use events::Gesture;
pub use events::{Hit, Operation, Work};
pub use input::{InputTarget, StartOn};
use lifecycle::{Claim, Creation};
use line::Ask;
pub use menus::{Emphasis, ItemRef, Menu, MenuId, MenuKind, MenuLayout, SavedStatus, SessionRef};
use prompts::UiPrompt;
pub use queue::{QueuedInput, QueuedInputId};
use skyhook_display::DraftPlace;
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::config::mode::ModeName;
use skyhook_display::interaction::ApprovalMode;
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

/// Reads follow the message through edits and history navigation, not the
/// next message to occupy the composer.
#[derive(Default)]
struct AttachmentReads {
    ticket: Ticket,
    pending: usize,
}

/// What each draft of the terminal opens from, shared by every open session: what each
/// session it creates blocks, its command line's, and the catalog of a draft so blocked,
/// subscribed to as the terminal starts, and asked again where an opening finds it no
/// longer holds. A session it resumes or joins keeps its own.
pub struct Drafts {
    product: HostName,
    blocked: ModeCapabilities,
    /// Where each session the terminal creates is rooted.
    pub(crate) rooting: crate::tether::Rooting,
    /// Where each draft is: in the terminal's directory, where it is rooted on a machine.
    place: DraftPlace,
    catalog: std::cell::RefCell<Arc<DraftCatalog>>,
    /// What keeps the catalog, until whoever follows it takes it.
    following: std::cell::RefCell<Option<skyhook::display::DraftSubscription>>,
}

impl Drafts {
    /// What the drafts of `product`'s sessions in `sessions` blocking `blocked`, rooted as
    /// `rooting` says in `workspace`, open from.
    pub(crate) async fn ask(
        sessions: &Sessions,
        product: &HostName,
        blocked: ModeCapabilities,
        (rooting, workspace): (crate::tether::Rooting, &std::path::Path),
    ) -> Result<Self, Refusal> {
        let place = rooting.draft(workspace);
        let draft = crate::draft((product, place.clone()), Attendance::Attended, &blocked);
        let (catalog, following) = sessions.subscribe_draft(draft).await?;
        let catalog = std::cell::RefCell::new(Arc::new(catalog));
        let product = product.clone();
        Ok(Self {
            product,
            blocked,
            rooting,
            place,
            catalog,
            following: std::cell::RefCell::new(Some(following)),
        })
    }

    pub fn catalog(&self) -> Arc<DraftCatalog> {
        self.catalog.borrow().clone()
    }

    /// What keeps the catalog as what new sessions launch from changes: the first to ask
    /// takes it.
    pub fn following(&self) -> Option<skyhook::display::DraftSubscription> {
        self.following.borrow_mut().take()
    }

    /// The drafts' catalog asked again of `sessions`, as it is configured now.
    fn asked_again(
        &self,
        sessions: &Sessions,
    ) -> impl Future<Output = Result<DraftCatalog, Refusal>> + Send + 'static {
        let (sessions, product) = (sessions.clone(), self.product.clone());
        let (blocked, place) = (self.blocked.clone(), self.place.clone());
        async move {
            let product = (&product, place);
            crate::catalog(&sessions, product, Attendance::Attended, &blocked).await
        }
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
        /// An explicit opening choice for this draft only; otherwise use the catalog.
        approvals: Option<ApprovalMode>,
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
    Stopping(Stop),
    Stopped,
}

/// Quitting leaves sessions rooted on a machine or joined; closing stops them too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Quit,
    Shutdown,
}

pub struct App {
    phase: Phase,
    /// What this app's session was, or will be, opened from.
    pub sessions: Sessions,
    /// The directory the terminal runs in: its own files are attached from there.
    pub workspace: Rc<Path>,
    /// UI-only choice, captured by each submitted user message.
    pub choice: Option<ModelChoice>,
    /// UI-only choice like `choice`; a new session starts in it.
    pub mode: ModeName,
    /// Only untouched drafts follow defaults. On reopen, a saved mode
    /// preference does not count as reselecting the root's mode.
    choice_picked: bool,
    mode_picked: bool,
    drafts: Rc<Drafts>,
    /// The terminal's preferences, shared by all its drafts and sessions.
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
    edit: queue::Edit,
    /// Rows wait here until a submission, `/resume` or `/retry` sends them.
    pub queue_stopped: bool,
    /// Busy until the snapshot reaches this revision, from which it shows the work a
    /// continuation set running.
    activity_revision: u64,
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
    reads: AttachmentReads,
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
}
impl App {
    pub fn entries(&self) -> &[Entry] {
        self.content_cache.entries()
    }

    /// What keeps its drafts' catalog as what new sessions launch from changes, unless
    /// another took it.
    pub fn drafts_following(&self) -> Option<skyhook::display::DraftSubscription> {
        self.drafts.following()
    }

    /// Where the sessions the terminal creates are rooted.
    pub(crate) fn rooting(&self) -> &crate::tether::Rooting {
        &self.drafts.rooting
    }

    /// What its session is offered: its product, models, modes and MCP servers; a
    /// draft's, until the session it is written for opens.
    pub fn catalog(&self) -> Arc<Catalog> {
        self.phase.catalog(&self.drafts)
    }

    fn attachment_target(&mut self, draft: &Ticket) -> Option<(&mut Composer, &mut usize)> {
        if draft.matches(&self.reads.ticket) {
            return Some((&mut self.editor, &mut self.reads.pending));
        }
        let queue::Edit::Open(edit) = &mut self.edit else {
            return None;
        };
        draft
            .matches(&edit.reads.ticket)
            .then_some((&mut edit.draft, &mut edit.reads.pending))
    }

    fn advance_draft(&mut self) {
        self.reads = AttachmentReads::default();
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

    /// An opened session's recorded selection outranks draft preferences, even
    /// when it is no longer offered. Only an absent selection takes a default.
    pub fn new(
        observation: Option<PreparedObservation>,
        sessions: Sessions,
        workspace: Rc<Path>,
        prefs: Rc<Prefs>,
        drafts: impl Into<Rc<Drafts>>,
        tx: mpsc::UnboundedSender<Work>,
    ) -> Self {
        let drafts = drafts.into();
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
                    approvals: None,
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
        let (choice, mode) = if draft {
            drafted.defaults(prefs.saved.borrow().last.as_ref())
        } else {
            (Some(drafted.choice.clone()), drafted.default_mode.clone())
        };
        let mut app = Self {
            choice,
            mode,
            choice_picked: false,
            mode_picked: false,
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
            edit: queue::Edit::Idle,
            queue_stopped: false,
            activity_revision: 0,
            prompts: VecDeque::new(),
            scope,
            menu: None,
            host: None,
            peers: Vec::new(),
            peer: None,
            next_menu_id: MenuId::default(),
            reads: AttachmentReads::default(),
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
        };
        app.refresh();
        app.sync_prompts();
        if let Some(root) = app.projection.outline(&app.selected) {
            // A still-offered delegation may now start on another model. Do not
            // send its name as a fresh selection over a missing recorded model.
            let catalog = app.catalog();
            let choice = root.choice();
            app.choice = Some(
                if catalog.model(&root.model).is_none() && catalog.offers(&choice) {
                    ModelChoice::Model(root.model.clone())
                } else {
                    choice
                },
            );
            if let Some(mode) = &root.mode {
                app.mode.clone_from(mode);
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
    use crate::state::Local;
    use crate::tests::CONFIG;
    pub(super) use crate::tests::bounded;
    use crate::tui::model::View;
    use crossterm::event::Event;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers as M;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEventKind;
    use ratatui::layout::Rect;
    pub(super) use serde_json::json;
    use skyhook::agent::QuestionError;
    use skyhook::agent::{HarnessConfig, SessionHandle};
    use skyhook::display::Viewer;
    use skyhook::product::{HookFuture, SessionContext, SessionExtension, SessionFactory};
    use skyhook::provider::{Provider, ProviderContext, ResponseStream};
    use skyhook::tool::policy::{AllowAll, Policy};
    use skyhook_base::job::JobId;
    use skyhook_display::Attendance::Attended;
    pub(super) use skyhook_display::agent::{
        Question, QuestionAnswer, QuestionOption, QuestionReply,
    };
    use skyhook_display::job::JobTransition;
    use skyhook_display::product::form::ScopeForm;
    use skyhook_display::product::page::{Disclosed, Page};
    use skyhook_display::provider::ProviderError;
    use skyhook_display::provider::model::ModelRef;
    use skyhook_display::provider::protocol::{
        AssistantItem, BlockRef, Completion, ContextId, ItemKind, ModelRequest, ResponseEvent,
        ToolCall,
    };
    use skyhook_display::session::{AgentActivity, Message, ObservationSnapshot};
    use skyhook_display::session::{EventRecord, RequestSeq, SessionEvent, UserPart};
    use skyhook_display::session::{ObservedEvent, RuntimeEvent};
    use skyhook_display::{
        Begin, CancelJob, Load, Loaded, Note, Noted, Opening, Outcome, Outline, Prompt, Read,
        Refusal, Scripted, Shutdown, StartScript, Update, Want,
    };
    use skyhook_display::{Preferences, Selection};
    use skyhook_media::Attachment;
    use std::sync::Arc;

    impl App {
        /// Back this fixture's preferences with a local database before submitting edits.
        pub(crate) fn persist_preferences(&mut self) {
            let local = local_preferences(&self.workspace, &self.drafts.product);
            let Sessions::Local(sessions) = &self.sessions else {
                panic!("standalone fixture")
            };
            let (prefs, warning) = Prefs::local(sessions, Ok(local), |error| panic!("{error}"));
            assert_eq!(warning, None);
            self.prefs = Rc::new(prefs);
        }

        /// A new session opened from what this app opens its sessions from, as the
        /// launch selected its root.
        pub(crate) async fn create(&self) -> Viewer {
            let opening = crate::tests::opening(&self.drafts.catalog(), Some(self.mode.clone()));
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
            let rooting = (self.drafts.rooting.clone(), &*self.workspace);
            let drafts = Drafts::ask(&self.sessions, &host, blocked, rooting);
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
        let rooting = (crate::tether::Rooting::Own, std::path::Path::new("."));
        bounded(Drafts::ask(sessions, product, blocked, rooting))
            .await
            .unwrap()
    }

    /// [`drafts_blocking`] nothing.
    pub(crate) async fn drafts(sessions: &Sessions) -> Drafts {
        drafts_blocking(sessions, ModeCapabilities::empty()).await
    }

    pub(super) fn local_preferences(workspace: &Path, product: &HostName) -> Local {
        Local::at(&workspace.join(".preferences.db"), workspace, product).unwrap()
    }

    pub(in super::super) async fn draft_fixture() -> (tempfile::TempDir, App) {
        draft_of(&skyhook::product::Skyhook, CONFIG).await
    }

    async fn draft_of(
        product: &(impl skyhook::product::Product<Launch = ()> + Clone),
        yaml: &str,
    ) -> (tempfile::TempDir, App) {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions_of(product, root.path(), yaml).await;
        let (tx, _) = mpsc::unbounded_channel();
        let workspace: Rc<Path> = std::fs::canonicalize(root.path()).unwrap().into();
        let drafts = drafts(&sessions).await;
        let app = App::new(
            None,
            sessions,
            workspace,
            Rc::new(Prefs::transient()),
            drafts,
            tx,
        );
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
    /// Open the jobs tab on `count` completed scripts. Only their recorded order matters.
    pub(super) async fn jobs_fixture(
        budget: model::Budget,
        count: usize,
    ) -> (tempfile::TempDir, App) {
        let (root, mut app) = draft_fixture().await;
        let viewer = app.create().await;
        let scripts = (0..count).map(|_| execute(&viewer, "return 1;"));
        bounded(futures_util::future::try_join_all(scripts))
            .await
            .unwrap();
        app.budget = budget;
        attach(&mut app, viewer).await;
        app.tab = Tab::Jobs;
        (root, app)
    }

    /// An app open on a played session that approves every call, and the session, which
    /// [`asking`] asks through.
    pub(crate) async fn asking_fixture() -> (tempfile::TempDir, App, SessionHandle) {
        let (root, app, _, session) = played_fixture().await;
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
        let yaml = format!("{CONFIG}default_approvals: allow\n");
        let (root, mut app) = draft_of(&skyhook::product::Skyhook, &yaml).await;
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
        crate::tests::bounded(PreparedObservation::load(viewer, budget, None))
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
        observe_until(app, applied).await;
        let mut read = read(app, &app.selected).await;
        read.live = app.snapshot.clone();
        read.entries(&app.outputs, details)
    }
    /// Observe the session again as a lagged app does, installing what it reads.
    pub(crate) async fn resubscribed(app: &mut App) {
        let mut rx = capture_work(app);
        app.resubscribe();
        reobserved(app, &mut rx).await;
    }
    /// Apply the work `app` is sent on `rx` until what it observed again lands.
    pub(crate) async fn reobserved(app: &mut App, rx: &mut mpsc::UnboundedReceiver<Work>) {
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
    /// Another observation of the same session, its first page on `tab` loaded.
    pub(crate) async fn viewing(source: &App, tab: Tab) -> App {
        let viewer = source.viewer().unwrap().clone();
        let observation = prepared_within(viewer, source.budget).await;
        let (tx, _) = mpsc::unbounded_channel();
        let mut app = source.sibling(Some(observation), source.sessions.clone(), tx);
        app.tab = tab;
        settled(&mut app).await;
        app
    }
    /// Draw until the viewed tab has loaded what the view shows, applying the work
    /// its loads send.
    pub(crate) async fn settled(app: &mut App) {
        let mut rx = capture_work(app);
        settle_at(app, &mut rx, 60).await;
    }
    /// Settle the window at `width`, including any loads already sent to `rx`.
    pub(crate) async fn settle_at(
        app: &mut App,
        rx: &mut mpsc::UnboundedReceiver<Work>,
        width: u16,
    ) {
        Screen::new(width, 24).settle(app, rx).await;
    }
    /// Ask the session what `app`'s viewed agent holds, as drawing the sidebar does,
    /// and apply its answer.
    pub(crate) async fn grants_read(app: &mut App) {
        let mut work = capture_work(app);
        app.grants = None;
        app.read_grants();
        worked(app, &mut work, |app| app.grants().is_some()).await;
    }
    /// Apply work in order until the app reaches `done`.
    pub(super) async fn worked(
        app: &mut App,
        rx: &mut mpsc::UnboundedReceiver<Work>,
        mut done: impl FnMut(&mut App) -> bool,
    ) {
        bounded(async {
            while !done(app) {
                app.work(rx.recv().await.expect("work channel open"));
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
        observe_until(app, |app| app.prompts.len() > held).await;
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
        /// Draw each frame, applying page loads until the view has settled.
        pub(crate) async fn settle(
            &mut self,
            app: &mut App,
            rx: &mut mpsc::UnboundedReceiver<Work>,
        ) {
            worked(app, rx, |app| {
                self.draw(app);
                !app.window.as_ref().is_some_and(model::Window::loading)
            })
            .await;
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
        Screen::new(width, height)
            .draw(app)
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
    /// Read the database once all saves so far have finished.
    pub(crate) async fn prefs_saved(app: &App) -> Preferences {
        bounded(app.prefs.flushed()).await;
        local_preferences(&app.workspace, &app.drafts.product)
            .load()
            .unwrap()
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
        observe_until(app, |app| !app.snapshot.jobs.is_empty() && done(app)).await;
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
    /// The model a test plays: each request a played session sends waits for the
    /// response the test streams back through its [`Turn`].
    pub(crate) struct Model {
        turns: mpsc::UnboundedReceiver<Turn>,
        refused: Refused,
    }

    /// Conversations the played provider no longer opens.
    type Refused = Arc<std::sync::Mutex<std::collections::HashSet<ContextId>>>;

    /// One request the played model received, open until the test ends it.
    pub(crate) struct Turn {
        /// The conversation it continues: the requesting agent's.
        pub(crate) context: ContextId,
        events: mpsc::UnboundedSender<Result<ResponseEvent, ProviderError>>,
    }

    #[derive(Clone)]
    struct Played {
        turns: mpsc::UnboundedSender<Turn>,
        refused: Refused,
    }

    struct Conversation {
        turns: mpsc::UnboundedSender<Turn>,
        context: ContextId,
    }

    impl Provider for Played {
        fn open_context(
            &self,
            context: ContextId,
        ) -> Result<Box<dyn ProviderContext>, ProviderError> {
            if self.refused.lock().unwrap().contains(&context) {
                let kind = skyhook_display::provider::ProviderErrorKind::Authentication;
                return Err(kind.error("the provider no longer opens this conversation"));
            }
            let turns = self.turns.clone();
            Ok(Box::new(Conversation { turns, context }))
        }
    }

    impl ProviderContext for Conversation {
        fn invoke(&mut self, _: ModelRequest) -> ResponseStream {
            let (events, received) = mpsc::unbounded_channel();
            let context = self.context.clone();
            let _ = self.turns.send(Turn { context, events });
            Box::pin(futures_util::stream::unfold(
                received,
                async |mut received| Some((received.recv().await?, received)),
            ))
        }
    }

    impl Model {
        /// The next request the session sends.
        pub(crate) async fn turn(&mut self) -> Turn {
            bounded(self.turns.recv())
                .await
                .expect("the played session is open")
        }

        /// Open no further conversation for `agent`.
        pub(crate) fn refuse(&self, agent: &AgentId) {
            self.refused.lock().unwrap().insert(ContextId::from(agent));
        }
    }

    /// The next request `agent` sends, answering any other agent's on the way.
    pub(crate) async fn next_turn(model: &mut Model, agent: &AgentId) -> Turn {
        let context = ContextId::from(agent);
        loop {
            let turn = model.turn().await;
            if turn.context == context {
                return turn;
            }
            turn.answer("noted");
        }
    }

    impl Turn {
        /// Stream `text` into the single-block item `item`.
        pub(crate) fn delta(&self, item: &str, kind: ItemKind, text: &str) {
            let block = BlockRef::single(item);
            let text = text.into();
            let _ = self
                .events
                .send(Ok(ResponseEvent::Delta { block, kind, text }));
        }

        pub(crate) fn complete(self, completion: Completion) {
            let _ = self.events.send(Ok(ResponseEvent::End(completion)));
        }

        /// End the response with `items`: a normal finish, which runs its calls.
        pub(crate) fn end(self, items: Vec<AssistantItem>) {
            self.complete(Completion::finished(items).unwrap());
        }

        pub(crate) fn answer(self, text: &str) {
            self.end(vec![AssistantItem::text("text", 0, text)]);
        }

        pub(crate) fn fail(self, error: ProviderError) {
            let _ = self.events.send(Err(error));
        }
    }

    /// A tool call item at `position`, its call ID also its item ID.
    pub(crate) fn call(
        id: &str,
        tool: &str,
        arguments: serde_json::Value,
        position: u32,
    ) -> AssistantItem {
        AssistantItem::tool_call(id, position, ToolCall::new(id, tool, arguments).unwrap())
    }

    /// A fixture's sessions, opened as the terminal opens any: on the model `test/first`
    /// the test plays, their operations authorized by `policy` where one is given,
    /// carrying `extension`.
    struct Playing {
        played: Played,
        policy: Option<Arc<dyn Policy>>,
        extension: Arc<Keeping>,
    }

    impl SessionFactory for Playing {
        fn prepare<'a>(
            &'a self,
            config: &'a mut HarnessConfig,
            _: SessionContext<'a>,
        ) -> HookFuture<'a, ()> {
            let first = config
                .models
                .get_mut(&"test/first".parse::<ModelRef>().unwrap())
                .unwrap();
            first.provider = Arc::new(self.played.clone());
            // `test/seeing` is `test/first` taking images, which `first` refuses.
            let mut seeing = first.clone();
            seeing.profile.supports_images = true;
            config.models.insert("test/seeing".parse().unwrap(), seeing);
            if let Some(policy) = &self.policy {
                config.policy = policy.clone();
            }
            config.extension = self.extension.clone();
            Box::pin(async { Ok(()) })
        }
    }

    /// An extension that keeps the handle of the first session it begins, beside what it
    /// extends.
    pub(crate) struct Keeping {
        extension: Arc<dyn SessionExtension>,
        session: std::sync::OnceLock<SessionHandle>,
    }

    impl SessionExtension for Keeping {
        fn views(&self) -> &[&'static str] {
            self.extension.views()
        }

        fn refresh(
            &self,
            view: usize,
            session: SessionHandle,
            open: Disclosed,
        ) -> HookFuture<'_, Arc<Page>> {
            self.extension.refresh(view, session, open)
        }

        fn opened<'a>(
            &'a self,
            session: &'a SessionHandle,
            context: SessionContext<'a>,
        ) -> HookFuture<'a, ()> {
            let _ = self.session.set(session.clone());
            self.extension.opened(session, context)
        }

        fn scope<'a>(&'a self, session: &'a SessionHandle) -> HookFuture<'a, Option<ScopeForm>> {
            self.extension.scope(session)
        }
    }

    /// A draft whose sessions run on the model `test/first` of `yaml`, played by the test.
    pub(crate) async fn played_draft(
        yaml: &str,
        policy: Option<Arc<dyn Policy>>,
        extension: Arc<dyn SessionExtension>,
    ) -> (tempfile::TempDir, App, Model, Arc<Keeping>) {
        let (sender, turns) = mpsc::unbounded_channel();
        let refused = Refused::default();
        let played = Played {
            turns: sender,
            refused: refused.clone(),
        };
        let extension = Arc::new(Keeping {
            extension,
            session: Default::default(),
        });
        let playing = Playing {
            played,
            policy,
            extension: extension.clone(),
        };
        let product = crate::tests::Fixture {
            factory: Arc::new(playing),
            ..Default::default()
        };
        let (root, app) = draft_of(&product, yaml).await;
        (root, app, Model { turns, refused }, extension)
    }

    /// Create a session of `app`'s, begin it as the terminal does and attach `app` to it:
    /// its handle, which `kept` keeps.
    pub(crate) async fn begun(app: &mut App, kept: &Keeping) -> SessionHandle {
        let viewer = app.create().await;
        bounded(viewer.call(Begin { choice: None })).await.unwrap();
        attach(app, viewer).await;
        kept.session.get().expect("the session began").clone()
    }

    /// An app open on a played session.
    pub(crate) async fn played_fixture() -> (tempfile::TempDir, App, Model, SessionHandle) {
        played_fixture_under(Some(Arc::new(AllowAll)), Arc::new(())).await
    }

    /// [`played_fixture`], its operations needing approval asking the app.
    pub(crate) async fn attended_fixture() -> (tempfile::TempDir, App, Model, SessionHandle) {
        played_fixture_under(None, Arc::new(())).await
    }

    /// An app open on a played session whose operations `policy` authorizes where one is
    /// given, and otherwise its viewers are asked to, carrying `extension`.
    pub(crate) async fn played_fixture_under(
        policy: Option<Arc<dyn Policy>>,
        extension: Arc<dyn SessionExtension>,
    ) -> (tempfile::TempDir, App, Model, SessionHandle) {
        let (root, mut app, model, kept) = played_draft(CONFIG, policy, extension).await;
        let session = begun(&mut app, &kept).await;
        (root, app, model, session)
    }

    /// Fail `session`'s journal as storage fails one: its database refuses the next
    /// status, which stops the session.
    pub(crate) async fn fail_journal(app: &App, session: &SessionHandle) {
        use skyhook::db::{Db, OpenMode};
        let sessions = sessions_directory(app);
        let journal = sessions.join(session.id().to_string()).join("session.db");
        let refusing = "CREATE TRIGGER refusing BEFORE INSERT ON entry_text \
                        BEGIN SELECT RAISE(ABORT, 'refused'); END";
        let db = Db::connect(&journal, OpenMode::Open).unwrap();
        db.execute(refusing, Vec::new()).unwrap();
        drop(db);
        let root = session.root_agent().clone();
        assert!(session.record_status(root, "refused".into()).await.is_err());
    }

    /// A call that fails before any job starts: an empty command line.
    pub(crate) fn failing_call(id: &str) -> AssistantItem {
        call(id, "exec", json!({"command": []}), 0)
    }

    /// Run a host script on `viewer`'s session that sleeps until cancelled.
    pub(crate) fn sleeping_script(
        viewer: &Viewer,
    ) -> tokio::task::JoinHandle<Result<skyhook_display::job::JobEnd, Refusal>> {
        let viewer = viewer.clone();
        tokio::spawn(async move { execute(&viewer, "await sleep(60000);").await })
    }

    /// Prompt `viewer`'s session as a user would; its turn waits on the played model.
    pub(crate) fn ask(
        viewer: &Viewer,
        text: &str,
    ) -> tokio::task::JoinHandle<Result<String, Refusal>> {
        let viewer = viewer.clone();
        let prompt = Prompt {
            text: text.to_owned(),
            attachments: Vec::new(),
            choice: None,
            mode: None,
        };
        tokio::spawn(async move { viewer.call(prompt).await })
    }

    /// Fold the next observed update as the host does, returning it.
    pub(crate) async fn observe_next(app: &mut App) -> Update {
        let update = bounded(app.recv_observation()).await;
        let update = update.expect("observation open");
        let records = app.observe(update.clone());
        app.observed(records);
        update
    }

    /// Fold observed updates as the host does until the stream ends, which the app then
    /// takes as the host has it, applying what `rx` is sent until what it observed again
    /// lands: a failed journal ends the stream as lagged.
    pub(crate) async fn observe_to_end(app: &mut App, rx: &mut mpsc::UnboundedReceiver<Work>) {
        let missed = bounded(async {
            loop {
                match app.recv_observation().await {
                    Ok(update) => {
                        let records = app.observe(update);
                        app.observed(records);
                    }
                    Err(missed) => return missed,
                }
            }
        })
        .await;
        app.missed(missed);
        reobserved(app, rx).await;
    }

    /// Fold observed updates as the host does until `done` holds.
    pub(crate) async fn observe_until(app: &mut App, done: impl Fn(&App) -> bool) {
        observe_find(app, |app| done(app).then_some(())).await;
    }

    /// Fold observed updates as the host does until `find` finds something, returning it.
    pub(crate) async fn observe_find<T>(app: &mut App, find: impl Fn(&App) -> Option<T>) -> T {
        bounded(async {
            loop {
                if let Some(found) = find(app) {
                    return found;
                }
                observe_next(app).await;
                app.rebuild_content();
            }
        })
        .await
    }

    /// The records of `app`'s session it has folded, read through its viewer.
    pub(crate) async fn seen(app: &App) -> Vec<Arc<EventRecord>> {
        let mut records = journal(app.viewer().unwrap()).await;
        records.retain(|record| record.sequence <= app.snapshot.applied);
        records
    }

    /// Fold observed updates as the host does until `done` holds of `app` and the
    /// records it has folded.
    pub(crate) async fn observe_seen_until(
        app: &mut App,
        done: impl Fn(&App, &[Arc<EventRecord>]) -> bool,
    ) {
        observe_seen_find(app, |app, seen| done(app, seen).then_some(())).await;
    }

    /// Fold observed updates as the host does until `find` finds something of `app`
    /// and the records it has folded, returning it.
    pub(crate) async fn observe_seen_find<T>(
        app: &mut App,
        find: impl Fn(&App, &[Arc<EventRecord>]) -> Option<T>,
    ) -> T {
        bounded(async {
            let mut seen = seen(app).await;
            loop {
                if let Some(found) = find(app, &seen) {
                    return found;
                }
                observe_seen_next(app, &mut seen).await;
                app.rebuild_content();
            }
        })
        .await
    }

    /// [`observe_next`], adding the record it folds to `seen`, the records `app` had
    /// folded.
    pub(crate) async fn observe_seen_next(app: &mut App, seen: &mut Vec<Arc<EventRecord>>) {
        let update = observe_next(app).await;
        if let Update::Event(ObservedEvent {
            event: RuntimeEvent::Record(record),
            ..
        }) = update
            && record.sequence <= app.snapshot.applied
            && seen
                .last()
                .is_none_or(|last| last.sequence < record.sequence)
        {
            seen.push(record);
        }
    }

    /// Fold observed updates as the host does until a record whose event `matches` commits.
    pub(crate) async fn observe_record(app: &mut App, matches: impl Fn(&SessionEvent) -> bool) {
        observe_seen_until(app, |_, seen| recorded(seen, &matches)).await;
    }

    /// Prompt `app`'s played session and end its turn with `items`, observing
    /// until the answer commits.
    pub(crate) async fn exchange(
        app: &mut App,
        model: &mut Model,
        prompt: &str,
        items: Vec<AssistantItem>,
    ) {
        let before = count(&seen(app).await, answered);
        let asked = ask(app.viewer().unwrap(), prompt);
        model.turn().await.end(items);
        bounded(asked).await.unwrap().unwrap();
        observe_seen_until(app, |_, seen| count(seen, answered) > before).await;
    }

    /// Have the root of `viewer`'s session start a child for each of `tasks`, its agent
    /// call's arguments: each child's first request, in the order it arrived.
    pub(crate) async fn delegate(
        viewer: &Viewer,
        model: &mut Model,
        tasks: &[serde_json::Value],
    ) -> Vec<Turn> {
        let _delegating = ask(viewer, "delegate");
        let calls = tasks.iter().enumerate().map(|(index, task)| {
            call(
                &format!("agent-{index}"),
                "agent",
                task.clone(),
                index as u32,
            )
        });
        model.turn().await.end(calls.collect());
        let mut turns = Vec::new();
        for _ in tasks {
            turns.push(model.turn().await);
        }
        turns
    }

    /// The call by which a child asks its parent which one.
    pub(crate) fn asking_call() -> AssistantItem {
        let question = json!({"header": "pick", "prompt": "Which one?"});
        call("question", "ask", question, 0)
    }

    /// Have the root of `viewer`'s session start a child for `task` that asks it a
    /// question, and the root end its turn unanswered: the child's agent job
    /// waits for its input.
    pub(crate) async fn asking_child(viewer: &Viewer, model: &mut Model, task: serde_json::Value) {
        let mut turns = delegate(viewer, model, &[task]).await;
        turns.remove(0).end(vec![asking_call()]);
        model.turn().await.answer("later");
    }

    /// The agents `records` saw start other than the root, in id order, as the
    /// projection lists them: concurrent launches start in any order.
    pub(crate) fn children(records: &[Arc<EventRecord>]) -> Vec<AgentId> {
        let started = records.iter().filter(|record| {
            record.agent.parent().is_some()
                && matches!(record.event, SessionEvent::AgentStarted { .. })
        });
        let mut children: Vec<_> = started.map(|record| record.agent.clone()).collect();
        children.sort_by(|a, b| a.path().cmp(b.path()));
        children
    }

    /// Have the root of `app`'s played session start `count` children, each
    /// holding its first request open: the children, and those requests.
    pub(crate) async fn spawn_children(
        app: &mut App,
        model: &mut Model,
        count: u32,
    ) -> (Vec<AgentId>, Vec<Turn>) {
        let tasks: Vec<_> = (0..count)
            .map(|index| json!({"prompt": format!("child task {index}")}))
            .collect();
        let turns = delegate(app.viewer().unwrap(), model, &tasks).await;
        let children = observe_seen_find(app, |_, seen| {
            let children = children(seen);
            (children.len() == tasks.len()).then_some(children)
        });
        (children.await, turns)
    }

    /// Whether `records` hold one whose event `matches`.
    pub(crate) fn recorded(
        records: &[Arc<EventRecord>],
        matches: impl Fn(&SessionEvent) -> bool,
    ) -> bool {
        records.iter().any(|record| matches(&record.event))
    }

    /// How many of `records` have an event that `matches`.
    pub(crate) fn count(
        records: &[Arc<EventRecord>],
        matches: impl Fn(&SessionEvent) -> bool,
    ) -> usize {
        (records.iter())
            .filter(|record| matches(&record.event))
            .count()
    }

    /// The first timestamp at which a matching event was observed.
    pub(crate) fn at(
        records: &[Arc<EventRecord>],
        matches: impl Fn(&SessionEvent) -> bool,
    ) -> Option<i64> {
        let record = records.iter().find(|record| matches(&record.event))?;
        Some(record.timestamp_millis)
    }

    /// Whether an event moves `job` to `state`.
    pub(crate) fn job_state(job: JobId, state: JobTransition) -> impl Fn(&SessionEvent) -> bool {
        move |event| {
            matches!(event, SessionEvent::JobStateChanged { job: changed, state: to }
                if *changed == job && *to == state)
        }
    }

    /// Observe until `job` journals `state`.
    pub(crate) async fn reached(app: &mut App, job: JobId, state: JobTransition) {
        observe_record(app, job_state(job, state)).await;
    }

    /// The job started for the call `id`, once there is one.
    pub(crate) fn job_of_call(records: &[Arc<EventRecord>], id: &str) -> Option<JobId> {
        records.iter().find_map(|record| match &record.event {
            SessionEvent::JobCreated { job, spec, .. }
                if spec
                    .origin
                    .as_ref()
                    .is_some_and(|origin| origin.call_id == id) =>
            {
                Some(*job)
            }
            _ => None,
        })
    }

    /// The sequence of the latest `ModelRequested` record.
    pub(crate) fn latest_request(records: &[Arc<EventRecord>]) -> Option<RequestSeq> {
        let request = records.iter().rev().find(|record| requested(&record.event));
        request.map(|record| record.sequence.request())
    }

    /// The error text of the last tool result `records` hold.
    pub(crate) fn tool_error(records: &[Arc<EventRecord>]) -> &str {
        let error = records.iter().rev().find_map(|record| match &record.event {
            SessionEvent::MessageCommitted {
                message: Message::Tool(result),
            } => result.result["error"].as_str(),
            _ => None,
        });
        error.unwrap()
    }

    /// Whether a response in `snapshot` streamed a block reading `text`.
    pub(crate) fn streamed(snapshot: &ObservationSnapshot, text: &str) -> bool {
        let mut responses = snapshot.views.responses.values();
        responses.any(|response| response.blocks().iter().any(|block| block.text == text))
    }

    pub(crate) fn requested(event: &SessionEvent) -> bool {
        matches!(event, SessionEvent::ModelRequested { .. })
    }

    pub(crate) fn completed(event: &SessionEvent) -> bool {
        matches!(event, SessionEvent::ResponseCompleted { .. })
    }

    pub(crate) fn answered(event: &SessionEvent) -> bool {
        matches!(event, SessionEvent::ResponseCompleted { outcome, .. }
            if *outcome == skyhook_display::session::CompletedOutcome::Answer)
    }

    pub(crate) fn model_failed(event: &SessionEvent) -> bool {
        matches!(event, SessionEvent::ModelFailed { .. })
    }

    pub(crate) fn status(event: &SessionEvent) -> bool {
        matches!(event, SessionEvent::Status { .. })
    }

    /// Whether an event commits a message that `kind` accepts.
    pub(crate) fn committed(kind: fn(&Message) -> bool) -> impl Fn(&SessionEvent) -> bool {
        move |event| matches!(event, SessionEvent::MessageCommitted { message } if kind(message))
    }

    pub(crate) fn user(message: &Message) -> bool {
        matches!(message, Message::User(_))
    }

    pub(crate) fn assistant(message: &Message) -> bool {
        matches!(message, Message::Assistant(_))
    }

    pub(crate) fn results(message: &Message) -> bool {
        matches!(message, Message::Tool(_))
    }

    /// Whether `message` delivers job events.
    pub(crate) fn job_events(message: &Message) -> bool {
        let part = |part: &UserPart| matches!(part, UserPart::JobEvents { .. });
        matches!(message, Message::User(parts) if parts.iter().any(part))
    }

    pub(crate) fn job_ended(event: &SessionEvent) -> bool {
        matches!(event, SessionEvent::JobFinished { .. })
    }

    /// Whether an event ends `job`.
    pub(crate) fn job_finished(job: JobId) -> impl Fn(&SessionEvent) -> bool {
        move |event| {
            matches!(event, SessionEvent::JobFinished { job: finished, .. }
                if *finished == job)
        }
    }

    /// What `snapshot` shows `agent` doing.
    pub(crate) fn activity<'a>(
        snapshot: &'a ObservationSnapshot,
        agent: &AgentId,
    ) -> Option<&'a AgentActivity> {
        snapshot.activity.get(agent).map(|activity| &activity.state)
    }

    /// Whether `snapshot` shows `agent` stopped.
    pub(crate) fn stopped(snapshot: &ObservationSnapshot, agent: &AgentId) -> bool {
        matches!(activity(snapshot, agent), Some(AgentActivity::Stopped(_)))
    }

    /// Send the agent job `job` the input `value`, a script expression, as its
    /// owner would.
    pub(crate) async fn answer_child(viewer: &Viewer, job: JobId, value: &str) {
        let source = format!("(await tool.control({{job:{job}, send:{value}}})).unwrap();");
        execute(viewer, source).await.unwrap();
    }

    #[tokio::test]
    async fn a_new_draft_defaults_only_the_unavailable_parts_of_the_last_submission() {
        let root = tempfile::tempdir().unwrap();
        let modes = "modes:\n  ops:\n    capabilities: [read]\n";
        let delegations = "default_delegation: quick\ndelegations:\n  quick: {model: test/first, children: {}}\n  deep: {model: test/second, children: {}}\n";
        let yaml = crate::tests::models(&["second"]) + modes + delegations;
        let sessions = sessions_of(&skyhook::product::Skyhook, root.path(), &yaml);
        let sessions = sessions.await;
        let workspace: Rc<Path> = std::fs::canonicalize(root.path()).unwrap().into();
        for (name, mode, expected_choice, expected_mode) in [
            ("test/second", "ops", "test/second", "ops"),
            ("deep", "removed", "deep", "general"),
            ("test/removed", "removed", "quick", "general"),
            ("gone", "ops", "quick", "ops"),
        ] {
            let choice = if name.contains('/') {
                ModelChoice::Model(name.parse().unwrap())
            } else {
                ModelChoice::Delegation(name.parse().unwrap())
            };
            let mode = mode.parse().unwrap();
            let drafts = drafts(&sessions).await;
            let local = local_preferences(&workspace, &drafts.product);
            local.submit(&Selection { choice, mode }).unwrap();
            let prefs = Prefs::transient();
            prefs.saved.send_replace(local.load().unwrap());
            let (tx, _) = mpsc::unbounded_channel();
            let app = App::new(
                None,
                sessions.clone(),
                workspace.clone(),
                Rc::new(prefs),
                drafts,
                tx,
            );
            assert_eq!(app.choice.as_ref().unwrap().to_string(), expected_choice);
            assert_eq!(app.mode.as_str(), expected_mode);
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
            draft.prefs.clone(),
            drafts,
            tx,
        );
        assert_startup_warnings_ui_only(&mut initial).await;
        let mut work = capture_work(&mut draft);
        draft.session_started(viewer.clone());
        reobserved(&mut draft, &mut work).await;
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
