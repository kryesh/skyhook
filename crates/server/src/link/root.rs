//! Sessions' streams: to a machine's daemon, the machine a session is rooted on or one that
//! is a target of the session's, for as long as the session's account may use the
//! machine; or to a tethered command line's terminal serving its directory, for as long as
//! its client is enrolled.

use std::{
    fmt,
    sync::{Arc, Mutex, OnceLock, Weak},
};

use futures_util::future::BoxFuture;
use skyhook::{
    db::{Db, DbError},
    remote::{Caller, ConnectorError, Initial, Lent, Reason, RootConnector, ScriptLease},
};
use skyhook_base::path::TargetPath;
use skyhook_config::target::TargetName;
use skyhook_display::Closure;
use skyhook_link::{Control, Terminal};
use skyhook_worker::origin::transport::Transport;

use super::{
    Links,
    online::{Carries, Gone, Online},
    peer::{self, Among, Machine, MachineName, PeerId, PeerStatus, Role, Visibility},
};
use crate::account::AccountId;

#[derive(Clone, Debug)]
pub(crate) enum Sought {
    Root {
        machine: PeerId,
        workspace: TargetPath,
    },
    Target {
        machine: PeerId,
        workspace: TargetPath,
        target: TargetName,
    },
    Terminal {
        client: PeerId,
        terminal: Terminal,
        workspace: String,
        gone: Gone,
    },
}

impl Sought {
    fn directory(&self) -> &str {
        match self {
            Self::Root { workspace, .. } | Self::Target { workspace, .. } => workspace.as_str(),
            Self::Terminal { workspace, .. } => workspace,
        }
    }

    /// The same peer, serving `root`.
    fn serving(&self, root: &TargetPath) -> Self {
        let mut sought = self.clone();
        match &mut sought {
            Self::Root { workspace, .. } | Self::Target { workspace, .. } => {
                workspace.clone_from(root);
            }
            Self::Terminal { workspace, .. } => root.as_str().clone_into(workspace),
        }
        sought
    }

    pub(super) fn peer(&self) -> PeerId {
        match self {
            Self::Root { machine, .. } | Self::Target { machine, .. } => *machine,
            Self::Terminal { client, .. } => *client,
        }
    }

    /// The peer sought, for a session of `account` or a listing of its without one, as the
    /// store and the peers online, `online`, say: a machine must be one `account` may use
    /// and not revoked, and a root's not out of date; a terminal's client must be enrolled.
    /// This alone says why a stream to it is refused.
    fn admits(&self, db: &Db, account: AccountId, online: &Online) -> Result<PeerId, Unreachable> {
        let usable = |among| peer::listed(db, among, |peer| online.present(peer));
        let (Machine { peer, .. }, which) = match self {
            Self::Terminal { client, gone, .. } => {
                if let Some(gone) = gone.get() {
                    return Err(Unreachable::Gone(*gone));
                }
                return match peer::status(db, *client)? {
                    Some(PeerStatus::Enrolled) => Ok(*client),
                    Some(PeerStatus::Revoked) => Err(Unreachable::Unenrolled),
                    None => Err(Unreachable::Deleted(Role::Client)),
                };
            }
            Self::Root { machine, .. } => {
                let Some(found) = usable(Among::Id(account, *machine))?.pop() else {
                    return Err(match peer::status(db, *machine)? {
                        Some(_) => Unreachable::Unusable(*machine),
                        None => Unreachable::Deleted(Role::Machine),
                    });
                };
                let which = Which::Root(found.peer.name.clone());
                (found, which)
            }
            Self::Target {
                machine, target, ..
            } => {
                let unavailable = || Unreachable::Unavailable(target.clone());
                let found = usable(Among::Id(account, *machine))?.pop();
                let found = found.ok_or_else(unavailable)?;
                if found.target == Visibility::Hidden {
                    return Err(Unreachable::Hidden(target.clone()));
                }
                (found, Which::Target(target.clone()))
            }
        };
        if peer.status == PeerStatus::Revoked {
            return Err(Unreachable::Revoked(which));
        }
        // A target's machine whose daemon is out of date is not connected, as an offline
        // one is not.
        if let (Which::Root(_), Some(out_of_date)) = (&which, peer.out_of_date) {
            return Err(Unreachable::OutOfDate { which, out_of_date });
        }
        Ok(peer.id)
    }

    /// The peer sought, for a session of `account` or a listing of its without one, as
    /// [`admits`](Self::admits) says, with its control connection if it has one now that no
    /// close takes away.
    pub(crate) fn settle(
        &self,
        db: &Db,
        account: AccountId,
        online: &Online,
    ) -> Result<Option<(PeerId, Arc<Control>)>, Unreachable> {
        let peer = self.admits(db, account, online)?;
        Ok(self.control(peer, online).map(|control| (peer, control)))
    }

    fn control(&self, peer: PeerId, online: &Online) -> Option<Arc<Control>> {
        match self {
            Self::Terminal {
                client, terminal, ..
            } => online.terminal(*client, *terminal),
            Self::Root { .. } | Self::Target { .. } => online.control(peer),
        }
    }

    /// Why a stream sought so is refused once a turn has changed what admits it: what
    /// seeking it afresh answers in that turn.
    pub(crate) fn refused(&self, db: &Db, account: AccountId, online: &Online) -> Unreachable {
        match (self.admits(db, account, online), self) {
            (Err(refused), _) => refused,
            (Ok(_), Self::Target { target, .. }) => Unreachable::Unavailable(target.clone()),
            (Ok(_), Self::Root { machine, .. }) => Unreachable::Unusable(*machine),
            (Ok(_), Self::Terminal { .. }) => Unreachable::Unenrolled,
        }
    }
}

/// A machine a session sought, as a failure to reach it names it: a target by the name
/// the session knows it by.
#[derive(Debug)]
pub(crate) enum Which {
    Root(MachineName),
    Target(TargetName),
}

impl fmt::Display for Which {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Root(name) => write!(formatter, "the machine `{name}` this session is rooted on"),
            Self::Target(name) => write!(formatter, "the machine `{name}`"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Unreachable {
    #[error(
        "the machine this session is rooted on (id {0}) is not one you may use; an admin may \
         grant it to you"
    )]
    Unusable(PeerId),
    /// Whether a machine was the target, and whether the account may use it, is not told.
    #[error("no machine named `{0}` is available to this session")]
    Unavailable(TargetName),
    #[error("the machine `{0}` is offline")]
    Offline(TargetName),
    /// The peer the session is rooted on is not connected, for a call that does not wait
    /// for it.
    #[error("the {} this session is rooted on is offline", rooted_on(*.0))]
    Away(Role),
    #[error("the machine `{0}` is not available as a target")]
    Hidden(TargetName),
    #[error("{0} was revoked")]
    Revoked(Which),
    #[error(
        "{which} is out of date: its daemon speaks link {} and protocol {}, and the server \
         link {} and protocol {}; update its daemon",
        out_of_date.speaks.link, out_of_date.speaks.protocol,
        out_of_date.server.link, out_of_date.server.protocol
    )]
    OutOfDate {
        which: Which,
        out_of_date: skyhook_display::OutOfDate,
    },
    #[error("the command line this session is rooted on was revoked")]
    Unenrolled,
    #[error(
        "no terminal is serving this session; close all views and resume it from the same \
         command line and directory to run it"
    )]
    NeedsTerminal,
    #[error(
        "the {} this session is rooted on was deleted; the session can be read but not run \
         again",
        rooted_on(*.0)
    )]
    Deleted(Role),
    #[error("the server could not read its machines: {0}")]
    Db(#[from] DbError),
    #[error("the server is stopping")]
    Stopping,
    /// The terminal sought is gone, for good.
    #[error(transparent)]
    Gone(Closure),
}

fn rooted_on(kind: Role) -> &'static str {
    match kind {
        Role::Machine => "machine",
        Role::Client => "command line",
    }
}

impl Reason for Unreachable {
    fn model(&self) -> String {
        match self {
            Self::Unusable(_) | Self::OutOfDate { .. } => {
                "the machine this session is rooted on is no longer available to it".to_owned()
            }
            Self::Unavailable(_) | Self::Offline(_) | Self::Away(_) | Self::Hidden(_) => {
                self.to_string()
            }
            Self::Revoked(Which::Root(_)) => {
                "the machine this session is rooted on was revoked".to_owned()
            }
            Self::Revoked(Which::Target(name)) => Self::Unavailable(name.clone()).to_string(),
            Self::Unenrolled => self.to_string(),
            Self::NeedsTerminal => "this session has no terminal serving its root".to_owned(),
            Self::Deleted(kind) => {
                format!(
                    "the {} this session is rooted on was deleted",
                    rooted_on(*kind)
                )
            }
            Self::Db(_) => "the server could not read its machines".to_owned(),
            Self::Stopping => self.to_string(),
            Self::Gone(Closure::Revoked) => Self::Unenrolled.to_string(),
            Self::Gone(_) => "the command line this session is rooted on left".to_owned(),
        }
    }

    fn ended(&self) -> Option<Closure> {
        match self {
            Self::Gone(gone) => Some(*gone),
            _ => None,
        }
    }
}

pub(crate) type InitialRoot = (Weak<Control>, Initial);

impl Links {
    /// A stream to the peer `sought` names, for a session of `account` or a listing of its
    /// without one, carrying `caller`'s calls. It fails at once if
    /// `account` may use no such machine, or the machine is revoked, or a root's daemon is
    /// out of date, or the terminal's client is no longer enrolled, and so once that comes
    /// to be while the peer is yet to dial the stream. A target's fails at once while its machine is offline,
    /// since no call waits for a machine as a target; a root's fails so too for a viewer,
    /// and for the session waits for its peer, settling again each time it looks. The
    /// stream ends once `account` may no longer use the machine, or the client's enrolment
    /// ends.
    pub(crate) async fn reach(
        &self,
        account: AccountId,
        sought: &Sought,
        caller: Caller,
    ) -> Result<Lent, Unreachable> {
        self.open_stream(account, sought, caller)
            .await
            .map(|(lent, _)| lent)
    }

    /// The same stream as `reach`, with the control connection it came from so a
    /// launch can tell whether the stream still belongs to the peer it would reach.
    pub(crate) async fn for_launch(
        &self,
        account: AccountId,
        sought: &Sought,
    ) -> Result<(Lent, Weak<Control>), skyhook_display::Refusal> {
        self.open_stream(account, sought, Caller::Viewer)
            .await
            .map_err(|error| skyhook_display::Refusal::Said(error.to_string()))
    }

    async fn open_stream(
        &self,
        account: AccountId,
        sought: &Sought,
        caller: Caller,
    ) -> Result<(Lent, Weak<Control>), Unreachable> {
        loop {
            // Watched before the store is read, so nothing that changes after it is
            // missed.
            let mut changed = self.online.watch(sought.peer(), account);
            if self.online.stopping() {
                return Err(Unreachable::Stopping);
            }
            let (online, asked) = (self.online.clone(), sought.clone());
            // In a turn for writing: whatever ends `account`'s use of the peer in a turn
            // of its own closes the stream kept here once it has committed, or is seen
            // here.
            let reach = move |db: &Db| -> Result<_, Unreachable> {
                let settled = asked.settle(db, account, &online)?;
                Ok(settled.and_then(|(peer, control)| {
                    let carried = online.stream(account, Carries::Stream(asked));
                    Some((peer, control, carried?))
                }))
            };
            let offline = || match (sought, caller) {
                (Sought::Target { target, .. }, _) => Err(Unreachable::Offline(target.clone())),
                (Sought::Root { .. }, Caller::Viewer) => Err(Unreachable::Away(Role::Machine)),
                (Sought::Terminal { .. }, Caller::Viewer) => Err(Unreachable::Away(Role::Client)),
                (Sought::Root { .. } | Sought::Terminal { .. }, Caller::Session) => Ok(()),
            };
            let Some((peer, control, carried)) = self.db.write(reach).await? else {
                offline()?;
                drop(changed.changed().await);
                continue;
            };
            let closing = carried.closing();
            let mut closed = closing.clone();
            tokio::select! {
                // Lost with the connection it was asked on: there is none until the
                // peer's next, unless that replaced it, when it is sought again on that.
                // One the peer did not serve is sought again once something changes.
                opened = control.open(sought.directory().into(), carried.cut()) => match opened {
                    Ok((transport, daemon)) => {
                        let owner = Box::new((transport.owner, carried));
                        let transport = Transport { owner, ..transport };
                        return Ok((Lent { transport, closing, daemon }, Arc::downgrade(&control)));
                    }
                    Err(_) => {
                        let now = sought.control(peer, &self.online);
                        if now.is_none_or(|now| Arc::ptr_eq(&now, &control)) {
                            offline()?;
                            drop(changed.changed().await);
                        }
                    }
                },
                // Closed before it arrived: settled again, the peer sought says why.
                _ = closed.changed() => {}
                () = carried.cut() => {}
            }
        }
    }

    /// The root of a session of `account` on the peer `sought` names, reached afresh at
    /// every connection, in the directory the first resolved, which waits for the peer
    /// while it is offline.
    pub(crate) fn root(
        self: &Arc<Self>,
        account: AccountId,
        sought: Sought,
    ) -> Arc<dyn RootConnector> {
        self.launch_root(account, sought, None)
    }

    pub(crate) fn launch_root(
        self: &Arc<Self>,
        account: AccountId,
        sought: Sought,
        initial: Option<InitialRoot>,
    ) -> Arc<dyn RootConnector> {
        Arc::new(Reached {
            initial: Mutex::new(initial),
            links: self.clone(),
            account,
            sought,
            resolved: OnceLock::new(),
        })
    }
}

struct Reached {
    initial: Mutex<Option<InitialRoot>>,
    links: Arc<Links>,
    account: AccountId,
    /// As the opening spelled it, until a connection has resolved it.
    sought: Sought,
    /// Serving the directory the first connection resolved, which every later one
    /// opens: the directory the session runs in, lists and resumes by.
    resolved: OnceLock<Sought>,
}

impl RootConnector for Reached {
    fn connect(&self, caller: Caller) -> BoxFuture<'_, Result<Lent, ConnectorError>> {
        let sought = self.resolved.get().unwrap_or(&self.sought);
        Box::pin(async move { Ok(self.links.reach(self.account, sought, caller).await?) })
    }

    fn script(&self, session: &str) -> Option<ScriptLease> {
        let Sought::Root { machine, .. } = self.sought else {
            return None;
        };
        Some(self.links.online.script(machine, session))
    }

    fn offline_scripts(&self) -> Option<skyhook_base::job::ScriptLeases> {
        self.links.online.offline_scripts(self.sought.peer())
    }

    fn initial(&self) -> BoxFuture<'_, Result<Option<Initial>, ConnectorError>> {
        Box::pin(async move {
            let Some((previous, initial)) = self.initial.lock().unwrap().take() else {
                return Ok(None);
            };
            // As for a new stream, in a writer turn. This one is already registered
            // with Online; if its peer reconnected it may still be serving, but it
            // isn't the stream the new control connection would give us.
            let (sought, account) = (self.sought.clone(), self.account);
            let online = self.links.online.clone();
            let current = move |db: &Db| -> Result<_, Unreachable> {
                if online.stopping() {
                    return Err(Unreachable::Stopping);
                }
                let control = sought.settle(db, account, &online)?;
                Ok(control.is_some_and(|(_, now)| previous.ptr_eq(&Arc::downgrade(&now))))
            };
            if !self.links.db.write(current).await? {
                return Ok(None);
            }
            Ok(initial
                .serving(TargetPath::new(self.sought.directory()))
                .await)
        })
    }

    fn resolved(&self, root: &TargetPath) {
        self.resolved.get_or_init(|| self.sought.serving(root));
    }
}
