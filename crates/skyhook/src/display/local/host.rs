//! Where the sessions performed in this process are launched from: the host that keeps
//! them, and the one a front end is when it opens one product's sessions itself.
use crate::agent::SessionHandle;
use crate::launch::Hosting;
use crate::launch::startup::Startup;
use crate::session::{Schema, SessionStore};
use skyhook_display::identity::{HostName, SessionId};
use skyhook_display::{Account, Accounted, Machine, Place, PlaceKind, Refusal, Site};
use std::collections::BTreeSet;
use std::path::Path;
use std::{future::Future, pin::Pin};

pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, Refusal>> + Send + 'a>>;

pub struct Kept {
    pub session: SessionId,
    pub product: HostName,
    pub schema: Schema,
    pub site: Site,
}

/// How a host lets its front end resume one of the sessions it keeps for it.
pub enum Resumed<'a> {
    /// Joined where it is open here; else opened afresh as `product`'s in a place of the
    /// kind `place`, on a launch of the session prepared from `launch`, which runs only
    /// then.
    Reopened {
        product: HostName,
        place: PlaceKind,
        launch: HostFuture<'a, (Startup, Hosting)>,
    },
    /// Joined where it is open here, but never opened afresh from this front end, for
    /// the refusal's reason: its root is not the front end's to serve.
    Joined(Refusal),
}

/// The host of the sessions a front end opens: it starts each as it opens, which the
/// sessions launch for that opening ([`Startup::new_session`]), and says which sessions it
/// keeps for that front end.
pub trait Host: Send + Sync + 'static {
    /// What a new session of `product` in `place` is launched from, and what hosts it.
    fn launch<'a>(
        &'a self,
        product: &'a HostName,
        place: &'a Place,
    ) -> HostFuture<'a, (Startup, Hosting)>;

    /// What a new session of `product` in a place of the kind `place` would be launched
    /// from now, which its draft's catalog is of: what [`launch`](Self::launch) starts it
    /// from, reaching nothing that would host it.
    fn startup<'a>(&'a self, product: &'a HostName, place: PlaceKind) -> HostFuture<'a, Startup>;

    /// How the front end resumes `session`, which every resume of it asks first, whether
    /// the session is open here or not. A session the host keeps none of for its front end is refused as one it has
    /// never heard of.
    fn resume(&self, session: SessionId) -> HostFuture<'_, Resumed<'_>>;

    /// Keep `session`, which a launch of `product` just created in `place`, whose
    /// workspace on a machine is the one the machine resolved, getting the MCP servers
    /// `mcp` names: a host that resumes it with others configured since narrows its
    /// launch to these. A refusal shuts the session down and removes it, journal and
    /// files.
    fn created<'a>(
        &'a self,
        session: SessionId,
        product: &'a HostName,
        place: &'a Place,
        mcp: &'a BTreeSet<String>,
    ) -> HostFuture<'a, ()>;

    /// Every session the host keeps for its front end, or only `one` where it names one:
    /// the same question asked of one, so that a lookup never admits what the listing
    /// leaves out.
    fn kept(&self, one: Option<SessionId>) -> HostFuture<'_, Vec<Kept>>;

    /// The directory the host keeps its front end's sessions in, each in a directory of
    /// its own.
    fn sessions(&self) -> &Path;

    /// The machines the front end may root a new session on.
    fn machines(&self) -> HostFuture<'_, Vec<Machine>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Whether the front end may still act: every call it makes asks first.
    fn admit(&self) -> HostFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    /// Perform `chore` for the front end's account, where the host keeps it.
    fn account(&self, _chore: Account) -> HostFuture<'_, Accounted> {
        Box::pin(async { Err(Refusal::NoAccount) })
    }

    /// `session`, which `product` created and was opened in `place`, is no longer open
    /// here, or its opening was given up: told before it can be opened here again.
    fn closed(&self, _session: SessionId, _product: &HostName, _place: PlaceKind) {}

    /// What the list of its sessions shows changed here: one was opened or closed, or
    /// what the row of one open here shows beside its counters changed: its title or
    /// mode, or its root's turn.
    fn listed(&self) {}
}

/// `place`, where `session` was just created, as its root settled it: a machine's
/// workspace as the machine resolved it.
pub(super) async fn rooted(session: &SessionHandle, place: Place) -> Result<Place, Refusal> {
    Ok(match place {
        Place::Machine { machine, .. } => Place::Machine {
            machine,
            workspace: session.workspace().await?,
        },
        place @ (Place::Own | Place::Scratch) => place,
    })
}

/// The host a front end is when it opens its own product's sessions in its own place, on
/// what its hosting supplies.
pub(super) struct Own {
    pub(super) startup: Startup,
    pub(super) hosting: Hosting,
}

impl Own {
    fn host(&self) -> &HostName {
        &self.startup.host.product.profile.host
    }

    pub(super) fn started(&self) -> (Startup, Hosting) {
        (self.startup.clone(), self.hosting.clone())
    }

    /// Refuse what is not its own product in its own place.
    fn owns(&self, product: &HostName, place: PlaceKind) -> Result<(), Refusal> {
        match (product == self.host(), place) {
            (true, PlaceKind::Own) => Ok(()),
            _ => Err(Refusal::OwnOnly {
                own: self.host().clone(),
                product: product.clone(),
                place,
            }),
        }
    }
}

impl Host for Own {
    fn launch<'a>(
        &'a self,
        product: &'a HostName,
        place: &'a Place,
    ) -> HostFuture<'a, (Startup, Hosting)> {
        let started = self.owns(product, place.kind()).map(|()| self.started());
        Box::pin(std::future::ready(started))
    }

    fn startup<'a>(&'a self, product: &'a HostName, place: PlaceKind) -> HostFuture<'a, Startup> {
        let startup = self.owns(product, place).map(|()| self.startup.clone());
        Box::pin(std::future::ready(startup))
    }

    fn resume(&self, _: SessionId) -> HostFuture<'_, Resumed<'_>> {
        Box::pin(async move {
            Ok(Resumed::Reopened {
                product: self.host().clone(),
                place: PlaceKind::Own,
                launch: Box::pin(async move { Ok(self.started()) }),
            })
        })
    }

    fn created<'a>(
        &'a self,
        _: SessionId,
        _: &'a HostName,
        _: &'a Place,
        _: &'a BTreeSet<String>,
    ) -> HostFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn kept(&self, one: Option<SessionId>) -> HostFuture<'_, Vec<Kept>> {
        Box::pin(async move {
            let configured = &self.startup.host.product;
            let sessions = self.sessions();
            let (product, schema) = (&configured.profile.host, configured.schema);
            let ids = match one {
                None => SessionStore::ids(sessions).await,
                Some(one) => tokio::fs::try_exists(sessions.join(one.to_string()))
                    .await
                    .map(|kept| Vec::from_iter(kept.then_some(one))),
            };
            let ids =
                ids.map_err(|error| Refusal::from(crate::session::SessionError::from(error)))?;
            let kept = ids.into_iter().map(|session| Kept {
                session,
                product: product.clone(),
                schema,
                site: Site::Own,
            });
            Ok(kept.collect())
        })
    }

    fn sessions(&self) -> &Path {
        &self.startup.host.product.sessions
    }
}
