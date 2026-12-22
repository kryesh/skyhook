//! The display interface as a host performs it: what a front end opens sessions from,
//! reads them through and sends them its commands with. [`Sessions`] offers a catalog of
//! each product in each kind of place it opens sessions, a [`HostsSubscription`] to the
//! machines it may root one on, the sessions kept, a [`ListSubscription`] that keeps a list
//! of them current, a product's
//! pages of them and the opening of one; a [`Viewer`] is
//! one viewer of one open session, which follows a product's page of it with a
//! [`PageSubscription`] and how its workspace differs from `HEAD` with a
//! [`FilesSubscription`]. Each request either answers is an
//! [`Operation`](skyhook_display::Operation) naming its reply, which `call` performs; a
//! viewer follows its session through [`Viewer::observe`], a snapshot and the stream of
//! [`Updates`] after it, which hold what the session asks whoever attends it until one of
//! its viewers [answers](skyhook_display::Answer).
//!
//! Both are performed in this process ([`local`]), where a call is the operation's own
//! body, or through a connection to another that [serves](serve) them
//! ([`remote`](skyhook_display::remote)), where every value crosses by the
//! [wire](skyhook_display::wire). Nothing that uses them asks which.
mod catalog;
pub mod local;
mod ops;
mod serve;
mod subscription;
mod updates;

pub(crate) use catalog::{catalog, draft};
pub use ops::logins::checked;
pub use serve::{Hello, ServeError, refuse, serve};
pub use subscription::{
    DraftSubscription, FilesSubscription, HostsSubscription, ListSubscription, OutputSubscription,
    PageSubscription,
};
pub use updates::{Observation, Updates};

use crate::agent::HarnessError;
use crate::launch::{Hosting, LaunchError, startup::Startup};
use crate::product::Hosted;
use crate::session::SessionError;
use skyhook_display::wire::{SessionsRequest, ViewerRequest};
use skyhook_display::{
    Begin, Closure, Draft, DraftCatalog, Entry, ListPage, ListQuery, Load, Loaded, Offered,
    Opening, Outline, Outlined, Perform, Refusal, ViewerFacts, remote,
};
use std::sync::Arc;

/// What a front end opens sessions from. Clones share the sessions open there.
#[derive(Clone)]
pub enum Sessions {
    Local(local::Sessions),
    Remote(remote::Sessions),
}

impl Sessions {
    /// The sessions of `product` that `startup` opens in this process's front end, on
    /// what `hosting` supplies, each launched for its opening.
    pub fn own(product: Arc<dyn Hosted>, startup: Startup, hosting: Hosting) -> Self {
        Self::Local(local::Sessions::own(product, startup, hosting))
    }

    /// The products whose sessions these are, each in the kind of place it is opened in.
    pub fn offered(&self) -> Vec<Offered> {
        match self {
            Self::Local(sessions) => sessions.offered(),
            Self::Remote(sessions) => sessions.offered().to_vec(),
        }
    }

    /// What a new session opened as `draft` says would be offered now: refused as that
    /// opening would be where it cannot be launched.
    pub async fn catalog(&self, draft: Draft) -> Result<DraftCatalog, Refusal> {
        match self {
            Self::Local(sessions) => sessions.call(draft).await,
            Self::Remote(sessions) => sessions.catalog(draft).await,
        }
    }

    pub async fn call<O>(&self, op: O) -> Result<O::Reply, Refusal>
    where
        O: Perform<local::Sessions> + Into<SessionsRequest>,
    {
        match self {
            Self::Local(sessions) => op.perform(sessions).await,
            Self::Remote(sessions) => sessions.call(op).await,
        }
    }

    /// Subscribe to the list `query` asks for: its first page, and what keeps the rows it
    /// holds as they are.
    pub async fn subscribe_list(
        &self,
        query: ListQuery,
    ) -> Result<(ListPage, ListSubscription), Refusal> {
        Ok(match self {
            Self::Local(sessions) => {
                let (page, subscription) = sessions.subscribe_list(query).await?;
                (page, ListSubscription::Local(Box::new(subscription)))
            }
            Self::Remote(sessions) => {
                let (page, subscription) = sessions.subscribe_list(query).await?;
                (page, ListSubscription::Remote(Box::new(subscription)))
            }
        })
    }

    /// Create or resume a session. Resuming one already open where the sessions are
    /// joins it, as another viewer of the same session; one being closed is opened
    /// afresh once it has closed.
    pub async fn open(&self, opening: Opening) -> Result<Viewer, Refusal> {
        match self {
            Self::Local(sessions) => sessions.open(opening).await.map(Viewer::Local),
            Self::Remote(sessions) => sessions.open(opening).await.map(Viewer::Remote),
        }
    }

    /// Stop every session still open in this process, as the process that roots them
    /// leaves, and wait until each has closed; one open elsewhere is its host's.
    pub async fn close(&self) {
        if let Self::Local(sessions) = self {
            sessions.0.open.stop(Closure::Stopped).await;
            sessions.0.open.stopped().await;
        }
    }
}

/// The first view of a session, with the stream from its snapshot boundary.
pub struct Visit {
    pub scope: Option<skyhook_display::product::form::ScopeForm>,
    pub observation: Observation,
    pub outlined: Outlined,
    pub loaded: Loaded,
}

/// One viewer of one open session. Clones are the same viewer; the last to go leaves
/// the session.
#[derive(Clone)]
pub enum Viewer {
    Local(local::Viewer),
    Remote(remote::Viewer),
}

impl Viewer {
    pub fn facts(&self) -> &ViewerFacts {
        match self {
            Self::Local(viewer) => viewer.facts(),
            Self::Remote(viewer) => viewer.facts(),
        }
    }

    pub fn entry(&self) -> Entry {
        match self {
            Self::Local(viewer) => viewer.entry(),
            Self::Remote(viewer) => viewer.entry(),
        }
    }

    /// Whether what is asked of it is answered: one in this process always is, and one
    /// across a connection while the connection stands.
    pub fn connected(&self) -> bool {
        match self {
            Self::Local(_) => true,
            Self::Remote(viewer) => viewer.connected(),
        }
    }

    pub async fn call<O>(&self, op: O) -> Result<O::Reply, Refusal>
    where
        O: Perform<local::Viewer> + Into<ViewerRequest>,
    {
        match self {
            Self::Local(viewer) => viewer.call(op).await,
            Self::Remote(viewer) => viewer.call(op).await,
        }
    }

    /// Begin a visit, observe and read its first view. Each operation has its own
    /// reply; neither history read starts before the snapshot.
    pub async fn visit(&self, begin: Begin, load: Load) -> Result<Visit, Refusal> {
        let (scope, observation, (outlined, loaded)) = match self {
            Self::Local(viewer) => {
                let scope = viewer.call(begin).await?;
                let observed = viewer.observe().await?;
                let reads = tokio::join!(viewer.call(Outline), viewer.call(load));
                (scope, observed, reads)
            }
            Self::Remote(viewer) => {
                let (scope, visit) = viewer.visit(begin, load).await?;
                let (snapshot, updates, outline, page) = visit.observe().await?;
                let updates = Updates::Remote(updates);
                let reads = tokio::join!(outline, page);
                (scope, Observation { snapshot, updates }, reads)
            }
        };
        Ok(Visit {
            scope,
            observation,
            outlined: outlined?,
            loaded: loaded?,
        })
    }

    /// The session's live part and the stream of what follows it. It copies only what
    /// the session holds live, so it costs the same however long the session is.
    pub async fn observe(&self) -> Result<Observation, Refusal> {
        match self {
            Self::Local(viewer) => viewer.observe().await,
            Self::Remote(viewer) => {
                let (snapshot, updates) = viewer.observe().await?;
                let updates = Updates::Remote(updates);
                Ok(Observation { snapshot, updates })
            }
        }
    }
}

impl From<LaunchError> for Refusal {
    fn from(error: LaunchError) -> Self {
        match error {
            LaunchError::Session(error) => error.into(),
            LaunchError::Harness(error) => error.into(),
            LaunchError::Unswitched => Self::Unswitched,
            LaunchError::Required(required) => Self::Required(required),
            LaunchError::UnknownModel(model) => Self::UnknownModel(model),
            LaunchError::UnknownDelegation(name) => Self::UnknownDelegation(name),
            LaunchError::Config(crate::config::ConfigError::Mode { name, .. }) => {
                Self::UnknownMode(name)
            }
            error => Self::Said(error.to_string()),
        }
    }
}

impl From<HarnessError> for Refusal {
    fn from(error: HarnessError) -> Self {
        use crate::remote::{RemoteError, RemoteFault};
        match error {
            HarnessError::Unreachable(crate::mcp::RootUnreachable(RemoteError {
                fault: RemoteFault::Connector { ref error, .. },
                ..
            })) if let Some(ended) = error.ended() => Self::Closed(ended),
            HarnessError::Session(error) => error.into(),
            HarnessError::UnknownModel(model) => Self::UnknownModel(model),
            HarnessError::UnknownMode(mode) => Self::UnknownMode(mode),
            HarnessError::UnknownDelegation(name) => Self::UnknownDelegation(name),
            HarnessError::Interrupted => Self::Interrupted,
            error => Self::Said(error.to_string()),
        }
    }
}

impl From<SessionError> for Refusal {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::AlreadyOpen(session) => Self::AlreadyOpen(session),
            error @ SessionError::JournalFailed(_) => Self::JournalFailed(error.to_string().into()),
            error => Self::Said(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::local::tests::{closed_for, new, sessions};
    use crate::display::serve::tests::{Wired, joined, wired, wired_within};
    use crate::tests::bounded;
    use skyhook_base::limits::Unfinished;
    use skyhook_display::Shutdown;
    use skyhook_display::{Missed, Outcome, Scripted, StartScript, Title};

    /// What a viewer viewed of a session it closed is refused alike, whether the viewer
    /// is in this process or across a connection.
    #[tokio::test]
    async fn a_closed_view_is_refused_alike_here_and_across_a_connection() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let holder = new(&sessions).await;
        let wired = wired(&sessions).await;
        let across = joined(&wired.client, &holder).await;
        bounded(holder.call(Shutdown)).await.unwrap();
        for viewer in [Viewer::Local(holder), across] {
            closed_for(bounded(viewer.call(Title)).await, Closure::Stopped);
            closed_for(bounded(viewer.observe()).await.map(drop), Closure::Stopped);
        }
    }

    /// A call larger than its connection carries is refused where it is made, and the
    /// connection carries on.
    #[tokio::test]
    async fn a_call_larger_than_its_connection_carries_is_refused_unsent() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let local = new(&sessions).await;
        let ceiling = Unfinished {
            bytes: 64 * 1024,
            ..Unfinished::CONNECTION
        };
        let wired = wired_within(&sessions, ceiling).await;
        let viewer = joined(&wired.client, &local).await;
        let source = format!("// {}\nreturn 1;", "x".repeat(ceiling.bytes));
        let refused = bounded(viewer.call(StartScript { source }))
            .await
            .unwrap_err();
        assert!(matches!(refused, Refusal::Unsent(_)), "{refused}");
        assert!(bounded(viewer.call(Title)).await.unwrap().is_none());
        local.session().shutdown().await.unwrap();
    }

    /// A connection lost while a call waits, by the other end going or by this end's work
    /// being let go, refuses it, ends every stream as closed, and refuses each call after
    /// it.
    #[tokio::test]
    async fn a_lost_connection_refuses_its_calls_and_closes_its_streams() {
        let losses: [fn(&Wired); 2] = [|wired| wired.serving.abort(), |wired| wired.work.abort()];
        for lose in losses {
            let root = tempfile::tempdir().unwrap();
            let sessions = sessions(root.path());
            let local = new(&sessions).await;
            let wired = wired(&sessions).await;
            let viewer = joined(&wired.client, &local).await;
            let mut updates = bounded(viewer.observe()).await.unwrap().updates;
            let source = "await sleep(60000);".to_owned();
            let Scripted { job } = bounded(viewer.call(StartScript { source })).await.unwrap();
            let sleeping = tokio::spawn({
                let viewer = viewer.clone();
                async move { viewer.call(Outcome { job }).await }
            });
            lose(&wired);
            let refused = bounded(sleeping).await.unwrap().unwrap_err();
            assert_eq!(refused, Refusal::Disconnected);
            let ended = async {
                loop {
                    if let Err(missed) = updates.recv().await {
                        return missed;
                    }
                }
            };
            assert_eq!(bounded(ended).await, Missed::Disconnected);
            let after = bounded(viewer.call(Title)).await.unwrap_err();
            assert_eq!(after, Refusal::Disconnected);
            local.session().shutdown().await.unwrap();
        }
    }
}
