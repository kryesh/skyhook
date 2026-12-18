//! Signing a provider in on the server: a sign-in of one layer's entry, begun by an
//! account with the device flow, which the server polls until the service accepts it, or
//! with the browser flow, whose return the front end that began it catches and hands
//! over; the server then keeps the login with that layer's entry, where sessions read and
//! refresh it. The tokens never leave the server; what crosses is where to enter the code
//! and the code, or where a browser grants the sign-in and what it returned, and which
//! sign-in it is. Each change of a login, or of its sign-in under way, is pushed to the
//! subscriptions to the shared configuration that read the entry, as its readers read it.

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
    Attempt as Shown, AttemptId, Authorizing, Checked, DeviceCode, Kept, ProviderLogin, Settle,
    config::effective::{ConfigurationDelta, EntryLogin, LoginShown, Signed},
    config::row::Named,
    provider::{
        ProviderError, ProviderErrorKind::Authentication, login::Returned, model::ProviderName,
    },
    tool::policy::HostCapabilityDeclaration,
};
use tokio::sync::{oneshot, watch};
use tokio_util::{
    sync::CancellationToken,
    task::{AbortOnDropHandle, TaskTracker},
};

use crate::{
    Error,
    account::{Account, AccountId, Asker},
    config::{Defines, Pushes, Reader, Signing, defines},
    layer::{Layer, Layers},
    notices::Notices,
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
    /// The server's tasks, which its stop ends and awaits: each sign-in's flow is one, and
    /// each telling of a change.
    tasks: TaskTracker,
    stopping: CancellationToken,
    notices: Arc<Notices>,
    /// What the modes of an entry read by itself may grant.
    declared: Arc<[HostCapabilityDeclaration]>,
    /// Each provider name's turn to be read and pushed, so that what is pushed of its
    /// entries is pushed in the order it was read; names apart are told side by side.
    telling: crate::turns::Turns<ProviderName>,
}

/// A provider entry as one read of the layers found it, for an account: the layer that
/// defines it, its text there, which a sign-in of it is bound to, and the shared
/// configuration it was read in.
#[derive(Clone)]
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
/// its return goes until it is handed over. Dropping it, as it is forgotten, ends it.
struct Attempt {
    id: AttemptId,
    phase: Arc<watch::Sender<Phase>>,
    returns: Option<oneshot::Sender<Returned>>,
    _flow: AbortOnDropHandle<()>,
}

impl Drop for Attempt {
    fn drop(&mut self) {
        end(&self.phase, Ended::Withdrawn);
    }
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
    /// As it was cancelled.
    Cancelled,
    /// As its entry changed or was signed out, or its account was deleted.
    Withdrawn,
}

impl Phase {
    fn ended(&self) -> bool {
        matches!(self, Self::Ended(_))
    }

    /// The sign-in standing here as it reads.
    fn shown(&self) -> Option<Shown> {
        match self {
            Self::Starting | Self::Ended(Ended::Kept) => None,
            Self::Pending(code) => Some(Shown::Pending(code.clone())),
            Self::Browser => Some(Shown::Browser),
            Self::Ended(Ended::Failed(reason)) => Some(Shown::Failed(reason.clone())),
            Self::Ended(Ended::Replaced) => Some(Shown::Replaced),
            Self::Ended(Ended::Cancelled) => Some(Shown::Cancelled),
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
    told: Told,
}

/// What tells of the changes of one entry's sign-in.
#[derive(Clone)]
struct Told {
    logins: Arc<Logins>,
    owner: Option<AccountId>,
    provider: ProviderName,
}

impl Told {
    /// Tell of a change of the entry's login or sign-in, as soon as may be.
    fn tell(&self) {
        let Self {
            logins,
            owner,
            provider,
        } = self.clone();
        let tasks = logins.tasks.clone();
        tasks.spawn(async move { logins.tell(owner, &provider).await });
    }
}

impl LoginPresenter for Presenter {
    fn authorize(&self, _url: &str) {}

    fn device_code(&self, url: &str, code: &str) {
        let code = DeviceCode {
            url: url.to_owned(),
            code: code.to_owned(),
            attempt: self.id,
        };
        let shown = self.phase.send_if_modified(|phase| match phase {
            Phase::Starting => {
                *phase = Phase::Pending(code);
                true
            }
            _ => false,
        });
        if shown {
            self.told.tell();
        }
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
    /// once `stopping` is cancelled, whose changes are pushed through `notices`, and whose
    /// entries' modes may grant what `declared` declares.
    pub(crate) fn new(
        layers: Arc<Layers>,
        (notices, declared): (Arc<Notices>, Vec<HostCapabilityDeclaration>),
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
            notices,
            declared: declared.into(),
            telling: crate::turns::Turns::default(),
        })
    }

    /// Where a session of `account` finds the login of a provider `layer` defines, which
    /// the server refreshes.
    pub(crate) fn home(self: &Arc<Self>, account: AccountId, layer: Layer) -> ConfigHome {
        self.kept(account.owning(layer), layer, Keeper::Server)
    }

    fn kept(
        self: &Arc<Self>,
        owner: Option<AccountId>,
        layer: Layer,
        keeper: Keeper,
    ) -> ConfigHome {
        let logins = self.clone();
        ConfigHome::Store(Arc::new(Store {
            logins,
            layer,
            owner,
            keeper,
        }))
    }

    /// `defined`'s login, kept as `keeper` keeps it, unless its dialect signs nothing in.
    fn login(self: &Arc<Self>, defined: Defined, keeper: Keeper) -> Result<Login, Error> {
        let Defined {
            account,
            layer,
            provider,
            config,
            ..
        } = defined;
        self.login_of((account.owning(layer), layer), &provider, config, keeper)
    }

    /// The login of `provider` as `config` defines it in `owner`'s `layer`, kept as
    /// `keeper` keeps it, unless its dialect signs nothing in.
    fn login_of(
        self: &Arc<Self>,
        (owner, layer): (Option<AccountId>, Layer),
        provider: &ProviderName,
        mut config: Config,
        keeper: Keeper,
    ) -> Result<Login, Error> {
        let entry = config.providers.get_mut(provider);
        let entry = entry.ok_or_else(|| Error::NoProvider(provider.clone()))?;
        entry.home = self.kept(owner, layer, keeper);
        // A login kept in a store says what to do about it itself: no command names it.
        let program = skyhook::product::Product::profile(&skyhook::product::Skyhook).host;
        Ok(config.login(provider, &program)?)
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
        self: &Arc<Self>,
        begun: Begun,
        returns: Option<oneshot::Sender<Returned>>,
        flow: impl Future<Output = Result<(), ProviderError>> + Send + 'static,
    ) {
        let Begun {
            id,
            entry,
            phase,
            asked: (account, layer, provider),
        } = begun;
        let (stopping, ending, name) = (self.stopping.clone(), phase.clone(), provider.clone());
        let told = self.told(account.owning(layer), &provider);
        let ended_told = told.clone();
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
            let kept = matches!(ended, Ended::Kept);
            end(&ending, ended);
            ended_told.tell();
            if kept {
                (ended_told.logins.notices).redraft(ended_told.owner, &Named::Config);
            }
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
        told.tell();
        tracing::info!(account = account.0, %layer, %provider, "began signing a provider in");
    }

    fn told(self: &Arc<Self>, owner: Option<AccountId>, provider: &ProviderName) -> Told {
        Told {
            logins: self.clone(),
            owner,
            provider: provider.clone(),
        }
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
        let owner = defined.account.owning(defined.layer);
        let told = self.told(owner, &defined.provider);
        let (begun, login) = self.begin(defined, asker, Phase::Starting)?;
        let presenter = Presenter {
            id: begun.id,
            phase: begun.phase.clone(),
            told,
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
    /// server holds the authorization's state and verifier; the login is kept once a
    /// return it accepts is handed over and the service grants it, if the asker still may.
    pub(crate) async fn authorize(
        self: &Arc<Self>,
        defined: Defined,
        asker: Asker,
    ) -> Result<Authorizing, Error> {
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
        self.run(begun, Some(to), flow);
        Ok(authorizing)
    }

    /// Hand `returned`, what a browser brought back, to the browser sign-in of `defined`,
    /// and read the login once that sign-in has ended. The sign-in checks it against the
    /// authorization it made.
    pub(crate) async fn returned(
        self: &Arc<Self>,
        defined: Defined,
        returned: Returned,
    ) -> Result<ProviderLogin, Error> {
        let entry = defined.entry();
        let handed = match self.current.lock().unwrap().get_mut(&entry) {
            Some(Attempt { id, returns, .. }) => {
                (returns.take()).and_then(|to| to.send(returned).ok().map(|()| *id))
            }
            None => None,
        };
        let id = handed.ok_or_else(|| Error::Unawaited(defined.provider.clone()))?;
        self.state(defined, Settle::Settled(id)).await
    }

    /// Sign `defined` out, in a write `asker` is checked in: forget the login it keeps,
    /// under the login's turn so that no refresh writes it back, and end its sign-in
    /// under way. Its sessions find no login at their next request.
    pub(crate) async fn log_out(
        self: &Arc<Self>,
        asker: impl Into<Asker>,
        defined: Defined,
    ) -> Result<(), Error> {
        let (entry, account) = (defined.entry(), defined.account.0);
        let (layer, provider) = (defined.layer, defined.provider.clone());
        self.login(defined, Keeper::Server)?;
        let turn = self.turns.turn(&entry).await;
        let (logins, name) = (self.clone(), provider.clone());
        let forget = move |account: &Account, db: &Db| {
            store::forget(db, account.id.owning(layer), name.as_str())?;
            logins.forget_entry(layer, account.id, &name);
            Ok::<_, Error>(())
        };
        self.layers.turn(asker, forget).await?;
        drop(turn);
        tracing::info!(account, %layer, %provider, "signed a provider out");
        let owner = entry.owner();
        self.changed(owner, &provider);
        self.notices.redraft(owner, &Named::Config);
        Ok(())
    }

    /// End `defined`'s sign-in under way, keeping the login it keeps: the login as it is
    /// then.
    pub(crate) async fn cancel(self: &Arc<Self>, defined: Defined) -> Result<ProviderLogin, Error> {
        let entry = defined.entry();
        let ended = self.current.lock().unwrap().remove(&entry);
        if let Some(ended) = &ended {
            end(&ended.phase, Ended::Cancelled);
            let (account, layer) = (defined.account.0, defined.layer);
            let provider = &defined.provider;
            tracing::info!(account, %layer, %provider, "cancelled a provider's sign-in");
        }
        drop(ended);
        self.changed(entry.owner(), &defined.provider);
        self.state(defined, Settle::Now).await
    }

    /// Tell of a change of the login of `owner`'s entry `provider`, the system's where it
    /// names none, or of its sign-in, as soon as may be.
    pub(crate) fn changed(self: &Arc<Self>, owner: Option<AccountId>, provider: &ProviderName) {
        self.told(owner, provider).tell();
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
            Settle::Now => self.attempt(&entry),
            Settle::Settled(id) => {
                let settled = self.settled(&entry, id).await;
                // A sign-in is told it kept its login inside the turn that keeps it, which
                // has committed once its login's turn is let go.
                drop(self.turns.turn(&entry).await);
                settled
            }
        };
        let kept = login.status().await?;
        Ok(ProviderLogin { kept, attempt })
    }

    /// `entry`'s sign-in under way or the last one's failure.
    fn attempt(&self, entry: &Entry) -> Option<Shown> {
        let current = self.current.lock().unwrap();
        current.get(entry)?.phase.borrow().shown()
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

    /// What `reader` reads of the login of each of `signing`, the entries that sign in of
    /// those it reads, in their place.
    pub(crate) async fn read(
        self: &Arc<Self>,
        reader: Reader,
        signing: Vec<Signing>,
    ) -> Vec<EntryLogin> {
        let mut read = Vec::with_capacity(signing.len());
        for signing in signing {
            let (layer, provider) = (signing.layer, signing.provider.clone());
            let login = self.standing(signing).await;
            read.push(EntryLogin {
                layer,
                provider,
                login: login.shown(reader),
            });
        }
        read.sort_by(|one, other| one.place().cmp(&other.place()));
        read
    }

    /// `signing`'s login as it is kept now, and its sign-in under way or the last one's
    /// failure.
    async fn standing(self: &Arc<Self>, signing: Signing) -> Standing {
        let Signing {
            layer,
            owner,
            provider,
            config,
        } = signing;
        let entry = Entry::new(owner, &provider);
        let login = self.login_of((owner, layer), &provider, *config, Keeper::Server);
        let kept = match login {
            Ok(login) => login.status().await.ok(),
            Err(_) => None,
        };
        // A login its store cannot read, which the store logs, is none its sessions use.
        let signed = match kept {
            Some(Kept::LoggedIn { .. }) => Signed::In,
            Some(Kept::Required(reason)) => Signed::Out(reason),
            None => Signed::Out(skyhook_display::provider::login::LoginReason::LoggedOut),
        };
        let current = self.current.lock().unwrap();
        let attempt = current
            .get(&entry)
            .and_then(|attempt| attempt.phase.borrow().shown());
        Standing {
            layer,
            signed,
            attempt,
        }
    }

    /// Push the login of `provider`'s entries, as it is now, to each subscription to the
    /// shared configuration that reads one of them: of `owner`'s layer where it names an
    /// account, whose subscriptions alone read that entry, and of the system's, which the
    /// entry of `owner`'s layer takes the place of but on a signed-in admin's connection;
    /// of the system's alone where it names none, for every subscription. Nothing is read
    /// where nobody follows, and nothing waits on another name's telling or on a login's
    /// turn.
    pub(crate) async fn tell(self: &Arc<Self>, owner: Option<AccountId>, provider: &ProviderName) {
        let _telling = self.telling.turn(provider).await;
        let followed = self.notices.configured(&Named::Config, owner);
        if followed.is_empty() {
            return;
        }
        let (declared, name) = (self.declared.clone(), provider.clone());
        // Whose own entry of the name takes the system's place, of the followers that
        // read an account's way.
        let readers = followed
            .iter()
            .filter(|(_, reader)| *reader == Reader::Account);
        let accounts = Vec::from_iter(
            readers
                .map(|(account, _)| *account)
                .filter(|_| owner.is_none()),
        );
        let read = move |db: &Db| {
            let own = owner.map(|owner| defines(db, &declared, Some(owner), &name));
            let system = defines(db, &declared, None, &name)?;
            let replacing = defining(db, &accounts, &name)?;
            Ok::<_, Error>((own.transpose()?, system, replacing))
        };
        let (own, system, mut replacing) = match self.layers.system.read(read).await {
            Ok(read) => read,
            Err(error) => {
                tracing::error!(%error, "a provider's login could not be read to push it");
                return;
            }
        };
        if let Some(owner) = owner
            && !matches!(own, Some(Defines::Nothing))
        {
            replacing.insert(owner);
        }
        let own = match own {
            Some(Defines::Signing(signing)) => Some(self.standing(signing).await),
            _ => None,
        };
        let system = match system {
            Defines::Signing(signing) => Some(self.standing(signing).await),
            Defines::Nothing | Defines::Unsigned => None,
        };
        let mut pushes: Pushes = Vec::with_capacity(followed.len());
        for (account, reader) in followed {
            let mut deltas = Vec::with_capacity(2);
            if owner.is_some() {
                let login = (own.as_ref()).map(|own| own.shown(reader));
                deltas.push(ConfigurationDelta::Login {
                    layer: Layer::User,
                    provider: provider.clone(),
                    login,
                });
            }
            let replaced = reader == Reader::Account && replacing.contains(&account);
            let shown = (system.as_ref()).filter(|_| !replaced);
            deltas.push(ConfigurationDelta::Login {
                layer: Layer::System,
                provider: provider.clone(),
                login: shown.map(|system| system.shown(reader)),
            });
            pushes.push(((account, reader), deltas));
        }
        self.notices.push_configuration(&Named::Config, pushes);
    }
}

/// Which of `accounts` have an entry `provider` of their own layer of the shared
/// configuration: one read.
fn defining(
    db: &Db,
    accounts: &[AccountId],
    provider: &ProviderName,
) -> skyhook::db::DbResult<std::collections::HashSet<AccountId>> {
    if accounts.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let held = Vec::from_iter((0..accounts.len()).map(|at| format!("?{}", at + 2)));
    let sql = format!(
        "SELECT d.account FROM document d JOIN named_entry e ON e.document = d.id \
         WHERE d.account IN ({}) AND d.product IS NULL \
         AND e.section = 'providers' AND e.name = ?1 AND e.machine IS NULL",
        held.join(", ")
    );
    let mut values = vec![libsql::Value::from(provider.as_str().to_owned())];
    values.extend(
        accounts
            .iter()
            .map(|account| libsql::Value::from(account.0)),
    );
    let found = db.query(skyhook::db::SqlText::Built(sql), values, |row| {
        Ok(AccountId(row.get(0)?))
    })?;
    Ok(found.into_iter().collect())
}

/// A provider entry's login as it is kept, and its sign-in under way or the last one's
/// failure.
struct Standing {
    layer: Layer,
    signed: Signed,
    attempt: Option<Shown>,
}

impl Standing {
    /// The login as `reader` reads it: of the system's entry, whether it can be used, but
    /// on a signed-in admin's connection.
    fn shown(&self, reader: Reader) -> LoginShown {
        if self.layer == Layer::System && reader == Reader::Account {
            return LoginShown::Shared {
                usable: self.signed == Signed::In,
            };
        }
        LoginShown::Kept {
            signed: self.signed.clone(),
            attempt: self.attempt.clone(),
        }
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
    use skyhook_display::config::skill::TheirSkills;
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
        turns::tests::holders,
    };
    use skyhook_display::Kept;

    /// A codex issuer on loopback granting device sign-ins as the test decides: each
    /// poll of a code is answered once the test decides it, as this status. It also
    /// answers a check of a login, beneath it, with the status the test last set.
    struct Issuer {
        root: String,
        decided: watch::Sender<HashMap<String, StatusCode>>,
        /// Whether a code asked for is given now; one asked while not waits.
        giving: watch::Sender<bool>,
        issued: Arc<Mutex<Vec<String>>>,
        usage: Arc<Mutex<StatusCode>>,
        _serving: AbortOnDropHandle<()>,
    }

    #[derive(Clone)]
    struct Granting {
        codes: Arc<AtomicU64>,
        giving: watch::Receiver<bool>,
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
        let mut giving = granting.giving.clone();
        giving.wait_for(|giving| *giving).await.unwrap();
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
            let (giving, gives) = watch::channel(true);
            let (issued, usage) = (Arc::default(), Arc::new(Mutex::new(StatusCode::OK)));
            let granting = Granting {
                codes: Arc::default(),
                giving: gives,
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
                giving,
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
    /// system's entry only an admin's signs in.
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
            layer: Layer::User,
        }))
        .await;
        let code = code_of(code.unwrap());
        let read = bounded(sessions.call(Chore::Login {
            provider: provider.clone(),
            layer: Layer::User,
            settle: Settle::Now,
        }))
        .await;
        let read = login_of(read.unwrap());
        assert_eq!(read.attempt, Some(Shown::Pending(code.clone())));
        let settling = {
            let (sessions, provider) = (sessions.clone(), provider.clone());
            let settle = Settle::Settled(code.attempt);
            let layer = Layer::User;
            let login = Chore::Login {
                provider,
                layer,
                settle,
            };
            tokio::spawn(async move { sessions.call(login).await })
        };
        issuer.decide(&code, StatusCode::OK);
        let settled = login_of(bounded(settling).await.unwrap().unwrap());
        assert!(matches!(settled.kept, Kept::LoggedIn { .. }), "{settled:?}");
        assert_eq!(settled.attempt, None);

        let shared = Chore::LogIn {
            provider: "shared".parse().unwrap(),
            layer: Layer::User,
        };
        let refused = bounded(sessions.call(shared))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("`shared` is the system's provider"),
            "{refused}"
        );
        // An admin's terminal signs in the system's entry where its own layer has none of
        // the name.
        let identity = registered(&hosted, "root").await;
        let admin = tether(&hosted, &identity, &root, SPEAKS)
            .await
            .unwrap()
            .sessions;
        let shared = || "shared".parse::<ProviderName>().unwrap();
        let (provider, layer) = (shared(), Layer::User);
        let code = code_of(
            bounded(admin.call(Chore::LogIn { provider, layer }))
                .await
                .unwrap(),
        );
        issuer.decide(&code, StatusCode::OK);
        let settle = Settle::Settled(code.attempt);
        let (provider, layer) = (shared(), Layer::User);
        let settled = bounded(admin.call(Chore::Login {
            provider,
            layer,
            settle,
        }))
        .await;
        let settled = login_of(settled.unwrap());
        assert!(matches!(settled.kept, Kept::LoggedIn { .. }), "{settled:?}");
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
            layer: Layer::User,
        };
        let settled = |sessions: &skyhook::display::Sessions, code: &DeviceCode| {
            let (sessions, provider) = (sessions.clone(), provider.clone());
            let settle = Settle::Settled(code.attempt);
            let layer = Layer::User;
            let login = Chore::Login {
                provider,
                layer,
                settle,
            };
            tokio::spawn(async move { sessions.call(login).await })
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
            let deleted = (hosted.app.configs).change(
                leave,
                Layer::User,
                Named::Config,
                vec![(row, Change::Delete)],
                Vec::new(),
            );
            bounded(deleted).await.unwrap();
            assert_eq!(held(), 0);
        }
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        let code = begun(&hosted, "alice", "user", "work").await;
        let settling = settling(&hosted, "alice", Layer::User, "work", code.attempt).await;
        let changed = format!("{work}startup_timeout_secs: 599\n");
        hosted
            .put("alice", Layer::User, "providers", "work", &changed)
            .await;
        assert_eq!(held(), 0);
        let settled = bounded(settling).await.unwrap().unwrap();
        assert_eq!(settled.attempt, withdrawn());
    }

    /// A renamed entry keeps its login, which its new name reads and its old one no
    /// longer does.
    #[tokio::test]
    async fn a_renamed_provider_keeps_its_login() {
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
        let renamed = (
            entry("providers", "work"),
            Change::Rename("job".parse().unwrap()),
        );
        let changes = vec![renamed];
        let renamed = (hosted.app.configs).change(
            alice.leave(),
            Layer::User,
            Named::Config,
            changes,
            Vec::new(),
        );
        bounded(renamed).await.unwrap();
        let kept = api(&hosted, "alice", Method::GET, &login("user", "job")).await;
        assert!(kept.body["kept"]["logged_in"].is_object(), "{}", kept.body);
        let gone = api(&hosted, "alice", Method::GET, &login("user", "work")).await;
        assert_eq!(gone.refusal(), (StatusCode::NOT_FOUND, "no_entry"));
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
        let changed = format!("{work}startup_timeout_secs: 599\n");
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
        let layer = Layer::System;
        let code = code_of(
            bounded(root.call(Chore::LogIn { provider, layer }))
                .await
                .unwrap(),
        );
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
            owner: Some(alice.account.id),
            keeper: Keeper::Server,
        };
        let provider = "work".parse().unwrap();
        let (turn, read) = bounded(store.saved(&provider)).await.unwrap().unwrap();
        bounded(turn.save(read)).await.unwrap();
        let (turn, read) = bounded(store.saved(&provider)).await.unwrap().unwrap();
        let (leave, row) = (alice.leave(), entry("providers", "work"));
        let deleted = (hosted.app.configs).change(
            leave,
            Layer::User,
            Named::Config,
            vec![(row, Change::Delete)],
            Vec::new(),
        );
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
    /// browser's return is handed over, by any admin for a system entry: a return of
    /// another state ends it, keeping nothing.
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

        authorized().await;
        let ended = login_of(bounded(root.call(returned("another"))).await.unwrap());
        assert_eq!(ended.kept, Kept::Required(LoginReason::LoggedOut));
        let Some(Shown::Failed(reason)) = ended.attempt else {
            panic!("the sign-in left {ended:?}");
        };
        assert!(reason.contains("another sign-in"), "{reason}");

        let state = authorized().await;
        let status = Chore::Login {
            provider: provider.clone(),
            layer: Layer::User,
            settle: Settle::Now,
        };
        let pending = login_of(bounded(root.call(status)).await.unwrap());
        assert_eq!(pending.attempt, Some(Shown::Browser));
        let kept = login_of(bounded(carol.call(returned(&state))).await.unwrap());
        assert!(matches!(kept.kept, Kept::LoggedIn { .. }), "{kept:?}");
        assert_eq!(kept.attempt, None);
    }

    /// Cancelling a sign-in ends the one under way, as whoever waits for it is told it was
    /// cancelled, and keeps the login the entry keeps.
    #[tokio::test]
    async fn a_cancelled_sign_in_keeps_the_kept_login() {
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
        let attempt = format!("{}/attempt", login("user", "work"));
        let cancelled = api(&hosted, "alice", Method::DELETE, &attempt).await;
        assert_eq!(
            cancelled.status,
            StatusCode::NO_CONTENT,
            "{}",
            cancelled.body
        );
        let cancelled = bounded(settling).await.unwrap().unwrap().attempt;
        assert_eq!(cancelled, Some(Shown::Cancelled));
        let state = api(&hosted, "alice", Method::GET, &login("user", "work")).await;
        assert!(
            state.body["kept"]["logged_in"].is_object(),
            "{}",
            state.body
        );
        assert!(state.body["attempt"].is_null(), "{}", state.body);
    }

    /// The login `held` holds of `layer`'s entry `provider`, if any.
    fn held_login<'a>(
        held: &'a skyhook_display::config::effective::Configuration,
        layer: Layer,
        provider: &str,
    ) -> Option<&'a LoginShown> {
        let found = held.logins.iter();
        let mut found = found.filter(|login| login.layer == layer);
        let found = found.find(|login| login.provider.as_str() == provider);
        found.map(|login| &login.login)
    }

    /// What a subscription to the shared configuration holds of logins is what a fresh
    /// read gives after each kind of change, read by an account, admins' signed-in
    /// connections and a tethered terminal alike: of an account's own entry, its login and
    /// its sign-in under way, what that asks for included; of the system's, whether its
    /// sessions can use it, but on an admin's signed-in connection, which reads the sign-in
    /// under way as whichever admin began it.
    #[tokio::test]
    async fn a_subscriber_holds_each_change_of_the_logins_it_reads() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        account(&hosted.app.accounts, "carol", crate::account::Role::Admin).await;
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        hosted
            .put("root", Layer::System, "providers", "shared", &work)
            .await;
        let identity = registered(&hosted, "alice").await;
        let (_directory, directory) = directory();
        let terminal = tether(&hosted, &identity, &directory, SPEAKS)
            .await
            .unwrap();
        let (alice, root) = (hosted.connect("alice").await, hosted.connect("root").await);
        let carol = hosted.connect("carol").await;
        let mut followers = Vec::new();
        for sessions in [&alice, &root, &carol, &terminal.sessions] {
            let skyhook::display::Sessions::Remote(remote) = sessions else {
                unreachable!("a display connection is remote");
            };
            let following = remote.subscribe_configuration(Named::Config, TheirSkills::Hidden);
            followers.push((remote, bounded(following).await.unwrap()));
        }
        macro_rules! caught {
            () => {
                for (remote, following) in &mut followers {
                    crate::config::tests::caught_up((remote, TheirSkills::Hidden), following).await;
                }
            };
        }
        let read = |followers: &[(_, (_, _))], layer, provider| {
            let held = followers
                .iter()
                .map(|(_, (held, _))| held_login(held, layer, provider));
            Vec::from_iter(held.map(Option::<&LoginShown>::cloned))
        };
        let kept = |signed, attempt| Some(LoginShown::Kept { signed, attempt });
        let out = || Signed::Out(LoginReason::LoggedOut);
        let usable = |usable| Some(LoginShown::Shared { usable });

        // The code arrives after the sign-in has begun and that is pushed: its arrival is
        // pushed of itself.
        issuer.giving.send_replace(false);
        let beginning = {
            let (app, bearer) = (hosted.app.clone(), [hosted.bearer("alice").await]);
            let path = login("user", "work");
            tokio::spawn(async move { answered(&app, Method::POST, &path, &bearer, None).await })
        };
        let (_, (held, follows)) = &mut followers[0];
        held.apply(bounded(follows.recv()).await.unwrap());
        issuer.giving.send_replace(true);
        let begun = bounded(beginning).await.unwrap();
        let code: DeviceCode = serde_json::from_value(begun.body).unwrap();
        caught!();
        let pending = kept(out(), Some(Shown::Pending(code.clone())));
        assert_eq!(read(&followers, Layer::User, "work")[0], pending);
        issuer.decide(&code, StatusCode::OK);
        settled(&hosted, "alice", Layer::User, "work", code.attempt).await;
        caught!();
        assert_eq!(
            read(&followers, Layer::User, "work")[0],
            kept(Signed::In, None)
        );

        let shared = || "shared".parse::<ProviderName>().unwrap();
        let log_in = Chore::LogIn {
            provider: shared(),
            layer: Layer::System,
        };
        let code = code_of(bounded(root.call(log_in)).await.unwrap());
        caught!();
        let under_way = [
            usable(false),
            kept(out(), Some(Shown::Pending(code.clone()))),
            kept(out(), Some(Shown::Pending(code.clone()))),
            usable(false),
        ];
        assert_eq!(read(&followers, Layer::System, "shared"), under_way);
        let cancel = Chore::Cancel {
            provider: shared(),
            layer: Layer::System,
        };
        bounded(root.call(cancel)).await.unwrap();
        caught!();
        let log_in = Chore::LogIn {
            provider: shared(),
            layer: Layer::System,
        };
        let code = code_of(bounded(root.call(log_in)).await.unwrap());
        issuer.decide(&code, StatusCode::OK);
        settled(&hosted, "root", Layer::System, "shared", code.attempt).await;
        caught!();
        assert_eq!(read(&followers, Layer::System, "shared")[0], usable(true));

        // An account's own entry of the name takes the system's place.
        hosted
            .put(
                "alice",
                Layer::User,
                "providers",
                "shared",
                crate::config::tests::PROVIDER,
            )
            .await;
        caught!();
        assert_eq!(read(&followers, Layer::System, "shared")[0], None);
        // An admin's own entry of the name leaves it the system's to read and sign in.
        hosted
            .put("root", Layer::User, "providers", "shared", &work)
            .await;
        caught!();
        let admins = read(&followers, Layer::System, "shared");
        assert_eq!(admins[1], kept(Signed::In, None));
        let leave = caller(&hosted.app.accounts, "root").await.leave();
        let deleted = vec![(entry("providers", "shared"), Change::Delete)];
        let deleted =
            (hosted.app.configs).change(leave, Layer::User, Named::Config, deleted, Vec::new());
        bounded(deleted).await.unwrap();
        caught!();
        let leave = caller(&hosted.app.accounts, "alice").await.leave();
        let deleted = vec![(entry("providers", "shared"), Change::Delete)];
        let deleted =
            (hosted.app.configs).change(leave, Layer::User, Named::Config, deleted, Vec::new());
        bounded(deleted).await.unwrap();
        caught!();
        let log_out = Chore::LogOut {
            provider: shared(),
            layer: Layer::System,
        };
        bounded(root.call(log_out)).await.unwrap();
        caught!();
        assert_eq!(read(&followers, Layer::System, "shared")[0], usable(false));
        let renamed = vec![(
            entry("providers", "work"),
            Change::Rename("job".parse().unwrap()),
        )];
        let renamed =
            (hosted.app.configs).change(leave, Layer::User, Named::Config, renamed, Vec::new());
        bounded(renamed).await.unwrap();
        caught!();
        assert_eq!(
            read(&followers, Layer::User, "job")[0],
            kept(Signed::In, None)
        );
        let signed_out = api(&hosted, "alice", Method::DELETE, &login("user", "job")).await;
        assert_eq!(signed_out.status, StatusCode::NO_CONTENT);
        caught!();

        // Many changes of one entry at once: each subscriber ends holding what the last of
        // them left.
        let (hosted, path) = (&hosted, login("system", "shared"));
        let churn = (0..8).map(|task| {
            let (method, path) = match task % 2 {
                0 => (Method::POST, path.clone()),
                _ => (Method::DELETE, format!("{path}/attempt")),
            };
            async move { drop(api(hosted, "root", method, &path).await) }
        });
        futures_util::future::join_all(churn).await;
        caught!();
        // A tell of a name waits for the one before it, and one of another name is pushed
        // meanwhile.
        let logins = &hosted.app.logins;
        let turn = logins.telling.turn(&shared()).await;
        logins.changed(None, &shared());
        until(async || (holders(&logins.telling, &shared()) > 1).then_some(())).await;
        let alice = caller(&hosted.app.accounts, "alice").await.account.id;
        logins.changed(Some(alice), &"job".parse().unwrap());
        let (_, (held, follows)) = &mut followers[0];
        held.apply(bounded(follows.recv()).await.unwrap());
        drop(turn);
        caught!();
    }

    /// While a login's turn is held, as a refresh holds it, its changes are pushed, its
    /// status read, and drafts and first answers answered; only a waiter told its sign-in
    /// kept the login waits, and reads it once the turn is let go.
    #[tokio::test]
    async fn a_held_login_turn_keeps_only_a_settled_sign_in_waiting() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        let alice = hosted.connect("alice").await;
        let skyhook::display::Sessions::Remote(remote) = &alice else {
            unreachable!("a display connection is remote");
        };
        let mut following =
            bounded(remote.subscribe_configuration(Named::Config, TheirSkills::Hidden))
                .await
                .unwrap();
        let code = begun(&hosted, "alice", "user", "work").await;
        issuer.decide(&code, StatusCode::OK);
        settled(&hosted, "alice", Layer::User, "work", code.attempt).await;
        crate::config::tests::caught_up((remote, TheirSkills::Hidden), &mut following).await;

        let defined = defined(&hosted, "alice", Layer::User, "work").await;
        let (logins, entry) = (&hosted.app.logins, defined.entry());
        let turn = logins.turns.turn(&entry).await;
        logins.changed(entry.owner(), &defined.provider);
        following
            .0
            .apply(bounded(following.1.recv()).await.unwrap());
        let status = api(&hosted, "alice", Method::GET, &login("user", "work")).await;
        assert_eq!(status.status, StatusCode::OK, "{}", status.body);
        let draft = skyhook_display::Draft {
            product: "skyhook-chat".parse().unwrap(),
            place: skyhook_display::DraftPlace::Scratch,
            attendance: skyhook_display::Attendance::Attended,
            blocked: skyhook_display::tool::policy::ModeCapabilities::empty(),
        };
        bounded(alice.catalog(draft)).await.unwrap();
        bounded(remote.subscribe_configuration(Named::Config, TheirSkills::Hidden))
            .await
            .unwrap();
        let waiting = logins.state(defined, Settle::Settled(code.attempt));
        let letting = async {
            until(async || (holders(&logins.turns, &entry) > 1).then_some(())).await;
            drop(turn);
        };
        let (waited, ()) = bounded(async { tokio::join!(waiting, letting) }).await;
        assert!(matches!(waited.unwrap().kept, Kept::LoggedIn { .. }));
    }

    /// A draft lists a signed-out provider's models once it is signed in, and no more once
    /// it is signed out, as its subscription is told; an opening names one it does not list
    /// all the same.
    #[tokio::test]
    async fn a_draft_follows_its_providers_sign_in_and_out() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        hosted
            .put("alice", Layer::User, "providers", "work", &work)
            .await;
        let skyhook::display::Sessions::Remote(remote) = hosted.connect("alice").await else {
            unreachable!("a display connection is remote");
        };
        let draft = skyhook_display::Draft {
            product: "skyhook-chat".parse().unwrap(),
            place: skyhook_display::DraftPlace::Scratch,
            attendance: skyhook_display::Attendance::Attended,
            blocked: skyhook_display::tool::policy::ModeCapabilities::empty(),
        };
        let (catalog, mut drafts) = bounded(remote.subscribe_draft(draft)).await.unwrap();
        let work =
            || skyhook_display::config::delegation::ModelChoice::Model("work/m".parse().unwrap());
        let offers = |catalog: &skyhook_display::DraftCatalog| catalog.catalog.lists(&work());
        assert!(!offers(&catalog));
        // What the draft lists no more an opening still names, as a terminal starts on it:
        // the session opens, and its first request is told the provider is signed out.
        let connection = skyhook::display::Sessions::Remote(remote.clone());
        let viewer = chat(&connection, Some("work/m")).await;
        let refused = bounded(prompt(&viewer, "hello", Vec::new())).await.unwrap();
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("`work` is not logged in"), "{refused}");
        let code = begun(&hosted, "alice", "user", "work").await;
        issuer.decide(&code, StatusCode::OK);
        let pushed = bounded(drafts.recv()).await.unwrap().unwrap();
        assert!(offers(&pushed));
        let signed_out = api(&hosted, "alice", Method::DELETE, &login("user", "work")).await;
        assert_eq!(signed_out.status, StatusCode::NO_CONTENT);
        let pushed = bounded(drafts.recv()).await.unwrap().unwrap();
        assert!(!offers(&pushed));
    }

    /// A signed-in connection asks of the system's entry by its account's role as it is
    /// when it asks: an account made an admin since it connected asks it, and one an admin
    /// no more since is refused at once.
    #[tokio::test]
    async fn a_connection_asks_by_its_accounts_role_as_it_is_now() {
        let hosted = Hosted::start().await;
        let (issuer, model) = (Issuer::start().await, Model::start().await);
        let work = codex(&model, &issuer);
        hosted
            .put("root", Layer::System, "providers", "shared", &work)
            .await;
        let alice = hosted.connect("alice").await;
        let read = || Chore::Login {
            provider: "shared".parse().unwrap(),
            layer: Layer::System,
            settle: Settle::Now,
        };
        let role = async |role| {
            let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
            let alice = crate::account::tests::name("alice");
            bounded(hosted.app.accounts.set_role(root, alice, role))
                .await
                .unwrap();
        };
        role(crate::account::Role::Admin).await;
        let read_as_admin = bounded(alice.call(read())).await;
        assert!(read_as_admin.is_ok(), "{:?}", read_as_admin.err());
        role(crate::account::Role::User).await;
        let refused = bounded(alice.call(read())).await.err().unwrap().to_string();
        assert!(refused.contains("only an admin"), "{refused}");
    }
}
