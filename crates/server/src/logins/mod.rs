//! Signing a provider in on the server: a sign-in of one layer's entry, begun by an
//! account with the device flow, which the server polls until the service accepts it, or
//! with the browser flow, whose return the front end that began it catches and hands
//! over; the server then keeps the login with that layer's entry, where sessions read and
//! refresh it. The tokens never leave the server; what crosses is where to enter the code
//! and the code, or where a browser grants the sign-in and what it returned, and which
//! sign-in it is.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use skyhook::{
    config::Config,
    db::Db,
    provider::dialect::{ConfigHome, Login, LoginFlow, LoginPresenter},
};
use skyhook_display::{
    Attempt as Shown, AttemptId, Authorizing, Checked, DeviceCode, ProviderLogin, Settle,
    provider::{
        ProviderError, ProviderErrorKind::Authentication, login::Returned, model::ProviderName,
    },
};
use tokio::sync::{oneshot, watch};
use tokio_util::{
    sync::CancellationToken,
    task::{AbortOnDropHandle, TaskTracker},
};

use crate::{
    Error,
    account::{Account, AccountId, Asker, Leave},
    layer::{Layer, Layers},
};

mod store;

use store::{Entry, Keeper, SignIn, Store, Turns};

/// The sign-ins of the layers' provider entries and the logins they keep: of each entry,
/// the sign-in under way or the last one, bound to the entry's text as that sign-in
/// found it, and the turn its login is read, refreshed, kept and forgotten in.
pub(crate) struct Logins {
    layers: Arc<Layers>,
    turns: Turns,
    current: Mutex<HashMap<Entry, Attempt>>,
    next: AtomicU64,
    /// The server's tasks, which its stop ends and awaits: each sign-in's flow is one.
    tasks: TaskTracker,
    stopping: CancellationToken,
}

/// A provider entry as one read of the layers found it, for an account: the layer that
/// defines it, its text there, which a sign-in of it is bound to, and the shared
/// configuration it was read in.
pub(crate) struct Defined {
    pub(crate) account: AccountId,
    pub(crate) layer: Layer,
    pub(crate) provider: ProviderName,
    pub(crate) revision: String,
    pub(crate) config: Config,
}

impl Defined {
    fn entry(&self) -> Entry {
        Entry::of(self.layer, self.account, &self.provider)
    }
}

/// A sign-in of an entry: which it is, where it stands, and for one in a browser, where
/// its return goes. Dropping it, as it is forgotten, ends it.
struct Attempt {
    id: AttemptId,
    phase: Arc<watch::Sender<Phase>>,
    returns: Option<Returns>,
    _flow: AbortOnDropHandle<()>,
}

impl Drop for Attempt {
    fn drop(&mut self) {
        end(&self.phase, Ended::Withdrawn);
    }
}

/// Where a browser sign-in's return goes: only the account that began it hands it over,
/// once.
struct Returns {
    began: AccountId,
    to: Option<oneshot::Sender<Returned>>,
}

/// Where a sign-in stands: what its first answer, its status and its outcome are all
/// read from.
enum Phase {
    /// Asking the service for a code.
    Starting,
    /// Waiting for the code to be entered.
    Pending(DeviceCode),
    /// Waiting for what a browser returned.
    Browser,
    Ended(Ended),
}

enum Ended {
    Kept,
    Failed(String),
    /// As another sign-in of the entry began.
    Replaced,
    /// As its entry changed or was signed out, or its account was deleted.
    Withdrawn,
}

impl Phase {
    fn ended(&self) -> bool {
        matches!(self, Self::Ended(_))
    }

    fn shown(&self) -> Option<Shown> {
        match self {
            Self::Starting | Self::Ended(Ended::Kept) => None,
            Self::Pending(code) => Some(Shown::Pending(code.clone())),
            Self::Browser => Some(Shown::Browser),
            Self::Ended(Ended::Failed(reason)) => Some(Shown::Failed(reason.clone())),
            Self::Ended(Ended::Replaced) => Some(Shown::Replaced),
            Self::Ended(Ended::Withdrawn) => Some(Shown::Failed(Error::Replaced.to_string())),
        }
    }
}

/// End the sign-in standing at `phase` as `ended`, unless it has ended.
fn end(phase: &watch::Sender<Phase>, ended: Ended) {
    phase.send_if_modified(|phase| {
        let ending = !phase.ended();
        if ending {
            *phase = Phase::Ended(ended);
        }
        ending
    });
}

struct Presenter {
    id: AttemptId,
    phase: Arc<watch::Sender<Phase>>,
}

impl LoginPresenter for Presenter {
    fn authorize(&self, _url: &str) {}

    fn device_code(&self, url: &str, code: &str) {
        let code = DeviceCode {
            url: url.to_owned(),
            code: code.to_owned(),
            attempt: self.id,
        };
        self.phase.send_if_modified(|phase| match phase {
            Phase::Starting => {
                *phase = Phase::Pending(code);
                true
            }
            _ => false,
        });
    }
}

struct Begun {
    id: AttemptId,
    entry: Entry,
    phase: Arc<watch::Sender<Phase>>,
    asked: (AccountId, Layer, ProviderName),
}

impl Logins {
    /// The logins the layers keep, whose sign-ins run among the server's `tasks` and end
    /// once `stopping` is cancelled.
    pub(crate) fn new(
        layers: Arc<Layers>,
        tasks: TaskTracker,
        stopping: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            layers,
            turns: Turns::default(),
            current: Mutex::default(),
            next: AtomicU64::default(),
            tasks,
            stopping,
        })
    }

    /// Where a session of `account` finds the login of a provider `layer` defines, which
    /// the server refreshes.
    pub(crate) fn home(self: &Arc<Self>, account: AccountId, layer: Layer) -> ConfigHome {
        self.kept(account, layer, Keeper::Server)
    }

    fn kept(self: &Arc<Self>, account: AccountId, layer: Layer, keeper: Keeper) -> ConfigHome {
        let logins = self.clone();
        ConfigHome::Store(Arc::new(Store {
            logins,
            layer,
            account,
            keeper,
        }))
    }

    /// `defined`'s login, kept as `keeper` keeps it, unless its dialect signs nothing in.
    fn login(self: &Arc<Self>, defined: Defined, keeper: Keeper) -> Result<Login, Error> {
        let Defined {
            account,
            layer,
            provider,
            mut config,
            ..
        } = defined;
        let entry = config.providers.get_mut(&provider);
        let entry = entry.ok_or_else(|| Error::NoProvider(provider.clone()))?;
        entry.home = self.kept(account, layer, keeper);
        // A login kept in a store says what to do about it itself: no command names it.
        let program = skyhook::product::Product::profile(&skyhook::product::Skyhook).host;
        Ok(config.login(&provider, &program)?)
    }

    /// A new sign-in of `defined`, as `asker` asks, starting at `starting`, and the login
    /// it keeps once the service grants one, if the asker still may then and the entry
    /// is still as `defined` found it.
    fn begin(
        self: &Arc<Self>,
        defined: Defined,
        asker: Asker,
        starting: Phase,
    ) -> Result<(Begun, Login), Error> {
        let id = AttemptId(self.next.fetch_add(1, Ordering::Relaxed));
        let (entry, phase) = (defined.entry(), Arc::new(watch::channel(starting).0));
        let sign_in = SignIn {
            asker,
            entry: entry.clone(),
            id,
            revision: defined.revision.clone(),
            phase: phase.clone(),
        };
        let asked = (defined.account, defined.layer, defined.provider.clone());
        let login = self.login(defined, Keeper::SignIn(sign_in))?;
        let begun = Begun {
            id,
            entry,
            phase,
            asked,
        };
        Ok((begun, login))
    }

    /// Run `flow`, `begun`'s sign-in, in place of the sign-in of its entry under way,
    /// until it ends, it is replaced or forgotten, or the server stops.
    fn run(
        &self,
        begun: Begun,
        returns: Option<Returns>,
        flow: impl Future<Output = Result<(), ProviderError>> + Send + 'static,
    ) {
        let Begun {
            id,
            entry,
            phase,
            asked: (account, layer, provider),
        } = begun;
        let (stopping, ending, name) = (self.stopping.clone(), phase.clone(), provider.clone());
        let flow = self.tasks.spawn(async move {
            let outcome = tokio::select! {
                biased;
                () = stopping.cancelled() => {
                    Err(Authentication.error("The server stopped before the sign-in ended"))
                }
                outcome = flow => outcome,
            };
            let (account, provider) = (account.0, &name);
            let ended = match outcome {
                Ok(()) => {
                    tracing::info!(account, %layer, %provider, "kept a provider's login");
                    Ended::Kept
                }
                Err(error) => {
                    tracing::info!(
                        account, %layer, %provider, %error,
                        "a provider's sign-in ended without a login"
                    );
                    Ended::Failed(error.to_string())
                }
            };
            end(&ending, ended);
        });
        let attempt = Attempt {
            id,
            phase,
            returns,
            _flow: AbortOnDropHandle::new(flow),
        };
        let replaced = self.current.lock().unwrap().insert(entry, attempt);
        if let Some(replaced) = replaced {
            end(&replaced.phase, Ended::Replaced);
        }
        tracing::info!(account = account.0, %layer, %provider, "began signing a provider in");
    }

    /// Held while `entry`'s sign-in `id` is the one under way, so that none replaces it
    /// meanwhile.
    fn under_way(&self, entry: &Entry, id: AttemptId) -> Option<impl Sized + '_> {
        let current = self.current.lock().unwrap();
        let under_way = (current.get(entry))
            .is_some_and(|attempt| attempt.id == id && !attempt.phase.borrow().ended());
        under_way.then_some(current)
    }

    /// Begin signing `defined` in, as `asker` asks, with the device flow, replacing a
    /// sign-in of it under way: where to enter the code, the code, and which sign-in it
    /// is. The login is kept once the service accepts the code, if the asker still may.
    pub(crate) async fn log_in(
        self: &Arc<Self>,
        defined: Defined,
        asker: Asker,
    ) -> Result<DeviceCode, Error> {
        let (begun, login) = self.begin(defined, asker, Phase::Starting)?;
        let presenter = Presenter {
            id: begun.id,
            phase: begun.phase.clone(),
        };
        let mut phase = begun.phase.subscribe();
        let flow = async move { login.login(LoginFlow::Device, &presenter).await };
        self.run(begun, None, flow);
        let shown = phase.wait_for(|phase| !matches!(phase, Phase::Starting));
        match shown.await.as_deref() {
            Ok(Phase::Pending(code)) => Ok(code.clone()),
            Ok(Phase::Ended(Ended::Failed(reason))) => Err(Error::Failed(reason.clone())),
            _ => Err(Error::Replaced),
        }
    }

    /// Begin signing `defined` in, as `asker` asks, with the browser flow, replacing a
    /// sign-in of it under way: where a browser grants it, and which sign-in it is. The
    /// server holds the authorization's state and verifier; the login is kept once the
    /// account that began it hands over a return they accept and the service grants it,
    /// if the asker still may.
    pub(crate) async fn authorize(
        self: &Arc<Self>,
        defined: Defined,
        asker: Asker,
    ) -> Result<Authorizing, Error> {
        let began = defined.account;
        let (begun, login) = self.begin(defined, asker, Phase::Browser)?;
        let authorization = login.authorize()?;
        let authorizing = Authorizing {
            url: authorization.url().to_owned(),
            state: authorization.state().to_owned(),
            attempt: begun.id,
        };
        let (to, returning) = oneshot::channel();
        let returned = async move {
            let ended = || Authentication.error("The sign-in ended before a browser's return");
            returning.await.map_err(|_| ended())
        };
        let flow = async move { login.redeem(authorization, returned).await };
        let returns = Returns {
            began,
            to: Some(to),
        };
        self.run(begun, Some(returns), flow);
        Ok(authorizing)
    }

    /// Hand `returned`, what a browser brought back, to the browser sign-in of `defined`
    /// that its account began, and read the login once that sign-in has ended. The
    /// sign-in checks it against the authorization it made.
    pub(crate) async fn returned(
        self: &Arc<Self>,
        defined: Defined,
        returned: Returned,
    ) -> Result<ProviderLogin, Error> {
        let (entry, account) = (defined.entry(), defined.account);
        let handed = match self.current.lock().unwrap().get_mut(&entry) {
            Some(Attempt {
                id,
                returns: Some(Returns { began, to }),
                ..
            }) if *began == account => {
                (to.take()).and_then(|to| to.send(returned).ok().map(|()| *id))
            }
            _ => None,
        };
        let id = handed.ok_or_else(|| Error::Unawaited(defined.provider.clone()))?;
        self.state(defined, Settle::Settled(id)).await
    }

    /// Sign `defined` out, in a write `leave` is checked in: forget the login it keeps,
    /// under the login's turn so that no refresh writes it back, and end its sign-in
    /// under way. Its sessions find no login at their next request.
    pub(crate) async fn log_out(
        self: &Arc<Self>,
        leave: Leave,
        defined: Defined,
    ) -> Result<(), Error> {
        let (entry, account) = (defined.entry(), defined.account.0);
        let (layer, provider) = (defined.layer, defined.provider.clone());
        self.login(defined, Keeper::Server)?;
        let _turn = self.turns.turn(&entry).await;
        let (logins, name) = (self.clone(), provider.clone());
        let forget = move |account: &Account, db: &Db| {
            store::forget(db, account.id.owning(layer), name.as_str())?;
            logins.forget_entry(layer, account.id, &name);
            Ok::<_, Error>(())
        };
        self.layers.turn(leave, forget).await?;
        tracing::info!(account, %layer, %provider, "signed a provider out");
        Ok(())
    }

    /// `defined`'s login, read when `settle` says, and the sign-in of it under way or the
    /// last one's failure; once settled, how the sign-in it names ended.
    pub(crate) async fn state(
        self: &Arc<Self>,
        defined: Defined,
        settle: Settle,
    ) -> Result<ProviderLogin, Error> {
        let entry = defined.entry();
        let login = self.login(defined, Keeper::Server)?;
        let attempt = match settle {
            Settle::Now => (self.current.lock().unwrap().get(&entry))
                .and_then(|attempt| attempt.phase.borrow().shown()),
            Settle::Settled(id) => self.settled(&entry, id).await,
        };
        let kept = login.status().await?;
        Ok(ProviderLogin { kept, attempt })
    }

    /// How `entry`'s sign-in `id` ended, once it has: replaced where another is the
    /// entry's now, and withdrawn where the entry has none.
    async fn settled(&self, entry: &Entry, id: AttemptId) -> Option<Shown> {
        let withdrawn = || Phase::Ended(Ended::Withdrawn).shown();
        let mut phase = match self.current.lock().unwrap().get(entry) {
            Some(attempt) if attempt.id == id => attempt.phase.subscribe(),
            Some(_) => return Some(Shown::Replaced),
            None => return withdrawn(),
        };
        match phase.wait_for(Phase::ended).await {
            Ok(ended) => ended.shown(),
            Err(_) => withdrawn(),
        }
    }

    pub(crate) async fn check(self: &Arc<Self>, defined: Defined) -> Result<Checked, Error> {
        let login = self.login(defined, Keeper::Server)?;
        Ok(skyhook::display::checked(login.check().await))
    }

    /// Forget the sign-in of `layer`'s entry `provider` as `account` has the layer,
    /// ending it if it is under way: the entry changed.
    pub(crate) fn forget_entry(&self, layer: Layer, account: AccountId, provider: &ProviderName) {
        let entry = Entry::of(layer, account, provider);
        let forgotten = self.current.lock().unwrap().remove(&entry);
        drop(forgotten);
    }

    /// Forget every sign-in of `account`'s own layer, ending those under way.
    pub(crate) fn forget(&self, account: AccountId) {
        let mut current = self.current.lock().unwrap();
        current.retain(|entry, _| !entry.owned_by(account));
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        Json,
        extract::State,
        http::{Method, StatusCode},
        response::{IntoResponse, Response},
        routing::{get, post},
    };
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::{Value, json};
    use skyhook::provider::dialect::LoginStore;
    use skyhook_display::{Account as Chore, Accounted, provider::login::LoginReason};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{
        account::tests::{account, caller},
        config::{Change, Named, tests::entry},
        http::tests::{Answer, answered},
        sessions::tests::{
            Hosted, Model, Reply, SPEAKS, chat, directory, prompt, provider, registered, tether,
        },
        tests::{bounded, until},
    };
    use skyhook_display::Kept;

    /// A codex issuer on loopback granting device sign-ins as the test decides: each
    /// poll of a code is answered once the test decides it, as this status. It also
    /// answers a check of a login, beneath it, with the status the test last set.
    struct Issuer {
        root: String,
        decided: watch::Sender<HashMap<String, StatusCode>>,
        issued: Arc<Mutex<Vec<String>>>,
        usage: Arc<Mutex<StatusCode>>,
        _serving: AbortOnDropHandle<()>,
    }

    #[derive(Clone)]
    struct Granting {
        codes: Arc<AtomicU64>,
        decided: watch::Receiver<HashMap<String, StatusCode>>,
        issued: Arc<Mutex<Vec<String>>>,
        usage: Arc<Mutex<StatusCode>>,
    }

    async fn checked(State(granting): State<Granting>) -> Response {
        match *granting.usage.lock().unwrap() {
            StatusCode::OK => Json(json!({"plan_type": "plus"})).into_response(),
            status => (status, Json(json!({}))).into_response(),
        }
    }

    async fn user_code(State(granting): State<Granting>) -> Json<Value> {
        let n = granting.codes.fetch_add(1, Ordering::Relaxed) + 1;
        Json(
            json!({"device_auth_id": format!("device-{n}"), "user_code": format!("CODE-{n}"),
                    "interval": 1}),
        )
    }

    async fn poll(State(granting): State<Granting>, Json(body): Json<Value>) -> Response {
        let code = body["user_code"].as_str().unwrap_or_default().to_owned();
        let mut decided = granting.decided.clone();
        let status = decided
            .wait_for(|decided| decided.contains_key(&code))
            .await;
        let status = status.unwrap()[&code];
        match status {
            StatusCode::OK => Json(json!({"authorization_code": format!("issued-{code}"),
                                          "code_verifier": "verifier"}))
            .into_response(),
            status => (status, Json(json!({}))).into_response(),
        }
    }

    async fn token(State(granting): State<Granting>) -> Json<Value> {
        let mut issued = granting.issued.lock().unwrap();
        let claims = json!({"exp": chrono::Utc::now().timestamp() + 3600, "n": issued.len(),
                            "https://api.openai.com/auth": {"chatgpt_account_id": "account"}});
        let access = format!(
            "e30.{}.signature",
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        issued.push(access.clone());
        Json(json!({"access_token": access, "refresh_token": "refresh", "expires_in": 3600}))
    }

    impl Issuer {
        async fn start() -> Self {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await;
            let listener = listener.unwrap();
            let root = format!("http://{}", listener.local_addr().unwrap());
            let (decided, deciding) = watch::channel(HashMap::new());
            let (issued, usage) = (Arc::default(), Arc::new(Mutex::new(StatusCode::OK)));
            let granting = Granting {
                codes: Arc::default(),
                decided: deciding,
                issued: Arc::clone(&issued),
                usage: Arc::clone(&usage),
            };
            let router = axum::Router::new()
                .route("/api/accounts/deviceauth/usercode", post(user_code))
                .route("/api/accounts/deviceauth/token", post(poll))
                .route("/oauth/token", post(token))
                .route("/wham/usage", get(checked))
                .with_state(granting);
            let serving = tokio::spawn(async move { drop(axum::serve(listener, router).await) });
            Self {
                root,
                decided,
                issued,
                usage,
                _serving: AbortOnDropHandle::new(serving),
            }
        }

        /// Answer the checks of a login from now on with `status`.
        fn checks(&self, status: StatusCode) {
            *self.usage.lock().unwrap() = status;
        }

        /// Answer the polls of `code` with `status`: the service accepting it, or not.
        fn decide(&self, code: &DeviceCode, status: StatusCode) {
            self.decided.send_modify(|decided| {
                decided.insert(code.code.clone(), status);
            });
        }

        /// The access token the issuer granted `n`th.
        fn issued(&self, n: usize) -> String {
            self.issued.lock().unwrap()[n].clone()
        }
    }

    /// A codex entry whose requests go to `model` and whose logins `issuer` grants.
    fn codex(model: &Model, issuer: &Issuer) -> String {
        format!(
            "{}auth_url: {}\n",
            provider("codex", &model.root),
            issuer.root
        )
    }

    /// What the management API answers `account`, signed in anew, with on `path`.
    async fn api(hosted: &Hosted, account: &str, method: Method, path: &str) -> Answer {
        let bearer = [hosted.bearer(account).await];
        bounded(answered(&hosted.app, method, path, &bearer, None)).await
    }

    /// The path of `layer`'s login of `provider`.
    fn login(layer: &str, provider: &str) -> String {
        format!("/api/v1/config/{layer}/providers/{provider}/login")
    }

    /// The device code the management API began a sign-in of `layer`'s `provider` with,
    /// as `account` asked.
    async fn begun(hosted: &Hosted, account: &str, layer: &str, provider: &str) -> DeviceCode {
        let begun = api(hosted, account, Method::POST, &login(layer, provider)).await;
        assert_eq!(begun.status, StatusCode::OK, "{}", begun.body);
        serde_json::from_value(begun.body).unwrap()
    }

    /// `layer`'s entry `provider` as `account` has it now.
    async fn defined(hosted: &Hosted, account: &str, layer: Layer, provider: &str) -> Defined {
        let account = caller(&hosted.app.accounts, account).await.account.id;
        let name = provider.parse().unwrap();
        let defined = hosted.app.configs.provider(account, layer, &name);
        bounded(defined).await.unwrap().unwrap()
    }

    /// `layer`'s login of `provider` as `account` has it, once its sign-in `attempt` has
    /// ended.
    async fn settled(
        hosted: &Hosted,
        account: &str,
        layer: Layer,
        provider: &str,
        attempt: AttemptId,
    ) -> ProviderLogin {
        let defined = defined(hosted, account, layer, provider).await;
        let settled = hosted.app.logins.state(defined, Settle::Settled(attempt));
        bounded(settled).await.unwrap()
    }

    /// What `layer`'s login of `provider` as `account` has it will be once its sign-in
    /// `attempt`, under way now, ends, which it is waited for.
    async fn settling(
        hosted: &Hosted,
        account: &str,
        layer: Layer,
        provider: &str,
        attempt: AttemptId,
    ) -> tokio::task::JoinHandle<Result<ProviderLogin, Error>> {
        let defined = defined(hosted, account, layer, provider).await;
        let entry = defined.entry();
        let logins = hosted.app.logins.clone();
        let settling = tokio::spawn({
            let logins = logins.clone();
            async move { logins.state(defined, Settle::Settled(attempt)).await }
        });
        until(async || {
            let current = logins.current.lock().unwrap();
            let waited = current.get(&entry)?.phase.receiver_count() > 0;
            waited.then_some(())
        })
        .await;
        settling
    }

    /// The credential a session of `account` on `work/m` presents `model` with, its
    /// request answered with a failure.
    async fn asked_with(hosted: &Hosted, model: &mut Model, account: &str) -> Option<String> {
        let viewer = chat(&hosted.connect(account).await, Some("work/m")).await;
        let answered = prompt(&viewer, "hello", Vec::new());
        let asked = model.asked().await;
        assert!(asked.path.ends_with("/responses"), "{}", asked.path);
        model.reply(Reply::Status(StatusCode::BAD_REQUEST));
        bounded(answered).await.unwrap().unwrap_err();
        asked.authorization
    }

    /// The reason a sign-in that was withdrawn reads.
    fn withdrawn() -> Option<Shown> {
        Some(Shown::Failed(Error::Replaced.to_string()))
    }

    fn code_of(accounted: Accounted) -> DeviceCode {
        match accounted {
            Accounted::Device(code) => code,
            other => panic!("a sign-in begins with its code, not {other:?}"),
        }
    }

    fn login_of(accounted: Accounted) -> ProviderLogin {
        match accounted {
            Accounted::Login(login) => login,
            other => panic!("a login is read, not {other:?}"),
        }
    }

    /// An account signs its own entry in through the management API: it is told where to
    /// enter which code, reads the sign-in under way, and once the service accepts the
    /// code its sessions on the entry present the login granted. An entry its layer does
    /// not define, and one whose dialect takes a key, are refused.
    #[tokio::test]
    async fn an_account_signs_its_own_entry_in_and_its_sessions_use_the_login() {
        let hosted = Hosted::start().await;
        let (issuer, mut model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        let code = begun(&hosted, "alice", "user", "work").await;
        assert_eq!(code.url, format!("{}/codex/device", issuer.root));
        assert_eq!(code.code, "CODE-1");
        let state = api(&hosted, "alice", Method::GET, &login("user", "work")).await;
        let pending = json!({"url": code.url, "code": "CODE-1", "attempt": code.attempt.0});
        let expected = json!({"kept": {"required": "logged_out"}, "attempt": {"pending": pending}});
        assert_eq!(state.body, expected);

        issuer.decide(&code, StatusCode::OK);
        settled(&hosted, "alice", Layer::User, "work", code.attempt).await;
        let state = api(&hosted, "alice", Method::GET, &login("user", "work")).await;
        assert!(
            state.body["kept"]["logged_in"]["expires_at"].is_u64(),
            "{}",
            state.body
        );
        assert!(state.body["attempt"].is_null(), "{}", state.body);
        let presented = asked_with(&hosted, &mut model, "alice").await;
        assert_eq!(presented, Some(format!("Bearer {}", issuer.issued(0))));

        let undefined = api(&hosted, "alice", Method::POST, &login("user", "local")).await;
        assert_eq!(undefined.refusal(), (StatusCode::NOT_FOUND, "no_entry"));
        let keyed = api(&hosted, "root", Method::POST, &login("system", "local")).await;
        assert_eq!(keyed.refusal(), (StatusCode::CONFLICT, "keyed_provider"));
        let reason = keyed.body["message"].as_str().unwrap();
        assert!(reason.contains("authenticates with api_key"), "{reason}");
    }

    /// The system's entry is signed in, checked and signed out by an admin alone, and every
    /// account's sessions on it present that login; an account's own entry of the same
    /// name is not signed in by it and never receives it.
    #[tokio::test]
    async fn the_systems_login_serves_every_account_but_never_a_users_entry_of_its_name() {
        let hosted = Hosted::start().await;
        let issuer = Issuer::start().await;
        let (mut system, mut own) = (Model::start().await, Model::start().await);
        let (shared, mine) = (codex(&system, &issuer), codex(&own, &issuer));
        hosted
            .put("root", Layer::System, "providers", "work", &shared)
            .await;
        hosted
            .put("alice", Layer::User, "providers", "work", &mine)
            .await;
        account(&hosted.app.accounts, "bob", crate::account::Role::User).await;
        for method in [Method::POST, Method::GET] {
            let refused = api(&hosted, "alice", method, &login("system", "work")).await;
            assert_eq!(refused.refusal(), (StatusCode::FORBIDDEN, "not_admin"));
        }
        let code = begun(&hosted, "root", "system", "work").await;
        issuer.decide(&code, StatusCode::OK);
        settled(&hosted, "root", Layer::System, "work", code.attempt).await;
        let system_login = login("system", "work");
        let check = format!("{system_login}/check");
        for (method, path) in [(Method::DELETE, &system_login), (Method::POST, &check)] {
            let refused = api(&hosted, "alice", method, path).await;
            assert_eq!(refused.refusal(), (StatusCode::FORBIDDEN, "not_admin"));
        }

        let presented = asked_with(&hosted, &mut system, "bob").await;
        assert_eq!(presented, Some(format!("Bearer {}", issuer.issued(0))));
        let state = api(&hosted, "alice", Method::GET, &login("user", "work")).await;
        let logged_out = json!({"kept": {"required": "logged_out"}, "attempt": null});
        assert_eq!(state.body, logged_out);
        let viewer = chat(&hosted.connect("alice").await, Some("work/m")).await;
        let refused = bounded(prompt(&viewer, "hello", Vec::new())).await.unwrap();
        let refused = refused.unwrap_err().to_string();
        let remedy = "`work` is not logged in; sign it in on the server: `auth login work`";
        assert!(refused.contains(remedy), "{refused}");
        assert!(own.asked.try_recv().is_err());
    }

    /// A tethered command line signs its account's entry in through its display
    /// connection, reading the sign-in under way and then the login it left; the
    /// system's entry it may not sign in.
    #[tokio::test]
    async fn a_tethered_command_line_signs_in_and_reads_the_login_on_its_connection() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        hosted
            .put("root", Layer::System, "providers", "shared", &work)
            .await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let sessions = terminal.sessions;
        let provider: ProviderName = "work".parse().unwrap();
        let code = bounded(sessions.call(Chore::LogIn {
            provider: provider.clone(),
        }))
        .await;
        let code = code_of(code.unwrap());
        let read = bounded(sessions.call(Chore::Login {
            provider: provider.clone(),
            settle: Settle::Now,
        }))
        .await;
        let read = login_of(read.unwrap());
        assert_eq!(read.attempt, Some(Shown::Pending(code.clone())));
        let settling = {
            let (sessions, provider) = (sessions.clone(), provider.clone());
            let settle = Settle::Settled(code.attempt);
            tokio::spawn(async move { sessions.call(Chore::Login { provider, settle }).await })
        };
        issuer.decide(&code, StatusCode::OK);
        let settled = login_of(bounded(settling).await.unwrap().unwrap());
        assert!(matches!(settled.kept, Kept::LoggedIn { .. }), "{settled:?}");
        assert_eq!(settled.attempt, None);

        let shared = Chore::LogIn {
            provider: "shared".parse().unwrap(),
        };
        let refused = bounded(sessions.call(shared))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("`shared` is the system's provider"),
            "{refused}"
        );
    }

    /// A command that began a sign-in learns how its own ended: replaced, when another
    /// connection began one of the same entry, whose success it is not told as its own;
    /// the other learns of that success.
    #[tokio::test]
    async fn a_replaced_sign_in_is_told_it_was_replaced_not_the_replacements_outcome() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        let (first, second) = (hosted.connect("alice").await, hosted.connect("alice").await);
        let provider: ProviderName = "work".parse().unwrap();
        let log_in = || Chore::LogIn {
            provider: provider.clone(),
        };
        let settled = |sessions: &skyhook::display::Sessions, code: &DeviceCode| {
            let (sessions, provider) = (sessions.clone(), provider.clone());
            let settle = Settle::Settled(code.attempt);
            tokio::spawn(async move { sessions.call(Chore::Login { provider, settle }).await })
        };
        let mine = code_of(bounded(first.call(log_in())).await.unwrap());
        let theirs = code_of(bounded(second.call(log_in())).await.unwrap());
        let (mine_settled, theirs_settled) = (settled(&first, &mine), settled(&second, &theirs));
        let mine_settled = login_of(bounded(mine_settled).await.unwrap().unwrap());
        assert_eq!(mine_settled.attempt, Some(Shown::Replaced));

        issuer.decide(&mine, StatusCode::OK);
        issuer.decide(&theirs, StatusCode::OK);
        let theirs = login_of(bounded(theirs_settled).await.unwrap().unwrap());
        assert!(matches!(theirs.kept, Kept::LoggedIn { .. }), "{theirs:?}");
        assert_eq!(theirs.attempt, None);
    }

    /// A sign-in under way is its account's alone: another account's entry of the same
    /// name, and the system's, show none, and no other account reaches the account's.
    #[tokio::test]
    async fn another_account_sees_nothing_of_a_sign_in_under_way() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        account(&hosted.app.accounts, "bob", crate::account::Role::User).await;
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        hosted
            .put("bob", Layer::User, "providers", "work", &work)
            .await;
        hosted
            .put("root", Layer::System, "providers", "work", &work)
            .await;
        let code = begun(&hosted, "alice", "user", "work").await;
        let logged_out = json!({"kept": {"required": "logged_out"}, "attempt": null});
        for (account, layer) in [("bob", "user"), ("root", "system")] {
            let state = api(&hosted, account, Method::GET, &login(layer, "work")).await;
            assert_eq!(state.body, logged_out, "{account}");
        }
        let unowned = api(&hosted, "root", Method::GET, &login("user", "work")).await;
        assert_eq!(unowned.refusal(), (StatusCode::NOT_FOUND, "no_entry"));
        let state = api(&hosted, "alice", Method::GET, &login("user", "work")).await;
        let pending = json!({"url": code.url, "code": code.code, "attempt": code.attempt.0});
        assert_eq!(state.body["attempt"], json!({"pending": pending}));
    }

    /// A sign-in begun anew replaces the one under way, which keeps nothing whatever the
    /// service later says of its code, and whoever waited for the replaced one is told
    /// it was replaced; one the service refuses ends, holding no code, and its reason is
    /// read until another begins.
    #[tokio::test]
    async fn a_replaced_sign_in_keeps_nothing_and_a_refused_one_is_reported() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        let first = begun(&hosted, "alice", "user", "work").await;
        let settling = settling(&hosted, "alice", Layer::User, "work", first.attempt).await;
        let second = begun(&hosted, "alice", "user", "work").await;
        assert_eq!(
            bounded(settling).await.unwrap().unwrap().attempt,
            Some(Shown::Replaced)
        );
        assert_eq!(
            (first.code.as_str(), second.code.as_str()),
            ("CODE-1", "CODE-2")
        );
        let state = api(&hosted, "alice", Method::GET, &login("user", "work")).await;
        assert_eq!(state.body["attempt"]["pending"]["code"], "CODE-2");
        issuer.decide(&first, StatusCode::OK);
        issuer.decide(&second, StatusCode::BAD_REQUEST);
        settled(&hosted, "alice", Layer::User, "work", second.attempt).await;
        let state = api(&hosted, "alice", Method::GET, &login("user", "work")).await;
        assert_eq!(state.body["kept"], json!({"required": "logged_out"}));
        let reason = state.body["attempt"]["failed"].as_str().unwrap();
        assert!(reason.contains("authorization was rejected"), "{reason}");
    }

    /// A sign-in lasts only while its entry stands as it was: deleting the entry forgets
    /// one that failed, so defining, failing and deleting entries over and over leaves
    /// nothing held, and changing the entry ends the one under way, as whoever waits for
    /// it is told.
    #[tokio::test]
    async fn changing_or_deleting_an_entry_ends_and_forgets_its_sign_in() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        let alice = caller(&hosted.app.accounts, "alice").await;
        let held = || hosted.app.logins.current.lock().unwrap().len();
        for n in 0..3 {
            let name = format!("p{n}");
            hosted
                .put("alice", Layer::User, "providers", &name, &work)
                .await;
            let code = begun(&hosted, "alice", "user", &name).await;
            issuer.decide(&code, StatusCode::BAD_REQUEST);
            settled(&hosted, "alice", Layer::User, &name, code.attempt).await;
            assert_eq!(held(), 1);
            let (leave, row) = (alice.leave(), entry("providers", &name));
            let deleted =
                (hosted.app.configs).change(leave, Layer::User, Named::Config, row, Change::Delete);
            bounded(deleted).await.unwrap();
            assert_eq!(held(), 0);
        }
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        let code = begun(&hosted, "alice", "user", "work").await;
        let settling = settling(&hosted, "alice", Layer::User, "work", code.attempt).await;
        let changed = format!("{work}# changed\n");
        hosted
            .put("alice", Layer::User, "providers", "work", &changed)
            .await;
        assert_eq!(held(), 0);
        let settled = bounded(settling).await.unwrap().unwrap();
        assert_eq!(settled.attempt, withdrawn());
    }

    /// A sign-in is bound to its entry as it read it: one whose entry changed after that
    /// read, before it began, keeps no login for the entry that replaced it.
    #[tokio::test]
    async fn a_sign_in_of_an_entry_changed_before_it_began_keeps_nothing() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        let read = defined(&hosted, "alice", Layer::User, "work").await;
        let changed = format!("{work}# changed\n");
        hosted
            .put("alice", Layer::User, "providers", "work", &changed)
            .await;
        let alice = caller(&hosted.app.accounts, "alice").await;
        let begun = hosted.app.logins.log_in(read, Asker::Signed(alice.leave()));
        let code = bounded(begun).await.unwrap();
        issuer.decide(&code, StatusCode::OK);
        let settled = settled(&hosted, "alice", Layer::User, "work", code.attempt).await;
        assert_eq!(settled.kept, Kept::Required(LoginReason::LoggedOut));
        let Some(Shown::Failed(reason)) = settled.attempt else {
            panic!("the sign-in left {settled:?}");
        };
        assert!(reason.contains("its entry changed"), "{reason}");
    }

    /// The login is kept in the turn that finds its asker still standing: a sign-in whose
    /// asker signed out before the service accepted the code keeps nothing, and says why.
    #[tokio::test]
    async fn a_sign_in_whose_asker_signed_out_keeps_nothing() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        let alice = caller(&hosted.app.accounts, "alice").await;
        let read = defined(&hosted, "alice", Layer::User, "work").await;
        let begun = hosted.app.logins.log_in(read, Asker::Signed(alice.leave()));
        let code = bounded(begun).await.unwrap();
        let ended = hosted.app.accounts.sign_out(alice.leave(), alice.sign_in);
        bounded(ended).await.unwrap();
        issuer.decide(&code, StatusCode::OK);
        let settled = settled(&hosted, "alice", Layer::User, "work", code.attempt).await;
        assert_eq!(settled.kept, Kept::Required(LoginReason::LoggedOut));
        let Some(Shown::Failed(reason)) = settled.attempt else {
            panic!("the sign-in left {settled:?}");
        };
        assert!(reason.contains("sign-in ended"), "{reason}");
    }

    /// A sign-in of the system's entry, begun on a display connection by an admin who is
    /// no admin by the time the service accepts its code, keeps nothing.
    #[tokio::test]
    async fn a_system_sign_in_whose_asker_lost_admin_keeps_nothing() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        hosted
            .put("root", Layer::System, "providers", "work", &work)
            .await;
        account(&hosted.app.accounts, "other", crate::account::Role::Admin).await;
        let root = hosted.connect("root").await;
        let provider = "work".parse().unwrap();
        let code = code_of(bounded(root.call(Chore::LogIn { provider })).await.unwrap());
        let settling = settling(&hosted, "root", Layer::System, "work", code.attempt).await;
        let other = caller(&hosted.app.accounts, "other").await.admin().unwrap();
        let root = crate::account::tests::name("root");
        let demoted = hosted
            .app
            .accounts
            .set_role(other, root, crate::account::Role::User);
        bounded(demoted).await.unwrap();
        issuer.decide(&code, StatusCode::OK);
        let settled = bounded(settling).await.unwrap().unwrap();
        assert_eq!(
            settled.kept,
            Kept::Required(LoginReason::LoggedOut),
            "{settled:?}"
        );
    }

    /// Signing an entry out forgets the login it keeps and ends its sign-in under way,
    /// as whoever waits for that is told.
    #[tokio::test]
    async fn signing_out_forgets_the_login_and_ends_the_sign_in_under_way() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        let code = begun(&hosted, "alice", "user", "work").await;
        issuer.decide(&code, StatusCode::OK);
        settled(&hosted, "alice", Layer::User, "work", code.attempt).await;
        let code = begun(&hosted, "alice", "user", "work").await;
        let settling = settling(&hosted, "alice", Layer::User, "work", code.attempt).await;
        let path = login("user", "work");
        let state = api(&hosted, "alice", Method::GET, &path).await;
        assert!(
            state.body["kept"]["logged_in"].is_object(),
            "{}",
            state.body
        );

        let signed_out = api(&hosted, "alice", Method::DELETE, &path).await;
        assert_eq!(
            signed_out.status,
            StatusCode::NO_CONTENT,
            "{}",
            signed_out.body
        );
        let state = api(&hosted, "alice", Method::GET, &path).await;
        let logged_out = json!({"kept": {"required": "logged_out"}, "attempt": null});
        assert_eq!(state.body, logged_out);
        let settled = bounded(settling).await.unwrap().unwrap();
        assert_eq!(settled.attempt, withdrawn());
    }

    /// A kept login is its layer's alone: of two accounts' entries and the system's of one
    /// name, each reads only the login its own entry keeps, signing one out leaves the
    /// other's, and deleting an account removes its login with its layer.
    #[tokio::test]
    async fn a_kept_login_is_read_and_forgotten_by_its_own_layer_alone() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        account(&hosted.app.accounts, "bob", crate::account::Role::User).await;
        for (account, layer) in [
            ("alice", Layer::User),
            ("bob", Layer::User),
            ("root", Layer::System),
        ] {
            hosted.put(account, layer, "providers", "work", &work).await;
        }
        let kept = async |account, layer| {
            let state = api(&hosted, account, Method::GET, &login(layer, "work")).await;
            state.body["kept"]["logged_in"].is_object()
        };
        for account in ["alice", "bob"] {
            let code = begun(&hosted, account, "user", "work").await;
            issuer.decide(&code, StatusCode::OK);
            settled(&hosted, account, Layer::User, "work", code.attempt).await;
        }
        assert!(kept("alice", "user").await && kept("bob", "user").await);
        assert!(!kept("root", "system").await);
        let signed_out = api(&hosted, "bob", Method::DELETE, &login("user", "work")).await;
        assert_eq!(signed_out.status, StatusCode::NO_CONTENT);
        assert!(kept("alice", "user").await && !kept("bob", "user").await);

        let logins = async || {
            let sql = "SELECT count(*) FROM provider_login";
            let count = move |db: &Db| db.query_row(sql, Vec::new(), |row| Ok(row.get::<i64>(0)?));
            hosted.app.layers.system.read(count).await.unwrap()
        };
        assert_eq!(logins().await, Some(1));
        let deleted = api(&hosted, "root", Method::DELETE, "/api/v1/accounts/alice").await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        assert_eq!(logins().await, Some(0));
    }

    /// A refresh replaces only the login it read: one whose entry stands keeps its login,
    /// and one whose entry was deleted while it held the login's turn, and another of the
    /// same name defined, keeps nothing in the entry that replaced it, and its caller is
    /// told.
    #[tokio::test]
    async fn a_refresh_keeps_nothing_in_an_entry_that_replaced_the_one_it_read() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        let code = begun(&hosted, "alice", "user", "work").await;
        issuer.decide(&code, StatusCode::OK);
        settled(&hosted, "alice", Layer::User, "work", code.attempt).await;
        let alice = caller(&hosted.app.accounts, "alice").await;
        let store = Store {
            logins: hosted.app.logins.clone(),
            layer: Layer::User,
            account: alice.account.id,
            keeper: Keeper::Server,
        };
        let provider = "work".parse().unwrap();
        let (turn, read) = bounded(store.saved(&provider)).await.unwrap().unwrap();
        bounded(turn.save(read)).await.unwrap();
        let (turn, read) = bounded(store.saved(&provider)).await.unwrap().unwrap();
        let (leave, row) = (alice.leave(), entry("providers", "work"));
        let deleted =
            (hosted.app.configs).change(leave, Layer::User, Named::Config, row, Change::Delete);
        bounded(deleted).await.unwrap();
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        bounded(turn.save(read)).await.unwrap_err();
        let state = api(&hosted, "alice", Method::GET, &login("user", "work")).await;
        assert_eq!(state.body["kept"], json!({"required": "logged_out"}));
    }

    /// A sign-in under way as the server stops ends with the stop, keeping nothing: once
    /// the server has stopped no sign-in runs, so the service accepting its code later
    /// reaches nobody.
    #[tokio::test]
    async fn a_sign_in_under_way_ends_with_the_servers_stop() {
        let mut hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        let code = begun(&hosted, "alice", "user", "work").await;
        hosted.stop().await;
        assert!(hosted.app.logins.tasks.is_empty());
        issuer.decide(&code, StatusCode::OK);
        let read = defined(&hosted, "alice", Layer::User, "work").await;
        let state = bounded(hosted.app.logins.state(read, Settle::Now)).await;
        let state = state.unwrap();
        assert_eq!(state.kept, Kept::Required(LoginReason::LoggedOut));
        let Some(Shown::Failed(reason)) = state.attempt else {
            panic!("the sign-in left {state:?}");
        };
        assert!(reason.contains("server stopped"), "{reason}");
    }

    /// A check presents the kept login to its service and answers what the service made
    /// of it: none to present, accepted with what it reported, rejected, or a failure to
    /// answer.
    #[tokio::test]
    async fn a_check_answers_what_the_service_made_of_the_login() {
        let hosted = Hosted::start().await;
        let issuer = Issuer::start().await;
        let work = format!(
            "{}auth_url: {}\n",
            provider("codex", &issuer.root),
            issuer.root
        );
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        let path = format!("{}/check", login("user", "work"));
        let check = async || api(&hosted, "alice", Method::POST, &path).await.body;
        assert_eq!(check().await, json!({"required": "logged_out"}));
        let code = begun(&hosted, "alice", "user", "work").await;
        issuer.decide(&code, StatusCode::OK);
        settled(&hosted, "alice", Layer::User, "work", code.attempt).await;
        let accepted = json!({"accepted": {"plan": "plus", "windows": []}});
        assert_eq!(check().await, accepted);
        issuer.checks(StatusCode::UNAUTHORIZED);
        assert_eq!(check().await, json!({"required": "rejected"}));
        issuer.checks(StatusCode::SERVICE_UNAVAILABLE);
        let failed = check().await;
        let reason = failed["failed"].as_str().unwrap();
        assert!(reason.contains("HTTP 503"), "{reason}");
    }

    /// A browser sign-in is granted where the server says, and keeps the login once the
    /// account that began it hands over the browser's return: another account's hand-over
    /// is refused and leaves it waiting, and a return of another state ends it, keeping
    /// nothing.
    #[tokio::test]
    async fn a_browser_sign_in_keeps_a_login_only_from_its_own_return() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        hosted
            .put("root", Layer::System, "providers", "work", &work)
            .await;
        account(&hosted.app.accounts, "carol", crate::account::Role::Admin).await;
        let (_directory, directory) = directory();
        let mut terminals = Vec::new();
        for holder in ["root", "carol"] {
            let identity = registered(&hosted, holder).await;
            terminals.push(
                tether(&hosted, &identity, &directory, SPEAKS)
                    .await
                    .unwrap(),
            );
        }
        let (root, carol) = (&terminals[0].sessions, &terminals[1].sessions);
        let provider: ProviderName = "work".parse().unwrap();
        let authorized = async || {
            let authorize = Chore::Authorize {
                provider: provider.clone(),
            };
            let Accounted::Authorizing(Authorizing { url, .. }) =
                bounded(root.call(authorize)).await.unwrap()
            else {
                panic!("a browser sign-in is authorized somewhere");
            };
            assert!(url.starts_with(&format!("{}/oauth/authorize?", issuer.root)));
            let url = reqwest::Url::parse(&url).unwrap();
            let mut pairs = url.query_pairs();
            pairs
                .find(|(key, _)| key == "state")
                .unwrap()
                .1
                .into_owned()
        };
        let returned = |state: &str| Chore::Returned {
            provider: provider.clone(),
            returned: Returned {
                code: "granted".to_owned(),
                state: state.to_owned(),
            },
        };

        let state = authorized().await;
        let refused = bounded(carol.call(returned(&state))).await.err().unwrap();
        let reason = "no browser sign-in of `work` that you began";
        assert!(refused.to_string().contains(reason), "{refused}");
        let ended = login_of(bounded(root.call(returned("another"))).await.unwrap());
        assert_eq!(ended.kept, Kept::Required(LoginReason::LoggedOut));
        let Some(Shown::Failed(reason)) = ended.attempt else {
            panic!("the sign-in left {ended:?}");
        };
        assert!(reason.contains("another sign-in"), "{reason}");

        let state = authorized().await;
        let status = Chore::Login {
            provider: provider.clone(),
            settle: Settle::Now,
        };
        let pending = login_of(bounded(root.call(status)).await.unwrap());
        assert_eq!(pending.attempt, Some(Shown::Browser));
        let kept = login_of(bounded(root.call(returned(&state))).await.unwrap());
        assert!(matches!(kept.kept, Kept::LoggedIn { .. }), "{kept:?}");
        assert_eq!(kept.attempt, None);
    }
}
