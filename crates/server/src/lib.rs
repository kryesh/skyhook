//! The central Skyhook server: one process on one plain-HTTP port, behind whatever
//! terminates TLS for it, with everything it keeps under one data directory.
//!
//! It keeps [accounts](account) in its system store, signs their holders in by password
//! or through an [OIDC provider](oidc), enrols
//! the machines and the command lines that connect out to it over links, hosts its
//! accounts' sessions and serves them over display connections, and serves a JSON
//! management API. Its [`Settings`] come from the environment, and it is the one
//! Skyhook crate that logs.

// Whether a request's handler is `Send` is proven through every type the server holds
// of its sessions and its peers' connections, which nest deeper than the default limit.
#![recursion_limit = "256"]

use std::{
    collections::HashMap,
    ffi::OsString,
    fs::{File, TryLockError},
    io,
    net::SocketAddr,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

pub mod account;
mod binaries;
mod config;
mod error;
mod http;
mod layer;
mod link;
mod logins;
mod notices;
pub mod oidc;
mod sessions;
pub mod settings;
mod skills;
mod store;
mod token;
mod turns;

pub use binaries::Unlisted;
pub use config::SeedError;
pub use http::WebClient;
pub use settings::Settings;
pub use store::StoreError;

use account::{AccountId, Accounts};
use binaries::Daemons;
use config::Configs;
use error::Error;
use layer::Layers;
use link::Links;
use logins::Logins;
use oidc::Provider;
use sessions::Held;
use settings::{FirstAdmin, PublicUrl, SettingsError, SignInMethods, Variable};
use skyhook::{product::Products, remote::EmbeddedShimCatalog};
use store::Database;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

/// Why the server did not start, or stopped serving.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("the data directory {}: {source}", path.display())]
    DataDir { path: PathBuf, source: io::Error },
    #[error("the data directory {} is in use by another server", .0.display())]
    DataDirHeld(PathBuf),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(
        "{} is new and nobody could sign in to it: set {} and {}, or the SKYHOOK_OIDC_* \
         variables",
        .0.display(), Variable::AdminName, Variable::AdminPassword
    )]
    Unreachable(PathBuf),
    #[error(transparent)]
    FirstAdmin(#[from] SettingsError),
    #[error("the first start: {0}")]
    FirstStart(Box<dyn std::error::Error + Send + Sync>),
    #[error("the seed configuration: {0}")]
    Seed(#[from] SeedError),
    #[error("the shims directory {0}")]
    Shims(Unlisted),
    #[error("the daemons directory {0}")]
    Daemons(Unlisted),
    #[error("what an earlier run left unfinished: {0}")]
    Unfinished(skyhook::db::DbError),
    #[error("listening at {address}: {source}")]
    Listen {
        address: SocketAddr,
        source: io::Error,
    },
    #[error("serving: {0}")]
    Serve(io::Error),
}

struct Server {
    accounts: Accounts,
    links: Arc<Links>,
    layers: Arc<Layers>,
    configs: Arc<Configs>,
    logins: Arc<Logins>,
    /// The shims targets reached from a session's root are bootstrapped with.
    shims: EmbeddedShimCatalog,
    held: Mutex<HashMap<AccountId, Held>>,
    /// The list rows the sessions told that are not yet in the index.
    listing: Mutex<sessions::Listing>,
    public_url: PublicUrl,
    /// The daemon binaries it hands out.
    daemons: Daemons,
    /// The web client its pages are.
    web: http::Site,
    /// The provider browsers sign in with, if any.
    oidc: Option<Provider>,
    /// The connections requests were switched to.
    connections: http::Connections,
    /// The work the server does beside its accounts' sessions: its events, and its
    /// providers' sign-ins.
    tasks: TaskTracker,
    /// Cancelled once the server stops: nothing more is held, no event starts, and a
    /// sign-in under way ends.
    stopping: CancellationToken,
}

impl Server {
    fn over(
        system: Database,
        data: &Path,
        products: Products,
        public_url: PublicUrl,
        (daemons, shims, web): (Daemons, EmbeddedShimCatalog, WebClient),
        sign_in: SignInMethods,
    ) -> Self {
        let system = Arc::new(system);
        let layers = Arc::new(Layers::new(system.clone(), data));
        let (tasks, stopping) = (TaskTracker::new(), CancellationToken::new());
        let routing = config::Routing::new(&products);
        let links = Links::new(
            system.clone(),
            public_url.required_server().cloned(),
            routing,
        );
        let links = Arc::new(links);
        let told = (links.notices.clone(), products.capabilities());
        let logins = Logins::new(layers.clone(), told, tasks.clone(), stopping.clone());
        let configs = Configs::new(layers.clone(), products, logins.clone(), links.clone());
        Self {
            accounts: Accounts::new(
                system,
                links.online.clone(),
                links.notices.clone(),
                &sign_in,
            ),
            links,
            configs: Arc::new(configs),
            logins,
            layers,
            shims,
            held: Mutex::default(),
            listing: Mutex::default(),
            oidc: (sign_in.into_oidc()).map(|oidc| Provider::new(oidc, &public_url)),
            web: http::Site::new(web, &public_url),
            public_url,
            daemons,
            connections: http::Connections::default(),
            tasks,
            stopping,
        }
    }

    /// Hold the data directory, open the system store in it, creating what is not there,
    /// and see to the store's [first start](Self::first_start), which reads the
    /// environment with `read`. The directory is held for as long as the file this
    /// returns beside the server is kept.
    async fn start(
        settings: Settings,
        read: impl Fn(&str) -> Option<OsString>,
        products: Products,
        web: WebClient,
    ) -> Result<(Arc<Self>, File), RunError> {
        let Settings {
            data_dir,
            shims_dir,
            daemons_dir,
            public_url,
            seed_config,
            sign_in,
            ..
        } = settings;
        let data = data_dir.clone();
        let system = skyhook_base::blocking(move || {
            // The directory holds password and token hashes: one the server makes is
            // its user's alone.
            let made = std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&data_dir);
            match made {
                Ok(()) => {
                    let held = hold(&data_dir)?;
                    let system = Database::open(data_dir.join("system.db"))?;
                    layer::abandon_staged(&data_dir);
                    Ok((system, held))
                }
                Err(source) => Err(RunError::DataDir {
                    path: data_dir,
                    source,
                }),
            }
        });
        let (mut system, held) = system.await?;
        let first = system.first_start.take();
        let shims = match shims_dir {
            Some(directory) => skyhook_base::blocking(move || binaries::shims(directory)).await,
            None => Ok(EmbeddedShimCatalog::default()),
        };
        let shims = shims.map_err(RunError::Shims)?;
        for platform in shims.platforms() {
            tracing::info!(%platform, "offering a shim");
        }
        let daemons = match daemons_dir {
            Some(directory) => skyhook_base::blocking(move || Daemons::listed(directory)).await,
            None => Ok(Daemons::default()),
        };
        let daemons = daemons.map_err(RunError::Daemons)?;
        for platform in daemons.platforms() {
            tracing::info!(%platform, "offering a daemon");
        }
        let server = Arc::new(Self::over(
            system,
            &data,
            products,
            public_url,
            (daemons, shims, web),
            sign_in,
        ));
        server.first_start(first, &data, read, seed_config).await?;
        let finishing = server.finish_deletions().await;
        finishing.map_err(RunError::Unfinished)?;
        server.settle_rows().await.map_err(RunError::Unfinished)?;
        Ok((server, held))
    }

    /// Take what a deployment gives a new store, the first admin the environment `read`
    /// reads names and the seed `seed`, in the one write that ends the store's first
    /// start, on `data`; a store that has had it reads neither. A first start that would
    /// leave nobody able to sign in is refused, as one whose admin or seed is refused is,
    /// and takes nothing.
    async fn first_start(
        &self,
        first: Option<store::FirstStart>,
        data: &Path,
        read: impl Fn(&str) -> Option<OsString>,
        seed: Option<PathBuf>,
    ) -> Result<(), RunError> {
        let failed = |error: Error| RunError::FirstStart(error.into());
        let system = &self.layers.system;
        let Some(first) = first else {
            if let Some(seed) = seed {
                tracing::info!(
                    seed = %seed.display(),
                    "the data directory had its first start before: the seed is not read again"
                );
            }
            return Ok(());
        };
        let admin = FirstAdmin::from_environment(read)?;
        if admin.is_none() && self.oidc.is_none() {
            return Err(RunError::Unreachable(data.to_owned()));
        }
        let seed = self.configs.read_seed(seed).await?;
        let write = move |db: &skyhook::db::Db| -> Result<_, Error> {
            let admin = admin
                .map(|admin| account::first_admin(db, admin))
                .transpose()?;
            seed.put(db)?;
            Ok((admin, seed))
        };
        let (admin, seed) = first.write(system, write).await.map_err(failed)?;
        if let Some(admin) = admin {
            tracing::info!(account = %admin.name, "created the first admin");
        } else if !self.oidc.as_ref().is_some_and(Provider::decides_roles) {
            tracing::warn!(
                "first start completed with no admin: {} is unset, so OIDC creates only users; \
                 later starts will not read {} or {} to create a local admin",
                Variable::OidcAdminRole,
                Variable::AdminName,
                Variable::AdminPassword
            );
        }
        seed.imported();
        Ok(())
    }
}

/// Hold the data directory `data` against every other server while the file this
/// returns is open, or refuse it if another server holds it. The lock is the one a
/// session's directory is held with: an exclusive `flock` on a `lock` file, which
/// belongs to the open file, so closing some other descriptor of that file, as SQLite
/// does of its own, does not release it as it would a POSIX `fcntl` lock. The kernel
/// releases it when the process ends, so no stale lock outlives a server. It blocks.
fn hold(data: &Path) -> Result<File, RunError> {
    let failed = |source| RunError::DataDir {
        path: data.to_owned(),
        source,
    };
    let file = (File::options().create(true).truncate(false).write(true))
        .open(data.join("lock"))
        .map_err(failed)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(RunError::DataDirHeld(data.to_owned())),
        Err(TryLockError::Error(source)) => Err(failed(source)),
    }
}

/// Serve the deployment `settings` describe, which the environment `read` reads gives its
/// first admin, hosting `products` and serving `web` as its pages, until `stop` completes,
/// then stop as [`serve`] does.
pub async fn run(
    settings: Settings,
    read: impl Fn(&str) -> Option<OsString>,
    products: Products,
    web: WebClient,
    stop: impl Future<Output = ()> + Send + 'static,
) -> Result<(), RunError> {
    let address = settings.listen;
    let (server, held) = Server::start(settings, read, products, web).await?;
    let listener = tokio::net::TcpListener::bind(address).await;
    let listener = listener.map_err(|source| RunError::Listen { address, source })?;
    if server.public_url.is_plain() {
        tracing::warn!(
            "the public URL is plain http: sign-ins, enrolment tokens, passwords and everything \
             sessions read and run cross the network unencrypted"
        );
    }
    if !server.web.has_page() {
        tracing::warn!("no web client is staged: run `just build-web` and refresh the page");
    }
    tracing::info!(%address, url = %server.public_url.server(), "listening");
    serve(server, held, listener, stop).await
}

/// Serve `server`, which holds its data directory while `held` is open, on `listener`
/// until `stop` completes. Then accept nothing new, stop the server in order, whose
/// closing of its connections ends the requests in hand rather than waiting for them,
/// wait for those connections to end, and release the data directory last.
async fn serve(
    server: Arc<Server>,
    held: File,
    listener: tokio::net::TcpListener,
    stop: impl Future<Output = ()> + Send + 'static,
) -> Result<(), RunError> {
    let accepting = tokio_util::sync::CancellationToken::new();
    let (listener, router) = (
        server.connections.listening(listener),
        http::router(server.clone()),
    );
    let served = axum::serve(listener, router);
    let served = served.with_graceful_shutdown(accepting.clone().cancelled_owned());
    let mut served = std::pin::pin!(served.into_future());
    let failed = tokio::select! {
        served = &mut served => Some(served),
        () = stop => None,
    };
    accepting.cancel();
    server.stop().await;
    let served = match failed {
        Some(served) => served,
        None => served.await,
    };
    drop(held);
    tracing::info!("stopped");
    served.map_err(RunError::Serve)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use super::*;
    use crate::account::{
        Caller, Role,
        tests::{caller, insert, name},
    };

    // The hash of `root`, at the least cost Argon2 has.
    pub(crate) const ROOT_PASSWORD: (&str, &str) = (
        "SKYHOOK_ADMIN_PASSWORD",
        "$argon2id$v=19$m=8,t=1,p=1$WNWSXxyLzSXfbvmSIGMaFg$ffJy7UyUC4OzmV6WgNVGx45klzTINU0YZ8MLU8hZtV8",
    );

    /// Await `future`, failing the test at the caller if it stalls.
    #[track_caller]
    pub(crate) fn bounded<T>(future: impl Future<Output = T>) -> impl Future<Output = T> {
        let caller = std::panic::Location::caller();
        async move {
            tokio::time::timeout(Duration::from_secs(20), future)
                .await
                .unwrap_or_else(|_| panic!("test synchronization timed out at {caller}"))
        }
    }

    /// What `read` reads once it reads something, which is how a test waits for what
    /// the server does in its own time.
    #[track_caller]
    pub(crate) fn until<T>(mut read: impl AsyncFnMut() -> Option<T>) -> impl Future<Output = T> {
        bounded(async move {
            loop {
                if let Some(read) = read().await {
                    return read;
                }
                tokio::task::yield_now().await;
            }
        })
    }

    /// A server over a new system store under `data` that has had its first start,
    /// which its peers know as `public_url`, with the admin `root` and the user `alice`,
    /// each with its name for a password, `daemons` for its daemon binaries, and the
    /// [fixture products](crate::config::tests::products).
    pub(crate) async fn server(data: &Path, public_url: &str, daemons: Option<PathBuf>) -> Server {
        seeded_server(data, public_url, daemons, None).await
    }

    /// As [`server`], seeding the local model provider when hosting sessions.
    pub(crate) async fn seeded_server(
        data: &Path,
        public_url: &str,
        daemons: Option<PathBuf>,
        local: Option<String>,
    ) -> Server {
        let shims = EmbeddedShimCatalog::default();
        let mut system = Database::open(data.join("system.db")).unwrap();
        let first = system.first_start.take().unwrap();
        first
            .write(&system, move |db| {
                insert(db, name("root"), Role::Admin)?;
                insert(db, name("alice"), Role::User)?;
                if let Some(body) = local {
                    crate::config::tests::seed_local(db, &body)?;
                }
                Ok::<_, Error>(())
            })
            .await
            .unwrap();
        let products = crate::config::tests::products();
        let url = public_url.parse().unwrap();
        let daemons = daemons.map(|daemons| Daemons::listed(daemons).unwrap());
        let (daemons, passwords) = (daemons.unwrap_or_default(), SignInMethods::Passwords(None));
        let web = WebClient::default();
        let files = (daemons, shims, web);
        Server::over(system, data, products, url, files, passwords)
    }

    /// A server with the admin `root` and the user `alice`, and the caller of each.
    pub(crate) async fn fixture() -> (tempfile::TempDir, Server, Caller, Caller) {
        let data = tempfile::tempdir().unwrap();
        let server = server(data.path(), "http://skyhook.example", None).await;
        let root = caller(&server.accounts, "root").await;
        let alice = caller(&server.accounts, "alice").await;
        (data, server, root, alice)
    }

    /// The settings of a deployment on `data` that names no more than it must.
    pub(crate) fn settings(data: &Path) -> Settings {
        Settings {
            data_dir: data.to_owned(),
            shims_dir: None,
            daemons_dir: None,
            listen: (std::net::Ipv4Addr::LOCALHOST, 0).into(),
            public_url: "http://skyhook.example".parse().unwrap(),
            seed_config: None,
            sign_in: SignInMethods::Passwords(None),
        }
    }

    /// A server stopping tells a session's viewer why, closes the session and the
    /// connection it was viewed on, waits for all it started, and only then lets go of
    /// its data directory. Neither a request in hand whose body never arrives nor one
    /// whose head never ends, which need no sign-in, holds any of it.
    #[tokio::test]
    async fn a_stopped_server_has_closed_all_it_started_and_let_go_of_its_directory() {
        use skyhook_display::{Closure, List, Missed};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut hosted = crate::sessions::tests::Hosted::start().await;
        let alice = hosted.connect("alice").await;
        let viewer = crate::sessions::tests::chat(&alice, None).await;
        let session = viewer.facts().id;
        let mut updates = bounded(viewer.observe()).await.unwrap().updates;
        let sessions = hosted.sessions("alice").await;
        let address = hosted.origin().replace("http://", "");
        let mut headless = tokio::net::TcpStream::connect(&address).await.unwrap();
        let head = b"POST /api/v1/sign-in HTTP/1.1\r\nHost: skyhook\r\n";
        headless.write_all(head).await.unwrap();
        let mut stalled = tokio::net::TcpStream::connect(address).await.unwrap();
        let head = "POST /api/v1/sign-in HTTP/1.1\r\nHost: skyhook\r\nExpect: 100-continue\r\n\
                    Content-Type: application/json\r\nContent-Length: 64\r\n\r\n";
        stalled.write_all(head.as_bytes()).await.unwrap();
        // Asked to go on, the request is in hand, its handler reading the body.
        let mut continued = [0; 25];
        bounded(stalled.read_exact(&mut continued)).await.unwrap();
        assert_eq!(&continued, b"HTTP/1.1 100 Continue\r\n\r\n");
        hosted.stop().await;
        let missed = crate::sessions::tests::ended(&mut updates).await;
        assert_eq!(missed, Missed::Closed(Closure::Stopping));
        let open = skyhook::session::SessionStore::is_open(&sessions, session).await;
        assert!(!open.unwrap());
        assert!(bounded(alice.call(List::newest())).await.is_err());
        hold(&hosted.data).unwrap();
    }

    /// What a deployment gives a new store, the first admin and the seed, is taken at
    /// its first start, in one write: the admin's name and password hash together, or
    /// neither. A later start reads neither, whatever it is given. A first start that
    /// leaves nobody able to sign in, or whose admin is malformed, is refused and takes
    /// nothing, so the next start is the first.
    #[tokio::test]
    async fn the_first_start_takes_the_first_admin_and_the_seed_once() {
        use crate::account::tests::password;
        const NAME: (&str, &str) = ("SKYHOOK_ADMIN_NAME", "root");
        const MALFORMED: (&str, &str) = ("SKYHOOK_ADMIN_NAME", "Root");
        const PLAIN: (&str, &str) = ("SKYHOOK_ADMIN_PASSWORD", "root");
        let data = tempfile::tempdir().unwrap();
        let seed = data.path().join("config.yaml");
        let start = |directory: &str, variables: &[(&'static str, &'static str)], depth: u8| {
            std::fs::write(&seed, format!("max_child_depth: {depth}\n")).unwrap();
            let (directory, seed) = (data.path().join(directory), seed.clone());
            let variables = variables.to_vec();
            let read = move |name: &str| match name {
                "SKYHOOK_DATA_DIR" => Some(directory.clone().into()),
                "SKYHOOK_SEED_CONFIG" => Some(seed.clone().into()),
                name => (variables.iter())
                    .find(|(variable, _)| *variable == name)
                    .map(|(_, value)| value.into()),
            };
            let settings = Settings::from_environment(&read).unwrap();
            let products = crate::config::tests::products();
            Server::start(settings, read, products, WebClient::default())
        };
        // With an account's files but no inventory, even a valid first admin
        // must not let recovery start treating those files as abandoned.
        let lost = data.path().join("lost");
        let sessions = lost.join("users/7/sessions");
        let staging = lost.join(layer::STAGING);
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir(&staging).unwrap();
        let path = lost.join("system.db");
        let refused = || async {
            let result = start("lost", &[NAME, ROOT_PASSWORD], 2).await;
            assert!(matches!(result, Err(RunError::Store(_))));
            assert!(sessions.is_dir() && staging.is_dir());
        };
        refused().await;
        assert!(!path.exists());
        File::create(&path).unwrap();
        refused().await;
        assert_eq!(path.metadata().unwrap().len(), 0);
        let blank = data.path().join("blank.db");
        drop(Database::open(blank.clone()).unwrap());
        std::fs::rename(blank, &path).unwrap();
        refused().await;

        for variables in [&[][..], &[NAME]] {
            let refused = start("local", variables, 2).await.err().unwrap();
            assert!(matches!(refused, RunError::Unreachable(_)), "{refused}");
        }
        use Variable::{AdminName, AdminPassword};
        for (variables, at_fault) in [
            ([MALFORMED, ROOT_PASSWORD], AdminName),
            ([NAME, PLAIN], AdminPassword),
        ] {
            let refused = start("local", &variables, 2).await.err().unwrap();
            let named = matches!(
                &refused,
                RunError::FirstAdmin(
                    SettingsError::Name(variable, _) | SettingsError::PasswordHash(variable)
                ) if *variable == at_fault
            );
            assert!(named, "{refused}");
        }
        drop(start("local", &[NAME, ROOT_PASSWORD], 3).await.unwrap());
        let later = [
            &[("SKYHOOK_ADMIN_NAME", "admin"), ROOT_PASSWORD][..],
            &[NAME],
        ];
        for variables in later {
            drop(start("local", variables, 4).await.unwrap());
        }
        let (server, _held) = start("local", &[MALFORMED, PLAIN], 4).await.unwrap();

        let (_, root) = server
            .accounts
            .sign_in("root", password("root"))
            .await
            .unwrap();
        let local = account::Access::Local { password: true };
        assert_eq!((root.role, root.access), (account::Role::Admin, local));
        assert_eq!(server.accounts.list().await.unwrap(), [root]);
        let sql = "SELECT body FROM value WHERE key = 'max_child_depth'";
        let read = move |db: &skyhook::db::Db| db.query(sql, Vec::new(), |row| Ok(row.get(0)?));
        let depth: Vec<String> = server.layers.system.read(read).await.unwrap();
        assert_eq!(depth, ["3\n"]);

        let oidc = [
            ("SKYHOOK_OIDC_ISSUER", "https://id.example"),
            ("SKYHOOK_OIDC_CLIENT_ID", "skyhook"),
            ("SKYHOOK_OIDC_CLIENT_SECRET", "secret"),
            NAME,
        ];
        // OIDC without an admin role still starts, but warns once that the
        // opportunity to create a local admin at startup has passed.
        let log = data.path().join("warnings");
        let warnings = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(File::create(&log).unwrap())
            .finish();
        let capture = tracing::subscriber::set_default(warnings);
        drop(start("oidc", &oidc, 2).await.unwrap());
        let warning = std::fs::read_to_string(&log).unwrap();
        assert!(warning.contains("no admin"), "{warning}");
        assert!(warning.contains("SKYHOOK_OIDC_ADMIN_ROLE"), "{warning}");
        assert!(warning.contains("later starts"), "{warning}");

        let mut later = oidc.to_vec();
        later.push(ROOT_PASSWORD);
        let (server, held) = start("oidc", &later, 2).await.unwrap();
        assert!(server.accounts.list().await.unwrap().is_empty());
        drop((server, held));
        let mut mapped = oidc.to_vec();
        mapped.push(("SKYHOOK_OIDC_ADMIN_ROLE", "admins"));
        drop(start("mapped", &mapped, 2).await.unwrap());
        drop(capture);
        let warnings = std::fs::read_to_string(log).unwrap();
        assert_eq!(warnings.matches("no admin").count(), 1, "{warnings}");
        // First start completed, but nobody has signed in yet. Restoring just
        // this store over another installation's files is no safer than a blank.
        std::fs::rename(data.path().join("oidc/system.db"), &path).unwrap();
        refused().await;

        // A committed last-account deletion, on the other hand, can leave its
        // directory for the next startup to finish removing.
        let db = skyhook::db::Db::connect(&path, skyhook::db::OpenMode::Open).unwrap();
        db.batch(
            "INSERT INTO account (id, name, role, kind, created, enrolment_token, enrolment_token_hash)
             VALUES (7, 'alice', 'user', 'local', 0, randomblob(32), randomblob(32));
             INSERT INTO account_deleting VALUES (7);
             DELETE FROM account;",
        ).unwrap();
        drop(db);
        drop(start("lost", &oidc, 2).await.unwrap());
        assert!(!sessions.exists());
    }

    /// A server holds its data directory while it runs: another started on it is
    /// refused, naming the directory.
    #[tokio::test]
    async fn a_second_server_on_a_held_data_directory_is_refused() {
        let data = tempfile::tempdir().unwrap();
        drop(server(data.path(), "http://skyhook.example", None).await);
        let start = || {
            let products = crate::config::tests::products();
            Server::start(
                settings(data.path()),
                |_| None,
                products,
                WebClient::default(),
            )
        };
        let _running = start().await.unwrap();
        let refused = start().await.err().unwrap();
        assert!(matches!(&refused, RunError::DataDirHeld(path) if path == data.path()));
        let named = data.path().display().to_string();
        assert!(refused.to_string().contains(&named), "{refused}");
    }
}
