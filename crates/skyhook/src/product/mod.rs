//! What a product supplies every host: its identity, its configuration edit, and the
//! extension each of its sessions carries, with the pages and forms that extension shows.
mod hosted;
pub mod text;

pub use hosted::{Admitted, Configuring, Duplicate, Hosted, Launching, Products, Unhosted};

use crate::{
    agent::{HarnessConfig, HostSession, HostStateFuture, SessionHandle},
    config::{Config, Refused},
    session::Schema,
};
use skyhook_base::decode::{Decode, Fields, Layer};
use skyhook_display::config::effective::{Delegated, Shared};
use skyhook_display::config::row::Row;
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::product::form::{ScopeForm, ScopeReply};
use skyhook_display::product::page::{Disclosed, Page};
use skyhook_display::product::{Presentation, Profile, RootMode, Rooting};
use skyhook_display::session::{HostCursor, HostEvent};
use skyhook_display::tool::policy::Requires;
use std::{future::Future, path::Path, pin::Pin, sync::Arc};

/// A product failure, displayed by the host with terminal controls escaped.
pub type Error = Box<dyn std::error::Error + Send + Sync>;
/// What a view an extension does not offer is read as.
pub fn unoffered() -> Error {
    "view is not available".into()
}

/// Object-safe asynchronous session work.
pub type HookFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, Error>> + Send + 'a>>;

/// What a session is opened as. Only a new session carries scope answers.
#[derive(Clone, Copy, Debug)]
pub enum Opening<'a> {
    /// A new session, with the scope form's answers when the host sent them; a launch
    /// refuses answers its factory's form does not offer before the factory sees them.
    New(Option<&'a ScopeReply>),
    Resume(SessionId),
}

/// Context available before constructing a harness, including the identity of a resumed session.
#[derive(Clone, Copy, Debug)]
pub struct SessionContext<'a> {
    pub sessions: &'a Path,
    pub opening: Opening<'a>,
}

/// What a host stores for a product: the product's own settings, decoded from the documents
/// the host keeps them in and layers as it layers the shared configuration's, each
/// top-level map by the names of its entries.
pub trait Settings: Decode + Fields + Default + Send + 'static {
    /// The least trusted layer that writes the settings, where a host layers them: a host
    /// refuses them written in any layer less trusted.
    const WRITER: Layer = Layer::User;

    /// What the settings' parts refuse of each other, each by its path from the
    /// document's root.
    fn check(&self) -> Vec<Refused> {
        Vec::new()
    }

    /// What an account reads of `row`, an entry of the system's layer, of settings that
    /// hold that row alone: what the product's sessions run with of it, where that is more
    /// than its name. Only what its sessions run with may be shown, never a credential nor
    /// where one is read from.
    fn shared(&self, _row: &Row) -> Shared {
        Shared::Named
    }

    /// The delegation the settings make for sessions launched from `config`, where the
    /// product's [profile](Product::profile) declares one, as [`Product::configure`] gives
    /// them it.
    fn delegation(&self, _config: &Config) -> Option<Delegated> {
        None
    }
}

#[derive(Debug, Default, Decode)]
pub struct NoSettings {}
impl Settings for NoSettings {}

/// The schema `product`'s sessions are hosted with: its tables, presented as its profile
/// says. Every schema of a product's sessions is this one ([`Hosted::schema`]).
pub fn schema<P: Product + ?Sized>(product: &P) -> Schema {
    product.tables().presented(product.profile().presentation)
}

/// A product resolves its configuration before runtime admission.
///
/// `configure` runs inside the async runtime; `profile` must not write stdout or start
/// threads, as a host may still be starting up when it asks.
pub trait Product: Send + Sync + 'static {
    type Settings: Settings;
    /// What one launch chooses beside the settings.
    type Launch: Send + 'static;

    fn profile(&self) -> Profile;

    /// The journal and any tables this product adds to each session. [`Hosted::schema`]
    /// takes the session's presentation from the product's profile. A session of this
    /// product in a supported older format is upgraded on resume, not on listing.
    fn tables(&self) -> Schema {
        Schema::JOURNAL
    }

    /// Edit resolved configuration before admission; a host's configuration dump shows the
    /// result and sessions run with it. Returns what the product warns of the settings it
    /// was handed, which the host shows, and the factory for actual session openings.
    /// Drafts are lazy; their factory is called only when first submitted. Must not read
    /// configuration files, create runs, connect MCP, or write stdout.
    fn configure(
        &self,
        _config: &mut Config,
        _settings: Self::Settings,
        _launch: Self::Launch,
        _context: SessionContext<'_>,
    ) -> impl Future<Output = Result<Configured, Error>> + Send {
        async { Ok(Configured::default()) }
    }

    /// Show what `launch` chooses as the values of `form`, a new session's scope form as
    /// another host of this product made it from its own settings: a front end that opens
    /// sessions there chooses with the form's answers what this host's launch chooses.
    fn fill(&self, _launch: &Self::Launch, _form: &mut ScopeForm) {}

    /// The product's page of the sessions `ids`, kept in `sessions`, read without opening
    /// any or configuring anything, supplying records and detail only for what `open`
    /// shows. Like [`SessionExtension::refresh`], the future must be cancellation-safe and
    /// must not block an executor.
    fn survey(
        &self,
        _sessions: &Path,
        _ids: Vec<SessionId>,
        _open: Disclosed,
    ) -> impl Future<Output = Result<Page, Error>> + Send {
        async { Err("the product has no page of its sessions".into()) }
    }

    /// The saved session `session`, kept in `sessions`, as its extension's view `view`
    /// shows it, read without opening it or configuring anything, supplying what `open`
    /// shows.
    fn inspect(
        &self,
        _view: usize,
        _sessions: &Path,
        _session: SessionId,
        _open: Disclosed,
    ) -> impl Future<Output = Result<Page, Error>> + Send {
        async { Err("view is not available".into()) }
    }
}

/// What a product's configuration edit produced.
pub struct Configured {
    /// What the product warns of its settings. A host that knows where it read them says
    /// so with each.
    pub warnings: Vec<String>,
    pub factory: Arc<dyn SessionFactory>,
}

impl Default for Configured {
    fn default() -> Self {
        Self {
            warnings: Vec::new(),
            factory: Arc::new(()),
        }
    }
}

/// The plain coding-agent harness: no settings, launch choices or session tables.
#[derive(Clone, Copy)]
pub struct Skyhook;
impl Product for Skyhook {
    type Settings = NoSettings;
    type Launch = ();

    fn profile(&self) -> Profile {
        Profile {
            host: "skyhook".parse().expect("the host name is nonblank"),
            display_name: "Skyhook".into(),
            root_mode: RootMode::Switchable,
            rooting: Rooting::Workspace,
            capabilities: Vec::new(),
            required: Requires::none(),
            badge: None,
            presentation: Presentation::Workbench,
            delegation: None,
        }
    }
}

/// Shared process configuration, preparing a separate extension for each session.
///
/// A resumed session's resources are its own: tables the product keeps in its sessions
/// (see [`Product::tables`]) reach tools through their context and the extension through
/// the session it is handed.
pub trait SessionFactory: Send + Sync + 'static {
    /// The scope a new session's draft is written with: shown above the conversation
    /// and sent with the first message, whose text the form supplies when the draft is
    /// empty. The answers reach `prepare` with the new opening. Built from what the
    /// factory already holds; nothing is read here.
    fn form(&self, _context: SessionContext<'_>) -> Option<ScopeForm> {
        None
    }

    /// Edit what the session opened runs with: its prompts, tools and extension, the
    /// session's own resources rather than the process's current run.
    fn prepare<'a>(
        &'a self,
        _config: &'a mut HarnessConfig,
        _context: SessionContext<'a>,
    ) -> HookFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}
impl SessionFactory for () {}

/// Resources retained with an opened session, including its views and actions.
/// Hooks always belong to the session that supplied them, even after the user switches sessions.
pub trait SessionExtension: Send + Sync + 'static {
    /// The titles of stable read-only tabs, each a page beside the session's live agents.
    /// The host owns cycling, headers, and refresh scheduling.
    fn views(&self) -> &[&'static str] {
        &[]
    }

    /// Read `views()[view]` off the UI thread, as `session`, the session that supplied
    /// this extension, sees it, supplying records and detail only for what `open` shows.
    /// The host lays the page out with its own theme, reflow and scrolling. The host runs
    /// one refresh per session at a time and bounds it; the future must be
    /// cancellation-safe and must not spawn detached work or block an executor. Return
    /// the same `Arc` for an unchanged page: the host lays a page out again only when it
    /// receives another one.
    fn refresh(
        &self,
        _view: usize,
        _session: SessionHandle,
        _open: Disclosed,
    ) -> HookFuture<'_, Arc<Page>> {
        Box::pin(async { Err(unoffered()) })
    }

    /// Set up what the session runs with, and recover what an interrupted setup left
    /// undone: a new session's as it is begun; a reopened one's as the last step of its
    /// activation, before the work of any call, which waits for it, while calls through
    /// `session`, or a clone of it, run at once. A session only viewed never reaches it, and
    /// its product tables refuse every write. A failure refuses the call that ran it, a
    /// new session's `Begin` or the call that activated a reopened one, and the next
    /// such call runs it again; or the opening that carried a new session's first message,
    /// which then leaves nothing of the session.
    fn opened<'a>(
        &'a self,
        _session: &'a SessionHandle,
        _context: SessionContext<'a>,
    ) -> HookFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    /// The scope `session` runs under, as the factory's form with those values: shown
    /// frozen above the conversation of a session the host opens that it did not
    /// start from a draft. Read as a viewer begins the session, after a new session's
    /// [`Self::opened`].
    fn scope<'a>(&'a self, _session: &'a SessionHandle) -> HookFuture<'a, Option<ScopeForm>> {
        Box::pin(async { Ok(None) })
    }

    /// The product's section of `agent`'s next request in `session`, one with the
    /// product's tables; `None` adds nothing to that request. It joins every request's
    /// state block and the compaction summary's, so what it says is never lost to
    /// compaction. An interrupt drops the future and ends the request it was for.
    fn state<'a>(&'a self, _session: HostSession<'a>, _agent: &'a AgentId) -> HostStateFuture<'a> {
        Box::pin(std::future::ready(None))
    }

    /// What the product's log holds for `agent` after `since`, how far the last event it
    /// was given went, or from its start when it was given none. Asked only as a
    /// request is about to be made: the event joins the job events delivered with it,
    /// in one commit with how far it went, so each is given once and none starts,
    /// reopens or keeps open the agent's work, or ends a wait. `None` gives nothing; a
    /// failure fails the request. An interrupt drops the future and commits nothing.
    fn events<'a>(
        &'a self,
        _session: HostSession<'a>,
        _agent: &'a AgentId,
        _since: Option<HostCursor>,
    ) -> HookFuture<'a, Option<HostEvent>> {
        Box::pin(std::future::ready(Ok(None)))
    }
}
impl SessionExtension for () {}
