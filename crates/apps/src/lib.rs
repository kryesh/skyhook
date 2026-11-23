//! The terminal applications' library: the shared command line, batch jobs, the auth, dump
//! and stats commands, a product's pages of saved sessions and the terminal, which the
//! `skyhook` and `skyhook-security` binaries dispatch.

// Whether the terminal's tasks are `Send` is proven through every type a viewer of an
// open session holds, which nest deeper than the default limit.
#![recursion_limit = "256"]
pub mod args;
pub mod auth;
pub mod batch;
pub mod config;
mod dotenv;
pub mod dump;
pub mod pages;
mod shims;
mod state;
pub mod stats;
pub mod tether;
pub mod text;
pub mod tui;
pub mod workspace;

use skyhook::display::{Sessions, Viewer};
use skyhook_display::identity::HostName;
use skyhook_display::product::Profile;
use skyhook_display::tool::policy::ModeCapabilities;
use skyhook_display::{Attendance, Draft, DraftCatalog, Entry, PlaceKind, Refusal, Shutdown};

/// What a new session of `product` the command line opens in its own place, as
/// `attendance` says and blocking `blocked`, is offered now.
pub(crate) async fn catalog(
    sessions: &Sessions,
    product: &HostName,
    attendance: Attendance,
    blocked: &ModeCapabilities,
) -> Result<DraftCatalog, Refusal> {
    let draft = Draft {
        product: product.clone(),
        place: PlaceKind::Own,
        attendance,
        blocked: blocked.clone(),
    };
    sessions.catalog(draft).await
}

/// Leave `viewer`'s session as the command line ends: one its opening launched is rooted
/// here and stops, unless it is closed already; one it joined runs on where it is
/// rooted, its other viewers told nothing.
pub(crate) async fn leave(viewer: &Viewer) -> Result<(), Refusal> {
    match viewer.entry() {
        Entry::Joined => Ok(()),
        Entry::Launched => match viewer.call(Shutdown).await {
            Err(Refusal::Closed(_)) => Ok(()),
            stopped => stopped,
        },
    }
}

/// Why a submitted prompt or script failed.
#[derive(Debug, thiserror::Error)]
pub enum OperationError {
    #[error(transparent)]
    Refused(#[from] skyhook_display::Refusal),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Attachment(#[from] skyhook::attachment::AttachmentError),
    #[error("{}", told(.0))]
    Script(Box<skyhook_display::job::Ended>),
}

/// Why a script ended as it did: its diagnostic, as a host reads it, where it left one.
fn told(ended: &skyhook_display::job::Ended) -> String {
    use skyhook_display::job::JobEnd;
    let targets = skyhook_display::tool::policy::CapabilitySet::default().target_view();
    match (&ended.diagnostic, ended.end) {
        (Some(diagnostic), _) => diagnostic.render(targets),
        (None, JobEnd::Cancelled) => "the script was cancelled".into(),
        (None, JobEnd::Interrupted) => "the script was interrupted".into(),
        (None, JobEnd::Completed | JobEnd::Failed) => "the script failed".into(),
    }
}

impl OperationError {
    /// Whether the session's journal failed, which stopped the session.
    pub fn journal_failed(&self) -> bool {
        matches!(
            self,
            Self::Refused(skyhook_display::Refusal::JournalFailed(_))
        )
    }
}

/// Exit when `result` failed, reporting the error under `label` with its
/// terminal controls escaped.
pub fn exit_on<T>(label: &str, result: Result<T, impl std::fmt::Display>) -> T {
    result.unwrap_or_else(|error| {
        eprintln!("{label}: {}", escape_lines(error));
        std::process::exit(1)
    })
}

/// `text` with every terminal control escaped but its line breaks, which multi-line
/// reports such as a configuration's diagnostics use as structure.
fn escape_lines(text: impl std::fmt::Display) -> String {
    let text = text.to_string();
    let lines = text
        .split('\n')
        .map(skyhook_tools::diagnostic::escape_controls);
    lines.collect::<Vec<_>>().join("\n")
}

/// Load the invocation's `.env` unless the command line is tethered, whose sessions
/// read nothing of it, then start the async runtime; either failing exits under
/// `profile`'s name.
///
/// # Safety
/// The process must still be single-threaded: `.env` loading mutates its environment.
/// Call it once the command line is parsed, before any runtime, terminal worker, provider,
/// or tracing subscriber has started.
pub unsafe fn start(profile: &Profile, mode: &tether::Mode) -> tokio::runtime::Runtime {
    if let tether::Mode::Local = mode {
        // SAFETY: the caller guarantees single-threaded startup.
        exit_on(profile.name(), unsafe { dotenv::load_invocation_env() });
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| "could not start async runtime");
    exit_on(profile.name(), runtime)
}

#[cfg(test)]
mod tests {
    use skyhook_display::Attendance::Attended;
    use skyhook_display::tool::policy::ModeCapabilities;
    use std::sync::Arc;

    /// Await `future`, failing the test at the caller if it stalls.
    #[track_caller]
    pub(crate) fn bounded<T>(future: impl Future<Output = T>) -> impl Future<Output = T> {
        let caller = std::panic::Location::caller();
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(20), future)
                .await
                .unwrap_or_else(|_| panic!("test synchronization timed out at {caller}"))
        }
    }

    /// `sessions` as a front end a server serves them to views them: across a connection,
    /// here in memory, which the server leaves once `departure` says why.
    pub(crate) async fn served(
        sessions: &skyhook::display::Sessions,
        departure: impl Future<Output = skyhook_display::Refusal> + Send + 'static,
    ) -> skyhook::display::Sessions {
        use futures_util::{sink, stream};
        use skyhook::display::Sessions;
        use tokio::sync::mpsc;
        use tokio_util::bytes::Bytes;
        let Sessions::Local(local) = sessions else {
            panic!("served from this process");
        };
        let pipe = || {
            let (sent, received) = mpsc::channel::<Bytes>(1);
            let sink = sink::unfold(sent, async |sent, frame| {
                sent.send(frame).await.map(|()| sent)
            });
            let stream = stream::unfold(received, async |mut received| {
                Some((received.recv().await?, received))
            });
            (Box::pin(sink), Box::pin(stream))
        };
        let ((to_server, server), (to_client, client)) = (pipe(), pipe());
        let unchanged = tokio::sync::broadcast::channel(1).1;
        let serving =
            skyhook::display::serve(local.clone(), server, to_client, departure, unchanged);
        tokio::spawn(serving);
        let versions = local.versions(&local.offered()[0].profile.host).unwrap();
        let connected = skyhook_display::remote::Sessions::connect(client, to_server, versions);
        let (remote, work) = bounded(connected).await.unwrap();
        tokio::spawn(work);
        Sessions::Remote(remote)
    }

    /// An attended new session of the catalog's product in the terminal's own place, its
    /// root as the launch selected it.
    pub(crate) async fn new_session(
        sessions: &skyhook::display::Sessions,
    ) -> skyhook_display::Opening {
        let product = &sessions.offered()[0].profile.host;
        let unblocked = &ModeCapabilities::empty();
        let drafted = crate::catalog(sessions, product, Attended, unblocked)
            .await
            .unwrap();
        skyhook_display::Opening::New {
            product: drafted.catalog.profile.host.clone(),
            place: skyhook_display::Place::Own,
            scope: None,
            model: drafted.model.clone(),
            mode: None,
            approvals: None,
            mcp: drafted.catalog.default_mcp(),
            attendance: Attended,
            blocked: ModeCapabilities::empty(),
        }
    }

    /// What `product`'s sessions in `root` open from as the terminal starts, configured
    /// by `yaml`, with no skills, user instructions or shims.
    pub(crate) async fn sessions_of(
        product: &(impl skyhook::product::Product<Launch = ()> + Clone),
        root: &std::path::Path,
        yaml: &str,
    ) -> skyhook::display::Sessions {
        use skyhook::launch::{Approvals, Hosting, request::ExecutionRequest};
        let config = skyhook::config::Config::from_yaml(yaml).unwrap();
        let request = ExecutionRequest { resume: None };
        let workspace = std::fs::canonicalize(root).unwrap();
        let sessions = crate::workspace::sessions(&workspace);
        let settings = Default::default();
        let host = skyhook::launch::configure(product, settings, (), config, sessions, &request);
        let host = host.await.unwrap();
        let (prefs, _) = crate::state::Prefs::load(&workspace, "state.json");
        let saved = prefs.saved.into_inner();
        let remembered = (saved.model, saved.mode);
        let hosting = Hosting {
            root: skyhook::agent::Root::Local(workspace),
            skills: Default::default(),
            instructions: Default::default(),
            catalog: Default::default(),
            spill: None,
            machines: None,
        };
        let startup = skyhook::launch::startup::Startup {
            host,
            remembered,
            approvals: Approvals::Mode,
        };
        let product = Arc::new(product.clone());
        skyhook::display::Sessions::own(product, startup, hosting)
    }

    /// A command line leaving a session as it ends stops one it launched, and leaves one
    /// it joined running on.
    #[tokio::test]
    async fn leaving_stops_what_was_launched_and_leaves_what_was_joined() {
        use skyhook_display::{Attendance::Attended, Closure, Opening, Refusal, Title};
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions_of(&skyhook::product::Skyhook, root.path(), CONFIG).await;
        let launched = bounded(sessions.open(new_session(&sessions).await))
            .await
            .unwrap();
        let session = launched.facts().id;
        let opening = Opening::resume(session, Attended);
        let joined = bounded(sessions.open(opening)).await.unwrap();
        bounded(super::leave(&joined)).await.unwrap();
        bounded(launched.call(Title)).await.unwrap();
        bounded(super::leave(&launched)).await.unwrap();
        let closed = bounded(joined.call(Title)).await;
        assert_eq!(closed.err(), Some(Refusal::Closed(Closure::Stopped)));
    }

    #[test]
    fn exit_reports_keep_line_breaks_but_escape_other_controls() {
        assert_eq!(
            super::escape_lines("headline\n  file: \u{1b}[2Jtext\r"),
            "headline\n  file: \\u{1b}[2Jtext\\r"
        );
    }

    /// A configuration with one model, `test/first`, on an unreachable server. Its models
    /// come last, so a test can list more after them.
    pub(crate) const CONFIG: &str = "providers:\n  test:\n    dialect: compatible\n    codec: chat_completions\n    base_url: http://127.0.0.1:1\n    models:\n      first:\n        model: fixture\n        max_context: 128000\n        max_output: 4096\n";

    /// [`CONFIG`] with models `test/<name>` for each of `names` listed after its own.
    pub(crate) fn models(names: &[&str]) -> String {
        let entry = |name| {
            format!(
                "      {name}:\n        model: fixture\n        max_context: 128000\n        max_output: 4096\n"
            )
        };
        CONFIG.to_owned() + &names.iter().map(entry).collect::<String>()
    }

    /// A product of `profile`, whose sessions `factory` prepares and whose configuration
    /// edit warns of `warnings`.
    #[derive(Clone)]
    pub(crate) struct Fixture {
        pub(crate) profile: skyhook_display::product::Profile,
        pub(crate) factory: Arc<dyn skyhook::product::SessionFactory>,
        pub(crate) warnings: Vec<String>,
    }
    impl Default for Fixture {
        fn default() -> Self {
            Self {
                profile: skyhook::product::Product::profile(&skyhook::product::Skyhook),
                factory: Arc::new(()),
                warnings: Vec::new(),
            }
        }
    }
    impl skyhook::product::Product for Fixture {
        type Settings = skyhook::product::NoSettings;
        type Launch = ();
        fn profile(&self) -> skyhook_display::product::Profile {
            self.profile.clone()
        }
        async fn configure(
            &self,
            _: &mut skyhook::config::Config,
            _: skyhook::product::NoSettings,
            (): (),
            _: skyhook::product::SessionContext<'_>,
        ) -> Result<skyhook::product::Configured, skyhook::product::Error> {
            Ok(skyhook::product::Configured {
                factory: self.factory.clone(),
                warnings: self.warnings.clone(),
            })
        }
    }
}
